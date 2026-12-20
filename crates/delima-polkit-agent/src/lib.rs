//! `delima-polkit-agent`: native PolicyKit authentication agent for DELIMA.
//!
//! Pure safe Rust: talks to the socket-activated
//! `/usr/lib/polkit-1/polkit-agent-helper-1` over
//! `/run/polkit/agent-helper.socket`, exports
//! `org.freedesktop.PolicyKit1.AuthenticationAgent` on the system bus through
//! `gio::DBusConnection`, and renders prompts with Tupai.

#![forbid(unsafe_code)]

pub mod agent;
pub mod flow;
pub mod helper;
pub mod instance;
pub mod ui;
