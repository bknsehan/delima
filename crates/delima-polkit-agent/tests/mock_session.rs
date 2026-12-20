//! End-to-end mock-helper tests: real `UnixStream` pairs with the helper wire
//! protocol and the authentication flow state machine.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use delima_polkit_agent::flow::{AuthFlow, AuthOutcome, FlowAction};
use delima_polkit_agent::helper::{HelperEvent, HelperSession, SecretString};

fn read_line(reader: &mut impl BufRead) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).expect("read line");
    line
}

fn recv(rx: &Receiver<HelperEvent>) -> HelperEvent {
    rx.recv_timeout(Duration::from_secs(2)).expect("event")
}

fn start_mock(
    username: &str,
    cookie: &str,
) -> (
    HelperSession,
    Receiver<HelperEvent>,
    UnixStream,
    BufReader<UnixStream>,
) {
    let (client, server) = UnixStream::pair().expect("socket pair");
    let server_reader = BufReader::new(server.try_clone().expect("clone mock stream"));
    let (tx, rx) = mpsc::channel();
    let session = HelperSession::start(client, username, cookie, move |event| {
        let _ = tx.send(event);
    })
    .expect("start helper session");
    (session, rx, server, server_reader)
}

#[test]
fn wrong_password_failure_restarts_helper_and_retry_succeeds() {
    let mut flow = AuthFlow::new(vec!["alice".to_string()], 0);

    // First helper conversation: prompt, wrong password, failure.
    let (session, rx, mut helper, mut helper_reader) = start_mock("alice", "cookie-1");
    assert_eq!(read_line(&mut helper_reader), "alice\n");
    assert_eq!(read_line(&mut helper_reader), "cookie-1\n");
    helper
        .write_all(b"PAM_PROMPT_ECHO_OFF Password: \n")
        .unwrap();
    helper.flush().unwrap();
    assert_eq!(
        recv(&rx),
        HelperEvent::PromptEchoOff("Password: ".to_string())
    );
    let actions = flow.on_helper_prompt(false, "Password: ");
    assert!(matches!(
        actions[0],
        FlowAction::ShowPrompt { echo: false, .. }
    ));
    assert!(flow.on_user_submit());
    let mut wrong = SecretString::from_text("wrong-password");
    session.respond(&mut wrong).expect("write wrong password");
    assert!(wrong.is_zeroized(), "respond zeroizes the secret buffer");
    assert_eq!(read_line(&mut helper_reader), "wrong-password\n");
    helper
        .write_all(b"PAM_ERROR_MSG Sorry, try again\n")
        .unwrap();
    helper.flush().unwrap();
    assert_eq!(
        recv(&rx),
        HelperEvent::ErrorMsg("Sorry, try again".to_string())
    );
    helper.write_all(b"FAILURE\n").unwrap();
    helper.flush().unwrap();
    assert_eq!(recv(&rx), HelperEvent::Failure);
    let actions = flow.on_helper_failure();
    assert_eq!(
        actions,
        vec![
            FlowAction::ShowError("Authentication failed. Please try again.".to_string()),
            FlowAction::RestartHelper,
        ]
    );
    drop(session);

    // Retry starts a fresh helper for the same identity and cookie.
    let (session2, rx2, mut helper2, mut helper_reader2) = start_mock("alice", "cookie-1");
    assert_eq!(read_line(&mut helper_reader2), "alice\n");
    assert_eq!(read_line(&mut helper_reader2), "cookie-1\n");
    helper2
        .write_all(b"PAM_PROMPT_ECHO_OFF Password: \n")
        .unwrap();
    helper2.flush().unwrap();
    assert_eq!(
        recv(&rx2),
        HelperEvent::PromptEchoOff("Password: ".to_string())
    );
    let _ = flow.on_helper_prompt(false, "Password: ");
    assert!(flow.on_user_submit());
    let mut right = SecretString::from_text("correct horse");
    session2.respond(&mut right).expect("write password");
    assert!(right.is_zeroized());
    assert_eq!(read_line(&mut helper_reader2), "correct horse\n");
    helper2.write_all(b"SUCCESS\n").unwrap();
    helper2.flush().unwrap();
    assert_eq!(recv(&rx2), HelperEvent::Success);
    assert_eq!(
        flow.on_helper_success(),
        vec![FlowAction::Finish(AuthOutcome::Success)]
    );
}

#[test]
fn multi_identity_selection_uses_new_username_and_cancel_aborts_helper() {
    let mut flow = AuthFlow::new(vec!["alice".to_string(), "bob".to_string()], 0);
    let actions = flow.select_identity(1);
    assert_eq!(actions, vec![FlowAction::RestartHelper]);
    assert_eq!(flow.selected_username(), "bob");

    // The restarted helper receives the selected username, not the original.
    let (mut session, _rx, mut helper, mut helper_reader) = start_mock("bob", "cookie-2");
    assert_eq!(read_line(&mut helper_reader), "bob\n");
    assert_eq!(read_line(&mut helper_reader), "cookie-2\n");

    // Cancellation aborts the helper socket and finishes as Cancelled.
    assert_eq!(
        flow.on_cancel(),
        vec![FlowAction::Finish(AuthOutcome::Cancelled)]
    );
    session.cancel();
    let _ = helper.write_all(b"PAM_PROMPT_ECHO_OFF Password: \n");
    assert_eq!(
        read_line(&mut helper_reader),
        "",
        "helper side observes EOF after cancel"
    );
}
