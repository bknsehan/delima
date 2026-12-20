//! Env-gated pointer/keyboard harness that drives real input into a nested
//! client, then reports whether the compositor kept up.
//!
//! This exists because a compositor stall under input cannot be reproduced by
//! idling: the loop has to be given the exact event mix a user produces (move,
//! press, release, scroll, keystrokes, a header drag) while a second window is
//! mapped over the first. The harness injects through the same seat helpers the
//! hardware path uses, so it exercises `handle_input` rather than a shortcut.
//!
//! Run it with `DELIMA_INPUT_PROBE=<report path>`; a normal session starts no
//! timer and no extra state.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use smithay::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay::utils::{Logical, Point};
use tracing::info;

use crate::input::{key_tap, pointer_button, pointer_motion};
use crate::state::State;

const BTN_LEFT: u32 = 0x110;

/// Longest a single probe step may take before it counts as a stall.
///
/// A step is one injected event; the loop has to dispatch it, commit whatever
/// the client answered and return to the timer well inside a frame budget. One
/// second is generous enough that host scheduling noise cannot trip it while a
/// real deadlock cannot possibly pass it.
const STALL_LIMIT: Duration = Duration::from_millis(1000);

/// The probe's requested report path.
pub struct InputProbe {
    /// File the report is appended to.
    pub report: PathBuf,
}

/// One injected action and the point it targets, as a fraction of the dialog.
///
/// Fractions keep the harness independent of the compositor's placement policy:
/// the dialog is sized and positioned by the compositor, so a hard-coded pixel
/// would miss the widget on a different output size.
#[derive(Clone, Copy)]
struct Step {
    /// Short name recorded in the report.
    name: &'static str,
    /// Target point as `(x_ratio, y_ratio)` of the dialog's outline.
    at: (f64, f64),
    /// What to inject.
    action: Action,
    /// How long to leave the pointer parked afterwards, in milliseconds.
    ///
    /// A tooltip only appears after a dwell, and a tooltip is an `xdg_popup`
    /// on the dialog — the surface kind the original freeze report named. A
    /// harness that only moves 16ms at a time can never open one.
    dwell_ms: u64,
}

/// The event a [`Step`] injects.
#[derive(Clone, Copy)]
enum Action {
    /// Move the pointer to the point.
    Move,
    /// Move and click the left button.
    Click,
    /// Move and upload a wheel notch.
    Wheel(i32),
    /// Type one character's keycode.
    Key(u32),
    /// Press without releasing (drag start).
    Press,
    /// Release without moving.
    Release,
}

/// One pass over a grid of points inside the dialog.
///
/// A grid rather than named coordinates: the dialog's interior layout is the
/// client's business, so sweeping it is what guarantees the switch, the entry,
/// the tab strip and the buttons all receive real clicks.
fn sweep(passes: usize) -> Vec<Step> {
    let mut steps = Vec::new();
    for _ in 0..passes {
        // Column-major sweep of the dialog's face.
        for column in 0..4 {
            for row in 1..8 {
                let x = 0.12 + f64::from(column) * 0.26;
                let y = 0.04 + f64::from(row) * 0.11;
                steps.push(Step {
                    name: "sweep_click",
                    at: (x, y),
                    action: Action::Click,
                    dwell_ms: 0,
                });
                steps.push(Step {
                    name: "sweep_scroll",
                    at: (x, y),
                    action: Action::Wheel(if row % 2 == 0 { 1 } else { -1 }),
                    dwell_ms: 0,
                });
            }
        }
        // Typing into whatever entry the sweep focused.
        for code in [30, 48, 46, 18] {
            steps.push(Step {
                name: "type_key",
                at: (0.5, 0.18),
                action: Action::Key(code),
                dwell_ms: 0,
            });
        }
        // Park on the header's close control long enough for its tooltip to
        // open, then on a body control, then dismiss with a click. This is the
        // gesture the freeze report describes.
        steps.push(Step {
            name: "hover_close_tooltip",
            at: (0.92, 0.03),
            action: Action::Move,
            dwell_ms: 900,
        });
        steps.push(Step {
            name: "hover_footer_tooltip",
            at: (0.86, 0.95),
            action: Action::Move,
            dwell_ms: 900,
        });
        steps.push(Step {
            name: "dismiss_tooltip",
            at: (0.5, 0.5),
            action: Action::Click,
            dwell_ms: 0,
        });
        // A header drag, which is the gesture that installs a move grab.
        steps.push(Step {
            name: "header_press",
            at: (0.4, 0.02),
            action: Action::Press,
            dwell_ms: 0,
        });
        for step in 1..6 {
            steps.push(Step {
                name: "header_drag",
                at: (0.4, 0.02 + f64::from(step) * 0.02),
                action: Action::Move,
                dwell_ms: 0,
            });
        }
        steps.push(Step {
            name: "header_release",
            at: (0.5, 0.14),
            action: Action::Release,
            dwell_ms: 0,
        });
    }
    steps
}

impl InputProbe {
    /// Registers the probe with the running loop.
    pub fn install(
        &self,
        handle: &smithay::reexports::calloop::LoopHandle<'static, State>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let report = self.report.clone();
        let passes = std::env::var("DELIMA_INPUT_PROBE_PASSES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1);
        let steps = sweep(passes);
        let mut index = 0usize;
        let mut last = Instant::now();
        let mut worst = Duration::ZERO;
        let mut misses = 0u32;
        let started = Instant::now();
        handle.insert_source(
            Timer::from_duration(Duration::from_millis(16)),
            move |_, _, state: &mut State| {
                // The gap between timer callbacks is the loop's latency: the
                // timer only fires when the loop is back in `calloop`, so a
                // long gap means the previous iteration never returned.
                let gap = last.elapsed();
                last = Instant::now();
                if index > 0 {
                    worst = worst.max(gap);
                    if gap > STALL_LIMIT {
                        misses += 1;
                        record(
                            &report,
                            &format!("STALL step={} gap_ms={}", index - 1, gap.as_millis()),
                        );
                    }
                }

                // Wait for the dialog before injecting: the probe is only
                // meaningful once a second window is mapped over the first.
                let Some(dialog) = dialog_outline(state) else {
                    if started.elapsed() > Duration::from_secs(20) {
                        record(&report, "TIMEOUT no-dialog");
                        return TimeoutAction::Drop;
                    }
                    return TimeoutAction::ToDuration(Duration::from_millis(16));
                };

                if index >= steps.len() {
                    record(
                        &report,
                        &format!(
                            "DONE steps={} worst_ms={} stalls={misses}",
                            steps.len(),
                            worst.as_millis()
                        ),
                    );
                    info!(worst_ms = worst.as_millis(), "input probe finished");
                    return TimeoutAction::Drop;
                }

                let step = steps[index];
                let point = Point::<f64, Logical>::from((
                    f64::from(dialog.x) + f64::from(dialog.width) * step.at.0,
                    f64::from(dialog.y) + f64::from(dialog.height) * step.at.1,
                ));
                let before = Instant::now();
                match step.action {
                    Action::Move => pointer_motion(state, point),
                    Action::Click => {
                        pointer_motion(state, point);
                        pointer_button(state, BTN_LEFT, true);
                        pointer_button(state, BTN_LEFT, false);
                    }
                    Action::Wheel(notches) => {
                        pointer_motion(state, point);
                        crate::input::pointer_wheel(state, notches);
                    }
                    Action::Key(code) => {
                        pointer_motion(state, point);
                        key_tap(state, code);
                    }
                    Action::Press => {
                        pointer_motion(state, point);
                        pointer_button(state, BTN_LEFT, true);
                    }
                    Action::Release => {
                        pointer_motion(state, point);
                        pointer_button(state, BTN_LEFT, false);
                    }
                }
                let cost = before.elapsed();
                worst = worst.max(cost);
                record(
                    &report,
                    &format!(
                        "step={} name={} cost_ms={}",
                        index,
                        step.name,
                        cost.as_millis()
                    ),
                );
                index += 1;
                TimeoutAction::ToDuration(Duration::from_millis(16 + step.dwell_ms))
            },
        )?;
        Ok(())
    }
}

/// The newest mapped window's outline, which is the dialog once it appears.
fn dialog_outline(state: &State) -> Option<crate::snapping::Rect> {
    let stack = state.visible_window_stack();
    if stack.len() < 2 {
        return None;
    }
    stack.last().map(|window| window.outline)
}

/// Appends one line to the probe report, ignoring write failures.
fn record(path: &PathBuf, line: &str) {
    use std::io::Write;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::{Action, sweep};

    #[test]
    fn the_sweep_exercises_every_input_kind() {
        // The harness only proves "input does not stall the loop" if it
        // actually sends clicks, scrolls, keystrokes and a drag; a sweep that
        // silently stopped covering one of them would let a regression through.
        let steps = sweep(1);
        assert!(
            steps
                .iter()
                .any(|step| matches!(step.action, Action::Click))
        );
        assert!(
            steps
                .iter()
                .any(|step| matches!(step.action, Action::Wheel(_)))
        );
        assert!(
            steps
                .iter()
                .any(|step| matches!(step.action, Action::Key(_)))
        );
        assert!(
            steps
                .iter()
                .any(|step| matches!(step.action, Action::Press))
        );
        assert!(steps.iter().any(|step| matches!(step.action, Action::Move)));
        assert!(
            steps
                .iter()
                .any(|step| matches!(step.action, Action::Release))
        );
        // A tooltip needs a dwell, which is the only way an xdg_popup opens on
        // the dialog.
        assert!(steps.iter().any(|step| step.dwell_ms >= 500));
        // Every point has to stay inside the dialog it targets.
        for step in &steps {
            assert!(
                (0.0..=1.0).contains(&step.at.0) && (0.0..=1.0).contains(&step.at.1),
                "{} targets outside the dialog at {:?}",
                step.name,
                step.at
            );
        }
    }

    #[test]
    fn passes_scale_the_run_length() {
        assert_eq!(sweep(3).len(), sweep(1).len() * 3);
    }
}
