//! Pure model and GTK4 interface for `delima-calc`.
//!
//! [`engine`] holds the tokenizer, recursive-descent evaluator, number
//! formatting, memory register and history. [`ui`] builds the Tupai window
//! around it.

#![forbid(unsafe_code)]

pub mod engine;
pub mod ui;

/// GApplication identifier used by the calculator.
///
/// The final dotted segment normalizes to `delimacalc`, matching the
/// `delima-calc` desktop entry and `StartupWMClass` through
/// `delima_ipc::app_ids_match`.
pub const APP_ID: &str = "io.delima.DelimaCalc";
/// Visible application name.
pub const APP_NAME: &str = "Calculator";
/// Icon name shared with the desktop entry.
pub const ICON_NAME: &str = "delima-calc";

pub use engine::{
    AngleMode, CalcError, Calculator, CalculatorMode, HISTORY_LIMIT, History, HistoryEntry,
    Memory, evaluate, evaluate_formatted, format_number,
};

#[cfg(test)]
mod tests {
    use super::{APP_ID, ICON_NAME};

    /// Mirrors `delima_ipc::app_ids_match`: equal normalized alphanumerics or
    /// equal normalized final dotted segment. Kept local because `delima-calc`
    /// intentionally does not depend on the IPC crate.
    fn normalize_id(value: &str) -> String {
        value
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric())
            .map(|ch| ch.to_ascii_lowercase())
            .collect()
    }

    fn last_segment(value: &str) -> String {
        normalize_id(value.rsplit('.').next().unwrap_or(value))
    }

    fn app_ids_match(left: &str, right: &str) -> bool {
        normalize_id(left) == normalize_id(right) || last_segment(left) == last_segment(right)
    }

    #[test]
    fn app_id_matches_desktop_entry_and_taskbar_class() {
        assert_eq!(APP_ID, "io.delima.DelimaCalc");
        assert_eq!(ICON_NAME, "delima-calc");
        assert!(
            app_ids_match(APP_ID, "delima-calc"),
            "{APP_ID} must match the delima-calc desktop id"
        );

        let desktop = include_str!("../delima-calc.desktop");
        assert!(desktop.contains("Icon=delima-calc"));
        let wm_class = desktop
            .lines()
            .find_map(|line| line.strip_prefix("StartupWMClass="))
            .expect("StartupWMClass in desktop entry");
        assert!(
            app_ids_match(APP_ID, wm_class),
            "{APP_ID} must match StartupWMClass={wm_class}"
        );
    }
}
