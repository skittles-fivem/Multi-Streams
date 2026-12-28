//! What is left when the app dies: another copy of this test program does the work and is killed,
//! or kills itself, at the worst moments.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::{env, process, thread, time::Duration};

use multi_streams_testkit::Random;
use multi_streams_testkit::folder::TestFolder;
use multi_streams_types::error::Error;
use multi_streams_types::identity::{FileIdentity, SavedFile};

use crate::folder_partial::FolderPartial;
use crate::names::SafeFileName;
use crate::partial::{PartialFile, was_published};
use crate::relative::RelativePath;

/// The part to play, then the folder to play it in. Only ever set by [`start`].
const PART: &str = "MULTI_STREAMS_FSIO_CRASH_TEST";
const FOLDER: &str = "MULTI_STREAMS_FSIO_CRASH_FOLDER";
const BLOCK: usize = 32 * 1024;

fn start(part: &str, folder: &TestFolder) -> Child {
    Command::new(env::current_exe().unwrap())
        .args(["--exact", "crash_tests::the_one_that_dies", "--ignored"])
        .env(PART, part)
        .env(FOLDER, folder.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn block(index: u64) -> Vec<u8> {
    let mut random = Random(index);
    (0..BLOCK).map(|_| random.next_u64() as u8).collect()
}

/// A download's record: the staging file, its identity, and the name being tried. Replaced in one
/// step, as the app does.
fn save(folder: &Path, file: &PartialFile, publication: Option<&Path>) {
    let (path, identity) = (file.path().display(), file.identity());
    let publication = publication.map(|path| path.display().to_string());
    let text = format!(
        "{path}\n{}\n{}\n{}",
        identity.volume(),
        identity.file(),
        publication.unwrap_or_default()
    );
    save_text(folder, &text);
}

fn save_text(folder: &Path, text: &str) {
    let new = folder.join("record.new");
    let mut out = File::create(&new).unwrap();
    out.write_all(text.as_bytes()).unwrap();
    drop(out);
    // Another program can have the record open for a moment.
    crate::disk::while_held(|| fs::rename(&new, folder.join("record"))).unwrap();
}

struct Record {
    path: PathBuf,
    identity: FileIdentity,
    publication: PathBuf,
}

fn load(folder: &TestFolder) -> Record {
    let text = fs::read_to_string(folder.join("record")).unwrap();
    let lines: Vec<&str> = text.split('\n').collect();
    Record {
        path: lines[0].into(),
        identity: FileIdentity::from_saved(lines[1], lines[2]).unwrap(),
        publication: lines[3].into(),
    }
}

/// Enough files for the app to be killed among them.
const FILES: u64 = 120;

fn paths() -> Vec<RelativePath> {
    let path = |index| format!("folder {}/{index}.bin", index / 10);
    let paths = (0..FILES).map(|index| RelativePath::parse(&path(index)).unwrap());
    paths.collect()
}

/// The record of a download of [`paths`]: its folder, and which files are its own.
fn save_folder(folder: &Path, partial: &FolderPartial, saved: &[SavedFile]) {
    let line = |(volume, file): (String, String)| format!("{volume}\n{file}\n");
    let id = |id: &FileIdentity| line((id.volume().to_string(), id.file().to_string()));
    let mut text = format!("{}\n{}", partial.path().display(), id(partial.identity()));
    for saved in saved {
        text += &match saved {
            SavedFile::Known(file) => id(file),
            _ => "\n\n".to_owned(),
        };
    }
    save_text(folder, &text);
}

fn load_folder(folder: &TestFolder) -> Result<FolderPartial, Error> {
    let text = fs::read_to_string(folder.join("record")).unwrap();
    let lines: Vec<&str> = text.split('\n').collect();
    let identity = FileIdentity::from_saved(lines[1], lines[2]).unwrap();
    let files = lines[3..].as_chunks::<2>().0.iter();
    let saved: Vec<_> = files
        .map(
            |[volume, file]| match FileIdentity::from_saved(volume, file) {
                Some(file) => SavedFile::Known(file),
                None => SavedFile::NotWritten,
            },
        )
        .collect();
    FolderPartial::open(Path::new(lines[0]), &identity, paths(), &saved)
}

fn is_unwanted(index: &usize) -> bool {
    !index.is_multiple_of(3)
}

fn unwanted() -> Vec<usize> {
    (0..FILES as usize).filter(is_unwanted).collect()
}

fn play_folder(part: &str, folder: &Path) {
    let name = SafeFileName::new("many");
    let partial = FolderPartial::create(&folder.join("downloads"), &name, paths()).unwrap();
    if part == "folder write" {
        // Saved once, before there is any file.
        save_folder(folder, &partial, &partial.saved_files().unwrap());
        let mut written = File::create(folder.join("written")).unwrap();
        for index in 0..FILES {
            partial.write_at(index as usize, 0, &block(index)).unwrap();
            written.write_all(&index.to_le_bytes()).unwrap();
        }
        return;
    }
    for index in 0..FILES {
        partial.write_at(index as usize, 0, &block(index)).unwrap();
    }
    save_folder(folder, &partial, &partial.saved_files().unwrap());
    if part == "folder discard" {
        partial.discard().unwrap();
        return;
    }
    partial
        .publish(
            &unwanted(),
            |_| Some(BLOCK as u64),
            |_, saved| {
                save_folder(folder, &partial, saved);
                File::create(folder.join("complete")).unwrap();
                Ok(())
            },
        )
        .unwrap();
}

/// Not a test: the program that the others start and that dies.
#[test]
#[ignore = "started by the other tests here"]
fn the_one_that_dies() {
    let (Ok(part), Some(folder)) = (env::var(PART), env::var_os(FOLDER)) else {
        return;
    };
    let folder = PathBuf::from(folder);
    let downloads = folder.join("downloads");
    let reserve = || PartialFile::reserve(&downloads, &SafeFileName::new("a.bin")).unwrap();
    match part.as_str() {
        "write" => {
            let file = reserve();
            save(&folder, &file, None);
            let written = Mutex::new(File::create(folder.join("written")).unwrap());
            thread::scope(|scope| {
                for stream in 0..8 {
                    let (file, written) = (&file, &written);
                    scope.spawn(move || {
                        for index in (stream..).step_by(8) {
                            file.write_at(index * BLOCK as u64, &block(index)).unwrap();
                            let mut written = written.lock().unwrap();
                            written.write_all(&index.to_le_bytes()).unwrap();
                        }
                    });
                }
            });
        }
        "before rename" | "after rename" => {
            let file = reserve();
            file.write_at(0, &block(1)).unwrap();
            file.publish(Some(BLOCK as u64), |path| {
                save(&folder, &file, Some(path));
                if part == "before rename" {
                    process::abort();
                }
                Ok(())
            })
            .unwrap();
            process::abort();
        }
        "publish" => loop {
            let file = reserve();
            save(&folder, &file, None);
            file.write_at(0, &block(1)).unwrap();
            file.publish(Some(BLOCK as u64), |path| {
                save(&folder, &file, Some(path));
                Ok::<_, Error>(())
            })
            .unwrap();
        },
        // Has a file and a folder open until it is killed.
        "hold" => {
            let file = reserve();
            let name = SafeFileName::new("many");
            let partial = FolderPartial::create(&downloads, &name, paths()).unwrap();
            save(&folder, &file, None);
            fs::rename(folder.join("record"), folder.join("file record")).unwrap();
            save_folder(&folder, &partial, &partial.saved_files().unwrap());
            thread::sleep(Duration::from_secs(60));
        }
        folder_part => play_folder(folder_part, &folder),
    }
}

/// Waits for the record, so that there is something to check, then a little longer.
fn kill_after(mut child: Child, folder: &TestFolder, wait: Duration) {
    for _ in 0..2_000 {
        if folder.join("record").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    thread::sleep(wait);
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn killed_while_writing_every_block_reported_written_is_there() {
    let mut random = Random(3);
    let mut total = 0;
    for _ in 0..8 {
        let folder = TestFolder::new();
        let child = start("write", &folder);
        kill_after(child, &folder, Duration::from_millis(random.within(5, 150)));
        let record = load(&folder);
        let file = PartialFile::open(&record.path, &record.identity).unwrap();
        let mut written = Vec::new();
        if let Ok(mut log) = File::open(folder.join("written")) {
            log.read_to_end(&mut written).unwrap();
        }
        let mut found = vec![0; BLOCK];
        for index in written.as_chunks::<8>().0 {
            let index = u64::from_le_bytes(*index);
            let count = file.read_at(index * BLOCK as u64, &mut found).unwrap();
            assert!(count == BLOCK && found == block(index), "block {index}");
            total += 1;
        }
        // The name is still reserved.
        let next = PartialFile::reserve(&folder.join("downloads"), &SafeFileName::new("a.bin"));
        assert!(next.unwrap().path().ends_with("a (1).bin.multi"));
    }
    assert!(total > 0);
}

#[test]
fn dying_before_the_rename_leaves_the_partial_file_to_publish_again() {
    let folder = TestFolder::new();
    start("before rename", &folder).wait().unwrap();
    let record = load(&folder);
    let size = Some(BLOCK as u64);
    assert!(!was_published(&record.publication, &record.identity, size).unwrap());
    let file = PartialFile::open(&record.path, &record.identity).unwrap();
    let published = file.publish(size, |_| Ok(())).unwrap();
    assert_eq!(published, record.publication);
    assert_eq!(fs::read(published).unwrap(), block(1));
}

#[test]
fn dying_after_the_rename_is_found_to_be_complete() {
    let folder = TestFolder::new();
    start("after rename", &folder).wait().unwrap();
    let record = load(&folder);
    assert!(PartialFile::open(&record.path, &record.identity).is_err());
    let published = |identity, size| was_published(&record.publication, identity, size).unwrap();
    assert!(published(&record.identity, Some(BLOCK as u64)));
    assert!(published(&record.identity, None));
    assert!(!published(&record.identity, Some(1)));
    // The same name and size, but not our file.
    fs::remove_file(&record.publication).unwrap();
    fs::write(&record.publication, block(1)).unwrap();
    assert!(!published(&record.identity, Some(BLOCK as u64)));
}

#[test]
fn killed_at_any_moment_of_publishing_the_file_is_in_exactly_one_place() {
    let mut random = Random(4);
    let (mut published, mut staged) = (0, 0);
    for _ in 0..25 {
        let folder = TestFolder::new();
        let child = start("publish", &folder);
        kill_after(child, &folder, Duration::from_millis(random.within(0, 60)));
        let record = load(&folder);
        let is_published = !record.publication.as_os_str().is_empty()
            && was_published(&record.publication, &record.identity, None).unwrap();
        let is_staged = PartialFile::open(&record.path, &record.identity).is_ok();
        assert!(is_published != is_staged);
        if is_published {
            published += 1;
        } else {
            staged += 1;
        }
        // Every finished file is whole.
        for entry in fs::read_dir(folder.join("downloads")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "bin") {
                assert!(fs::read(&path).unwrap() == block(1), "{path:?}");
            }
        }
    }
    println!("{published} published, {staged} not yet");
}

#[test]
fn killed_while_writing_a_folder_its_files_are_known_and_a_users_is_not_touched() {
    let mut random = Random(5);
    let mut total = 0;
    for _ in 0..12 {
        let folder = TestFolder::new();
        let child = start("folder write", &folder);
        kill_after(child, &folder, Duration::from_millis(random.within(0, 80)));
        let partial = load_folder(&folder).unwrap();
        let written = fs::read(folder.join("written")).unwrap_or_default();
        let written = written.as_chunks::<8>().0.len();
        let mut found = vec![0; BLOCK];
        for index in 0..written {
            let count = partial.read_at(index, 0, &mut found).unwrap();
            assert!(count == BLOCK && found == block(index as u64), "{index}");
            total += 1;
        }
        // None is there that it doesn't know: it would be left behind.
        for index in written..FILES as usize {
            assert!(partial.size(index).is_ok());
        }
        // The last one was never written, unless the app wasn't killed in time.
        let last = FILES as usize - 1;
        let is_free = partial.size(last).unwrap().is_none();
        let theirs = partial.path().join(r"folder 11\119.bin");
        if is_free {
            fs::create_dir_all(theirs.parent().unwrap()).unwrap();
            fs::write(&theirs, "the user's own").unwrap();
        }
        partial.discard().unwrap();
        if is_free {
            assert_eq!(fs::read(&theirs).unwrap(), b"the user's own");
            assert_eq!(
                multi_streams_testkit::folder::names_in(partial.path()),
                ["folder 11"]
            );
        } else {
            assert!(!partial.path().exists());
        }
    }
    assert!(total > 0);
}

#[test]
fn killed_while_publishing_a_folder_it_can_be_published_again() {
    let mut random = Random(6);
    let (mut complete, mut incomplete) = (0, 0);
    for _ in 0..15 {
        let folder = TestFolder::new();
        let child = start("folder publish", &folder);
        kill_after(child, &folder, Duration::from_millis(random.within(0, 500)));
        let partial = load_folder(&folder).unwrap();
        if folder.join("complete").exists() {
            complete += 1;
        } else {
            incomplete += 1;
        }
        let size = |_| Some(BLOCK as u64);
        partial.publish(&unwanted(), size, |_, _| Ok(())).unwrap();
        for (index, path) in paths().iter().enumerate() {
            let path = path.under(partial.path());
            if is_unwanted(&index) {
                assert!(!path.exists());
            } else {
                assert!(fs::read(path).unwrap() == block(index as u64));
            }
        }
        partial.discard().unwrap();
        assert!(!partial.path().exists());
    }
    println!("{complete} complete, {incomplete} not yet");
}

#[test]
fn killed_while_discarding_a_folder_it_can_be_discarded_again() {
    let mut random = Random(7);
    for _ in 0..12 {
        let folder = TestFolder::new();
        let child = start("folder discard", &folder);
        kill_after(child, &folder, Duration::from_millis(random.within(0, 30)));
        if let Ok(partial) = load_folder(&folder) {
            partial.discard().unwrap();
        }
        assert!(multi_streams_testkit::folder::names_in(&folder.join("downloads")).is_empty());
    }
}

#[test]
fn another_process_keeps_a_download_to_itself_until_it_ends() {
    let folder = TestFolder::new();
    let mut child = start("hold", &folder);
    // The first record is renamed to "file record" before the folder's own is written.
    for _ in 0..2_000 {
        if folder.join("file record").exists() && folder.join("record").exists() {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let taken = |error: Error| assert!(error.user_text().contains("another copy of Multi Streams"));
    let folder_error = load_folder(&folder).unwrap_err();
    let text = fs::read_to_string(folder.join("file record")).unwrap();
    let lines: Vec<&str> = text.split('\n').collect();
    let identity = FileIdentity::from_saved(lines[1], lines[2]).unwrap();
    let file_error = PartialFile::open(Path::new(lines[0]), &identity).unwrap_err();
    child.kill().unwrap();
    child.wait().unwrap();
    taken(folder_error);
    taken(file_error);
    load_folder(&folder).unwrap();
    PartialFile::open(Path::new(lines[0]), &identity).unwrap();
}
