//! Authentication protocol state machine.
//!
//! GTK-free and D-Bus-free: the agent feeds helper and dialog events in and
//! applies the returned [`FlowAction`]s. This keeps cancellation, retry after
//! a wrong password and multi-identity selection unit-testable without a
//! display or a running PolicyKit daemon.

/// Result reported back on the pending `BeginAuthentication` invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthOutcome {
    /// The helper authenticated the identity and notified polkitd.
    Success,
    /// The user (or polkitd) cancelled the request.
    Cancelled,
    /// Authentication could not continue.
    Failed(String),
}

/// Something the agent should do in response to an event.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FlowAction {
    /// Show a PAM prompt and enable the response entry.
    ShowPrompt { echo: bool, text: String },
    /// Show the inline error banner.
    ShowError(String),
    /// Show informational PAM text.
    ShowInfo(String),
    /// Start a fresh helper session (same cookie and selected identity).
    RestartHelper,
    /// Finish the request with this outcome.
    Finish(AuthOutcome),
}

/// State of one authentication request.
pub struct AuthFlow {
    identities: Vec<String>,
    selected: usize,
    prompt_active: bool,
    submitted_since_start: bool,
    finished: bool,
}

impl AuthFlow {
    /// Creates a flow for the offered usernames, preselecting `initial`.
    #[must_use]
    pub fn new(identities: Vec<String>, initial: usize) -> Self {
        let selected = if identities.is_empty() {
            0
        } else {
            initial.min(identities.len() - 1)
        };
        Self {
            identities,
            selected,
            prompt_active: false,
            submitted_since_start: false,
            finished: false,
        }
    }

    /// Index of the selected identity.
    #[must_use]
    pub fn selected_index(&self) -> usize {
        self.selected
    }

    /// Username of the selected identity.
    #[must_use]
    pub fn selected_username(&self) -> &str {
        self.identities
            .get(self.selected)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Number of offered identities.
    #[must_use]
    pub fn identity_count(&self) -> usize {
        self.identities.len()
    }

    /// Whether the helper is waiting for a response to a prompt.
    #[must_use]
    pub fn prompt_active(&self) -> bool {
        self.prompt_active
    }

    /// Whether the request has already completed.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// User picked another identity.
    ///
    /// Changing identity aborts the current helper conversation and starts a
    /// new one for the newly selected user.
    pub fn select_identity(&mut self, index: usize) -> Vec<FlowAction> {
        if self.finished || index >= self.identities.len() || index == self.selected {
            return Vec::new();
        }
        self.selected = index;
        self.prompt_active = false;
        self.submitted_since_start = false;
        vec![FlowAction::RestartHelper]
    }

    /// User submitted the response entry. Returns whether a prompt was active
    /// and a response should be written to the helper.
    pub fn on_user_submit(&mut self) -> bool {
        if self.finished || !self.prompt_active {
            return false;
        }
        self.prompt_active = false;
        self.submitted_since_start = true;
        true
    }

    /// Helper sent a PAM prompt.
    pub fn on_helper_prompt(&mut self, echo: bool, text: &str) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        self.prompt_active = true;
        vec![FlowAction::ShowPrompt {
            echo,
            text: text.to_string(),
        }]
    }

    /// Helper sent `PAM_ERROR_MSG`.
    pub fn on_helper_error(&mut self, text: &str) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        vec![FlowAction::ShowError(text.to_string())]
    }

    /// Helper sent `PAM_TEXT_INFO`.
    pub fn on_helper_info(&mut self, text: &str) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        vec![FlowAction::ShowInfo(text.to_string())]
    }

    /// Helper reported `FAILURE` (or the conversation broke unexpectedly).
    ///
    /// After a user submission (typically a wrong password) the dialog stays
    /// open and a fresh helper is started for the same identity so the user
    /// can retry. A helper that fails before asking for anything (for example
    /// because PAM or the helper binary is misconfigured) fails the request
    /// instead of restarting in a tight loop.
    pub fn on_helper_failure(&mut self) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        self.prompt_active = false;
        if self.submitted_since_start {
            self.submitted_since_start = false;
            return vec![
                FlowAction::ShowError("Authentication failed. Please try again.".to_string()),
                FlowAction::RestartHelper,
            ];
        }
        self.finished = true;
        vec![
            FlowAction::ShowError("Authentication failed.".to_string()),
            FlowAction::Finish(AuthOutcome::Failed("Authentication failed".to_string())),
        ]
    }

    /// Helper reported `SUCCESS`.
    pub fn on_helper_success(&mut self) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.prompt_active = false;
        vec![FlowAction::Finish(AuthOutcome::Success)]
    }

    /// The user cancelled or polkitd called `CancelAuthentication`.
    pub fn on_cancel(&mut self) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.prompt_active = false;
        vec![FlowAction::Finish(AuthOutcome::Cancelled)]
    }

    /// The helper cannot be started or the request is otherwise unusable.
    pub fn on_unavailable(&mut self, message: &str) -> Vec<FlowAction> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        self.prompt_active = false;
        vec![FlowAction::Finish(AuthOutcome::Failed(message.to_string()))]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn wrong_password_retries_on_the_same_cookie_and_identity() {
        let mut flow = AuthFlow::new(names(&["alice"]), 0);
        assert_eq!(
            flow.on_helper_prompt(false, "Password:"),
            vec![FlowAction::ShowPrompt {
                echo: false,
                text: "Password:".to_string(),
            }]
        );
        assert!(flow.on_user_submit(), "prompt is active");
        assert!(
            !flow.on_user_submit(),
            "a second submit without a prompt is ignored"
        );

        // PAM rejects the first attempt and exits; the flow asks for a new
        // helper session while keeping the dialog and request alive.
        assert_eq!(
            flow.on_helper_failure(),
            vec![
                FlowAction::ShowError("Authentication failed. Please try again.".to_string()),
                FlowAction::RestartHelper,
            ]
        );
        assert!(!flow.is_finished());
        assert_eq!(flow.selected_username(), "alice");

        // Fresh helper asks again; the user retries and succeeds.
        assert_eq!(flow.on_helper_prompt(false, "Password:").len(), 1);
        assert!(flow.on_user_submit());
        assert_eq!(
            flow.on_helper_success(),
            vec![FlowAction::Finish(AuthOutcome::Success)]
        );
        assert!(flow.is_finished());
    }

    #[test]
    fn pam_error_message_is_shown_without_ending_the_request() {
        let mut flow = AuthFlow::new(names(&["alice"]), 0);
        let _ = flow.on_helper_prompt(false, "Password:");
        assert!(flow.on_user_submit());
        assert_eq!(
            flow.on_helper_error("Sorry, try again."),
            vec![FlowAction::ShowError("Sorry, try again.".to_string())]
        );
        assert!(!flow.is_finished());
        assert_eq!(
            flow.on_helper_info("3 attempts left"),
            vec![FlowAction::ShowInfo("3 attempts left".to_string())]
        );
        // PAM can prompt again in the same helper session after an error.
        assert_eq!(flow.on_helper_prompt(false, "Password:").len(), 1);
        assert!(flow.prompt_active());
    }

    #[test]
    fn selecting_another_identity_restarts_the_helper_with_that_user() {
        let mut flow = AuthFlow::new(names(&["alice", "bob", "root"]), 0);
        assert_eq!(flow.selected_username(), "alice");
        assert_eq!(flow.select_identity(1), vec![FlowAction::RestartHelper]);
        assert_eq!(flow.selected_username(), "bob");
        assert_eq!(flow.selected_index(), 1);
        // Same or out-of-range selections do nothing.
        assert!(flow.select_identity(1).is_empty());
        assert!(flow.select_identity(9).is_empty());
        assert_eq!(flow.selected_username(), "bob");
        // Switching while a prompt is active clears it until the new helper
        // sends its first prompt.
        let _ = flow.on_helper_prompt(false, "Password:");
        assert!(flow.prompt_active());
        assert_eq!(flow.select_identity(2), vec![FlowAction::RestartHelper]);
        assert!(!flow.prompt_active());
        assert_eq!(flow.selected_username(), "root");
    }

    #[test]
    fn cancellation_finishes_once_and_ignores_late_helper_events() {
        let mut flow = AuthFlow::new(names(&["alice"]), 0);
        let _ = flow.on_helper_prompt(false, "Password:");
        assert_eq!(
            flow.on_cancel(),
            vec![FlowAction::Finish(AuthOutcome::Cancelled)]
        );
        assert!(flow.is_finished());
        assert!(!flow.on_user_submit());
        assert!(flow.on_helper_prompt(false, "Password:").is_empty());
        assert!(flow.on_helper_success().is_empty());
        assert!(flow.on_cancel().is_empty());
    }

    #[test]
    fn failure_before_any_submission_does_not_restart_forever() {
        let mut flow = AuthFlow::new(names(&["alice"]), 0);
        assert_eq!(
            flow.on_helper_failure(),
            vec![
                FlowAction::ShowError("Authentication failed.".to_string()),
                FlowAction::Finish(AuthOutcome::Failed("Authentication failed".to_string())),
            ]
        );
        assert!(flow.is_finished());
    }

    #[test]
    fn unavailable_helper_fails_the_request() {
        let mut flow = AuthFlow::new(names(&["alice"]), 0);
        assert_eq!(
            flow.on_unavailable("helper socket missing"),
            vec![FlowAction::Finish(AuthOutcome::Failed(
                "helper socket missing".to_string()
            ))]
        );
        assert!(flow.is_finished());
    }

    #[test]
    fn initial_selection_is_clamped() {
        assert_eq!(AuthFlow::new(names(&["a", "b"]), 5).selected_index(), 1);
        assert_eq!(AuthFlow::new(Vec::new(), 3).selected_index(), 0);
        assert_eq!(AuthFlow::new(Vec::new(), 3).selected_username(), "");
    }
}
