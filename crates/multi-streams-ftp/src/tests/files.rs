use super::odd::{Odd, Rest};
use super::*;
use multi_streams_testkit::ftp::{Action, Fault, Trigger, UploadEnd};
use multi_streams_transfer::remote::{Removable, Renamed, Source, WriterState};
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;

fn deadline() -> Instant {
    Instant::now() + timings().old_writer
}

#[tokio::test]
async fn a_file_is_sent_checked_and_named() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let data = data(3_000_000);
        let mut session = console.open().await;
        let mut source = FakeSource::new(data.clone(), 0);
        let written = session
            .write(&path(PART), WriteMode::Create, &mut source)
            .await;
        let expected = Written {
            up_to: 3_000_000,
            confirmed: true,
        };
        assert_eq!((written.unwrap(), source.sent), (expected, 3_000_000));
        assert_eq!(session.settle(deadline()).await, WriterState::Gone);
        assert_eq!(size(&mut session, PART).await, Some(3_000_000));
        assert_eq!(read(&mut session, PART, 0..3_000_000).await.unwrap(), data);
        let renamed = session.rename(&path(PART), &path("/a"), false).await;
        assert_eq!(renamed.unwrap(), Renamed::Done);
        assert_eq!(console.get("a"), data);
        assert_eq!(console.folder.names(), ["a"]);
    }
}

#[tokio::test]
async fn an_empty_file_is_a_file() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let mut session = console.open().await;
        let written = write(&mut session, "/a", WriteMode::Create, b"")
            .await
            .unwrap();
        assert!(written.confirmed && written.up_to == 0);
        assert_eq!(size(&mut session, "/a").await, Some(0));
    }
}

#[tokio::test]
async fn a_new_file_never_takes_the_place_of_one() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put("a", b"precious");
        let mut session = console.open().await;
        let taken = write(&mut session, "/a", WriteMode::Create, b"new").await;
        assert_eq!(final_kind(taken), ErrorKind::RemoteExists);
        assert_eq!(console.get("a"), b"precious");
    }
}

#[tokio::test]
async fn rest_is_the_last_thing_before_stor() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let data = data(100_000);
        console.put("a", &data[..60_000]);
        let mut session = console.open().await;
        assert_eq!(session.can_go_on_at(60_000, 60_000), Some(60_000));
        console.commands();
        let how = WriteMode::GoOn { from: 60_000 };
        write(&mut session, "/a", how, &data).await.unwrap();
        assert_eq!(console.get("a"), data);
        let commands = console.commands();
        let end = &commands[commands.len() - 3..];
        assert_eq!(end, ["PASV", "REST 60000", "STOR /a"]);
        // Before its end too, to write bytes again.
        let how = WriteMode::GoOn { from: 30_000 };
        write(&mut session, "/a", how, &data).await.unwrap();
        assert_eq!(console.get("a"), data);
        // A new file after that begins at its start.
        write(&mut session, "/b", WriteMode::Create, &data)
            .await
            .unwrap();
        assert_eq!(console.get("b"), data);
    }
}

#[tokio::test]
async fn nothing_goes_on_from_0_or_past_the_end() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put("a", b"12345");
        let mut session = console.open().await;
        console.commands();
        let from_0 = write(&mut session, "/a", WriteMode::GoOn { from: 0 }, b"123").await;
        assert_eq!(final_kind(from_0), ErrorKind::CannotResume);
        assert!(console.commands().is_empty());
        let past = write(&mut session, "/a", WriteMode::GoOn { from: 6 }, b"1234567").await;
        assert_eq!(final_kind(past), ErrorKind::CannotResume);
        let missing = write(&mut session, "/b", WriteMode::GoOn { from: 1 }, b"123").await;
        assert_eq!(final_kind(missing), ErrorKind::RemoteNotFound);
        assert_eq!(console.get("a"), b"12345");
        assert_eq!(console.folder.names(), ["a"]);
    }
}

#[tokio::test]
async fn beginning_again_leaves_nothing_of_the_old_one() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put("a", &data(500_000));
        let mut session = console.open().await;
        write(&mut session, "/a", WriteMode::StartAgain, b"new")
            .await
            .unwrap();
        assert_eq!(size(&mut session, "/a").await, Some(3));
        assert_eq!(console.get("a"), b"new");

        // The console goes off right after the first bytes: ftpsrv would have left the old rest.
        console.put("a", &data(500_000));
        let restart = Action::Restart(millis(50));
        console
            .server
            .add_fault(Fault::once(Trigger::UploadBytes(1000), restart));
        let failed = write(&mut session, "/a", WriteMode::StartAgain, &[7; 200_000]).await;
        // All of it may have fitted into the system's buffers.
        assert!(!failed.is_ok_and(|written| written.confirmed));
        assert_eq!(console.get("a"), [7; 1000]);
    }
}

#[tokio::test]
async fn a_connection_that_breaks_leaves_what_arrived_and_the_rest_follows() {
    for flavor in BOTH {
        let faults = [
            Action::DropData,
            Action::DropConnection,
            Action::Restart(millis(50)),
        ];
        for fault in faults {
            let console = Console::new(flavor);
            let data = data(8_000_000);
            console
                .server
                .add_fault(Fault::once(Trigger::UploadBytes(300_000), fault.clone()));
            let mut session = console.open().await;
            let failed = write(&mut session, PART, WriteMode::Create, &data).await;
            assert!(
                matches!(failed, Err(SessionError::Connection(_))),
                "{fault:?} {failed:?}"
            );
            let after = session.stat(&path(PART)).await;
            assert!(matches!(after, Err(SessionError::Connection(_))));
            assert_eq!(
                session.settle(deadline()).await,
                WriterState::Gone,
                "{fault:?}"
            );
            assert!(
                console
                    .server
                    .wait_for(LONG, |c| c.uploads[0].end != UploadEnd::Running)
            );
            let mut session = console.open_again().await;
            let there = size(&mut session, PART).await.unwrap();
            assert!(there > 0 && there <= 300_000, "{there}");
            let from = session.can_go_on_at(there, there).unwrap();
            assert_eq!(from, there);
            write(&mut session, PART, WriteMode::GoOn { from }, &data)
                .await
                .unwrap();
            assert_eq!(console.get(&PART[1..]), data);
        }
    }
}

impl Console {
    /// Once it is back.
    async fn open_again(&self) -> FtpSession {
        for _ in 0..200 {
            if let Ok(session) = self.open_as("", None).await {
                return session;
            }
            tokio::time::sleep(millis(20)).await;
        }
        panic!("the server didn't come back");
    }
}

#[tokio::test]
async fn an_old_writer_that_may_cut_the_file_is_never_called_gone() {
    // ftpsrv's thread hangs while its disk or the network does, and cuts the file when it wakes up.
    let console = Console::new(Flavor::FtpSrv023);
    console.server.add_fault(Fault::once(
        Trigger::UploadBytes(200_000),
        Action::Stall(None),
    ));
    let data = data(30_000_000);
    let mut session = console.open().await;
    let failed = write(&mut session, PART, WriteMode::Create, &data).await;
    assert!(
        matches!(failed, Err(SessionError::Connection(_))),
        "{failed:?}"
    );
    let begun = Instant::now();
    let state = session.settle(begun + millis(300)).await;
    let WriterState::MayBeOpen(ports) = state else {
        panic!("{state:?}");
    };
    assert!(ports.local > 0 && ports.remote > 0 && begun.elapsed() < millis(1000));
    // It wakes up, and now it can be proven.
    console.server.release_stalls();
    assert_eq!(session.settle(deadline()).await, WriterState::Gone);
    assert_eq!(console.server.counters().uploads[0].end, UploadEnd::Broken);

    // etaHEN's never cuts, so nobody needs to wait for it for long.
    let console = Console::new(Flavor::EtaHen25b);
    console.server.add_fault(Fault::once(
        Trigger::UploadBytes(200_000),
        Action::Stall(None),
    ));
    let mut session = console.open().await;
    assert!(
        write(&mut session, PART, WriteMode::Create, &data)
            .await
            .is_err()
    );
    let begun = Instant::now();
    assert_eq!(session.settle(begun + LONG).await, WriterState::Gone);
    assert!(begun.elapsed() < millis(1500));
    console.server.release_stalls();
}

#[tokio::test]
async fn a_future_that_is_dropped_leaves_a_session_that_only_settles() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console
            .server
            .configure(|config| config.throttle = Some(200_000));
        let mut session = console.open().await;
        let data = data(20_000_000);
        {
            let mut source = FakeSource::new(data, 0);
            let part = path(PART);
            let write = session.write(&part, WriteMode::Create, &mut source);
            assert!(tokio::time::timeout(millis(400), write).await.is_err());
        }
        assert!(session.stat(&path(PART)).await.is_err());
        assert_eq!(session.settle(deadline()).await, WriterState::Gone);
        let uploads = console.server.counters().uploads;
        assert_eq!(uploads[0].end, UploadEnd::Broken);
        // The data connection was reset, not closed: the server knows that this isn't all.
        assert!(uploads[0].received < 20_000_000);
    }
}

#[tokio::test]
async fn a_control_connection_that_dies_does_not_stop_the_file() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.server.add_fault(Fault::once(
            Trigger::UploadBytes(100_000),
            Action::DropControl,
        ));
        let data = data(2_000_000);
        let mut session = console.open().await;
        let written = write(&mut session, PART, WriteMode::Create, &data).await;
        let written = written.unwrap();
        assert_eq!((written.up_to, written.confirmed), (2_000_000, false));
        assert!(
            console
                .server
                .wait_for(LONG, |c| c.uploads[0].end == UploadEnd::Complete)
        );
        assert_eq!(console.get(&PART[1..]), data);
        assert!(session.stat(&path(PART)).await.is_err());
    }
}

#[tokio::test]
async fn a_last_word_that_never_comes_is_not_made_up() {
    let console = Console::new(Flavor::FtpSrv023);
    console
        .server
        .add_fault(Fault::once(Trigger::UploadBytes(1000), Action::Mute));
    let mut session = console.open().await;
    let written = write(&mut session, PART, WriteMode::Create, &data(1000)).await;
    assert!(!written.unwrap().confirmed);
    let state = session.settle(Instant::now() + millis(300)).await;
    assert!(matches!(state, WriterState::MayBeOpen(_)), "{state:?}");
}

/// Gives some bytes, and then an error or nothing.
struct Fails {
    data: Option<bytes::Bytes>,
    error: bool,
}

impl Source for Fails {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<bytes::Bytes>, SessionError>> {
        let next = match (self.data.take(), self.error) {
            (None, true) => Err(SessionError::Disk(Error::other("gone"))),
            (data, _) => Ok(data),
        };
        Box::pin(std::future::ready(next))
    }

    fn sent(&mut self, _: u64) {}
}

#[tokio::test]
async fn a_source_that_fails_keeps_its_error_and_what_was_sent() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let mut session = console.open().await;
        let mut source = Fails {
            data: Some(data(500_000).into()),
            error: true,
        };
        let part = path(PART);
        let failed = session.write(&part, WriteMode::Create, &mut source).await;
        assert!(matches!(failed, Err(SessionError::Disk(_))), "{failed:?}");
        assert_eq!(session.settle(deadline()).await, WriterState::Gone);
        assert_eq!(console.get(&PART[1..]), data(500_000));
        // Paused: no error at all.
        source = Fails {
            data: Some(data(500_000).into()),
            error: false,
        };
        let mut session = console.open().await;
        let paused = session
            .write(&path("/b"), WriteMode::Create, &mut source)
            .await
            .unwrap();
        assert_eq!((paused.up_to, paused.confirmed), (500_000, true));
    }
}

#[tokio::test]
async fn full_and_forbidden_are_told_apart() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        std::fs::create_dir(console.folder.join("no")).unwrap();
        console.server.configure(|config| {
            config.disk_full_at = Some(100_000);
            config.denied = vec!["/no".into()];
        });
        let mut session = console.open().await;
        // Large enough that the server speaks while bytes still go out, and small.
        for size in [20_000_000, 100_001] {
            let full = write(&mut session, "/a", WriteMode::StartAgain, &data(size)).await;
            assert_eq!(final_kind(full), ErrorKind::RemoteFull, "{flavor:?} {size}");
            assert_eq!(session.settle(deadline()).await, WriterState::Gone);
        }
        let denied = write(&mut session, "/no/a", WriteMode::Create, b"x").await;
        assert_eq!(final_kind(denied), ErrorKind::RemoteDenied);
        let missing = write(&mut session, "/none/a", WriteMode::Create, b"x").await;
        assert!(
            matches!(missing, Err(SessionError::Final(_))),
            "{missing:?}"
        );
        // The session is still good.
        write(&mut session, "/b", WriteMode::Create, b"x")
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn exactly_the_bytes_asked_for_are_read_back() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let data = data(1_000_000);
        console.put("a", &data);
        let mut session = console.open().await;
        for range in [
            0..10,
            5..6,
            999_999..1_000_000,
            400_000..800_000,
            0..1_000_000,
            7..7,
        ] {
            let expected = &data[range.start as usize..range.end as usize];
            let got = read(&mut session, "/a", range.clone()).await.unwrap();
            assert!(got == expected, "{range:?}");
        }
        let past = read(&mut session, "/a", 999_990..1_000_001).await;
        assert!(
            matches!(past, Err(SessionError::WrongAnswer(_))),
            "{past:?}"
        );
        let mut session = console.open().await;
        let missing = read(&mut session, "/b", 0..1).await;
        assert_eq!(final_kind(missing), ErrorKind::RemoteNotFound);
        // A write after a read begins where it should.
        write(&mut session, "/c", WriteMode::Create, &data)
            .await
            .unwrap();
        assert_eq!(console.get("c"), data);
        let lose = Fault::once(Trigger::DownloadBytes(500_000), Action::DropData);
        console.server.add_fault(lose);
        let broken = read(&mut session, "/a", 0..1_000_000).await;
        assert!(
            matches!(broken, Err(SessionError::Connection(_))),
            "{broken:?}"
        );
    }
}

#[tokio::test]
async fn a_server_that_reads_only_from_the_start_is_found_out() {
    use multi_streams_testkit::ftp::RestMode;
    for flavor in BOTH {
        let console = Console::new(flavor);
        console
            .server
            .configure(|config| config.rest = RestMode::IgnoredByRetr);
        let data = data(600_000);
        console.put("a", &data);
        let mut session = console.open().await;
        let got = read(&mut session, "/a", 500_000..600_000).await.unwrap();
        assert!(got == data[500_000..]);
        // What came before is counted, though nobody wanted it.
        assert!(console.limits.taken(&console.network) >= 500_000);
        console.commands();
        let mut other = console.open().await;
        assert!(read(&mut other, "/a", 100..200).await.unwrap() == data[100..200]);
        // It is known by now.
        assert!(
            !console
                .commands()
                .iter()
                .any(|line| line.starts_with("REST 5"))
        );
    }
}

#[tokio::test]
async fn a_name_that_is_taken_is_given_only_after_a_yes() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put(&PART[1..], b"new");
        console.put("a", b"old!");
        std::fs::create_dir(console.folder.join("dir")).unwrap();
        let mut session = console.open().await;
        let part = path(PART);
        let taken = session.rename(&part, &path("/a"), false).await.unwrap();
        assert!(matches!(taken, Renamed::Taken(info) if info.size == 4 && !info.is_folder));
        assert_eq!(console.get("a"), b"old!");
        for replace in [false, true] {
            let taken = session.rename(&part, &path("/dir"), replace).await.unwrap();
            assert!(matches!(taken, Renamed::Taken(info) if info.is_folder));
        }
        let done = session.rename(&part, &path("/a"), true).await.unwrap();
        assert_eq!(done, Renamed::Done);
        assert_eq!(console.get("a"), b"new");
        let missing = session.rename(&part, &path("/b"), false).await;
        assert_eq!(final_kind(missing), ErrorKind::RemoteNotFound);
        console
            .server
            .configure(|config| config.denied = vec!["/dir".into()]);
        let refused = session
            .rename(&path("/a"), &path("/dir/a"), false)
            .await
            .unwrap();
        assert!(matches!(refused, Renamed::Refused(_)), "{refused:?}");
        assert_eq!(console.get("a"), b"new");
    }
}

#[tokio::test]
async fn only_an_unfinished_file_of_ours_is_deleted() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put(&PART[1..], b"x");
        console.put("a", b"theirs");
        // An empty folder with such a name: ftpsrv's DELE would take it.
        std::fs::create_dir(console.folder.join(".b.abcd1234.multi-part")).unwrap();
        let mut session = console.open().await;
        console.commands();
        let theirs = session.remove(&Removable::Partial(path("/a"))).await;
        assert_eq!(final_kind(theirs), ErrorKind::InvalidRequest);
        assert!(console.commands().is_empty());
        let folder = Removable::Partial(path("/.b.abcd1234.multi-part"));
        assert_eq!(
            final_kind(session.remove(&folder).await),
            ErrorKind::RemoteNotFound
        );
        session
            .remove(&Removable::Partial(path(PART)))
            .await
            .unwrap();
        assert_eq!(console.folder.names(), [".b.abcd1234.multi-part", "a"]);
        session
            .remove(&Removable::Replaced(path("/a")))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_unknown_server_is_gone_on_with_at_the_end_alone() {
    let odd = Odd::start().await;
    odd.state().rest = Rest::Forgotten;
    let data = data(50_000);
    odd.state()
        .files
        .insert("/a".into(), data[..20_000].to_vec());
    let mut session = Rig::to(odd.port).open().await;
    assert_eq!(session.can_go_on_at(20_000, 20_000), Some(20_000));
    assert_eq!(session.can_go_on_at(10_000, 20_000), None);
    let back = write(&mut session, "/a", WriteMode::GoOn { from: 10_000 }, &data).await;
    assert_eq!(final_kind(back), ErrorKind::CannotResume);
    write(&mut session, "/a", WriteMode::GoOn { from: 20_000 }, &data)
        .await
        .unwrap();
    assert_eq!(odd.state().files["/a"], data);
    assert_eq!((odd.count("APPE"), odd.count("REST")), (1, 0));
    // It reads from the start whatever it is told.
    assert_eq!(
        read(&mut session, "/a", 40_000..50_000).await.unwrap(),
        data[40_000..]
    );
    assert_eq!(odd.count("REST"), 1);
    // After a REST, APPE goes over a connection that never saw one.
    let users = odd.count("USER");
    let longer = super::data(60_000);
    odd.state()
        .files
        .insert("/b".into(), longer[..50_000].to_vec());
    write(
        &mut session,
        "/b",
        WriteMode::GoOn { from: 50_000 },
        &longer,
    )
    .await
    .unwrap();
    assert_eq!(odd.state().files["/b"], longer);
    assert_eq!(odd.count("USER"), users + 1);
}

#[tokio::test]
async fn one_that_forbids_going_on_is_believed_when_it_says_so() {
    let odd = Odd::start().await;
    let rig = Rig::to(odd.port);
    let data = data(100);
    odd.state().files.insert("/a".into(), data[..50].to_vec());
    let on = WriteMode::GoOn { from: 50 };
    let mut session = rig.open().await;
    // It may only be busy.
    odd.state().answer("APPE", &["550 Failed to open file."]);
    let busy = write(&mut session, "/a", on, &data).await;
    assert!(matches!(busy, Err(SessionError::Busy { .. })), "{busy:?}");
    let mut session = rig.open().await;
    assert_eq!(session.can_go_on_at(50, 50), Some(50));
    odd.state()
        .answer("APPE", &["451 /a: Append/Restart not permitted, try again"]);
    let never = write(&mut session, "/a", on, &data).await;
    assert_eq!(final_kind(never), ErrorKind::CannotResume);
    assert_eq!(session.can_go_on_at(50, 50), None);
    assert_eq!(rig.open().await.can_go_on_at(50, 50), None);
    assert_eq!(odd.state().files["/a"], data[..50]);
}

#[tokio::test]
async fn a_file_that_grew_at_the_last_moment_is_not_added_to() {
    let odd = Odd::start().await;
    let data = data(100);
    odd.state().files.insert("/a".into(), data[..60].to_vec());
    let mut session = Rig::to(odd.port).open().await;
    odd.state()
        .answer("MLST", &["250-Here\r\n type=file;size=50; /a\r\n250 End"]);
    let changed = write(&mut session, "/a", WriteMode::GoOn { from: 50 }, &data).await;
    assert!(
        matches!(changed, Err(SessionError::Connection(_))),
        "{changed:?}"
    );
    assert_eq!(odd.state().files["/a"], data[..60]);
}

#[tokio::test]
async fn limits_hold_up_what_is_read() {
    let console = Console::new(Flavor::FtpSrv023);
    console.put("a", b"x");
    let mut session = console.open().await;
    console.limits.set_wait(&console.network, millis(100));
    let root = RemotePath::ROOT;
    let list = multi_streams_transfer::remote::RemoteFolder::list(&mut session, &root);
    assert!(tokio::time::timeout(millis(700), list).await.is_err());
}

/// The unfinished file of another upload.
const OTHER: &str = "/.a.efgh5678.multi-part";

#[tokio::test]
async fn of_two_that_want_one_name_the_second_finds_it_taken() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put(&PART[1..], b"one");
        console.put(&OTHER[1..], b"two!");
        let (mut one, mut two) = (console.open().await, console.open().await);
        // Both would have looked by the time that either is through.
        console.server.add_fault(Fault::always(
            Trigger::Command("RNTO".into()),
            Action::Stall(Some(millis(300))),
        ));
        let (parts, name) = ([path(PART), path(OTHER)], path("/a"));
        let both = tokio::join!(
            one.rename(&parts[0], &name, false),
            two.rename(&parts[1], &name, false),
        );
        let both = [both.0.unwrap(), both.1.unwrap()];
        let done = both.iter().position(|one| *one == Renamed::Done).unwrap();
        let last = [&b"one"[..], b"two!"][done];
        assert_eq!(console.get("a"), last);
        assert!(
            matches!(&both[1 - done], Renamed::Taken(info) if info.size == last.len() as u64),
            "{both:?}"
        );
        let left = [OTHER, PART][done];
        assert!(console.folder.join(&left[1..]).exists());
    }
}

#[tokio::test]
async fn a_name_whose_fate_is_unknown_is_left_to_the_one_who_asked() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console.put(&PART[1..], b"one");
        console.put(&OTHER[1..], b"two!");
        let (part, other, name) = (path(PART), path(OTHER), path("/a"));
        console.server.add_fault(Fault::once(
            Trigger::Command("RNTO".into()),
            Action::DropConnection,
        ));
        let mut one = console.open().await;
        let lost = one.rename(&part, &name, false).await;
        assert!(matches!(lost, Err(SessionError::Connection(_))), "{lost:?}");
        assert!(!console.folder.join("a").exists());
        // Even one who may replace what is there has to wait: the answer may come after his.
        for replace in [false, true] {
            let mut two = console.open().await;
            let busy = two.rename(&other, &name, replace).await;
            assert!(matches!(busy, Err(SessionError::Busy { .. })), "{busy:?}");
        }
        let mut one = console.open().await;
        assert_eq!(
            one.rename(&part, &name, false).await.unwrap(),
            Renamed::Done
        );
        let mut two = console.open().await;
        let taken = two.rename(&other, &name, false).await.unwrap();
        assert!(matches!(taken, Renamed::Taken(_)), "{taken:?}");
        assert_eq!(console.get("a"), b"one");
    }
}

#[tokio::test]
async fn a_file_that_comes_while_it_is_looked_for_is_found() {
    let console = Console::new(Flavor::FtpSrv023);
    console.put("a", b"new");
    let mut session = console.open().await;
    console.server.add_fault(Fault::once(
        Trigger::Command("SIZE".into()),
        Action::Reply("550 No such file or directory".into()),
    ));
    assert_eq!(size(&mut session, "/a").await, Some(3));
}
