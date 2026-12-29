//! The engine without a window, for trying the browser extension on it:
//! `cargo run -p multi-streams-engine --example browser -- <data folder> <downloads folder>`.
//! Prints what the window would be told of downloads and links. Ends when its input does.

use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;

use multi_streams_engine::{Engine, EngineParts};
use multi_streams_types::engine::{Change, EngineEvent, PendingLink, Snapshot};
use multi_streams_types::fakes::FakeShell;

fn say(links: &[PendingLink]) {
    for link in links {
        let name = (link.probe.as_ref()).map(|probe| probe.suggested_file_name.as_str());
        let why = link.problem.as_ref().map(|problem| problem.user_text());
        println!(
            "waits: {name:?}, signed in to {:?}, {why:?}",
            link.signed_in_to
        );
    }
}

fn say_all(state: &Snapshot) {
    println!("browser: {:?}", state.browser);
    println!(
        "starts right away: {}",
        state.settings.settings.start_from_browser
    );
    say(&state.links);
}

fn main() {
    let folders: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [data, downloads] = &folders[..] else {
        panic!("give a data folder and a downloads folder");
    };
    let shell = Arc::new(FakeShell::default());
    let zone = Arc::new(|_: i64| 0);
    let parts = EngineParts::system(data.clone(), downloads.clone(), shell, zone).unwrap();
    let engine = Engine::start(parts).unwrap();
    let mut events = engine.events();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        // Prints the rest, and then ends the loop below.
        drop(engine.shutdown());
        std::mem::forget(engine);
    });
    let runtime = tokio::runtime::Builder::new_current_thread().build();
    runtime.unwrap().block_on(async {
        while let Some(event) = events.next().await {
            match event {
                EngineEvent::Snapshot(state) => say_all(&state),
                EngineEvent::Change { change, .. } => match change {
                    Change::Browser(browser) => println!("browser: {browser:?}"),
                    Change::Links(links) => say(&links),
                    Change::Download(update) => {
                        println!("{}: {:?}", update.info.file_name, update.info.status);
                    }
                    Change::Finished(done) => println!("{}: finished", done.info.file_name),
                    _ => {}
                },
            }
        }
    });
}
