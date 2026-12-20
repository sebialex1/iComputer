//! Opt-in deterministic guest tap for the explicit headless display loop.
//! No host pointer or desktop APIs are involved.
use anyhow::{bail, ensure, Context, Result};
use std::env;
use std::sync::{Arc, Mutex};
use wineglass_frameworks::{FrameworkState, GuestTouch, GuestTouchPhase};
use wineglass_graphics::SceneNode;
use wineglass_runtime::Machine;

const ENV: &str = "WINEGLASS_HEADLESS_TAP";
const MAX_TICK: u32 = 3600;
const STEP_BUDGET: u64 = 192_000_000;
const RELEASE_AFTER: f64 = 1.0 / 120.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeadlessTap {
    pub tick: u32,
    pub x: f64,
    pub y: f64,
}

impl HeadlessTap {
    /// Call this only when the caller has explicitly selected headless mode.
    pub fn from_env() -> Result<Option<Self>> {
        match env::var(ENV) {
            Ok(raw) => Self::parse(&raw).map(Some),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(err) => Err(err).with_context(|| format!("could not read {ENV}")),
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let mut fields = raw.split(',').map(str::trim);
        let (Some(tick), Some(x), Some(y), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            bail!("{ENV} expects tick,x,y");
        };
        let tick = tick.parse::<u32>().context("invalid headless tap tick")?;
        let x = x
            .parse::<f64>()
            .context("invalid headless tap x coordinate")?;
        let y = y
            .parse::<f64>()
            .context("invalid headless tap y coordinate")?;
        ensure!(
            (1..=MAX_TICK).contains(&tick),
            "headless tap tick must be in 1..={MAX_TICK}"
        );
        ensure!(
            x.is_finite() && y.is_finite() && x >= 0.0 && y >= 0.0,
            "headless tap coordinates must be finite and nonnegative"
        );
        Ok(Self { tick, x, y })
    }

    /// Run once after this tap's display tick has finished. Ok(2) means that
    /// both actual guest IMPs ran, not that any particular UI transition occurred.
    pub fn run(
        &self,
        fw: &Arc<Mutex<FrameworkState>>,
        machine: &mut Machine,
        time: f64,
    ) -> Result<u8> {
        let release_time = time + RELEASE_AFTER;
        ensure!(
            time.is_finite() && time >= 0.0 && release_time.is_finite() && release_time > time,
            "invalid headless tap timestamp"
        );
        {
            let state = fw
                .lock()
                .map_err(|_| anyhow::anyhow!("guest framework state was poisoned"))?;
            self.require_drawn_frame(&state)?;
        }
        let began = self.deliver(fw, machine, GuestTouchPhase::Began, time);
        match began {
            Ok(true) => {}
            other => {
                // A missing/faulting Begin can leave a captured gesture. Reset
                // the bridge without entering guest code after a failed press.
                if let Ok(mut state) = fw.lock() {
                    let _ = state.prepare_touch(self.sample(GuestTouchPhase::Cancelled, time));
                    state.finish_touch();
                }
                other?;
                bail!("headless tap found no guest touchesBegan:withEvent: callback");
            }
        }
        ensure!(
            self.deliver(fw, machine, GuestTouchPhase::Ended, release_time)?,
            "headless tap delivered Began but found no guest touchesEnded:withEvent: callback"
        );
        Ok(2)
    }

    fn require_drawn_frame(&self, state: &FrameworkState) -> Result<()> {
        ensure!(
            state.key_window.is_some(),
            "headless tap requires a guest key window"
        );
        let Some(SceneNode::Surface { frame, draws, .. }) = state
            .gl
            .get(&state.current_context)
            .and_then(|gl| gl.front.as_ref())
        else {
            bail!("headless tap requires a presented guest surface on the active context");
        };
        ensure!(
            draws.iter().any(|draw| draw.vertices.len() >= 3),
            "headless tap refuses a clear-only guest frame"
        );
        ensure!(
            frame.x == 0.0
                && frame.y == 0.0
                && frame.width.is_finite()
                && frame.height.is_finite()
                && frame.width > 0.0
                && frame.height > 0.0,
            "headless tap requires a positive guest surface at origin zero"
        );
        ensure!(
            self.x >= 0.0
                && self.y >= 0.0
                && self.x < f64::from(frame.width)
                && self.y < f64::from(frame.height),
            "headless tap ({},{}) outside guest surface {}x{}",
            self.x,
            self.y,
            frame.width,
            frame.height,
        );
        Ok(())
    }

    fn sample(&self, phase: GuestTouchPhase, timestamp: f64) -> GuestTouch {
        GuestTouch {
            phase,
            x: self.x,
            y: self.y,
            timestamp,
        }
    }

    pub(crate) fn deliver(
        &self,
        fw: &Arc<Mutex<FrameworkState>>,
        machine: &mut Machine,
        phase: GuestTouchPhase,
        timestamp: f64,
    ) -> Result<bool> {
        let call = {
            let mut state = fw
                .lock()
                .map_err(|_| anyhow::anyhow!("guest framework state was poisoned"))?;
            state.prepare_touch(self.sample(phase, timestamp))
        };
        // Guest selectors reached by this IMP need the same framework lock.
        // Do not hold it during execution. Terminal cleanup also runs on error.
        let result = if let Some(call) = call {
            machine
                .call_guest_callback(call.imp, &call.args, &[], STEP_BUDGET)
                .map(|_| true)
                .with_context(|| format!("headless guest touch {phase:?} callback failed"))
        } else {
            Ok(false)
        };
        fw.lock()
            .map_err(|_| anyhow::anyhow!("guest framework state was poisoned"))?
            .finish_touch();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_graphics::scene::{Draw, Vertex};
    use wineglass_graphics::Rect;
    use wineglass_runtime::{CpuState, GuestMemory, StubRegistry};

    #[test]
    fn tap_parser_requires_three_fields_and_bounded_finite_values() {
        assert_eq!(
            HeadlessTap::parse(" 19,406.5, 197 ").unwrap(),
            HeadlessTap {
                tick: 19,
                x: 406.5,
                y: 197.0
            },
        );
        for malformed in [
            "",
            "19,406",
            "19,406,197,",
            "0,406,197",
            "3601,406,197",
            "19,-1,0",
            "19,NaN,1",
            "19,1,inf",
            "19,,1",
            "2.0,1,1",
        ] {
            assert!(HeadlessTap::parse(malformed).is_err(), "{malformed:?}");
        }
    }

    #[test]
    fn tap_calls_real_emulated_handlers_only_when_frame_and_bounds_qualify() {
        let fw = Arc::new(Mutex::new(FrameworkState::new()));
        let view = 0x1100;
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        // Two synthetic guest IMPs record Began and Ended in typed view ivars.
        // mov w8,#42; str w8,[x0,#8]; ret; (then #77 at +16).
        for (addr, code) in [
            (0x1800, [0x5280_0548, 0xb900_0808, 0xd65f_03c0]),
            (0x1820, [0x5280_09a8, 0xb900_1008, 0xd65f_03c0]),
        ] {
            for (i, w) in code.into_iter().enumerate() {
                mem.write_u32(addr + (i as u64) * 4, w).unwrap();
            }
        }
        {
            let mut state = fw.lock().unwrap();
            let window = state.objc.alloc_object("UIWindow");
            let class = state
                .objc
                .register_class("FixtureTapView", Some("UIView"), Vec::new());
            state.objc.alloc_object_at(view, "FixtureTapView");
            state.key_window = Some(window);
            state.ensure_view(window).unwrap().subviews.push(view);
            state.ensure_view(view).unwrap().frame = Rect {
                x: 0.0,
                y: 0.0,
                width: 390.0,
                height: 844.0,
            };
            for (sel, imp) in [
                ("touchesBegan:withEvent:", 0x1800),
                ("touchesEnded:withEvent:", 0x1820),
            ] {
                let sel = state.objc.intern_selector(sel);
                assert!(state.objc.add_method(class, sel, imp));
            }
        }
        let mut machine = Machine::new(
            CpuState::default(),
            mem,
            StubRegistry::with_builtins(),
            vec![],
        );
        let tap = HeadlessTap::parse("19,100,200").unwrap();
        assert!(tap.run(&fw, &mut machine, 19.0 / 60.0).is_err());
        {
            let mut state = fw.lock().unwrap();
            state.current_context = 17;
            state.gl.entry(17).or_default().front = Some(SceneNode::Surface {
                frame: Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 390.0,
                    height: 844.0,
                },
                clear: [0.0; 4],
                draws: Arc::new(vec![Draw {
                    vertices: [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]]
                        .into_iter()
                        .map(|pos| Vertex {
                            pos,
                            uv: [0.0, 0.0],
                            color: [255; 4],
                        })
                        .collect(),
                    texture: None,
                    resident: None,
                    additive: false,
                    sampler: None,
                }]),
            });
        }
        let outside = HeadlessTap::parse("19,390,200").unwrap();
        assert!(outside.run(&fw, &mut machine, 19.0 / 60.0).is_err());
        assert_eq!(machine.memory.read_u32(view + 8).unwrap(), 0);
        assert_eq!(tap.run(&fw, &mut machine, 19.0 / 60.0).unwrap(), 2);
        assert_eq!(machine.memory.read_u32(view + 8).unwrap(), 42);
        assert_eq!(machine.memory.read_u32(view + 16).unwrap(), 77);
    }
}
