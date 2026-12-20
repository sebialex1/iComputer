//! Single-guest-thread CoreAnimation display-link scheduling.
use super::*;

const DISPLAY_HZ: u32 = 60;
const DUE_EPSILON: f64 = 1e-8;
const MAX_LINKS: usize = 64;

#[derive(Clone, Debug)]
pub(super) struct Link {
    pub(super) target: u64,
    pub(super) selector: String,
    pub(super) run_loop: Option<u64>,
    pub(super) mode: u64,
    pub(super) paused: bool,
    pub(super) fps: u32,
    pub(super) due: Option<f64>,
    pub(super) timestamp: f64,
}

impl Link {
    fn active(&self) -> bool {
        self.run_loop.is_some() && !self.paused
    }

    fn period(&self) -> f64 {
        1.0 / f64::from(self.fps)
    }

    fn set_fps(&mut self, fps: u32) {
        if self.fps != fps {
            self.fps = fps;
            if self.due.is_some() {
                self.due = Some(self.timestamp + self.period());
            }
        }
    }

    fn advance(&mut self, now: f64) -> u64 {
        let deadline = self.due.unwrap_or(now);
        let period = self.period();
        // Keep the cadence phase. Dispatch at most once for this poll even
        // after a stall; skip elapsed slots instead of replaying callbacks.
        let skipped = ((now + DUE_EPSILON - deadline) / period).floor().max(0.0);
        self.due = Some(deadline + period * (skipped + 1.0));
        self.timestamp = now;
        skipped as u64
    }
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    match (class, name) {
        ("CADisplayLink", "displayLinkWithTarget:selector:") => {
            let [_, _, target, sel, ..] = a.args;
            if target == 0 || sel == 0 || g.display_links.len() >= MAX_LINKS {
                return Some(StubOutcome::Return(0));
            }
            let selector = g.objc.selector_name(sel).map(str::to_owned).or_else(|| {
                mem.read_cstring(sel, 256).ok().filter(|value| {
                    !value.is_empty()
                        && value.len() < 256
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
                })
            });
            let Some(selector) = selector else {
                return Some(StubOutcome::Return(0));
            };
            let id = g.objc.alloc_object("CADisplayLink");
            g.display_links.insert(
                id,
                Link {
                    target,
                    selector,
                    run_loop: None,
                    mode: 0,
                    paused: false,
                    fps: DISPLAY_HZ,
                    due: None,
                    timestamp: 0.0,
                },
            );
            Some(StubOutcome::Return(id))
        }
        ("NSRunLoop", "currentRunLoop" | "mainRunLoop") => {
            let id = match g.main_run_loop {
                Some(id) => id,
                None => {
                    let id = g.objc.alloc_object("NSRunLoop");
                    g.main_run_loop = Some(id);
                    id
                }
            };
            Some(StubOutcome::Return(id))
        }
        _ => None,
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
) -> Option<StubOutcome> {
    if name == "maximumFramesPerSecond" && g.objc.object_class(object) == Some("UIScreen") {
        return Some(StubOutcome::Return(u64::from(DISPLAY_HZ)));
    }
    let link = g.display_links.get_mut(&object)?;
    match name {
        "addToRunLoop:forMode:" => {
            let loop_id = a.args[2];
            if g.main_run_loop == Some(loop_id)
                && (link.run_loop != Some(loop_id) || link.mode != a.args[3])
            {
                link.run_loop = Some(loop_id);
                link.mode = a.args[3];
                link.due = None;
                eprintln!(
                    "[wineglass:display] scheduled display-link {object:#x} selector={} fps={}",
                    link.selector, link.fps
                );
            }
        }
        "removeFromRunLoop:forMode:" => {
            if link.run_loop == Some(a.args[2]) && link.mode == a.args[3] {
                link.run_loop = None;
                link.due = None;
            }
        }
        "setPreferredFramesPerSecond:" => {
            let fps = a.args[2] as i64;
            if fps >= 0 {
                link.set_fps(if fps == 0 {
                    DISPLAY_HZ
                } else {
                    fps.min(i64::from(DISPLAY_HZ)) as u32
                });
            }
        }
        "setPreferredFrameRateRange:" => {
            let requested = f32::from_bits(a.fp[2] as u32);
            if requested.is_finite() && requested >= 0.0 {
                link.set_fps(if requested == 0.0 {
                    DISPLAY_HZ
                } else {
                    requested.round().clamp(1.0, DISPLAY_HZ as f32) as u32
                });
            }
        }
        "setPaused:" => {
            let paused = a.args[2] != 0;
            if link.paused != paused {
                link.paused = paused;
                link.due = None;
            }
        }
        "isPaused" => return Some(StubOutcome::Return(link.paused as u64)),
        "preferredFramesPerSecond" => return Some(StubOutcome::Return(u64::from(link.fps))),
        "timestamp" => return Some(StubOutcome::ReturnFloat(link.timestamp.to_bits())),
        "targetTimestamp" => {
            return Some(StubOutcome::ReturnFloat(
                link.due
                    .unwrap_or_else(|| link.timestamp + link.period())
                    .to_bits(),
            ));
        }
        "duration" => {
            return Some(StubOutcome::ReturnFloat(
                (1.0 / f64::from(DISPLAY_HZ)).to_bits(),
            ));
        }
        "invalidate" => {
            g.display_links.remove(&object);
        }
        _ => return None,
    }
    Some(StubOutcome::Return(0))
}

impl FrameworkState {
    /// Resolve due guest IMPs and advance display time before invoking them.
    /// The caller must drop the framework lock before entering guest code.
    pub fn next_display_callbacks(&mut self, now: f64) -> Vec<ButtonAction> {
        self.next_display_callbacks_with_skips(now).0
    }

    /// The missed slots are expired guest display deadlines, not host redraws.
    pub fn next_display_callbacks_with_skips(&mut self, now: f64) -> (Vec<ButtonAction>, u64) {
        if !self
            .next_display_deadline(now)
            .is_some_and(|deadline| deadline <= now + DUE_EPSILON)
        {
            return (Vec::new(), 0);
        }
        let mut ids: Vec<_> = self.display_links.keys().copied().collect();
        ids.sort_unstable();
        let mut actions = Vec::new();
        let mut skipped = 0u64;
        for id in ids {
            let link = self.display_links.get_mut(&id).expect("live display link");
            if !link.active() || link.due.is_some_and(|due| now + DUE_EPSILON < due) {
                continue;
            }
            let class = self.objc.object_class(link.target).map(str::to_owned);
            let Some(imp) = class
                .as_deref()
                .and_then(|c| self.objc.lookup_guest_imp(c, &link.selector))
            else {
                eprintln!(
                    "[compatibility] display link has no guest implementation for {}",
                    link.selector
                );
                link.run_loop = None;
                continue;
            };
            skipped = skipped.saturating_add(link.advance(now));
            let selector = self.objc.intern_selector(&link.selector);
            actions.push(ButtonAction {
                sender: id,
                target: link.target,
                selector,
                imp,
            });
        }
        (actions, skipped)
    }

    /// The earliest active guest deadline, in the same epoch as
    /// next_display_callbacks. A newly scheduled/resumed link is due now.
    pub fn next_display_deadline(&self, now: f64) -> Option<f64> {
        if !now.is_finite() || now < 0.0 {
            return None;
        }
        self.display_links
            .values()
            .filter(|link| link.active())
            .map(|link| link.due.unwrap_or(now))
            .reduce(f64::min)
    }

    pub fn has_active_display_links(&self) -> bool {
        self.display_links.values().any(Link::active)
    }

    pub fn guest_draw_batches(&self) -> usize {
        self.gl
            .values()
            .filter_map(|gl| match &gl.front {
                Some(SceneNode::Surface { draws, .. }) => Some(draws.len()),
                _ => None,
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wineglass_runtime::stubs::StubArgs;

    fn args(x2: u64, x3: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, x2, x3, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn link_at(g: &mut FrameworkState, fps: u64) -> (u64, u64) {
        let c = g
            .objc
            .register_class("PacingTarget", Some("NSObject"), vec![]);
        let sel = g.objc.intern_selector("tick:");
        g.objc.add_method(c, sel, 0x1700);
        let target = g.objc.alloc_object("PacingTarget");
        let mem = GuestMemory::new();
        let Some(StubOutcome::Return(link)) = class_message(
            g,
            "CADisplayLink",
            "displayLinkWithTarget:selector:",
            &args(target, sel),
            &mem,
        ) else {
            panic!("no display link")
        };
        let Some(StubOutcome::Return(loop_id)) =
            class_message(g, "NSRunLoop", "mainRunLoop", &args(0, 0), &mem)
        else {
            panic!("no run loop")
        };
        instance_message(g, link, "setPreferredFramesPerSecond:", &args(fps, 0));
        instance_message(g, link, "addToRunLoop:forMode:", &args(loop_id, 0));
        (link, loop_id)
    }

    #[test]
    fn display_link_late_dispatch_keeps_60_and_30_hz_phase_and_skips_missed_ticks() {
        for fps in [60, 30] {
            let mut g = FrameworkState::new();
            link_at(&mut g, fps);
            let start = 2.0;
            let period = 1.0 / fps as f64;
            assert_eq!(g.next_display_callbacks(start).len(), 1);
            let late = start + period + 0.006;
            assert_eq!(g.next_display_callbacks(late).len(), 1);
            assert!(g.next_display_callbacks(late).is_empty());
            assert_eq!(g.next_display_callbacks(start + 2.0 * period).len(), 1);
            let stalled = start + 7.0 * period + 0.005;
            assert_eq!(g.next_display_callbacks(stalled).len(), 1);
            assert!(g.next_display_callbacks(stalled).is_empty());
            assert_eq!(g.next_display_callbacks(start + 8.0 * period).len(), 1);
        }
    }

    #[test]
    fn display_link_counts_only_skipped_phase_slots_after_a_stall() {
        let mut g = FrameworkState::new();
        link_at(&mut g, 60);
        let (callbacks, missed) = g.next_display_callbacks_with_skips(1.0);
        assert_eq!((callbacks.len(), missed), (1, 0));
        let late = 1.0 + 4.0 / 60.0 + 0.001;
        let (callbacks, missed) = g.next_display_callbacks_with_skips(late);
        assert_eq!((callbacks.len(), missed), (1, 3));
        let (callbacks, missed) = g.next_display_callbacks_with_skips(late);
        assert_eq!((callbacks.len(), missed), (0, 0));
    }

    #[test]
    fn display_link_switching_rate_reschedules_without_duplicating_a_tick() {
        let mut g = FrameworkState::new();
        let (link, _) = link_at(&mut g, 30);
        assert_eq!(g.next_display_callbacks(1.0).len(), 1);
        instance_message(&mut g, link, "setPreferredFramesPerSecond:", &args(60, 0));
        assert!(g.next_display_callbacks(1.001).is_empty());
        assert_eq!(g.next_display_callbacks(1.0 + 1.0 / 60.0).len(), 1);
    }

    #[test]
    fn display_link_pause_resume_starts_a_new_phase_but_repeated_resume_does_not() {
        let mut g = FrameworkState::new();
        let (link, loop_id) = link_at(&mut g, 60);
        assert_eq!(g.next_display_callbacks(2.0).len(), 1);
        instance_message(&mut g, link, "setPaused:", &args(1, 0));
        assert!(g.next_display_callbacks(12.0).is_empty());
        instance_message(&mut g, link, "setPaused:", &args(0, 0));
        assert_eq!(g.next_display_callbacks(12.0).len(), 1);
        instance_message(&mut g, link, "setPaused:", &args(0, 0));
        instance_message(&mut g, link, "addToRunLoop:forMode:", &args(loop_id, 0));
        assert!(g.next_display_callbacks(12.001).is_empty());
        assert_eq!(g.next_display_callbacks(12.0 + 1.0 / 60.0).len(), 1);
        instance_message(
            &mut g,
            link,
            "removeFromRunLoop:forMode:",
            &args(loop_id, 0),
        );
        assert!(g.next_display_callbacks(13.0).is_empty());
    }

    #[test]
    fn display_link_timer_deadline_and_target_timestamp_follow_the_active_link() {
        let mut g = FrameworkState::new();
        assert_eq!(g.next_display_deadline(1.0), None);
        let (link, _) = link_at(&mut g, 60);
        assert_eq!(g.next_display_deadline(1.0), Some(1.0));
        assert_eq!(g.next_display_callbacks(1.0).len(), 1);
        assert_eq!(g.next_display_callbacks(1.02).len(), 1);
        let deadline = g.next_display_deadline(1.02).unwrap();
        assert!((deadline - (1.0 + 2.0 / 60.0)).abs() < 1e-10);
        assert_eq!(
            instance_message(&mut g, link, "targetTimestamp", &args(0, 0)),
            Some(StubOutcome::ReturnFloat(deadline.to_bits()))
        );
        instance_message(&mut g, link, "setPaused:", &args(1, 0));
        assert_eq!(g.next_display_deadline(1.02), None);
        instance_message(&mut g, link, "invalidate", &args(0, 0));
        assert_eq!(g.next_display_deadline(1.02), None);
    }
}
