use std::sync::Arc;
use std::sync::atomic::Ordering;

use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    FilesAtOnce, Greeting, RemotePath, ResumeSupport, ServerAddress, ServerDraft, ServerSoftware,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::Secret;
use serde_json::json;

use super::Folder;
use super::crash::{old_or_new, stop_everywhere};
use crate::secret::tests::FakeSecrets;

const FILE: &str = "servers.json";

fn id(n: u8) -> ServerId {
    ServerId::from_random_bytes([n; 16])
}

fn draft(password: Option<PasswordChange>) -> ServerDraft {
    let mut address = ServerAddress::ftp("console.test", 2121);
    address.user = "me".into();
    ServerDraft {
        name: "PS5".into(),
        address,
        password,
        start_folder: RemotePath::parse(b"/data/\xff").unwrap(),
        files_at_once: FilesAtOnce::fixed(8).unwrap(),
    }
}

fn set(password: &str) -> Option<PasswordChange> {
    Some(PasswordChange::Set(Secret::new(password)))
}

#[test]
fn a_server_comes_back_as_it_was_saved_with_its_password_sealed() {
    let folder = Folder::new();
    let store = folder.store().servers;
    let saved = store.save(id(1), &draft(set("hunter2"))).unwrap();
    assert_eq!(saved.login.password, Some(Secret::new("hunter2")));
    let greeting = Greeting {
        software: ServerSoftware::Ftpsrv,
        version: Some("0.23".into()),
        pid: Some(77),
    };
    let proven = ResumeSupport::Proven;
    store.learn(id(1), &greeting, proven).unwrap();
    // One that is gone isn't made again.
    store.learn(id(2), &greeting, proven).unwrap();
    let found = folder.store().servers.load().value;
    assert_eq!(found.len(), 1);
    assert_eq!(
        (&found[0].greeting, found[0].resume),
        (&Some(greeting), proven)
    );
    assert_eq!(found[0].login, saved.login);
    assert_eq!(found[0].start_folder, draft(None).start_folder);
    assert_eq!(found[0].files_at_once, draft(None).files_at_once);
    assert!(!folder.text(FILE).contains("hunter2"));
    store.remove(id(1)).unwrap();
    assert!(folder.store().servers.load().value.is_empty());
    assert!(!folder.text(FILE).contains("fake:"));
}

#[test]
fn a_password_stays_only_with_the_login_it_was_saved_for() {
    let password_after = |change: &dyn Fn(&mut ServerDraft)| {
        let folder = Folder::new();
        let store = folder.store().servers;
        store.save(id(1), &draft(set("hunter2"))).unwrap();
        let mut next = draft(None);
        change(&mut next);
        store.save(id(1), &next).unwrap();
        folder.store().servers.load().value[0]
            .login
            .password
            .clone()
    };
    let kept = Some(Secret::new("hunter2"));
    assert_eq!(password_after(&|d| d.name = "x".into()), kept);
    assert_eq!(
        password_after(&|d| d.address.host = "CONSOLE.test".into()),
        kept
    );
    assert_eq!(password_after(&|d| d.address.host = "other".into()), None);
    assert_eq!(password_after(&|d| d.address.port = 1337), None);
    assert_eq!(password_after(&|d| d.address.user = "you".into()), None);
    let clear = |d: &mut ServerDraft| d.password = Some(PasswordChange::Clear);
    assert_eq!(password_after(&clear), None);
    assert_eq!(
        password_after(&|d| d.password = set("new")),
        Some(Secret::new("new"))
    );
}

#[test]
fn a_password_that_cannot_be_sealed_lasts_until_the_app_quits_and_is_never_written() {
    let folder = Folder::new();
    let secrets = Arc::new(FakeSecrets::default());
    secrets.works.store(false, Ordering::Relaxed);
    let store = folder.store_with(&secrets).servers;
    store.save(id(1), &draft(set("hunter2"))).unwrap();
    let password = |store: &crate::ServerStore| store.load().value[0].login.password.clone();
    assert_eq!(password(&store), Some(Secret::new("hunter2")));
    assert!(!folder.text(FILE).contains("hunter2"));
    // Nor does it follow the server elsewhere.
    let mut other = draft(None);
    other.address.host = "other".into();
    store.save(id(1), &other).unwrap();
    assert_eq!(password(&store), None);
    assert_eq!(password(&folder.store().servers), None);
}

#[test]
fn a_sealed_password_that_cannot_be_opened_now_is_not_lost() {
    let folder = Folder::new();
    let secrets = Arc::new(FakeSecrets::default());
    let store = folder.store_with(&secrets).servers;
    store.save(id(1), &draft(set("hunter2"))).unwrap();
    secrets.works.store(false, Ordering::Relaxed);
    assert_eq!(store.load().value[0].login.password, None);
    store.save(id(1), &draft(None)).unwrap();
    secrets.works.store(true, Ordering::Relaxed);
    let password = store.load().value[0].login.password.clone();
    assert_eq!(password, Some(Secret::new("hunter2")));
}

#[test]
fn what_cannot_be_read_is_left_out_and_kept() {
    let folder = Folder::new();
    folder.store().servers.save(id(1), &draft(None)).unwrap();
    let good = folder.json(FILE)["servers"][0].clone();
    let spoiled = |n: u8, key: &str, value: serde_json::Value| {
        let mut entry = good.clone();
        entry["id"] = json!(id(n).to_string());
        entry[key] = value;
        entry
    };
    let others = [
        spoiled(2, "protocol", json!("ftp3")),
        // Never taken for a server without encryption.
        spoiled(3, "protection", json!("tls9")),
        spoiled(4, "port", json!(0)),
        spoiled(5, "port", json!(65536)),
        spoiled(6, "host", json!("")),
        json!("text"),
        json!({ "id": 5 }),
    ];
    let mut all = others.to_vec();
    all.push(good);
    let file = json!({ "version": 2, "more": 1, "servers": all });
    folder.write(FILE, file.to_string());
    let store = folder.store().servers;
    let found = store.load().value;
    assert_eq!(found.iter().map(|s| s.id).collect::<Vec<_>>(), [id(1)]);
    store.remove(id(1)).unwrap();
    let left = json!({ "version": 2, "more": 1, "servers": others });
    assert_eq!(folder.json(FILE), left);
}

#[test]
fn a_change_stopped_at_any_step_is_the_old_or_the_new() {
    let names = |folder: &Folder| {
        let found = folder.store().servers.load();
        assert!(found.notice.is_none());
        let names = found.value.into_iter().map(|s| (s.name, s.login.password));
        names.collect::<Vec<_>>()
    };
    let one = ("PS5".to_owned(), Some(Secret::new("one")));
    let two = ("PS5".to_owned(), Some(Secret::new("two")));
    stop_everywhere(
        |folder| {
            drop(
                folder
                    .store()
                    .servers
                    .save(id(1), &draft(set("one")))
                    .unwrap(),
            )
        },
        |store| store.servers.save(id(1), &draft(set("two"))).is_ok(),
        |folder, done| old_or_new(&names(folder), &vec![one.clone()], &vec![two.clone()], done),
    );
}
