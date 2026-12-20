//! Power profiles over `powerprofilesctl`, shared with `delima-settings`.

use super::{LastValue, run_command, run_quiet};
use delima_system::power;

/// Reads the active profile and pushes it into `on_profile`.
///
/// The reply is a bare profile name (`balanced`); anything else is ignored so a
/// daemon error never rewrites the UI.
pub fn refresh(on_profile: impl FnOnce(String) + 'static) {
    let Some(command) = power::current_profile_command() else {
        return;
    };
    run_command(&command, move |result| {
        if let Ok(text) = result
            && let Some(profile) = power::parse_powerprofiles_current(&text)
        {
            on_profile(profile);
        }
    });
}

/// Lists the profiles the daemon offers.
pub fn list_profiles(on_profiles: impl FnOnce(Vec<power::PowerProfile>) + 'static) {
    let Some(command) = power::list_profiles_command() else {
        return;
    };
    run_command(&command, move |result| {
        if let Ok(text) = result {
            on_profiles(power::parse_powerprofiles(&text));
        }
    });
}

/// Applies `profile` when it differs from the last applied one.
pub fn set_profile(last: &LastValue<String>, profile: &str) {
    if !last.take_change(profile.to_string()) {
        return;
    }
    if let Some(command) = power::set_profile_command(profile) {
        run_quiet(&command);
    }
}

/// Whether the host can change power profiles.
#[must_use]
pub fn available() -> bool {
    !super::mock_backends() && power::powerprofiles_available()
}

/// Maps the shell's three-way mode onto the `powerprofilesctl` names.
#[must_use]
pub fn profile_for_mode(mode: crate::quick_state::PowerMode) -> &'static str {
    match mode {
        crate::quick_state::PowerMode::PowerSaver => "power-saver",
        crate::quick_state::PowerMode::Balanced => "balanced",
        crate::quick_state::PowerMode::Performance => "performance",
    }
}

/// Maps a `powerprofilesctl` name back onto the shell's mode.
#[must_use]
pub fn mode_for_profile(profile: &str) -> Option<crate::quick_state::PowerMode> {
    use crate::quick_state::PowerMode;
    PowerMode::ALL
        .into_iter()
        .find(|mode| profile_for_mode(*mode) == profile.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quick_state::PowerMode;

    #[test]
    fn every_mode_round_trips_through_its_profile_name() {
        for mode in PowerMode::ALL {
            let profile = profile_for_mode(mode);
            assert_eq!(mode_for_profile(profile), Some(mode), "{profile}");
        }
        assert_eq!(mode_for_profile("nonsense"), None);
        assert_eq!(mode_for_profile("  balanced  "), Some(PowerMode::Balanced));
    }

    #[test]
    fn profile_names_match_powerprofilesctl() {
        assert_eq!(profile_for_mode(PowerMode::PowerSaver), "power-saver");
        assert_eq!(profile_for_mode(PowerMode::Balanced), "balanced");
        assert_eq!(profile_for_mode(PowerMode::Performance), "performance");
    }
}
