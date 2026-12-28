use super::*;
use multi_streams_testkit::ftp::{Action, Fault, RestMode, Trigger};
use multi_streams_transfer::remote::WriterState;

const GIB: u64 = 1 << 30;

/// Gives `data` as what follows at `from`, however far that is.
struct Tail(Option<Vec<u8>>);

impl multi_streams_transfer::remote::Source for Tail {
    fn next(
        &mut self,
    ) -> multi_streams_types::future::BoxFuture<'_, Result<Option<bytes::Bytes>, SessionError>>
    {
        Box::pin(std::future::ready(Ok(self
            .0
            .take()
            .map(bytes::Bytes::from))))
    }

    fn sent(&mut self, _: u64) {}
}

async fn go_on(session: &mut FtpSession, from: u64, data: &[u8]) -> Result<Written, SessionError> {
    let mut source = Tail(Some(data.to_vec()));
    session
        .write(&path("/a"), WriteMode::GoOn { from }, &mut source)
        .await
}

#[tokio::test]
async fn etahen_goes_on_at_the_end_between_2_and_4_gib() {
    for flavor in BOTH {
        for at in [
            2 * GIB,
            3 * GIB + 5,
            4 * GIB - 1,
            4 * GIB,
            5 * GIB,
            6 * GIB + 7,
        ] {
            let console = Console::new(flavor);
            console.put_large("a", at);
            let mut session = console.open().await;
            assert_eq!(session.can_go_on_at(at, at), Some(at));
            console.commands();
            let written = go_on(&mut session, at, b"tail").await.unwrap();
            assert_eq!((written.up_to, written.confirmed), (at + 4, true));
            assert_eq!(size(&mut session, "/a").await, Some(at + 4));
            let appended = console
                .commands()
                .iter()
                .any(|line| line.starts_with("APPE"));
            let is_broken = flavor == Flavor::EtaHen25b && at & (2 * GIB) != 0;
            assert_eq!(appended, is_broken, "{flavor:?} {at}");
            let upload = &console.server.counters();
            assert_eq!(upload.count("KILL"), 0);
        }
    }
}

#[tokio::test]
async fn etahen_steps_back_to_a_place_it_understands() {
    let console = Console::new(Flavor::EtaHen25b);
    let size_now = 3 * GIB;
    console.put_large("a", size_now);
    let mut session = console.open().await;
    let from = session.can_go_on_at(size_now - 100, size_now);
    assert_eq!(from, Some(2 * GIB - 1));
    // The place asked for would only cut the file, and then fail.
    let bad = go_on(&mut session, size_now - 100, b"x").await;
    assert_eq!(final_kind(bad), ErrorKind::CannotResume);
    assert_eq!(size(&mut session, "/a").await, Some(size_now));
    let written = go_on(&mut session, 2 * GIB - 1, b"abc").await.unwrap();
    assert_eq!(written.up_to, 2 * GIB + 2);

    let console = Console::new(Flavor::FtpSrv023);
    console.put_large("a", size_now);
    let session = console.open().await;
    assert_eq!(
        session.can_go_on_at(size_now - 100, size_now),
        Some(size_now - 100)
    );
}

#[tokio::test]
async fn far_into_a_file_the_right_bytes_are_read_back() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        // Just past 2 GiB, so that etaHEN's detour is a short one.
        let at = 2 * GIB + 1000;
        console.put_large("a", at);
        let mut session = console.open().await;
        go_on(&mut session, at, b"0123456789").await.unwrap();
        assert_eq!(
            read(&mut session, "/a", at + 2..at + 6).await.unwrap(),
            b"2345"
        );
        assert_eq!(
            read(&mut session, "/a", at..at + 10).await.unwrap(),
            b"0123456789"
        );
        let sent = console.server.counters().bytes_sent;
        assert!(sent < 5_000_000, "{sent}");
    }
}

#[tokio::test]
async fn a_server_without_rest_is_gone_on_with_at_the_end() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console
            .server
            .configure(|config| config.rest = RestMode::Refused);
        console.put("a", &[1; 1000]);
        let mut session = console.open().await;
        go_on(&mut session, 1000, &[2; 1000]).await.unwrap();
        assert_eq!(console.get("a"), [[1; 1000], [2; 1000]].concat());
        // Not from anywhere else, and the file stays as it is.
        assert!(go_on(&mut session, 500, &[3; 10]).await.is_err());
        assert_eq!(console.get("a").len(), 2000);
    }
}

/// A program of the console: 32 bytes, one entry, and an ELF inside.
fn program() -> Vec<u8> {
    let mut data = vec![9; 1000];
    data[..4].copy_from_slice(&0xEEF5_1454_u32.to_le_bytes());
    data[24..26].copy_from_slice(&1_u16.to_le_bytes());
    let elf = &mut data[64..];
    elf[..64].fill(0);
    elf[..4].copy_from_slice(b"\x7fELF");
    elf[32] = 64;
    elf[56] = 1;
    elf[64..120].fill(0);
    elf[64 + 8..64 + 16].copy_from_slice(&600_u64.to_le_bytes());
    elf[64 + 32..64 + 40].copy_from_slice(&177_u64.to_le_bytes());
    data
}

#[tokio::test]
async fn a_program_of_the_console_is_told_as_it_is_stored() {
    let program = program();
    // ftpsrv, once its unpacking is off.
    let console = Console::new(Flavor::FtpSrv023);
    console.put("a", &program);
    let mut session = console.open().await;
    assert_eq!(size(&mut session, "/a").await, Some(1000));
    assert_eq!(read(&mut session, "/a", 0..1000).await.unwrap(), program);
    go_on(&mut session, 1000, b"more").await.unwrap();
    assert_eq!(console.get("a").len(), 1004);

    // etaHEN tells its size, and unpacks it whenever it is read.
    let console = Console::new(Flavor::EtaHen25b);
    console
        .server
        .configure(|config| config.etahen_old_firmware = true);
    console.put("a", &program);
    console.put("b", &data(1000));
    let mut session = console.open().await;
    assert_eq!(size(&mut session, "/a").await, Some(1000));
    for range in [0..1000, 500..1000, 0..2, 999..1000] {
        let unreadable = read(&mut session, "/a", range.clone()).await;
        assert_eq!(final_kind(unreadable), ErrorKind::RemoteDenied, "{range:?}");
    }
    assert_eq!(
        read(&mut session, "/b", 500..900).await.unwrap(),
        data(1000)[500..900]
    );
}

#[tokio::test]
async fn etahens_misleading_codes() {
    let console = Console::new(Flavor::EtaHen25b);
    let mut session = console.open().await;
    let store =
        |code: &str| Fault::once(Trigger::Command("STOR".into()), Action::Reply(code.into()));
    // Its receiving failed; the disk is fine.
    console
        .server
        .add_fault(store("452 Insufficient storage space in system."));
    let failed = write(&mut session, "/a", WriteMode::Create, b"x").await;
    assert!(
        matches!(failed, Err(SessionError::Connection(_))),
        "{failed:?}"
    );
    // Refused before anything was written, so nothing is open.
    assert_eq!(
        session.settle(Instant::now() + LONG).await,
        WriterState::Gone
    );
}

#[tokio::test]
async fn an_old_appender_of_etahen_is_waited_for() {
    // It adds to the end, wherever that is by then.
    let console = Console::new(Flavor::EtaHen25b);
    let at = 2 * GIB;
    console.put_large("a", at);
    console
        .server
        .add_fault(Fault::once(Trigger::UploadBytes(1000), Action::Stall(None)));
    let mut session = console.open().await;
    let written = go_on(&mut session, at, &data(20_000_000)).await;
    assert!(!written.is_ok_and(|written| written.confirmed));
    let state = session.settle(Instant::now() + millis(500)).await;
    assert!(matches!(state, WriterState::MayBeOpen(_)), "{state:?}");
    console.server.release_stalls();
    assert_eq!(
        session.settle(Instant::now() + LONG).await,
        WriterState::Gone
    );
}
