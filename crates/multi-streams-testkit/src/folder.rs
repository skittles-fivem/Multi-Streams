//! A new folder for one test, under the system's temporary folder, deleted when it ends.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

#[derive(Debug)]
pub struct TestFolder(PathBuf);

#[allow(clippy::new_without_default, reason = "it makes a folder")]
impl TestFolder {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        loop {
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("multi-streams-test-{}-{number}", process::id());
            let path = env::temp_dir().join(name);
            // Fails if it exists, so what is deleted at the end is always what was made here.
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("{error}"),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The names in it, sorted.
    pub fn names(&self) -> Vec<String> {
        names_in(&self.0)
    }
}

/// The names in a folder, sorted.
pub fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Makes `link` a junction to `target`, which unlike a symbolic link needs no special rights.
pub fn junction(link: &Path, target: &Path) {
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

impl Drop for TestFolder {
    fn drop(&mut self) {
        // Doesn't follow links: it deletes a junction, not what it leads to.
        let _ = fs::remove_dir_all(&self.0);
    }
}
