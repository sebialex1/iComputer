//! Guest AudioQueue registration for device-free, sequential MP3 rendering.
//!
//! The queue owns guest buffers while WinMF owns codec state. Guest refill
//! runs via a resumable Darwin ABI call only after releasing the bridge lock.

use super::audio_audioqueue_buffer_refill::Monitor;
use super::audio_queue::{AudioQueues, Refill, Render};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use wineglass_host::audio_mp3::{Mp3DecodeError, Mp3Decoder};
use wineglass_runtime::stubs::{
    stub_handler, GuestCallback, GuestCallbackResult, StubArgs, StubOutcome, StubRegistry,
};
use wineglass_runtime::GuestMemory;

type Status = i32;
const INVALID_PROPERTY: Status = -66684;
const PARAM: Status = -66682;
const CANNOT_START: Status = -66681;
const RUN_STATE: Status = -66678;
const PRIME_TIMED_OUT: Status = -66674;
const CODEC_NOT_FOUND: Status = -66673;
const INVALID_CODEC_ACCESS: Status = -66672;
const INVALID_OFFLINE_MODE: Status = -66668;
const UNSUPPORTED_FORMAT: Status = i32::from_be_bytes(*b"fmt?");
const BAD_CODEC_DATA: Status = i32::from_be_bytes(*b"!dat");
const AUDIO_TIMESTAMP_BYTES: u64 = 64;
const PACKET_BUDGET: u16 = 512;
const REFILL_BUDGET: u8 = 32;

// One line each per process, so a device log shows whether the software
// decoder opened and whether it ever produced signal, without per-packet noise.
static DECODER_OPENED: AtomicBool = AtomicBool::new(false);
static DECODED_PCM: AtomicBool = AtomicBool::new(false);

/// Opt-in, bounded metadata only; high-rate successes can't eat the error budget.
pub(super) struct ApiTrace {
    pub enabled: bool,
    budget: [AtomicUsize; 3],
}

impl Default for ApiTrace {
    fn default() -> Self {
        Self {
            enabled: std::env::var("WINEGLASS_AUDIO_QUEUE_TRACE").as_deref() == Ok("1"),
            budget: [
                AtomicUsize::new(32),
                AtomicUsize::new(20),
                AtomicUsize::new(16),
            ],
        }
    }
}

impl ApiTrace {
    pub fn log(&self, status: Option<i32>, repeated: bool, detail: std::fmt::Arguments<'_>) {
        if !self.take(status, repeated) {
            return;
        }
        if let Some(code) = status {
            let bytes = (code as u32).to_be_bytes();
            if bytes.iter().all(u8::is_ascii_graphic) {
                let fourcc = std::str::from_utf8(&bytes).unwrap();
                eprintln!("[AudioApi:trace] {detail} status={code} fourcc={fourcc}");
            } else {
                eprintln!("[AudioApi:trace] {detail} status={code}");
            }
        } else {
            eprintln!("[AudioApi:trace] {detail}");
        }
    }

    fn take(&self, status: Option<i32>, repeated: bool) -> bool {
        let kind = if status.is_some_and(|s| s != 0 && s != -39) {
            1
        } else if repeated {
            2
        } else {
            0
        };
        self.enabled
            && self.budget[kind]
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
    }
}

pub(super) fn fourcc(value: u32) -> String {
    let bytes = value.to_be_bytes();
    if bytes.iter().all(u8::is_ascii_graphic) {
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        format!("{value:#010x}")
    }
}

struct Backend {
    decoder: Mp3Decoder,
    busy: Arc<AtomicBool>,
}

#[derive(Default)]
struct Bridge {
    trace: ApiTrace,
    queues: AudioQueues,
    backend: BTreeMap<u64, Backend>,
    refill: Monitor,
}

type Shared = Arc<Mutex<Bridge>>;

// A continuation can be unwound by a guest fault. Drop releases the operation
// slot even then, and needs neither the API lock nor GuestMemory.
struct Invocation(Arc<AtomicBool>);

impl Drop for Invocation {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn backend_status(err: Mp3DecodeError) -> Status {
    match err {
        Mp3DecodeError::UnsupportedPlatform => CODEC_NOT_FOUND,
        Mp3DecodeError::UnsupportedFormat => UNSUPPORTED_FORMAT,
        Mp3DecodeError::InvalidPacket => BAD_CODEC_DATA,
        Mp3DecodeError::Ended => RUN_STATE,
        Mp3DecodeError::Timeout => PRIME_TIMED_OUT,
        _ => INVALID_CODEC_ACCESS,
    }
}

fn start_address(mem: &GuestMemory, addr: u64) -> Result<(), Status> {
    if addr == 0 {
        return Ok(());
    }
    let time = read_sample_time(mem, addr)?;
    let flags = mem.read_u32(addr + 56).map_err(|_| PARAM)?;
    // No host clock scheduling or absolute frame seeks in offline mode.
    if flags & !1 != 0 || time != 0.0 {
        return Err(PARAM);
    }
    Ok(())
}

fn read_sample_time(mem: &GuestMemory, addr: u64) -> Result<f64, Status> {
    if addr == 0 || !mem.is_mapped(addr, AUDIO_TIMESTAMP_BYTES) {
        return Err(PARAM);
    }
    let time = f64::from_bits(mem.read_u64(addr).map_err(|_| PARAM)?);
    if time.is_finite() {
        Ok(time)
    } else {
        Err(PARAM)
    }
}

fn word(status: Status) -> u64 {
    u64::from(status as u32)
}

fn simple<F>(r: &mut StubRegistry, shared: &Shared, name: &'static str, action: F)
where
    F: Fn(&mut Bridge, &StubArgs, &mut GuestMemory) -> Result<(), Status> + Send + 'static,
{
    let shared = shared.clone();
    r.register(
        name,
        stub_handler(move |args, mem, _| {
            let code = match shared.lock() {
                Ok(mut bridge) => {
                    let code = action(&mut bridge, args, mem).err().unwrap_or(0);
                    if bridge.trace.enabled {
                        let x = args.args;
                        let asbd = match name {
                            "AudioQueueNewOutput" => x[0],
                            "AudioQueueSetOfflineRenderFormat" => x[1],
                            _ => 0,
                        };
                        let stream = if asbd != 0 && mem.is_mapped(asbd, 40) {
                            Some((
                                mem.read_u64(asbd).ok().map(f64::from_bits),
                                mem.read_u32(asbd + 8).ok().map(fourcc),
                                mem.read_u32(asbd + 12).ok(),
                                mem.read_u32(asbd + 16).ok(),
                                mem.read_u32(asbd + 24).ok(),
                                mem.read_u32(asbd + 28).ok(),
                                mem.read_u32(asbd + 32).ok(),
                            ))
                        } else {
                            None
                        };
                        let property = if name == "AudioQueueSetProperty" {
                            let value = if x[3] as u32 == 4 && x[2] != 0 {
                                mem.read_u32(x[2]).ok()
                            } else {
                                None
                            };
                            Some((fourcc(x[1] as u32), value))
                        } else {
                            None
                        };
                        bridge.trace.log(Some(code), name == "AudioQueueEnqueueBuffer",
                            format_args!("{name} caller={:#x} x0..x6={:x?} ASBD(rate,fmt,flags,bpp,bpf,ch,bits)={stream:?} property={property:?}", args.call_site, &x[..7]));
                    }
                    code
                }
                Err(_) => INVALID_CODEC_ACCESS,
            };
            StubOutcome::Return(word(code))
        }),
    );
}

pub(super) fn install(r: &mut StubRegistry) {
    let bridge = Shared::default();
    simple(r, &bridge, "AudioQueueNewOutput", |b, a, mem| {
        let [asbd, cb, user, run_loop, mode, flags, out, _] = a.args;
        if run_loop != 0 || mode != 0 || flags as u32 != 0 || out == 0 || !mem.is_mapped(out, 8) {
            return Err(PARAM);
        }
        let id = b.queues.new_output(mem, asbd, cb, user)?;
        let result = (|| {
            let pcm = b.queues.format(id)?;
            let decoder = Mp3Decoder::new(pcm).map_err(|error| {
                eprintln!("[AudioQueue] offline MP3 decoder not opened: {error}");
                match error {
                    Mp3DecodeError::Native { .. } => CODEC_NOT_FOUND,
                    other => backend_status(other),
                }
            })?;
            if !DECODER_OPENED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[AudioQueue] software decoder opened rate={} channels={}",
                    pcm.sample_rate(),
                    pcm.channels()
                );
            }
            mem.write_u64(out, id).map_err(|_| PARAM)?;
            b.backend.insert(
                id,
                Backend {
                    decoder,
                    busy: Arc::default(),
                },
            );
            Ok(())
        })();
        if result.is_err() {
            b.queues.dispose(mem, id)?;
        }
        result
    });
    simple(r, &bridge, "AudioQueueAllocateBuffer", |b, a, mem| {
        allocate(b, mem, a.args[0], a.args[1] as u32, 0, a.args[2])
    });
    simple(
        r,
        &bridge,
        "AudioQueueAllocateBufferWithPacketDescriptions",
        |b, a, mem| {
            allocate(
                b,
                mem,
                a.args[0],
                a.args[1] as u32,
                a.args[2] as u32,
                a.args[3],
            )
        },
    );
    simple(r, &bridge, "AudioQueueFreeBuffer", |b, a, mem| {
        b.queues.free_buffer(mem, a.args[0], a.args[1])
    });
    simple(r, &bridge, "AudioQueueEnqueueBuffer", |b, a, mem| {
        b.queues
            .enqueue(mem, a.args[0], a.args[1], a.args[2] as u32, a.args[3])
    });
    simple(
        r,
        &bridge,
        "AudioQueueSetOfflineRenderFormat",
        |b, a, mem| {
            b.ensure_idle(a.args[0])?;
            b.queues
                .set_offline_format(mem, a.args[0], a.args[1], a.args[2])
        },
    );
    simple(r, &bridge, "AudioQueueStart", |b, a, mem| {
        b.ensure_idle(a.args[0])?;
        start_address(mem, a.args[1])?;
        b.queues.start_offline(a.args[0]).map_err(|status| {
            if status == INVALID_OFFLINE_MODE {
                CANNOT_START
            } else {
                status
            }
        })
    });
    simple(r, &bridge, "AudioQueueFlush", |b, a, _| {
        // Mark end-of-input; buffered and delayed PCM still needs real reads.
        b.queues.request_finish(a.args[0])
    });
    simple(r, &bridge, "AudioQueueStop", |b, a, _| {
        let id = a.args[0];
        if a.args[1] as u8 == 0 {
            // In offline mode, downstream OfflineRender calls do the draining.
            return b.queues.request_finish(id);
        }
        b.ensure_idle(id)?;
        b.backend
            .get_mut(&id)
            .ok_or(PARAM)?
            .decoder
            .reset()
            .map_err(backend_status)?;
        b.queues.reset(id)
    });
    simple(r, &bridge, "AudioQueueDispose", |b, a, mem| {
        let id = a.args[0];
        b.ensure_idle(id)?;
        // A no-work asynchronous disposal can finish immediately. Active
        // asynchronous disposal needs a scheduler so do not claim success.
        if a.args[1] as u8 == 0 && !b.queues.can_dispose_immediately(id)? {
            return Err(RUN_STATE);
        }
        b.queues.dispose(mem, id)?;
        b.backend.remove(&id);
        Ok(())
    });
    simple(r, &bridge, "AudioQueueSetProperty", |b, a, mem| {
        let id = a.args[0];
        let property = a.args[1] as u32;
        b.queues.format(id)?;
        if property == u32::from_be_bytes(*b"aqcl") {
            b.ensure_idle(id)?;
            return b
                .queues
                .set_channel_layout(mem, id, a.args[2], a.args[3] as u32);
        }
        // MP3 frames need no magic cookie. Time-pitch, metering, device and
        // unimplemented codec properties must not silently report success.
        if std::env::var_os("WINEGLASS_AUDIO_QUEUE_TRACE").is_some() {
            eprintln!(
                "[AudioQueue] unsupported property {:#010x}",
                a.args[1] as u32
            );
        }
        Err(INVALID_PROPERTY)
    });

    for (name, render) in [
        ("AudioQueueOfflineRender", true),
        ("AudioQueuePrime", false),
    ] {
        let shared = bridge.clone();
        r.register(
            name,
            stub_handler(move |a, mem, _| {
                let mode = if render {
                    let time = match read_sample_time(mem, a.args[1]) {
                        Ok(time) => time,
                        Err(s) => return StubOutcome::Return(word(s)),
                    };
                    Mode::Render {
                        time,
                        buffer: a.args[2],
                        frames: a.args[3] as u32,
                    }
                } else {
                    if a.args[2] != 0 && !mem.is_mapped(a.args[2], 4) {
                        return StubOutcome::Return(word(PARAM));
                    }
                    Mode::Prime {
                        frames: a.args[1] as u32,
                        output: a.args[2],
                    }
                };
                let operation = Operation {
                    id: a.args[0],
                    caller: a.call_site,
                    mode,
                    packets_left: PACKET_BUDGET,
                    refills_left: REFILL_BUDGET,
                };
                let lease = match shared
                    .lock()
                    .map_err(|_| INVALID_CODEC_ACCESS)
                    .and_then(|b| b.invocation(operation.id))
                {
                    Ok(lease) => lease,
                    Err(status) => return StubOutcome::Return(word(status)),
                };
                match drive(shared.clone(), operation, Arc::new(lease), mem) {
                    GuestCallbackResult::Return(code) => StubOutcome::Return(code),
                    GuestCallbackResult::Call(callback) => StubOutcome::GuestCallback(callback),
                    GuestCallbackResult::Fail(_) => StubOutcome::Return(word(INVALID_CODEC_ACCESS)),
                }
            }),
        );
    }
}

fn allocate(
    b: &mut Bridge,
    mem: &mut GuestMemory,
    id: u64,
    size: u32,
    desc_count: u32,
    out: u64,
) -> Result<(), Status> {
    if out == 0 || !mem.is_mapped(out, 8) {
        return Err(PARAM);
    }
    let buf = b.queues.allocate_buffer(mem, id, size, desc_count)?;
    if mem.write_u64(out, buf).is_err() {
        b.queues.free_buffer(mem, id, buf)?;
        return Err(PARAM);
    }
    Ok(())
}

impl Bridge {
    fn ensure_idle(&self, id: u64) -> Result<(), Status> {
        if self
            .backend
            .get(&id)
            .ok_or(PARAM)?
            .busy
            .load(Ordering::Acquire)
        {
            return Err(RUN_STATE);
        }
        Ok(())
    }

    fn invocation(&self, id: u64) -> Result<Invocation, Status> {
        let busy = &self.backend.get(&id).ok_or(PARAM)?.busy;
        busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| RUN_STATE)?;
        Ok(Invocation(busy.clone()))
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Render { time: f64, buffer: u64, frames: u32 },
    Prime { frames: u32, output: u64 },
}

#[derive(Clone, Copy)]
struct Operation {
    caller: u64,
    id: u64,
    mode: Mode,
    packets_left: u16,
    refills_left: u8,
}

fn drive(
    shared: Shared,
    mut op: Operation,
    lease: Arc<Invocation>,
    mem: &mut GuestMemory,
) -> GuestCallbackResult {
    let result = shared
        .lock()
        .map_err(|_| INVALID_CODEC_ACCESS)
        .and_then(|mut b| {
            let result = step(&mut b, &mut op, mem);
            let name = match op.mode {
                Mode::Render { .. } => "AudioQueueOfflineRender",
                _ => "AudioQueuePrime",
            };
            let status = match &result {
                Ok(None) => Some(0),
                Err(s) => Some(*s),
                Ok(Some(_)) => None,
            };
            b.trace.log(
                status,
                true,
                format_args!(
                    "{name} caller={:#x} queue={:#x} packets={} refills={}",
                    op.caller,
                    op.id,
                    PACKET_BUDGET - op.packets_left,
                    REFILL_BUDGET - op.refills_left
                ),
            );
            result
        });
    // The guard is dropped before scheduling the guest buffer callback.
    match result {
        Err(s) => GuestCallbackResult::Return(word(s)),
        Ok(None) => GuestCallbackResult::Return(0),
        Ok(Some(Refill { function, args })) => {
            op.refills_left -= 1;
            let [user, queue, buffer] = args;
            GuestCallbackResult::Call(GuestCallback::new(
                function,
                [user, queue, buffer, 0, 0, 0, 0, 0],
                move |_, mem| drive(shared.clone(), op, lease.clone(), mem),
            ))
        }
    }
}

fn step(
    b: &mut Bridge,
    op: &mut Operation,
    mem: &mut GuestMemory,
) -> Result<Option<Refill>, Status> {
    loop {
        match op.mode {
            Mode::Render {
                time,
                buffer,
                frames,
            } => {
                let outcome = b.queues.render_into(mem, op.id, buffer, time, frames)?;
                let now_us = wineglass_host::time::monotonic_nanos() / 1000;
                match &outcome {
                    Render::Frames(rendered) => b.refill.note_render(op.id, *rendered, now_us),
                    Render::NeedInput => b.refill.note_render(op.id, 0, now_us),
                }
                if let Render::Frames(_) = outcome {
                    return Ok(None);
                }
            }
            Mode::Prime { frames, output } => {
                if let Some(prepared) = b.queues.prime_status(op.id, frames)? {
                    if output != 0 {
                        mem.write_u32(output, prepared).map_err(|_| PARAM)?;
                    }
                    return Ok(None);
                }
            }
        }
        if op.packets_left == 0 || op.refills_left == 0 {
            return Err(PRIME_TIMED_OUT);
        }
        let work = b.queues.begin_decode(op.id)?.ok_or(PRIME_TIMED_OUT)?;
        op.packets_left -= 1;
        let decoder = &mut b.backend.get_mut(&op.id).ok_or(PARAM)?.decoder;
        let decoded = match work.bytes {
            Some(data) => decoder.push_packet(&data),
            None => decoder.finish(),
        };
        if !DECODED_PCM.load(Ordering::Relaxed) {
            if let Ok(samples) = &decoded {
                if samples.iter().any(|&sample| sample != 0.0) {
                    DECODED_PCM.store(true, Ordering::Relaxed);
                    eprintln!(
                        "[AudioQueue] first nonzero PCM decoded: {} samples",
                        samples.len()
                    );
                }
            }
        }
        let pcm = decoded.as_deref().map_err(|&err| {
            eprintln!("[AudioQueue] MP3 decode failed: {err}");
            backend_status(err)
        });
        if let Some(refill) = b.queues.complete_decode(op.id, work.ticket, pcm)? {
            return Ok(Some(refill));
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use wineglass_runtime::{CpuState, Machine, ResolvedImport};

    fn frame() -> Vec<u8> {
        // Original authored Huffman-one coefficient fixture; same signal as
        // the wineglass_host Windows decoder test, with no asset dependency.
        let mut frame = vec![0; 417];
        let prefix = [
            0xff, 0xfb, 0x90, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0xe9, 0x00, 0x20, 0x00, 0x00,
            0x00, 0x00, 0x0d, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa4, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x34, 0x80, 0x00, 0x00, 0x00, 0x40,
        ];
        frame[..prefix.len()].copy_from_slice(&prefix);
        frame
    }

    fn set_asbd(mem: &mut GuestMemory, p: u64, format: [u8; 4], fields: [u32; 7]) {
        mem.write_u64(p, 44_100f64.to_bits()).unwrap();
        mem.write_u32(p + 8, u32::from_be_bytes(format)).unwrap();
        for (i, val) in fields.into_iter().enumerate() {
            mem.write_u32(p + 12 + i as u64 * 4, val).unwrap();
        }
    }

    #[test]
    fn registered_queue_returns_real_samples_and_runs_a_guest_refill_that_reenqueues() {
        let names = [
            "AudioQueueNewOutput",
            "AudioQueueAllocateBuffer",
            "AudioQueueEnqueueBuffer",
            "AudioQueueSetOfflineRenderFormat",
            "AudioQueueStart",
            "AudioQueueOfflineRender",
            "AudioQueueFlush",
            "AudioQueueDispose",
            "AudioQueueSetProperty",
            "AudioQueueStop",
        ];
        let base = 0x7f00_0000;
        let mut registry = StubRegistry::new();
        install(&mut registry);
        // Assert against the resolved Mach-O aliases and call through Machine
        // rather than invoking a host-only queue or the stub closures.
        let imports = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let name = format!("_{name}");
                assert!(registry.has_handler(&name), "{name} missing");
                ResolvedImport {
                    name,
                    stub_addr: base + i as u64 * 16,
                    library: None,
                    known: true,
                }
            })
            .collect();

        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x4000);
        mem.map_region(base, 0x1000);
        let cb = 0x1200;
        let user = 0x1400;
        let asbd = 0x1500;
        let out_ptr = 0x1600;
        let timestamp = 0x1700;
        let render_bytes = 40_000;

        // Output callback increments a count, records real (queue, buffer),
        // and tail-calls the registered EnqueueBuffer stub the first time.
        for (i, insn) in [
            0xf9400004u32, // ldr x4,[x0]
            0x91000484,    // add x4,x4,#1
            0xf9000004,    // str x4,[x0]
            0xf9000401,    // str x1,[x0,#8]
            0xf9000802,    // str x2,[x0,#16]
            0xf9400c03,    // ldr x3,[x0,#24]
            0xb4000103,    // cbz x3,+0x20 (ret)
            0xf9000c1f,    // str xzr,[x0,#24]
            0xf9401009,    // ldr x9,[x0,#32]
            0xaa0103e0,    // mov x0,x1
            0xaa0303e1,    // mov x1,x3
            0xaa1f03e2,    // mov x2,xzr
            0xaa1f03e3,    // mov x3,xzr
            0xd61f0120,    // br x9
            0xd65f03c0,    // ret
        ]
        .into_iter()
        .enumerate()
        {
            mem.write_u32(cb + i as u64 * 4, insn).unwrap();
        }
        mem.write_u64(user + 32, base + 2 * 16).unwrap();
        set_asbd(&mut mem, asbd, *b".mp3", [0, 417, 1152, 0, 2, 0, 0]);
        let mut m = Machine::new(CpuState::new(0x1800, 0x4fe0), mem, registry, imports);
        let call = |m: &mut Machine, ord: u64, args: &[u64]| -> i32 {
            m.call_guest_callback(base + ord * 16, args, &[], 15_000)
                .unwrap() as i32
        };
        assert_eq!(call(&mut m, 0, &[asbd, cb, user, 0, 0, 0, out_ptr]), 0);
        let q = m.memory.read_u64(out_ptr).unwrap();
        // Non-offline mode must not pretend to have opened a device.
        assert_ne!(call(&mut m, 4, &[q, 0]), 0);
        assert_ne!(call(&mut m, 8, &[q, 0xdead_beef, 0, 0]), 0);
        let layout = 0x1800;
        let aqcl = u64::from(u32::from_be_bytes(*b"aqcl"));
        m.memory.write_u32(layout, 0x0065_0002).unwrap();
        assert_eq!(call(&mut m, 8, &[q, aqcl, layout, 12]), 0);
        assert_eq!(call(&mut m, 8, &[q, aqcl, layout, 8]), -66683);
        m.memory.write_u32(layout, 0x0064_0001).unwrap();
        assert_eq!(call(&mut m, 8, &[q, aqcl, layout, 12]), -66675);
        m.memory.write_u32(layout, 0x0065_0002).unwrap();
        m.memory.write_u32(layout + 8, 1).unwrap();
        assert_eq!(call(&mut m, 8, &[q, aqcl, layout, 12]), -66675);
        m.memory.write_u32(layout + 8, 0).unwrap();
        set_asbd(&mut m.memory, asbd, *b"lpcm", [12, 4, 1, 4, 2, 16, 0]);
        assert_eq!(call(&mut m, 3, &[q, asbd, 0]), 0);

        let allocate = |m: &mut Machine, bytes| {
            assert_eq!(call(m, 1, &[q, bytes, out_ptr]), 0);
            m.memory.read_u64(out_ptr).unwrap()
        };
        let output = allocate(&mut m, render_bytes);
        let first = allocate(&mut m, 417);
        let second = allocate(&mut m, 417 * 7);
        let origin = frame();
        for (b, times) in [(first, 1), (second, 7)] {
            let bytes = origin.repeat(times);
            let audio = m.memory.read_u64(b + 8).unwrap();
            m.memory.write_bytes(audio, &bytes).unwrap();
            m.memory.write_u32(b + 16, bytes.len() as u32).unwrap();
        }
        // Stereo Madness's packet-aligned seek primes an empty buffer at
        // sample 1152, then provides compressed frames starting there.
        assert_eq!(call(&mut m, 9, &[q, 1]), 0);
        assert_eq!(call(&mut m, 4, &[q, 0]), 0);
        m.memory.write_u32(timestamp + 56, 1).unwrap();
        m.memory.write_u64(timestamp, 1152f64.to_bits()).unwrap();
        assert_eq!(call(&mut m, 5, &[q, timestamp, output, 0]), 0);
        assert_eq!(
            m.memory.read_u64(user).unwrap(),
            0,
            "zero-frame seek refilled"
        );
        assert_eq!(m.memory.read_u32(output + 16).unwrap(), 0);
        m.memory.write_u64(timestamp, 0).unwrap();
        assert_eq!(call(&mut m, 5, &[q, timestamp, output, 0]), -66682);
        m.memory.write_u64(timestamp, 1152f64.to_bits()).unwrap();
        m.memory.write_u64(user + 24, second).unwrap();

        assert_eq!(call(&mut m, 2, &[q, first, 0, 0]), 0);
        assert_eq!(call(&mut m, 5, &[q, timestamp, output, 1600]), 0);
        assert_eq!(m.memory.read_u32(output + 16).unwrap(), 1600 * 4);
        assert_eq!(m.memory.read_u64(user).unwrap(), 1);
        assert_eq!(m.memory.read_u64(user + 8).unwrap(), q);
        assert_eq!(m.memory.read_u64(user + 16).unwrap(), first);
        assert_eq!(m.memory.read_u64(user + 24).unwrap(), 0);

        let data = m.memory.read_u64(output + 8).unwrap();
        assert!(m
            .memory
            .read_bytes(data, 1600 * 4)
            .unwrap()
            .iter()
            .any(|&b| b != 0));
        assert_eq!(call(&mut m, 6, &[q]), 0);
        m.memory.write_u64(timestamp, 2752f64.to_bits()).unwrap();
        assert_eq!(call(&mut m, 5, &[q, timestamp, output, 9_000]), 0);
        assert_eq!(m.memory.read_u64(user).unwrap(), 2);
        assert_eq!(m.memory.read_u64(user + 16).unwrap(), second);
        let bytes = m.memory.read_u32(output + 16).unwrap();
        assert!(bytes > 5_000 * 4 && bytes < 9_000 * 4);
        assert_eq!(call(&mut m, 7, &[q, 1]), 0);
        assert!(!m.memory.is_mapped(output, 1));
    }
}
