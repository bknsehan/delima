//! Pluggable interactive prompt backend for `org.freedesktop.Secret.Prompt`.
//!
//! The daemon never reads a passphrase from a terminal by itself: it asks a [`PromptHook`]
//! to produce one. Two implementations ship here:
//!
//! - [`CommandPromptHook`] runs an external program (`--prompt-cmd`) and reads the secret
//!   from its stdout, which is the intended seam for a GUI dialog (`CeriseDialog`) or a
//!   pinentry-style helper.
//! - the blanket `Fn` implementation, so tests and embedders can pass a callback.
//!
//! Secrets travel as `Zeroizing<Vec<u8>>`; the hook's environment carries only the prompt
//! id, the action and the collection label — never a secret.

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use zeroize::Zeroizing;

/// What the prompt is being asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    /// Unlock one or more collections.
    Unlock,
    /// Create an item inside a locked collection.
    CreateItem,
}

impl PromptAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unlock => "unlock",
            Self::CreateItem => "create-item",
        }
    }
}

/// Everything a hook may need to render a prompt. Never contains secret material.
#[derive(Debug, Clone)]
pub struct PromptRequest {
    /// Prompt object id, also exported as `DELIMA_KEYRING_PROMPT_ID`.
    pub id: u64,
    pub action: PromptAction,
    /// Human-readable collection label (`"Login"`).
    pub label: String,
    /// Collection identifier (`"login"`).
    pub collection: String,
}

#[derive(Debug, thiserror::Error)]
pub enum PromptError {
    #[error("prompt was dismissed")]
    Cancelled,
    #[error("prompt backend failed: {0}")]
    Failed(String),
}

pub type PromptResult = Result<Zeroizing<Vec<u8>>, PromptError>;

/// A source of interactive passphrases.
///
/// Implementations run on a dedicated thread, so they may block (spawn a dialog, read a
/// tty, talk to a pinentry socket). They must never log the secret.
pub trait PromptHook: Send + Sync {
    fn prompt(&self, request: &PromptRequest) -> PromptResult;
}

impl<F> PromptHook for F
where
    F: Fn(&PromptRequest) -> PromptResult + Send + Sync,
{
    fn prompt(&self, request: &PromptRequest) -> PromptResult {
        self(request)
    }
}

/// Hard cap on what a prompt program may write to stdout.
const MAX_PROMPT_BYTES: usize = 4096;

/// Runs `sh -c <command>` and reads the passphrase from stdout.
#[derive(Debug, Clone)]
pub struct CommandPromptHook {
    command: String,
    /// Vault directory exported as non-secret metadata so the GUI prompt can verify a
    /// passphrase inline and keep the dialog open on a wrong retry.
    vault_dir: Option<PathBuf>,
}

impl CommandPromptHook {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            vault_dir: None,
        }
    }

    pub fn with_vault_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.vault_dir = Some(dir.into());
        self
    }

    pub fn command(&self) -> &str {
        &self.command
    }
}

impl PromptHook for CommandPromptHook {
    fn prompt(&self, request: &PromptRequest) -> PromptResult {
        let id = request.id.to_string();
        let action = request.action.as_str();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(&self.command)
            // Metadata only: no secret ever travels through argv, env or stdin.
            .env("DELIMA_KEYRING_PROMPT_ID", &id)
            .env("DELIMA_KEYRING_PROMPT_ACTION", action)
            .env("DELIMA_KEYRING_PROMPT_COLLECTION", &request.collection)
            .env("DELIMA_KEYRING_PROMPT_LABEL", &request.label)
            // Legacy names keep older prompt helpers working after the rename.
            .env("CHERRY_KEYRING_PROMPT_ID", &id)
            .env("CHERRY_KEYRING_PROMPT_ACTION", action)
            .env("CHERRY_KEYRING_PROMPT_COLLECTION", &request.collection)
            .env("CHERRY_KEYRING_PROMPT_LABEL", &request.label)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(dir) = &self.vault_dir {
            command.env("DELIMA_KEYRING_PROMPT_VAULT_DIR", dir);
        }
        let mut child = command
            .spawn()
            .map_err(|e| PromptError::Failed(format!("cannot run prompt command: {e}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| PromptError::Failed("prompt command has no stdout".to_string()))?;
        let mut secret = Zeroizing::new(Vec::new());
        (&mut stdout)
            .take(MAX_PROMPT_BYTES as u64 + 1)
            .read_to_end(&mut secret)
            .map_err(|e| PromptError::Failed(format!("reading prompt output: {e}")))?;
        let status = child
            .wait()
            .map_err(|e| PromptError::Failed(format!("waiting for prompt command: {e}")))?;
        if secret.len() > MAX_PROMPT_BYTES {
            return Err(PromptError::Failed(
                "prompt command wrote too much data".to_string(),
            ));
        }
        if !status.success() {
            return Err(PromptError::Cancelled);
        }
        // A single trailing line ending is a formatting artefact, not part of the secret.
        if secret.last() == Some(&b'\n') {
            secret.pop();
            if secret.last() == Some(&b'\r') {
                secret.pop();
            }
        }
        if secret.is_empty() {
            return Err(PromptError::Cancelled);
        }
        Ok(secret)
    }
}
