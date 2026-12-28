use super::odd::{Extended, Odd};
use super::*;
use multi_streams_net::NetError;
use multi_streams_net::fakes::Behaviour;
use multi_streams_testkit::ftp::{Action, Fault, Login, OverLimit, Trigger};
use multi_streams_transfer::remote::{RemoteFolder, RemoteSession};
use multi_streams_types::remote::{Protection, ServerSoftware};

fn is_login<T>(result: &Result<T, SessionError>) -> bool {
    matches!(result, Err(SessionError::Login(_)))
}

#[tokio::test]
async fn both_servers_of_a_ps5_let_everyone_in() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        let session = console.open().await;
        assert!(session.is_open_to_all() && session.traits().is_plain);
        let greeting = session.greeting().clone();
        let commands = console.commands();
        match flavor {
            Flavor::FtpSrv023 => {
                assert_eq!(greeting.software, ServerSoftware::Ftpsrv);
                assert!(greeting.pid.is_some());
                // Twice: first it was switched off already, and that switched it on.
                assert_eq!(commands[0..2], ["USER anonymous", "FEAT"]);
                assert_eq!(commands.last().unwrap(), "TYPE I");
            }
            Flavor::EtaHen25b => {
                assert_eq!(greeting.software, ServerSoftware::EtaHen);
                assert!(!commands.contains(&"SELF".into()));
            }
        }
        Box::new(session).close().await;
        assert_eq!(console.commands(), ["QUIT"]);
    }
}

#[tokio::test]
async fn unpacking_is_switched_off_whichever_way_it_was() {
    for already in [false, true] {
        let console = Console::new(Flavor::FtpSrv023);
        if already {
            // What another session left, on a version that remembers it for all.
            let on = Action::Reply("226 SELF transfer mode enabled".into());
            console
                .server
                .add_fault(Fault::once(Trigger::Command("SELF".into()), on));
        }
        let session = console.open().await;
        assert!(session.traits().is_plain);
        let count = console.server.counters().count("SELF");
        assert_eq!(count, 1 + usize::from(already));
    }
    // It can't be made sure of: then nothing is said of a file, and none is gone on with.
    let console = Console::new(Flavor::FtpSrv023);
    let no = Action::Reply("500 no".into());
    console
        .server
        .add_fault(Fault::always(Trigger::Command("SELF".into()), no));
    let mut session = console.open().await;
    assert_eq!(session.can_go_on_at(5, 10), None);
    console.put("a", b"0123456789");
    assert_eq!(
        final_kind(read(&mut session, "/a", 0..5).await),
        ErrorKind::RemoteDenied
    );
    let gone_on = write(&mut session, "/a", WriteMode::GoOn { from: 10 }, &data(20)).await;
    assert_eq!(final_kind(gone_on), ErrorKind::CannotResume);
    assert_eq!(console.get("a"), b"0123456789");
}

#[tokio::test]
async fn a_password_is_sent_when_it_is_asked_for_and_never_shown() {
    let console = Console::new(Flavor::FtpSrv023);
    console.server.configure(|config| {
        config.login = Login::Password {
            user: "me".into(),
            pass: "hunter2".into(),
        };
    });
    let session = console.open_as("me", Some("hunter2")).await.unwrap();
    assert!(!session.is_open_to_all());

    let missing = console.open_as("me", None).await;
    match missing {
        Err(SessionError::Login(error)) => assert_eq!(error.kind(), ErrorKind::LoginNeeded),
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(
        console
            .commands()
            .iter()
            .filter(|line| line.starts_with("PASS"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_server_that_repeats_the_password_gives_nothing_away() {
    let odd = Odd::start().await;
    odd.state().password = Some("right".into());
    let rig = Rig::to(odd.port);
    let error = rig.open_as("me", Some("secret-9")).await.err().unwrap();
    assert!(matches!(&error, SessionError::Login(_)));
    let shown = format!("{error:?} {}", error.clone().into_error().user_text());
    assert!(
        !shown.contains("secret-9") && !shown.contains("is wrong"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_wrong_password_is_sent_once_however_many_ask_and_twice_at_the_most() {
    let odd = Odd::start().await;
    odd.state().password = Some("right".into());
    let rig = Rig::to(odd.port);
    let all = tokio::join!(
        rig.open_as("me", Some("wrong")),
        rig.open_as("me", Some("wrong")),
        rig.open_as("me", Some("wrong")),
        rig.open_as("me", Some("wrong")),
    );
    assert!(is_login(&all.0) && is_login(&all.1) && is_login(&all.2) && is_login(&all.3));
    assert_eq!(odd.count("PASS"), 1);
    for _ in 0..3 {
        assert!(is_login(&rig.open_as("me", Some("wrong")).await));
    }
    assert_eq!(odd.count("PASS"), 2);
    // The user typed another one.
    assert!(rig.open_as("me", Some("right")).await.is_ok());
}

#[tokio::test]
async fn refused_while_another_is_in_means_full() {
    let odd = Odd::start().await;
    odd.state().password = Some("right".into());
    let rig = Rig::to(odd.port);
    let _inside = rig.open_as("me", Some("right")).await.unwrap();
    odd.state()
        .answer("PASS", &["530 Sorry, the maximum number is reached"]);
    match rig.open_as("me", Some("right")).await {
        Err(SessionError::Refused { error, retry_after }) => {
            assert_eq!(error.kind(), ErrorKind::TooManyConnections);
            assert!(retry_after.is_some());
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn nothing_that_would_be_two_commands_is_sent() {
    let console = Console::new(Flavor::FtpSrv023);
    for (user, password) in [("me\r\nDELE /a", None), ("me", Some("x\nDELE /a"))] {
        let refused = console.open_as(user, password).await.map(drop);
        assert_eq!(final_kind(refused), ErrorKind::InvalidRequest);
    }
    assert_eq!(console.server.counters().connections, 0);
}

#[tokio::test]
async fn what_has_to_be_encrypted_is_never_sent_plain() {
    let console = Console::new(Flavor::FtpSrv023);
    let mut login = console.login("me", Some("hunter2"));
    login.address.protection = Protection::Tls;
    let remotes = FtpRemotes::with(console.shared.clone(), login);
    let refused = remotes
        .session(&console.network, Instant::now() + LONG)
        .await;
    assert_eq!(final_kind(refused.map(drop)), ErrorKind::EncryptionRefused);
    assert_eq!(console.server.counters().connections, 0);
}

#[tokio::test]
async fn too_many_connections_are_no_wrong_password() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console
            .server
            .configure(|config| config.max_connections = Some(1));
        let _first = console.open().await;
        let second = console.open_as("", None).await;
        assert!(
            matches!(second, Err(SessionError::Refused { .. })),
            "{:?}",
            second.err()
        );
        console
            .server
            .configure(|config| config.over_limit = OverLimit::Close);
        let third = console.open_as("", None).await;
        assert!(matches!(third, Err(SessionError::Connection(_))));
    }
}

#[tokio::test]
async fn a_server_that_says_nothing_or_nonsense() {
    let console = Console::new(Flavor::EtaHen25b);
    console.server.configure(|config| {
        config.max_connections = Some(0);
        config.over_limit = OverLimit::NoGreeting;
    });
    let begun = Instant::now();
    let remotes = FtpRemotes::with(console.shared.clone(), console.login("", None));
    let silent = remotes.session(&console.network, begun + millis(300)).await;
    assert!(matches!(silent, Err(SessionError::Connection(_))));
    assert!(begun.elapsed() < millis(2000));

    let odd = Odd::start().await;
    let rig = Rig::to(odd.port);
    for (greeting, is_wrong) in [
        ("HTTP/1.1 400 Bad Request", true),
        ("331 already?", true),
        ("530 Too many users", false),
        ("421 Too many users", false),
    ] {
        odd.state().greeting = greeting.into();
        let error = rig.open_as("", None).await.err().unwrap();
        let expected = match is_wrong {
            true => matches!(error, SessionError::WrongAnswer(_)),
            false => matches!(error, SessionError::Refused { .. }),
        };
        assert!(expected, "{greeting}: {error:?}");
    }
    // Nobody was asked for a password, so none was refused.
    odd.state().greeting = "120 Wait\r\n220 Now".into();
    assert!(rig.open_as("", None).await.is_ok());
    odd.state().answer("USER", &["332 And the account?"]);
    assert_eq!(
        final_kind(rig.open_as("", None).await.map(drop)),
        ErrorKind::Other
    );
    // Without this, files could be changed on the way.
    odd.state().answer("TYPE", &["504 No"]);
    let refused = rig.open_as("", None).await.map(drop);
    assert_eq!(final_kind(refused), ErrorKind::UnexpectedReply);
}

#[tokio::test]
async fn data_goes_to_the_same_machine_whatever_address_the_server_names() {
    for flavor in BOTH {
        let console = Console::new(flavor);
        console
            .server
            .configure(|config| config.pasv_address = Some([192, 0, 2, 1]));
        console.put("a", b"x");
        let mut session = console.open().await;
        session.list(&path("/")).await.unwrap();
        let asked = console.connector.take_asked();
        assert_eq!(
            (asked.len(), &*asked[0].host, &*asked[1].host),
            (2, "console", "127.0.0.1")
        );
        assert!(
            asked
                .iter()
                .all(|asked| asked.network.as_ref() == Some(&console.network))
        );
        assert!(
            console
                .server
                .counters()
                .commands
                .iter()
                .all(|line| line != "EPSV")
        );
    }
}

#[tokio::test]
async fn the_way_to_open_data_connections_is_found_once() {
    let odd = Odd::start().await;
    odd.state().extended = Extended::LeadsNowhere;
    odd.state().odd_passive = true;
    let rig = Rig::to(odd.port);
    let mut session = rig.open().await;
    session.list(&path("/")).await.unwrap();
    session.list(&path("/")).await.unwrap();
    let mut other = rig.open().await;
    other.list(&path("/")).await.unwrap();
    assert_eq!((odd.count("EPSV"), odd.count("PASV")), (1, 3));
    // Another program answers now.
    odd.state().greeting = "220 Even odder".into();
    odd.state().extended = Extended::Works;
    rig.open().await.list(&path("/")).await.unwrap();
    assert_eq!((odd.count("EPSV"), odd.count("PASV")), (2, 3));
}

#[tokio::test]
async fn what_was_said_without_being_asked_is_no_answer() {
    let odd = Odd::start().await;
    odd.state().files.insert("/a".into(), data(9));
    odd.state().answer("TYPE", &["200 OK\r\n213 99999"]);
    let mut session = Rig::to(odd.port).open().await;
    let wrong = session.stat(&path("/a")).await;
    assert!(
        matches!(wrong, Err(SessionError::WrongAnswer(_))),
        "{wrong:?}"
    );
    // And it is over.
    let over = session.stat(&path("/a")).await;
    assert!(matches!(over, Err(SessionError::Connection(_))));
}

#[tokio::test]
async fn a_proxy_that_lets_no_data_connection_through_is_named_as_the_reason() {
    let console = Console::new(Flavor::FtpSrv023);
    let mut session = console.open().await;
    let refuses = Behaviour::Fails(NetError::ProxyRejected("403".into()));
    console.connector.behave(&console.network, refuses);
    match session.list(&path("/")).await {
        Err(SessionError::NoRoute(error)) => assert_eq!(error.kind(), ErrorKind::ProxyPortBlocked),
        other => panic!("{other:?}"),
    }
}
