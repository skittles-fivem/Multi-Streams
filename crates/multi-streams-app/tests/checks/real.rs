//! The window over the real engine, and an imitated PS5 on 127.0.0.1.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use gpui_kit::AsyncApp;
use multi_streams_engine::{Engine, EngineParts};
use multi_streams_testkit::folder::TestFolder;
use multi_streams_testkit::ftp::{Config, Flavor, start};
use multi_streams_types::fakes::FakeShell;
use multi_streams_types::remote::RemotePath;
use multi_streams_windows::LocalZone;

use super::check;
use super::uploads::drop_files;
use crate::support::rig::{Outcome, Rig};

/// Waits until some part's name has these words in it.
async fn until_says(rig: &mut Rig, words: &str) -> Outcome {
    for _ in 0..300 {
        if rig.says(words)? {
            return Ok(());
        }
        rig.wait(50).await;
    }
    Err(format!("never {words:?}: {}", rig.told()).into())
}

fn content(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_default()
}

pub async fn a_folder_goes_up_from_the_window_to_a_server(cx: &mut AsyncApp) -> Outcome {
    for flavor in [Flavor::FtpSrv023, Flavor::EtaHen25b] {
        let folder = TestFolder::new();
        let (own, console) = (folder.join("own").join("pack"), folder.join("console"));
        fs::create_dir_all(own.join("sub"))?;
        fs::create_dir_all(&console)?;
        fs::create_dir_all(folder.join("out"))?;
        fs::write(own.join("one.bin"), vec![1; 700_000])?;
        fs::write(own.join("sub").join("two.bin"), "two")?;
        let server = start(Config::new(flavor, console.clone()))?;

        let parts = EngineParts::system(
            folder.join("data"),
            folder.join("out"),
            Arc::new(FakeShell::default()),
            Arc::new(LocalZone),
        )?;
        let engine = Engine::start(parts)?;
        let mut rig = Rig::open_over(engine.clone(), cx).await?;
        for _ in 0..200 {
            if rig.desk(|desk| desk.state().networks.found.is_some()) {
                break;
            }
            rig.wait(50).await;
        }
        // The welcome.
        until_says(&mut rig, "Start downloading").await?;
        rig.wait(300).await;
        rig.key("enter").await?;
        rig.wait(400).await;
        drop_files(&mut rig, &[&own.to_string_lossy()]).await?;
        rig.tab_to("Server address").await?;
        // With the port, as it can be read off the PS5.
        let address = format!("127.0.0.1:{}", server.port());
        rig.type_text(&address).await?;
        rig.click("connect").await?;
        until_says(&mut rig, "Connected to").await?;

        // A folder that isn't there is made, with the one above it, but only when told to.
        rig.tab_to("Folder on the server").await?;
        rig.key("ctrl-a").await?;
        rig.type_text("/games/ps5").await?;
        rig.click("upload").await?;
        until_says(&mut rig, "isn’t on the server").await?;
        check!(!console.join("games").exists(), "it was made unasked");
        rig.click("make-folder").await?;
        for _ in 0..300 {
            if rig.desk(|desk| !desk.state().history.is_empty()) {
                break;
            }
            rig.wait(50).await;
        }
        until_says(&mut rig, "Uploaded").await?;

        let there = console.join("games").join("ps5").join("pack");
        for name in ["one.bin", "sub/two.bin"] {
            check!(
                there.join(name).exists() && content(&there.join(name)) == content(&own.join(name)),
                "{flavor:?}: {name} is not the same there"
            );
        }
        // The next one starts out where this one went.
        let starts_in = rig.desk(|desk| desk.state().servers[0].start_folder.clone());
        check!(
            starts_in == RemotePath::parse("/games/ps5")?,
            "in {starts_in}"
        );
        rig.close()?;
        engine.shutdown().await;
    }
    Ok(())
}

/// The likeliest first mistake: etaHEN is on another port than the one filled in.
pub async fn a_wrong_port_is_told_of_and_not_kept(cx: &mut AsyncApp) -> Outcome {
    let folder = TestFolder::new();
    for one in ["out", "own", "console"] {
        fs::create_dir_all(folder.join(one))?;
    }
    let own = folder.join("own").join("game.pkg");
    fs::write(&own, vec![7; 9_000])?;
    let server = start(Config::new(Flavor::EtaHen25b, folder.join("console")))?;
    let closed = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = closed.local_addr()?.port();
    drop(closed);
    let parts = EngineParts::system(
        folder.join("data"),
        folder.join("out"),
        Arc::new(FakeShell::default()),
        Arc::new(LocalZone),
    )?;
    let engine = Engine::start(parts)?;
    let mut rig = Rig::open_over(engine.clone(), cx).await?;
    until_says(&mut rig, "Start downloading").await?;
    rig.wait(300).await;
    rig.key("enter").await?;
    rig.wait(400).await;
    drop_files(&mut rig, &[&own.to_string_lossy()]).await?;
    rig.tab_to("Server address").await?;
    rig.type_text(&format!("127.0.0.1:{port}")).await?;
    rig.click("connect").await?;
    until_says(&mut rig, &format!("Nothing answers on port {port}")).await?;
    let servers = |rig: &Rig| rig.desk(|desk| desk.state().servers.len());
    check!(servers(&rig) == 0, "a server that isn’t there was kept");
    // The port is corrected in place, and now it is kept, once.
    rig.tab_to("Server port").await?;
    rig.key("ctrl-a").await?;
    rig.type_text(&server.port().to_string()).await?;
    rig.click("connect").await?;
    until_says(&mut rig, "Connected to").await?;
    rig.wait(200).await;
    check!(servers(&rig) == 1, "{} servers", servers(&rig));
    let known = rig.desk(|desk| desk.state().servers[0].greeting.is_some());
    check!(known, "what it is was forgotten");
    // The folder is missing, and the question about it can be clicked where it is.
    rig.tab_to("Folder on the server").await?;
    rig.key("ctrl-a").await?;
    rig.type_text("/new").await?;
    rig.click("upload").await?;
    until_says(&mut rig, "isn’t on the server").await?;
    rig.click("make-folder").await?;
    until_says(&mut rig, "Uploaded").await?;
    let there = folder.join("console").join("new").join("game.pkg");
    check!(content(&there) == content(&own), "not the same there");
    rig.close()?;
    engine.shutdown().await;
    Ok(())
}
