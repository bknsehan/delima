//! Real Linux system backends, kept off the GTK main thread.
//!
//! Parsing lives in [`delima_system`] and is unit-tested there. This module only
//! runs the resulting commands: every subprocess goes through
//! [`run_command`], which uses `GSubprocess` and reports back through the main
//! loop, so no probe or mutation ever blocks the UI thread and nothing polls.

pub mod audio;
pub mod backlight;
pub mod bluetooth;
pub mod mpris;
pub mod network;
pub mod notify_dbus;
pub mod power;
pub mod runtime;
pub mod sni;

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::rc::Rc;
use std::time::Duration;

use gtk::gio;

pub use delima_system::{Command, mock as mock_backends};

/// Runs `command` and delivers its stdout (or a user-facing error) to
/// `on_result` on the GTK main loop.
///
/// The child is spawned by GLib, so the main loop keeps running while it works
/// and the callback arrives as an event, not a poll.
pub fn run_command(command: &Command, on_result: impl FnOnce(Result<String, String>) + 'static) {
    let argv: Vec<OsString> = std::iter::once(OsString::from(command.program))
        .chain(command.args.iter().cloned())
        .collect();
    let borrowed: Vec<&std::ffi::OsStr> = argv.iter().map(OsString::as_os_str).collect();
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let launcher = gio::SubprocessLauncher::new(flags);
    if matches!(command.program, "wpctl" | "pactl") {
        launcher.setenv("LC_ALL", "C.UTF-8", true);
    }
    crate::layer_preload::sanitize_gio_launcher(&launcher);
    let subprocess = match launcher.spawn(&borrowed) {
        Ok(subprocess) => subprocess,
        Err(error) => {
            on_result(Err(format!("could not run {}: {error}", command.display())));
            return;
        }
    };
    let label = command.display();
    let finished = subprocess.clone();
    subprocess.communicate_utf8_async(None, gio::Cancellable::NONE, move |result| match result {
        Ok((stdout, stderr)) => {
            let status = finished.exit_status();
            if status == 0 {
                on_result(Ok(stdout.map(|text| text.to_string()).unwrap_or_default()));
            } else {
                let message = stderr
                    .map(|text| text.trim().to_string())
                    .filter(|text| !text.is_empty())
                    .unwrap_or_else(|| format!("{label} exited with status {status}"));
                on_result(Err(message));
            }
        }
        Err(error) => on_result(Err(format!("{label} failed: {error}"))),
    });
}

/// Runs `command` and drops its output, logging failures.
pub fn run_quiet(command: &Command) {
    run_command(command, |result| {
        if let Err(message) = result {
            eprintln!("delima-shell: backend command failed: {message}");
        }
    });
}

/// Trailing-edge debounce on the main loop.
///
/// A slider drag emits a change per pixel; writing each one would spawn a
/// process per frame and make `brightnessctl`/`wpctl` race itself. The pending
/// call is replaced, so only the last value in a burst is written.
pub struct Debouncer {
    pending: Rc<RefCell<Option<gtk::glib::SourceId>>>,
    generation: Rc<Cell<u64>>,
    delay: Duration,
}

impl Debouncer {
    /// Creates a debouncer that fires `delay` after the last request.
    #[must_use]
    pub fn new(delay: Duration) -> Self {
        Self {
            pending: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(0)),
            delay,
        }
    }

    /// Schedules `action`, cancelling any request that has not fired yet.
    pub fn call(&self, action: impl FnOnce() + 'static) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(source) = self.pending.borrow_mut().take() {
            source.remove();
        }
        let generation = self.generation.get();
        let pending = self.pending.clone();
        let slot_generation = self.generation.clone();
        let slot = gtk::glib::timeout_add_local_once(self.delay, move || {
            if slot_generation.get() != generation {
                return;
            }
            *pending.borrow_mut() = None;
            action();
        });
        *self.pending.borrow_mut() = Some(slot);
    }
}

/// Applies `value` only when it differs from the last one written.
///
/// Every control that reaches the same sink (panel scroll, island scroll,
/// slider, tray page) routes through one of these, so the backend sees one
/// write per real change instead of one per widget.
pub struct LastValue<T> {
    value: RefCell<Option<T>>,
}

impl<T: PartialEq + Clone> LastValue<T> {
    /// Creates a tracker with no value applied yet.
    #[must_use]
    pub fn new() -> Self {
        Self {
            value: RefCell::new(None),
        }
    }

    /// Records `value` without reporting a change (a probe result).
    pub fn adopt(&self, value: T) {
        *self.value.borrow_mut() = Some(value);
    }

    /// Returns `true` when `value` differs from the recorded one and stores it.
    pub fn take_change(&self, value: T) -> bool {
        let mut slot = self.value.borrow_mut();
        if slot.as_ref() == Some(&value) {
            return false;
        }
        *slot = Some(value);
        true
    }
}

impl<T: PartialEq + Clone> Default for LastValue<T> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_value_reports_only_real_changes() {
        let tracker = LastValue::new();
        assert!(tracker.take_change(10), "the first value is a change");
        assert!(!tracker.take_change(10));
        assert!(tracker.take_change(11));
        tracker.adopt(11);
        assert!(
            !tracker.take_change(11),
            "adopting a probe result is silent"
        );
        assert!(tracker.take_change(12));
    }

    #[test]
    fn rapid_mute_toggles_are_not_deduped_into_one_write() {
        let tracker = LastValue::new();
        assert!(tracker.take_change(true));
        assert!(tracker.take_change(false));
        assert!(tracker.take_change(true));
        assert!(
            !tracker.take_change(true),
            "a repeated desired state is still a no-op"
        );
        tracker.adopt(false);
        assert!(
            tracker.take_change(true),
            "a host read that differs from the last write re-arms the command"
        );
    }

    #[gtk::test]
    fn debouncer_call_after_timer_fired_does_not_panic() {
        let _gtk = crate::gtk_test_lock::lock();
        let debouncer = Debouncer::new(Duration::from_millis(5));
        let fired = Rc::new(Cell::new(false));
        let flag = fired.clone();
        debouncer.call(move || flag.set(true));

        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !fired.get() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(fired.get(), "the one-shot debounce timer must fire");
        assert!(
            debouncer.pending.borrow().is_none(),
            "a fired debounce timer must clear its stored SourceId"
        );

        // Calling again after the timer fired must not remove the stale id.
        let second = Rc::new(Cell::new(false));
        let flag = second.clone();
        debouncer.call(move || flag.set(true));
        assert!(pump_until(|| second.get()));
        assert!(debouncer.pending.borrow().is_none());
    }

    fn pump_until(done: impl Fn() -> bool) -> bool {
        let context = gtk::glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() && std::time::Instant::now() < deadline {
            while context.pending() {
                let _ = context.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        done()
    }

    #[test]
    fn mock_flag_is_read_from_the_environment() {
        // `mock_backends` must never be true by accident in a normal run.
        let expected = std::env::var("DELIMA_MOCK_BACKENDS").ok().as_deref() == Some("1")
            || std::env::var("DELIMA_SELF_TEST").ok().as_deref() == Some("1")
            || std::env::var("DELIMA_VERIFY").ok().as_deref() == Some("1");
        assert_eq!(mock_backends(), expected);
    }

    #[test]
    fn command_builders_refuse_to_run_under_mock() {
        if !mock_backends() {
            return;
        }
        assert_eq!(delima_system::audio::set_volume_command(40), None);
        assert_eq!(delima_system::network::set_radio_command(true), None);
        assert_eq!(delima_system::power::set_profile_command("balanced"), None);
        assert_eq!(
            delima_system::backlight::set_command("intel_backlight", 100),
            None
        );
    }
}
