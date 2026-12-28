//! Sealing passwords and sign-ins. What does it with Windows' help is in `multi-streams-store`.

use std::fmt;

use crate::state::Secret;

/// Seals secrets so that only this user can open them.
///
/// A failure is an error, never an empty secret: a caller that took one for the other would go on
/// without the password. Both calls block, so they are for worker threads.
pub trait SecretStore: Send + Sync {
    fn seal(&self, secret: &Secret) -> Result<String, SecretError>;
    fn unseal(&self, sealed: &str) -> Result<Secret, SecretError>;
}

/// Says nothing of the secret itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    /// Windows refused, with this code: sealed by another user or computer, or damaged.
    Refused { code: Option<i32> },
    /// It isn't in this app's format, as the original's sealed passwords aren't.
    UnknownFormat,
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { code: Some(code) } => {
                write!(f, "Windows can’t seal or open this secret (code {code})")
            }
            Self::Refused { code: None } => f.write_str("Windows can’t seal or open this secret"),
            Self::UnknownFormat => f.write_str("this secret was sealed by another program"),
        }
    }
}

impl std::error::Error for SecretError {}
