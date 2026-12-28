//! Sealing passwords and sign-ins.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
pub use multi_streams_types::secret::{SecretError, SecretStore};
use multi_streams_types::state::Secret;

use crate::win;

/// Windows' own data protection, for the current user. A sealed secret is [`TAG`](Self::TAG) and
/// the result in base64.
#[derive(Debug, Clone, Copy, Default)]
pub struct Dpapi;

impl Dpapi {
    /// Tells its secrets from the original's, and from those of any later scheme.
    pub const TAG: &str = "dpapi1:";
}

impl SecretStore for Dpapi {
    fn seal(&self, secret: &Secret) -> Result<String, SecretError> {
        let sealed = win::protect(secret.reveal().as_bytes()).map_err(refused)?;
        Ok(format!("{}{}", Self::TAG, STANDARD.encode(sealed)))
    }

    fn unseal(&self, sealed: &str) -> Result<Secret, SecretError> {
        let sealed = sealed
            .strip_prefix(Self::TAG)
            .and_then(|sealed| STANDARD.decode(sealed).ok())
            .ok_or(SecretError::UnknownFormat)?;
        let plain = win::unprotect(&sealed).map_err(refused)?;
        String::from_utf8(plain)
            .map(Secret::new)
            .map_err(|_| SecretError::UnknownFormat)
    }
}

fn refused(error: std::io::Error) -> SecretError {
    SecretError::Refused {
        code: error.raw_os_error(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Seals by reversing. `works` off is a session whose keychain can't be opened.
    pub(crate) struct FakeSecrets {
        pub works: AtomicBool,
    }

    impl Default for FakeSecrets {
        fn default() -> Self {
            Self {
                works: AtomicBool::new(true),
            }
        }
    }

    impl FakeSecrets {
        fn check(&self) -> Result<(), SecretError> {
            if self.works.load(Ordering::Relaxed) {
                Ok(())
            } else {
                Err(SecretError::Refused { code: None })
            }
        }
    }

    impl SecretStore for FakeSecrets {
        fn seal(&self, secret: &Secret) -> Result<String, SecretError> {
            self.check()?;
            let reversed: String = secret.reveal().chars().rev().collect();
            Ok(format!("fake:{reversed}"))
        }

        fn unseal(&self, sealed: &str) -> Result<Secret, SecretError> {
            self.check()?;
            let reversed = sealed
                .strip_prefix("fake:")
                .ok_or(SecretError::UnknownFormat)?;
            Ok(Secret::new(reversed.chars().rev().collect::<String>()))
        }
    }

    #[test]
    fn dpapi_opens_what_it_sealed_and_shows_none_of_it() {
        for text in ["hunter2", "pässwörd ☃", &"long ".repeat(100_000)] {
            let sealed = Dpapi.seal(&Secret::new(text)).unwrap();
            assert!(sealed.starts_with(Dpapi::TAG));
            assert!(!sealed.contains(text));
            assert_eq!(Dpapi.unseal(&sealed).unwrap().reveal(), text);
        }
        // Never the same twice, so that equal passwords don't show.
        let secret = Secret::new("hunter2");
        assert_ne!(Dpapi.seal(&secret), Dpapi.seal(&secret));
    }

    #[test]
    fn dpapi_refuses_what_it_cannot_open() {
        let sealed = Dpapi.seal(&Secret::new("hunter2")).unwrap();
        let mut bytes = STANDARD.decode(&sealed[Dpapi::TAG.len()..]).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        let damaged = format!("{}{}", Dpapi::TAG, STANDARD.encode(&bytes));
        assert!(matches!(
            Dpapi.unseal(&damaged),
            Err(SecretError::Refused { code: Some(_) })
        ));
        assert!(Dpapi.unseal(Dpapi::TAG).is_err());
        // Without the tag, as the original sealed them; and not base64.
        for sealed in [&sealed[Dpapi::TAG.len()..], "", "dpapi1:?", "djEwAAAA"] {
            assert_eq!(Dpapi.unseal(sealed), Err(SecretError::UnknownFormat));
        }
    }
}
