use std::sync::Arc;
use std::sync::atomic::Ordering;

use multi_streams_types::error::ErrorKind;
use multi_streams_types::state::{Probe, ProbeSource};

use super::*;
use crate::WaitingDownload;

const FILE: &str = "waiting.json";

fn waiting(name: &str) -> WaitingDownload {
    WaitingDownload {
        url: format!("https://files.test/{name}?key=signed"),
        probe: Probe {
            requested_url: format!("https://files.test/{name}?key=signed"),
            final_url: "https://store.test/x?pass=once".into(),
            supports_ranges: true,
            total_bytes: Some(5 * MIB),
            suggested_file_name: name.into(),
            content_type: Some("application/zip".into()),
            validators: FileValidators {
                etag: Some("\"a\"".into()),
                last_modified: None,
            },
            source: ProbeSource::Http,
        },
        problem: Some(Error::new(ErrorKind::DiskFull, "")),
        browser: Some(BrowserContext {
            cookies: vec![BrowserCookie {
                name: "id".into(),
                value: Secret::new("c00kie"),
                domain: "files.test".into(),
                host_only: true,
                path: "/".into(),
                secure: true,
            }],
            referer: Some("https://files.test/".into()),
            user_agent: None,
            name: Some("Chrome".into()),
        }),
        signed_in_to: Some("files.test".into()),
    }
}

#[test]
fn what_waits_comes_back_as_it_was_and_none_of_it_can_be_read() {
    let folder = Folder::new();
    let store = folder.store().waiting;
    store.save(&[]).unwrap();
    assert!(!folder.at(FILE).exists(), "a file for nothing");
    let mut bare = waiting("b ☃.zip");
    (bare.problem, bare.browser, bare.signed_in_to) = (None, None, None);
    bare.probe.total_bytes = None;
    let both = [waiting("a.zip"), bare];
    store.save(&both).unwrap();
    let found = folder.store().waiting.load();
    assert_eq!((found.value, found.notice), (both.to_vec(), None));
    let text = folder.text(FILE);
    for secret in ["c00kie", "signed", "once", "files.test"] {
        assert!(!text.contains(secret), "{secret} in {text}");
        assert!(!format!("{both:?}").contains(secret), "{secret} is told");
    }
    store.save(&both[1..]).unwrap();
    assert_eq!(folder.store().waiting.load().value, both[1..]);
    store.save(&[]).unwrap();
    assert!(folder.store().waiting.load().value.is_empty());
}

#[test]
fn one_that_cannot_be_opened_does_not_take_the_others_with_it() {
    let folder = Folder::new();
    folder.store().waiting.save(&[waiting("a.zip")]).unwrap();
    let mut held = folder.json(FILE);
    let list = held.as_array_mut().unwrap();
    list.insert(0, "fake:nonsense".into());
    list.insert(0, 7.into());
    folder.write(FILE, held.to_string());
    assert_eq!(folder.store().waiting.load().value, [waiting("a.zip")]);
}

#[test]
fn what_cannot_be_sealed_is_not_written() {
    let folder = Folder::new();
    let secrets = Arc::<FakeSecrets>::default();
    let store = folder.store_with(&secrets).waiting;
    store.save(&[waiting("a.zip")]).unwrap();
    secrets.works.store(false, Ordering::SeqCst);
    assert!(store.save(&[waiting("b.zip")]).is_err());
    secrets.works.store(true, Ordering::SeqCst);
    assert_eq!(store.load().value, [waiting("a.zip")]);
}
