use super::odd::Odd;
use super::*;
use multi_streams_testkit::ftp::{Action, Fault, Trigger};
use multi_streams_transfer::remote::RemoteFolder;
use multi_streams_types::remote::{EntryKind, Listing};

fn names(listing: &Listing) -> Vec<String> {
    let entries = listing.entries.iter();
    let mut names: Vec<_> = entries
        .map(|entry| match entry.kind {
            EntryKind::Folder => format!("{}/", entry.name),
            _ => format!("{} {}", entry.name, entry.size.unwrap()),
        })
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_folder_is_listed_as_it_is() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        std::fs::create_dir_all(console.folder.join("data/über all")).unwrap();
        console.put("data/a; b=c.pkg", b"12345");
        let mut session = console.open().await;
        assert_eq!(names(&session.list(&path("/")).await.unwrap()), ["data/"]);
        let listing = session.list(&path("/data")).await.unwrap();
        assert_eq!(names(&listing), ["a; b=c.pkg 5", "über all/"]);
        assert_eq!((listing.skipped, listing.is_cut), (0, false));
        assert!(listing.entries.iter().all(|entry| entry.modified.is_some()));
        assert!(names(&session.list(&path("/data/über all")).await.unwrap()).is_empty());
        // The bytes count too.
        assert!(console.limits.taken(&console.network) > 100);
        let missing = session.list(&path("/nowhere")).await;
        assert!(
            matches!(&missing, Err(SessionError::Final(error))
                if error.kind() == ErrorKind::RemoteNotFound),
            "{missing:?}"
        );
        let file = session.list(&path("/data/a; b=c.pkg")).await;
        assert!(matches!(file, Err(SessionError::Final(_))), "{file:?}");
        // The session is still good.
        assert_eq!(names(&session.list(&path("/")).await.unwrap()), ["data/"]);
    }
}

#[tokio::test]
async fn half_a_listing_is_never_taken_for_all_of_it() {
    let odd = Odd::start().await;
    let rig = Rig::to(odd.port);
    for index in 0..50 {
        odd.state()
            .files
            .insert(format!("/data/{index}"), Vec::new());
    }
    let mut session = rig.open().await;
    odd.state().cuts_listings = true;
    let broken = session.list(&path("/data")).await;
    assert!(
        matches!(broken, Err(SessionError::Connection(_))),
        "{broken:?}"
    );
    odd.state().cuts_listings = false;
    let mut session = rig.open().await;
    assert_eq!(
        session.list(&path("/data")).await.unwrap().entries.len(),
        50
    );
}

#[tokio::test]
async fn an_old_server_lists_too_and_nothing_is_guessed() {
    let odd = Odd::start().await;
    odd.state().features.clear();
    odd.state().files.insert("/data/a b".into(), data(7));
    let mut session = Rig::to(odd.port).open().await;
    assert_eq!(
        names(&session.list(&path("/data")).await.unwrap()),
        ["a b 7"]
    );
    assert_eq!((odd.count("MLSD"), odd.count("LIST")), (0, 1));
    assert_eq!(size(&mut session, "/data/a b").await, Some(7));
    // "Could not get file size" alone proves nothing. The folder is looked at.
    assert_eq!(size(&mut session, "/data/other").await, None);
    assert_eq!(odd.count("LIST"), 2);
    odd.state()
        .answer("SIZE", &["550 Could not get file size."]);
    let unclear = session.stat(&path("/data/a b")).await;
    assert_eq!(final_kind(unclear), ErrorKind::UnexpectedReply);
    odd.state().answer("SIZE", &["550 No"]);
    odd.state().answer("CWD", &["550 No", "550 No"]);
    assert!(session.stat(&path("/data/a b")).await.is_err());
}

#[tokio::test]
async fn what_is_there_and_what_is_not() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        std::fs::create_dir(console.folder.join("dir")).unwrap();
        console.put("dir/a", b"123");
        console.put("empty", b"");
        let mut session = console.open().await;
        let folder = session.stat(&path("/dir")).await.unwrap().unwrap();
        assert!(folder.is_folder);
        assert!(session.stat(&path("/")).await.unwrap().unwrap().is_folder);
        let file = session.stat(&path("/dir/a")).await.unwrap().unwrap();
        assert_eq!((file.is_folder, file.size), (false, 3));
        assert_eq!(size(&mut session, "/empty").await, Some(0));
        assert_eq!(size(&mut session, "/dir/b").await, None);
        // Where its folder isn't there either, or is a file, nothing can be; both may say so.
        let deep = session.stat(&path("/none/b")).await;
        assert!(
            matches!(deep, Ok(None) | Err(SessionError::Final(_))),
            "{deep:?}"
        );
        // A connection that breaks proves nothing.
        let drop = Fault::always(Trigger::Command("SIZE".into()), Action::DropConnection);
        console.server.add_fault(drop);
        let drop = Fault::always(Trigger::Command("MLST".into()), Action::DropConnection);
        console.server.add_fault(drop);
        let broken = session.stat(&path("/dir/b")).await;
        assert!(
            matches!(broken, Err(SessionError::Connection(_))),
            "{broken:?}"
        );
    }
}

#[tokio::test]
async fn a_folder_is_made_or_was_there() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put("file", b"1");
        std::fs::create_dir(console.folder.join("no")).unwrap();
        console
            .server
            .configure(|config| config.denied = vec!["/no".into()]);
        let mut session = console.open().await;
        for _ in 0..2 {
            session.make(&path("/new")).await.unwrap();
        }
        session.make(&RemotePath::ROOT).await.unwrap();
        assert!(console.folder.join("new").is_dir());
        assert_eq!(
            final_kind(session.make(&path("/file")).await),
            ErrorKind::RemoteExists
        );
        assert_eq!(
            final_kind(session.make(&path("/no/x")).await),
            ErrorKind::RemoteDenied
        );
        assert_eq!(console.get("file"), b"1");
        let long = path(&format!("/{}", "x/".repeat(50)));
        let longer = (0..5).fold(long, |path, _| {
            path.join(multi_streams_types::remote::RemoteName::new("y".repeat(200)).unwrap())
        });
        console.commands();
        assert_eq!(
            final_kind(session.make(&longer).await),
            ErrorKind::RemoteDenied
        );
        assert!(console.commands().is_empty());
    }
}

#[tokio::test]
async fn names_with_letters_from_everywhere() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let mut session = console.open().await;
        for name in [
            "ä ö ü",
            "日本語",
            " lead",
            "a'b\"c".trim_matches('"'),
            "100%",
        ] {
            let name = name.replace('"', "");
            let full = format!("/{name}");
            write(&mut session, &full, WriteMode::Create, b"x")
                .await
                .unwrap();
            assert_eq!(size(&mut session, &full).await, Some(1), "{name}");
            assert_eq!(console.get(&name), b"x");
        }
    }
}
