//! Bounded, opt-in retained draw coverage and offscreen CPU timing.
use std::sync::{
    atomic::{AtomicU32, Ordering},
    OnceLock,
};
use wineglass_graphics::scene::Vertex;

const MAX_TRIANGLES: usize = 128;
const MAX_GROUPS: usize = 16;
const MAX_LOG_LINES: u32 = 384;
const MAX_CHANGES_PER_FRAME: usize = 6;
const CHANGE_INTERVAL: u64 = 6;
const ROWS: [f32; 3] = [0.25, 0.5, 0.75];
const BINS: usize = 16;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("WINEGLASS_LARGE_DRAW_TRACE").is_some())
}

fn take_slot(used: &AtomicU32, limit: u32) -> bool {
    let mut n = used.load(Ordering::Relaxed);
    while n < limit {
        match used.compare_exchange_weak(n, n + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(value) => n = value,
        }
    }
    false
}

fn log_slot() -> bool {
    static USED: AtomicU32 = AtomicU32::new(0);
    take_slot(&USED, MAX_LOG_LINES)
}

#[derive(Clone, Copy, Debug)]
struct Coverage {
    xy: [f32; 4],
    uv: [f32; 4],
    rows: [u16; 3],
    sampled: usize,
}

fn bounds_extend(bounds: &mut [f32; 4], [x, y]: [f32; 2]) {
    bounds[0] = bounds[0].min(x);
    bounds[1] = bounds[1].min(y);
    bounds[2] = bounds[2].max(x);
    bounds[3] = bounds[3].max(y);
}

fn measure(vertices: &[Vertex], clip: [f32; 4]) -> Option<Coverage> {
    let count = vertices.len() / 3;
    if count == 0 {
        return None;
    }
    let empty = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    let mut result = Coverage {
        xy: empty,
        uv: empty,
        rows: [0; 3],
        sampled: count.min(MAX_TRIANGLES),
    };
    for sample in 0..result.sampled {
        // Even coverage including both ends; precise for ordinary sprite batches.
        let index = sample * (count - 1) / (result.sampled - 1).max(1);
        let tri = &vertices[index * 3..][..3];
        for v in tri {
            bounds_extend(&mut result.xy, v.pos);
            bounds_extend(&mut result.uv, v.uv);
        }
        for (row, y) in result.rows.iter_mut().zip(ROWS) {
            if y < clip[1] || y >= clip[3] {
                continue;
            }
            let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
            for edge in 0..3 {
                let [ax, ay] = tri[edge].pos;
                let [bx, by] = tri[(edge + 1) % 3].pos;
                if y >= ay.min(by) && y < ay.max(by) {
                    let x = ax + (bx - ax) * (y - ay) / (by - ay);
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
            lo = lo.max(clip[0]);
            hi = hi.min(clip[2]);
            if lo >= hi {
                continue;
            }
            let from = (lo.clamp(0., 1.) * BINS as f32).floor() as u32;
            let to = (hi.clamp(0., 1.) * BINS as f32).ceil() as u32;
            *row |= (((1u32 << to) - 1) ^ ((1u32 << from) - 1)) as u16;
        }
    }
    Some(result)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) framebuffer: u32,
    pub(super) program: u32,
    pub(super) texture: u32,
    pub(super) offscreen: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BatchState {
    pub(super) pixel_size: [i32; 2],
    pub(super) viewport: [i32; 4],
    pub(super) scissor: Option<[i32; 4]>,
    pub(super) scissor_applied: bool,
    pub(super) wrap: [u32; 2],
    pub(super) filter: [u32; 2],
}

impl BatchState {
    fn clip(self) -> [f32; 4] {
        let Some([x, y, w, h]) = self.scissor.filter(|_| self.scissor_applied) else {
            return [0., 0., 1., 1.];
        };
        let norm = |v: i32, axis: usize| (v as f32 / self.pixel_size[axis] as f32).clamp(0., 1.);
        [
            norm(x, 0),
            1. - norm(y.saturating_add(h.max(0)), 1),
            norm(x.saturating_add(w.max(0)), 0),
            1. - norm(y, 1),
        ]
    }
}

#[derive(Clone, Debug)]
struct Group {
    key: Key,
    texture_size: [usize; 2],
    state: BatchState,
    batch_range: [usize; 2],
    batches: usize,
    triangles: usize,
    mixed_state: bool,
    coverage: Coverage,
    last_change_report: u64,
    pending_change: bool,
}

impl Group {
    fn merge(&mut self, rhs: Self) {
        self.batch_range[1] = rhs.batch_range[1];
        self.batches += 1;
        self.triangles += rhs.triangles;
        self.mixed_state |= self.state != rhs.state || self.texture_size != rhs.texture_size;
        self.coverage.sampled += rhs.coverage.sampled;
        let merge = |b: &mut [f32; 4], [x, y, u, v]: [f32; 4]| {
            bounds_extend(b, [x, y]);
            bounds_extend(b, [u, v]);
        };
        merge(&mut self.coverage.xy, rhs.coverage.xy);
        merge(&mut self.coverage.uv, rhs.coverage.uv);
        for (a, b) in self.coverage.rows.iter_mut().zip(rhs.coverage.rows) {
            *a |= b;
        }
    }

    fn topology_changed(&self, before: &Self) -> bool {
        let outside =
            |[u0, v0, u1, v1]: [f32; 4]| [u0 < -0.001, v0 < -0.001, u1 > 1.001, v1 > 1.001];
        self.batches != before.batches
            || self.coverage.rows != before.coverage.rows
            || outside(self.coverage.uv) != outside(before.coverage.uv)
            || self.texture_size != before.texture_size
            || self.state != before.state
            || self.mixed_state != before.mixed_state
    }

    fn log(&self, frame: u64, event: &str, window_batches: usize, erased: usize, dropped: usize) {
        let Key {
            framebuffer,
            program,
            texture,
            offscreen,
        } = self.key;
        let Coverage {
            xy,
            uv,
            rows,
            sampled,
        } = self.coverage;
        let BatchState {
            pixel_size,
            viewport,
            scissor,
            scissor_applied,
            wrap,
            filter,
        } = self.state;
        let path = if offscreen { "offscreen" } else { "window" };
        eprintln!(
            "[gles:large-draw] frame={frame} event={event} path={path} fbo={framebuffer} \
             program={program} texture={texture} image={:?} target={pixel_size:?} batches={} \
             batch_range={:?} window_batches={window_batches} window_erased={erased} \
             excluded_groups={dropped} triangles={sampled}/{} viewport={viewport:?} \
             scissor={scissor:?} scissor_applied={scissor_applied} mixed_state={} \
             guest_wrap={wrap:#x?} guest_min_mag={filter:#x?} bbox={xy:.3?} uv={uv:.3?} \
             coverage_at_y_25_50_75={rows:04x?}",
            self.texture_size, self.batches, self.batch_range, self.triangles, self.mixed_state
        );
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Trace {
    frame: u64,
    ordinal: usize,
    current: Vec<Group>,
    prior: Vec<Group>,
    erased: usize,
    dropped: usize,
}

impl Trace {
    pub(super) fn record(
        &mut self,
        key: Key,
        texture_size: [usize; 2],
        state: BatchState,
        window_batch: usize,
        vertices: &[Vertex],
    ) {
        self.ordinal = self.ordinal.saturating_add(1);
        let batch = if key.offscreen {
            self.ordinal
        } else {
            window_batch
        };
        let known = self.current.iter().position(|g| g.key == key);
        if known.is_none() && self.current.len() >= MAX_GROUPS {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let Some(coverage) = measure(vertices, state.clip()) else {
            return;
        };
        let [x, y, u, v] = coverage.xy;
        // Look at large geometry, even if some or all of it lies off screen.
        if (u - x).min(1.).max(0.) * (v - y).min(1.).max(0.) < 0.125 && known.is_none() {
            return;
        }
        let group = Group {
            key,
            texture_size,
            state,
            batch_range: [batch; 2],
            batches: 1,
            triangles: vertices.len() / 3,
            mixed_state: false,
            coverage,
            last_change_report: 0,
            pending_change: false,
        };
        if let Some(i) = known {
            self.current[i].merge(group);
        } else {
            self.current.push(group);
        }
    }

    pub(super) fn clear_window(&mut self) {
        let before = self.current.len();
        self.current.retain(|g| g.key.offscreen);
        self.erased = self.erased.saturating_add(before - self.current.len());
    }

    pub(super) fn present(&mut self, window_batches: usize) {
        self.frame = self.frame.saturating_add(1);
        let frame = self.frame;
        let mut budget = MAX_CHANGES_PER_FRAME;
        let mut emit = |group: &Group, event| {
            if budget == 0 || !log_slot() {
                return false;
            }
            budget -= 1;
            group.log(frame, event, window_batches, self.erased, self.dropped);
            true
        };
        for old in &self.prior {
            if !self.current.iter().any(|g| g.key == old.key) {
                emit(old, "left");
            }
        }
        for new in &mut self.current {
            if let Some(old) = self.prior.iter().find(|g| g.key == new.key) {
                new.last_change_report = old.last_change_report;
                new.pending_change = old.pending_change || new.topology_changed(old);
                let changed = new.pending_change
                    && frame.saturating_sub(old.last_change_report) >= CHANGE_INTERVAL;
                if (changed || frame % 120 == 0)
                    && emit(new, if changed { "changed" } else { "sample" })
                {
                    new.last_change_report = frame;
                    new.pending_change = false;
                }
            } else if emit(new, "entered") {
                new.last_change_report = frame;
            }
        }
        std::mem::swap(&mut self.current, &mut self.prior);
        self.current.clear();
        self.ordinal = 0;
        self.erased = 0;
        self.dropped = 0;
    }
}

use std::time::{Duration, Instant};

pub(super) fn cpu_start() -> Option<Instant> {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    ENABLED
        .get_or_init(|| std::env::var_os("WINEGLASS_GLES_CPU_TRACE").is_some())
        .then(Instant::now)
}

#[derive(Clone, Debug, Default)]
struct CpuWindow {
    clears: u64,
    draws: u64,
    rejected_draws: u64,
    fast_blits: u64,
    triangles: u64,
    clear_target_pixels: u64,
    draw_target_pixels: u64,
    clear_sum: Duration,
    raster_sum: Duration,
    clear_max: Duration,
    raster_max: Duration,
}

#[derive(Clone, Debug, Default)]
pub(super) struct CpuTrace {
    start: Option<Instant>,
    window: CpuWindow,
}

impl CpuTrace {
    pub(super) fn record_clear(&mut self, start: Instant, elapsed: Duration, [w, h]: [usize; 2]) {
        self.start.get_or_insert(start);
        self.window.clears += 1;
        self.window.clear_target_pixels += (w * h) as u64;
        self.window.clear_sum += elapsed;
        self.window.clear_max = self.window.clear_max.max(elapsed);
    }

    pub(super) fn record_draw(
        &mut self,
        start: Instant,
        elapsed: Duration,
        [w, h]: [usize; 2],
        triangles: usize,
        accepted: bool,
        fast_blit: bool,
    ) {
        self.start.get_or_insert(start);
        self.window.draws += 1;
        self.window.rejected_draws += u64::from(!accepted);
        self.window.fast_blits += u64::from(fast_blit);
        self.window.triangles += triangles as u64;
        self.window.draw_target_pixels += (w * h) as u64;
        self.window.raster_sum += elapsed;
        self.window.raster_max = self.window.raster_max.max(elapsed);
    }

    fn take_if_ready(&mut self, now: Instant) -> Option<(Duration, CpuWindow)> {
        let span = now.saturating_duration_since(self.start?);
        if span < Duration::from_secs(1) {
            return None;
        }
        self.start = None;
        Some((span, std::mem::take(&mut self.window)))
    }

    pub(super) fn present(&mut self) {
        let Some((span, w)) = self.take_if_ready(Instant::now()) else {
            return;
        };
        static COUNT: AtomicU32 = AtomicU32::new(0);
        if !take_slot(&COUNT, 180) {
            return;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.;
        eprintln!(
            "[gles:offscreen-cpu] interval_ms={:.0} clear_calls={} draw_calls={} rejected={} fast_blits={} \
             triangles={} clear_target_pixels={} draw_target_pixels={} \
             clear_total_ms={:.2} clear_max_ms={:.2} raster_total_ms={:.2} raster_max_ms={:.2}",
            ms(span),
            w.clears,
            w.draws,
            w.rejected_draws,
            w.fast_blits,
            w.triangles,
            w.clear_target_pixels,
            w.draw_target_pixels,
            ms(w.clear_sum),
            ms(w.clear_max),
            ms(w.raster_sum),
            ms(w.raster_max)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_trace_distinguishes_a_middle_gap_without_inspecting_pixels() {
        let v = |pos: [f32; 2]| Vertex {
            pos,
            uv: [pos[0] * 2., pos[1]],
            color: [0; 4],
        };
        let quad = |l, r| [[l, 0.], [r, 0.], [r, 1.], [l, 0.], [r, 1.], [l, 1.]].map(v);
        let mut vertices = quad(0., 0.25).to_vec();
        vertices.extend(quad(0.75, 1.));
        let full = measure(&vertices, [0., 0., 1., 1.]).unwrap();
        assert_eq!(full.xy, [0., 0., 1., 1.]); // A union bbox alone hides the gap.
        assert_eq!(full.uv, [0., 0., 2., 1.]);
        assert_eq!(full.rows, [0xf00f; 3]);
        let clipped = measure(&vertices, [0.125, 0., 0.875, 1.]).unwrap();
        assert_eq!(clipped.rows, [0x300c; 3]);
    }

    #[test]
    fn cpu_summary_waits_one_second_and_resets_its_counts_and_maxima() {
        let start = Instant::now();
        let mut t = CpuTrace::default();
        t.record_clear(start, Duration::from_millis(4), [8, 8]);
        t.record_clear(start, Duration::from_millis(2), [4, 4]);
        t.record_draw(start, Duration::from_millis(7), [8, 8], 3, true, true);
        t.record_draw(start, Duration::from_millis(9), [8, 8], 1, false, false);
        assert!(t
            .take_if_ready(start + Duration::from_millis(999))
            .is_none());
        let (_, w) = t.take_if_ready(start + Duration::from_secs(1)).unwrap();
        assert_eq!(w.fast_blits, 1);
        assert_eq!(
            (w.clears, w.draws, w.rejected_draws, w.triangles),
            (2, 2, 1, 4)
        );
        assert_eq!((w.clear_target_pixels, w.draw_target_pixels), (80, 128));
        assert_eq!((w.clear_sum.as_millis(), w.clear_max.as_millis()), (6, 4));
        assert_eq!(
            (w.raster_sum.as_millis(), w.raster_max.as_millis()),
            (16, 9)
        );
        assert!(t.take_if_ready(start + Duration::from_secs(2)).is_none());
    }
}
