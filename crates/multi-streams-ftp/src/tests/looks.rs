//! How often a folder is listed to see whether a name in it is free.

use multi_streams_transfer::remote::Renamed;

use super::odd::Odd;
use super::*;

/// What an upload asks for each new file.
async fn send_new(session: &mut FtpSession, name: &str) -> Result<Renamed, SessionError> {
    let to = path(&format!("/data/{name}"));
    let partial = format!("/data/.{name}.abcd1234.multi-part");
    assert!(session.is_free(&to).await?);
    assert!(session.is_free(&path(&partial)).await?);
    write(session, &partial, WriteMode::Create, name.as_bytes()).await?;
    session.rename(&path(&partial), &to, false).await
}

async fn with_files(count: usize, has_mlst: bool) -> Odd {
    let odd = Odd::start().await;
    let mut state = odd.state();
    if !has_mlst {
        state.features = vec!["UTF8", "REST STREAM"];
    }
    for number in 0..count {
        state.files.insert(format!("/data/old-{number}"), vec![1]);
    }
    drop(state);
    odd
}

fn listings(odd: &Odd) -> usize {
    odd.count("MLSD") + odd.count("LIST")
}

#[tokio::test]
async fn a_folder_is_listed_once_for_each_new_file_and_not_four_times() {
    for has_mlst in [true, false] {
        let odd = with_files(100, has_mlst).await;
        let mut session = Rig::to(odd.port).open().await;
        for number in 0..10 {
            let done = send_new(&mut session, &format!("new-{number}")).await;
            assert_eq!(done, Ok(Renamed::Done));
        }
        let state = odd.state();
        for number in 0..10 {
            let name = format!("new-{number}");
            assert_eq!(state.files[&format!("/data/{name}")], name.as_bytes());
        }
        drop(state);
        // The first file has nothing to go by yet.
        assert!(listings(&odd) <= 11, "{}", listings(&odd));
    }
}

#[tokio::test]
async fn a_name_taken_by_another_meanwhile_is_not_overwritten() {
    for has_mlst in [true, false] {
        let odd = with_files(3, has_mlst).await;
        let mut session = Rig::to(odd.port).open().await;
        assert_eq!(send_new(&mut session, "first").await, Ok(Renamed::Done));
        let theirs = |name: &str| {
            let path = format!("/data/{name}");
            odd.state().files.insert(path, b"theirs".to_vec());
        };
        // The server says itself that these are there.
        theirs("a");
        assert!(!session.is_free(&path("/data/a")).await.unwrap());
        let created = write(&mut session, "/data/a", WriteMode::Create, b"ours").await;
        assert_eq!(final_kind(created), ErrorKind::RemoteExists);
        // And before a file gets its name the folder is always looked at anew, whatever else the
        // server says.
        assert!(session.is_free(&path("/data/b")).await.unwrap());
        write(&mut session, PART, WriteMode::Create, b"ours")
            .await
            .unwrap();
        theirs("b");
        for verb in ["MLST", "SIZE"] {
            odd.state().answer(verb, &["550 No"]);
        }
        let renamed = session.rename(&path(PART), &path("/data/b"), false).await;
        assert!(matches!(renamed, Ok(Renamed::Taken(_))), "{renamed:?}");
        assert_eq!(odd.state().files["/data/b"], b"theirs");
    }
}

#[tokio::test]
async fn what_this_session_made_is_not_called_free() {
    let odd = with_files(3, true).await;
    let mut session = Rig::to(odd.port).open().await;
    assert!(session.is_free(&path("/data/new")).await.unwrap());
    write(&mut session, "/data/new", WriteMode::Create, b"1")
        .await
        .unwrap();
    // Not even by a server that hides it.
    for verb in ["MLST", "SIZE"] {
        odd.state().answer(verb, &["550 No"]);
    }
    assert!(!session.is_free(&path("/data/new")).await.unwrap());
}
