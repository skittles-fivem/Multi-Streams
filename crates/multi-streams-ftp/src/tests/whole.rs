//! What the manager calls.

use super::odd::{Odd, Rest};
use super::*;
use crate::{Ftp, FtpEngine, FtpServices, ServerCall};
use multi_streams_net::fakes::Behaviour;
use multi_streams_net::{
    Conn, ConnectRequest, Connector, NetError, NetTimings, PinnedConnector, Via,
};
use multi_streams_testkit::ftp::{Action, Counters, Fault, Trigger, UploadEnd};
use multi_streams_transfer::remote::WriterState;
use multi_streams_types::error::Error;
use multi_streams_types::future::BoxFuture;
use multi_streams_types::remote::{RemoteName, ResumeSupport};
use multi_streams_types::upload::{FileUpload, IfExists};

fn engine(rig: &Rig) -> FtpEngine {
    FtpEngine::new(FtpServices {
        connector: rig.connector.clone(),
        limits: rig.limits.clone(),
        workers: tokio::runtime::Handle::current(),
        timings: timings(),
    })
}

fn call(rig: &Rig) -> ServerCall {
    ServerCall {
        login: rig.login("", None),
        networks: vec!["LAN".into(), "Wi-Fi".into()],
    }
}

#[tokio::test]
async fn a_server_is_reached_over_the_first_network_that_leads_there() {
    let console = Console::new(Flavor::FtpSrv023);
    let engine = engine(&console);
    let no_route = Behaviour::Silent;
    console.connector.behave(&"LAN".into(), no_route);
    let reached = engine.reach(call(&console)).await.unwrap();
    assert_eq!(reached.network, "Wi-Fi".into());
    assert_eq!(
        engine
            .list(call(&console), RemotePath::ROOT)
            .await
            .unwrap()
            .entries
            .len(),
        0
    );
    engine
        .make_folder(call(&console), path("/new"))
        .await
        .unwrap();
    assert!(console.folder.join("new").is_dir());
    let nobody = ServerCall {
        networks: Vec::new(),
        ..call(&console)
    };
    assert_eq!(
        engine.reach(nobody).await.unwrap_err().kind(),
        ErrorKind::NoRoute
    );
    assert!(console.server.wait_idle(LONG));
}

#[tokio::test]
async fn a_wrong_password_is_not_tried_over_the_next_network() {
    let odd = Odd::start().await;
    odd.state().password = Some("right".into());
    let rig = Rig::to(odd.port);
    let call = ServerCall {
        login: rig.login("me", Some("wrong")),
        ..call(&rig)
    };
    let error = engine(&rig).reach(call).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::LoginRefused);
    assert_eq!(odd.count("PASS"), 1);
}

#[tokio::test]
async fn a_call_that_is_dropped_ends() {
    let console = Console::new(Flavor::FtpSrv023);
    console.server.add_fault(Fault::once(
        Trigger::Command("CWD".into()),
        Action::Stall(None),
    ));
    let engine = engine(&console);
    let list = engine.list(call(&console), RemotePath::ROOT);
    assert!(tokio::time::timeout(millis(300), list).await.is_err());
    let begun = Instant::now();
    while console.connector.open(Some(&"LAN".into())) > 0 {
        assert!(begun.elapsed() < millis(1000));
        tokio::time::sleep(millis(5)).await;
    }
    console.server.release_stalls();
}

#[tokio::test]
async fn a_test_leaves_nothing_behind() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let engine = engine(&console);
        let test = engine.test(call(&console), None).await.unwrap();
        assert!(test.is_open && !test.is_encrypted);
        assert_eq!(test.resume, ResumeSupport::Unknown);
        assert_eq!(console.server.counters().count("STOR"), 0);
        let test = engine
            .test(call(&console), Some(RemotePath::ROOT))
            .await
            .unwrap();
        assert_eq!(test.resume, ResumeSupport::Proven);
        assert!(console.folder.names().is_empty());
    }
}

#[tokio::test]
async fn a_test_finds_out_how_an_unknown_server_goes_on() {
    let odd = Odd::start().await;
    let rig = Rig::to(odd.port);
    let engine = engine(&rig);
    let resume = async |engine: &FtpEngine| {
        let test = engine.test(call(&rig), Some(path("/data"))).await;
        test.map(|test| test.resume)
    };
    // It steps back, and that is remembered.
    assert_eq!(resume(&engine).await.unwrap(), ResumeSupport::Proven);
    assert_eq!(odd.count("APPE"), 0);
    let remotes = engine.remotes(rig.login("", None));
    let session = remotes
        .session(&rig.network, Instant::now() + LONG)
        .await
        .unwrap();
    assert_eq!(session.can_go_on_at(5, 10), Some(5));
    // One that forgets the offset is only added to.
    odd.state().greeting = "220 Forgetful".into();
    odd.state().rest = Rest::Forgotten;
    assert_eq!(resume(&engine).await.unwrap(), ResumeSupport::Proven);
    assert_eq!(odd.count("APPE"), 1);
    let session = remotes
        .session(&rig.network, Instant::now() + LONG)
        .await
        .unwrap();
    assert_eq!(session.can_go_on_at(5, 10), None);
    assert_eq!(session.can_go_on_at(10, 10), Some(10));
    // And one that does neither.
    odd.state().answer("APPE", &["502 No"]);
    assert_eq!(resume(&engine).await.unwrap(), ResumeSupport::Refused);
    let session = remotes
        .session(&rig.network, Instant::now() + LONG)
        .await
        .unwrap();
    assert_eq!(session.can_go_on_at(10, 10), None);
    assert!(odd.state().files.is_empty());
    // What can't be deleted is owned up to.
    odd.state().answer("DELE", &["550 No"]);
    let error = resume(&engine).await.unwrap_err();
    assert!(
        error.user_text().contains("couldn’t be deleted"),
        "{}",
        error.user_text()
    );
}

/// An upload of `data`, which is on this PC as `name`, of which `sent` bytes may be on the server.
fn upload(folder: &TestFolder, data: &[u8], sent: u64) -> FileUpload {
    let on_disk = folder.join("mine");
    std::fs::write(&on_disk, data).unwrap();
    let source = multi_streams_fsio::source::look(&on_disk).unwrap();
    let name = RemoteName::new("a").unwrap();
    let mut file = FileUpload::new(0, source, RemotePath::ROOT, name.clone(), IfExists::Ask);
    file.partial_name = name.partial("abcd1234");
    file.sent_mark = sent;
    file
}

#[tokio::test]
async fn an_unfinished_file_is_deleted_only_if_it_is_surely_ours() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let engine = engine(&console);
        let (mine, content) = (TestFolder::new(), data(5_000_000));
        let file = upload(&mine, &content, 5_000_000);
        let remove = async |file: &FileUpload| {
            let removed: Result<bool, Error> =
                engine.remove_partial(call(&console), file.clone()).await;
            removed.unwrap()
        };
        let part = &PART[1..];
        // Someone else's bytes, one more than was sent, and one that got its name at once.
        let mut other = content[..4_500_000].to_vec();
        other[4_499_999] ^= 1;
        console.put(part, &other);
        assert!(!remove(&file).await);
        console.put(part, &content[..4_500_000]);
        let less = FileUpload {
            sent_mark: 4_499_999,
            ..file.clone()
        };
        assert!(!remove(&less).await);
        let in_place = FileUpload {
            in_place: true,
            ..file.clone()
        };
        assert!(!remove(&in_place).await);
        assert_eq!(console.folder.names(), [part]);
        // The file on this PC is another now.
        std::fs::write(mine.join("mine"), b"changed").unwrap();
        assert!(!remove(&file).await);
        let file = upload(&mine, &content, 5_000_000);
        assert!(remove(&file).await);
        assert!(console.folder.names().is_empty());
        // Gone is gone.
        assert!(remove(&file).await);
        // And the owner's file is as it was.
        assert_eq!(std::fs::read(mine.join("mine")).unwrap(), content);
    }
}

/// The app's connector. It can't tie anything to the network a server on this PC is on, so the
/// system picks the way.
struct Real(PinnedConnector);

impl Connector for Real {
    fn connect<'a>(
        &'a self,
        mut request: ConnectRequest<'a>,
    ) -> BoxFuture<'a, Result<Conn, NetError>> {
        request.via = Via::System;
        request.host = "127.0.0.1";
        self.0.connect(request)
    }

    fn compatible<'a>(
        &'a self,
        _: &'a str,
        networks: &'a [NetworkId],
        _: Instant,
    ) -> BoxFuture<'a, Result<Vec<NetworkId>, NetError>> {
        Box::pin(std::future::ready(Ok(networks.to_vec())))
    }
}

#[tokio::test]
async fn an_upload_over_the_apps_own_connector_breaks_and_goes_on() {
    let connector = PinnedConnector::new(Arc::default(), NetTimings::default()).unwrap();
    let connector = Arc::new(Real(connector));
    for flavor in BOTH {
        let console = Console::new(flavor);
        let login = console.login("", None);
        let remotes = FtpRemotes::new(connector.clone(), console.limits.clone(), timings(), login);
        let open = async || {
            let deadline = Instant::now() + LONG;
            remotes.session(&console.network, deadline).await.unwrap()
        };
        let data = data(20_000_000);
        let cut = Fault::once(Trigger::UploadBytes(7_000_000), Action::DropData);
        console.server.add_fault(cut);
        let mut session = open().await;
        let failed = write(&mut session, PART, WriteMode::Create, &data).await;
        assert!(
            matches!(failed, Err(SessionError::Connection(_))),
            "{failed:?}"
        );
        assert_eq!(
            session.settle(Instant::now() + LONG).await,
            WriterState::Gone
        );
        let mut session = open().await;
        let from = size(&mut session, PART).await.unwrap();
        assert!(from > 0 && from <= 7_000_000);
        write(&mut session, PART, WriteMode::GoOn { from }, &data)
            .await
            .unwrap();
        assert!(read(&mut session, PART, 0..20_000_000).await.unwrap() == data);

        // Dropped in the middle, it must not look like the end of the file.
        console
            .server
            .configure(|config| config.throttle = Some(1_000_000));
        let mut source = FakeSource::new(data, 0);
        let other = path("/b");
        let write = session.write(&other, WriteMode::Create, &mut source);
        assert!(tokio::time::timeout(millis(300), write).await.is_err());
        drop(session);
        let is_broken = |c: &Counters| c.uploads[2].end == UploadEnd::Broken;
        assert!(console.server.wait_for(LONG, is_broken));
    }
}

#[tokio::test]
async fn a_folder_is_made_with_those_above_it() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        std::fs::create_dir(console.folder.join("data")).unwrap();
        console.put("data/file", b"mine");
        let engine = engine(&console);
        let make = |folder| engine.make_folder(call(&console), path(folder));
        make("/data/games/ps5/new").await.unwrap();
        assert!(console.folder.join("data/games/ps5/new").is_dir());
        // They may be there, one or all.
        make("/data/games/ps4").await.unwrap();
        make("/data/games/ps4").await.unwrap();
        assert!(console.folder.join("data/games/ps4").is_dir());
        assert!(make("/data/file/a/b").await.is_err());
        assert_eq!(console.get("data/file"), b"mine");
        // Without the right to, the user hears that, and not that something isn't there.
        console
            .server
            .configure(|config| config.denied = vec!["/data/games".into()]);
        let refused = make("/data/games/x/y").await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::RemoteDenied, "{refused:?}");
    }
}
