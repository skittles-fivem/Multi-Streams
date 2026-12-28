//! What the tests of this crate share, and the tests of `lib.rs`.

use std::process;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;
use crate::sys::registry;

fn next() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Names that nobody else has.
pub fn identity() -> AppIdentity {
    let number = format!("{}-{}", process::id(), next());
    AppIdentity {
        id: format!("MultiStreams.Test.{number}"),
        name: format!("Multi Streams Test {number}"),
    }
}

/// A key of its own in the registry, taken away with all below it when the test ends.
pub struct TestKey(String);

impl TestKey {
    pub fn new() -> Self {
        Self(format!(
            r"Software\MultiStreams.Test.{}-{}",
            process::id(),
            next()
        ))
    }

    pub fn name(&self) -> &str {
        &self.0
    }
}

impl Drop for TestKey {
    fn drop(&mut self) {
        registry::remove_key(&self.0).unwrap();
    }
}

#[test]
fn the_apps_own_names_are_allowed() {
    AppIdentity::default().check().unwrap();
}

#[test]
fn a_name_that_could_reach_other_keys_or_files_is_refused() {
    let good = identity();
    good.check().unwrap();
    for bad in [
        "",
        "a\\b",
        "..\\x",
        ".x",
        "a b",
        "a\0",
        "é",
        &"a".repeat(101),
    ] {
        let id = AppIdentity {
            id: bad.to_owned(),
            ..good.clone()
        };
        assert!(id.check().is_err(), "{bad:?}");
    }
    for bad in ["", " ", "a/b", "a\\b", "a.", "a ", "a\"", "a:b", "a\0"] {
        let name = AppIdentity {
            name: bad.to_owned(),
            ..good.clone()
        };
        assert!(name.check().is_err(), "{bad:?}");
    }
}

#[test]
fn a_key_without_a_name_is_never_removed() {
    for bad in ["", "\\", "\\Software", "Software\\"] {
        assert!(registry::remove_key(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn a_path_for_the_shell_names_the_same_file() {
    let same = |path: &str| shell_path(Path::new(path)).map(|p| p.to_str().unwrap().to_owned());
    assert_eq!(same(r"C:\a b\ü.bin").unwrap(), r"C:\a b\ü.bin");
    assert_eq!(same("C:/a/b.bin").unwrap(), r"C:\a\b.bin");
    assert_eq!(same(r"\\?\C:\a\b.bin").unwrap(), r"C:\a\b.bin");
    assert_eq!(
        same(r"\\server\share\a.bin").unwrap(),
        r"\\server\share\a.bin"
    );
    assert_eq!(
        same(r"\\?\UNC\server\share\a.bin").unwrap(),
        r"\\server\share\a.bin"
    );
    for bad in [
        "",
        "a.bin",
        r"\a.bin",
        "C:a.bin",
        r"C:\a\..\b.bin",
        r"C:\a.",
        r"C:\a.\b.bin",
        r"\\?\C:\a.bin.",
        r"\\?\C:\a.bin ",
        r"\\.\COM1",
        "http://localhost/",
        "C:\\a\0b",
    ] {
        assert!(same(bad).is_err(), "{bad:?}: {:?}", same(bad));
    }
}

#[test]
fn a_panic_does_not_leave_the_calls_from_windows() {
    let events: OnShellEvent = Arc::new(|_| panic!("on purpose"));
    tell(&events, ShellEvent::Resumed);
    let error = on_own_thread::<()>(|| panic!("on purpose")).unwrap_err();
    assert!(!error.user_text().is_empty());
}
