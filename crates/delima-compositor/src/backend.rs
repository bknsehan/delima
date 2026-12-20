//! Backend selection.
//!
//! One binary serves two very different situations: a developer's desktop,
//! where the compositor must run nested in a window, and a bare TTY, where it
//! owns the display. The choice is derived from the environment rather than
//! guessed, and every rule is a pure function so it can be tested without a
//! GPU, a seat or a display server.

/// Which presentation backend to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Nested inside the host compositor (winit window).
    Winit,
    /// Bare metal: DRM/KMS scanout, `libinput`, `libseat`.
    Drm,
}

impl Backend {
    /// Name used in logs and in `--backend`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Winit => "winit",
            Self::Drm => "drm",
        }
    }
}

/// The `--backend` value as written on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendChoice {
    /// Pick by environment (default).
    #[default]
    Auto,
    /// Force the nested backend.
    Winit,
    /// Force the DRM/KMS backend.
    Drm,
}

impl BackendChoice {
    /// Parses a `--backend` argument value.
    ///
    /// Returns `None` for anything unrecognised, so the caller can report it
    /// instead of silently falling back to a backend the user did not ask for.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "winit" | "nested" => Some(Self::Winit),
            "drm" | "kms" | "tty" => Some(Self::Drm),
            _ => None,
        }
    }
}

/// What the environment says about the session the compositor starts in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionEnv {
    /// `WAYLAND_DISPLAY` of the host compositor, if set and non-empty.
    pub wayland_display: Option<String>,
    /// `DISPLAY` of the host X server, if set and non-empty.
    pub display: Option<String>,
}

impl SessionEnv {
    /// Reads the host-display variables from this process.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            wayland_display: non_empty(std::env::var("WAYLAND_DISPLAY").ok()),
            display: non_empty(std::env::var("DISPLAY").ok()),
        }
    }

    /// Whether a host display server is reachable, i.e. a nested window can be
    /// created at all.
    ///
    /// Blank values do not count: `WAYLAND_DISPLAY=""` and `DISPLAY=" "` are
    /// both common in a TTY login, and treating either as a display would pick
    /// the nested backend with no window to create.
    #[must_use]
    pub fn has_host_display(&self) -> bool {
        let set = |value: &Option<String>| {
            value
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty())
        };
        set(&self.wayland_display) || set(&self.display)
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Why a particular backend was chosen, for the startup log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// `--backend winit` or `--winit`.
    ForcedNested,
    /// `--backend drm` or `--drm`.
    ForcedDrm,
    /// A nested-only feature (`--verify`, `--self-test`, `--capture`) was asked
    /// for, so the run must stay nested.
    NestedFeature,
    /// A host display exists, so the compositor runs nested by default.
    HostDisplay,
    /// No host display: this is a TTY, so take the display over.
    NoHostDisplay,
}

impl Selection {
    /// Short reason string for the startup log.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::ForcedNested => "--backend winit",
            Self::ForcedDrm => "--backend drm",
            Self::NestedFeature => "nested-only option requested",
            Self::HostDisplay => "host display present",
            Self::NoHostDisplay => "no host display",
        }
    }
}

/// Everything the selection rule looks at.
#[derive(Debug, Clone, Copy)]
pub struct SelectionInput {
    /// What the user asked for.
    pub choice: BackendChoice,
    /// Whether `--verify` was passed (repeatable, but presence is what counts).
    pub verify: bool,
    /// Whether `--self-test` was passed.
    pub self_test: bool,
    /// Whether `--capture` was passed.
    pub capture: bool,
}

/// Chooses the backend and explains the choice.
///
/// The rule, in order:
///
/// 1. An explicit `--backend drm`/`--drm` wins, so a developer can test bare
///    metal from inside a session (it will fail cleanly without a seat).
/// 2. An explicit `--backend winit`/`--winit` wins.
/// 3. `--verify`, `--self-test` or `--capture` force the nested backend: they
///    drive the compositor from a script and have no way to observe a TTY.
/// 4. With a host display, run nested — that is what a desktop user expects
///    when they launch the binary from a terminal emulator.
/// 5. Otherwise take the display over.
#[must_use]
pub fn select(input: SelectionInput, env: &SessionEnv) -> (Backend, Selection) {
    match input.choice {
        BackendChoice::Drm => (Backend::Drm, Selection::ForcedDrm),
        BackendChoice::Winit => (Backend::Winit, Selection::ForcedNested),
        BackendChoice::Auto => {
            if input.verify || input.self_test || input.capture {
                (Backend::Winit, Selection::NestedFeature)
            } else if env.has_host_display() {
                (Backend::Winit, Selection::HostDisplay)
            } else {
                (Backend::Drm, Selection::NoHostDisplay)
            }
        }
    }
}

/// A `--drm`/`--winit` alias was seen; folds it into the explicit choice.
///
/// Two explicit flags for different backends is a user error, so it is reported
/// rather than resolved silently in one direction.
#[must_use]
pub fn fold_alias(
    choice: BackendChoice,
    alias: BackendChoice,
) -> Result<BackendChoice, &'static str> {
    match (choice, alias) {
        (BackendChoice::Auto, alias) => Ok(alias),
        (existing, alias) if existing == alias => Ok(existing),
        _ => Err("conflicting --backend, --drm and --winit flags"),
    }
}

/// Parsed `--backend`/`--drm`/`--winit` result, plus the resolved backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The backend to run.
    pub backend: Backend,
    /// Why it was chosen.
    pub selection: Selection,
}

impl Resolved {
    /// Resolves a choice against an environment.
    #[must_use]
    pub fn resolve(input: SelectionInput, env: &SessionEnv) -> Self {
        let (backend, selection) = select(input, env);
        Self { backend, selection }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(wayland: Option<&str>, x11: Option<&str>) -> SessionEnv {
        SessionEnv {
            wayland_display: wayland.map(str::to_owned),
            display: x11.map(str::to_owned),
        }
    }

    fn input(choice: BackendChoice) -> SelectionInput {
        SelectionInput {
            choice,
            verify: false,
            self_test: false,
            capture: false,
        }
    }

    #[test]
    fn auto_picks_winit_when_a_host_display_exists() {
        let (backend, selection) =
            select(input(BackendChoice::Auto), &env(Some("wayland-0"), None));
        assert_eq!(backend, Backend::Winit);
        assert_eq!(selection, Selection::HostDisplay);

        let (backend, selection) = select(input(BackendChoice::Auto), &env(None, Some(":0")));
        assert_eq!(backend, Backend::Winit);
        assert_eq!(selection, Selection::HostDisplay);
    }

    #[test]
    fn auto_picks_drm_without_a_host_display() {
        let (backend, selection) = select(input(BackendChoice::Auto), &env(None, None));
        assert_eq!(backend, Backend::Drm);
        assert_eq!(selection, Selection::NoHostDisplay);
    }

    #[test]
    fn empty_display_variables_do_not_count_as_a_host_display() {
        let (backend, _) = select(input(BackendChoice::Auto), &env(Some("  "), Some("")));
        assert_eq!(backend, Backend::Drm);
    }

    #[test]
    fn nested_only_features_force_winit_even_on_a_tty() {
        for feature in 0..3 {
            let mut ask = input(BackendChoice::Auto);
            match feature {
                0 => ask.verify = true,
                1 => ask.self_test = true,
                _ => ask.capture = true,
            }
            let (backend, selection) = select(ask, &env(None, None));
            assert_eq!(backend, Backend::Winit, "feature {feature}");
            assert_eq!(selection, Selection::NestedFeature);
        }
    }

    #[test]
    fn explicit_flags_win_over_the_environment_and_features() {
        let mut ask = input(BackendChoice::Drm);
        ask.verify = true;
        let (backend, selection) = select(ask, &env(Some("wayland-0"), Some(":0")));
        assert_eq!(backend, Backend::Drm);
        assert_eq!(selection, Selection::ForcedDrm);

        let ask = input(BackendChoice::Winit);
        let (backend, selection) = select(ask, &env(None, None));
        assert_eq!(backend, Backend::Winit);
        assert_eq!(selection, Selection::ForcedNested);
    }

    #[test]
    fn backend_values_parse_and_reject_unknown() {
        assert_eq!(BackendChoice::parse("auto"), Some(BackendChoice::Auto));
        assert_eq!(BackendChoice::parse("Winit"), Some(BackendChoice::Winit));
        assert_eq!(BackendChoice::parse(" nested "), Some(BackendChoice::Winit));
        assert_eq!(BackendChoice::parse("drm"), Some(BackendChoice::Drm));
        assert_eq!(BackendChoice::parse("KMS"), Some(BackendChoice::Drm));
        assert_eq!(BackendChoice::parse("tty"), Some(BackendChoice::Drm));
        assert_eq!(BackendChoice::parse("vulkan"), None);
        assert_eq!(BackendChoice::parse(""), None);
    }

    #[test]
    fn aliases_fold_but_conflicts_are_reported() {
        assert_eq!(
            fold_alias(BackendChoice::Auto, BackendChoice::Drm),
            Ok(BackendChoice::Drm)
        );
        assert_eq!(
            fold_alias(BackendChoice::Drm, BackendChoice::Drm),
            Ok(BackendChoice::Drm)
        );
        assert!(fold_alias(BackendChoice::Drm, BackendChoice::Winit).is_err());
        assert!(fold_alias(BackendChoice::Winit, BackendChoice::Drm).is_err());
    }

    #[test]
    fn names_match_the_command_line_vocabulary() {
        assert_eq!(Backend::Winit.name(), "winit");
        assert_eq!(Backend::Drm.name(), "drm");
    }
}
