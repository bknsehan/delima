//! Shared pieces of the DELIMA shell crate used by both the shell binary and
//! the standalone `delima-capture` application.

#![forbid(unsafe_code)]

pub mod backends;
pub mod launch_placeholder;
pub mod layer_preload;
pub mod native_encoder;
pub mod quick_state;
pub mod recorder;
pub mod recorder_transport;
pub mod screenshot;

#[cfg(test)]
pub mod gtk_test_lock;
