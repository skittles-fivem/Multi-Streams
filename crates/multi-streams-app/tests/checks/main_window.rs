use gpui_kit::{AsyncApp, Modifiers};
use multi_streams_app::look::Design;
use multi_streams_types::engine::{Change, Command, EngineEvent};
use multi_streams_types::error::Error;
use multi_streams_types::state::{
    Download, DownloadStatus, DownloadUpdate, NetworkStatus, Streams,
};

use super::check;
use crate::support::rig::{Outcome, Rig};
use crate::support::scene::{self, id};

const FIRST: &str = "ubuntu-26.04-desktop-amd64.iso";
const SECOND: &str = "blender-5.1-windows-x64.zip";
const PAUSED: &str = "dataset-2026-part-3.tar.zst";

fn many(count: u32) -> Streams {
    Streams::fixed(count).unwrap_or_default()
}

/// Sends a download as it is now, whole.
fn tell(rig: &Rig, held: Download) {
    let before = rig.desk(|desk| desk.state().download(held.id()).map(|held| held.seq));
    rig.engine
        .fake
        .change(Change::Download(Box::new(DownloadUpdate {
            seq: before.map_or(1, |seq| seq + 1),
            total_blocks: held.transfer.block_count(),
            info: held.info,
            transfer: held.transfer,
        })));
}

fn held(rig: &Rig, number: u8) -> Outcome<Download> {
    let held = rig.desk(|desk| desk.state().download(id(number)).cloned());
    Ok(held.ok_or("the download is gone")?)
}

pub async fn buttons_do_what_they_say_in_every_look(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        rig.click("do-Pause").await?;
        let sent = rig.commands();
        check!(
            matches!(&sent[..], [Command::Pause(this)] if *this == id(1)),
            "Pause: {sent:?} {}",
            rig.told()
        );
        // The button in a row of the list is for that row's download, whatever is on show.
        rig.click(&format!("step-{SECOND}")).await?;
        let sent = rig.commands();
        check!(
            matches!(&sent[..], [Command::Pause(this)] if *this == id(2)),
            "row: {sent:?}"
        );
        let running = held(&rig, 1)?;
        let paused = DownloadStatus::Paused { since: scene::NOW };
        tell(&rig, scene::stopped(running.clone(), paused));
        rig.settle().await;
        check!(
            !rig.has("Button", "Pause")?,
            "{design:?}: a paused one has Pause"
        );
        rig.click("do-Resume").await?;
        let sent = rig.commands();
        check!(
            matches!(&sent[..], [Command::Resume(this)] if *this == id(1)),
            "Resume: {sent:?}"
        );
        tell(&rig, running);
        rig.settle().await;
        rig.click("use-Wi-Fi").await?;
        let sent = rig.commands();
        let switched = matches!(&sent[..], [Command::SetNetwork { id: this, network, on: false }]
            if *this == id(1) && network.as_str() == "wifi");
        check!(switched, "Wi-Fi off: {sent:?}");
        rig.click("do-Show in folder").await?;
        let sent = rig.commands();
        check!(
            matches!(&sent[..], [Command::Reveal(_)]),
            "Show in folder: {sent:?}"
        );
        // The streams, one by one.
        rig.click("fold-Ethernet").await?;
        check!(
            rig.has("Button", "Hide the 16 streams of Ethernet")?,
            "{design:?}: not unfolded"
        );
        rig.click("fold-Ethernet").await?;
    }
    rig.close()
}

pub async fn the_streams_follow_a_click_and_the_arrow_keys(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        for (word, wanted) in [
            ("4", many(4)),
            ("8", many(8)),
            ("16", many(16)),
            ("32", many(32)),
            ("64", many(64)),
            ("128", many(128)),
            ("Auto", Streams::Auto),
        ] {
            rig.click(&format!("streams-{word}")).await?;
            let sent = rig.commands();
            let right = matches!(&sent[..], [Command::SetStreams { id: this, streams }]
                if *this == id(1) && *streams == wanted);
            check!(right, "{design:?}, {word}: {sent:?}");
            let mut now = held(&rig, 1)?;
            scene::set_streams(&mut now, wanted);
            tell(&rig, now);
            rig.settle().await;
            let name = if word == "Auto" {
                "Auto".to_owned()
            } else {
                format!("{word} streams")
            };
            let chosen = rig.node("RadioButton", &name)?.ok_or_else(|| rig.told())?;
            check!(
                chosen.toggled.as_deref() == Some("True"),
                "{name} isn't announced: {chosen:?}"
            );
        }
    }
    // By keyboard: Auto is chosen, and the next one is 4.
    rig.key("shift-tab").await?;
    rig.tab_to("Streams per network").await?;
    rig.key("right").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::SetStreams { streams, .. }] if *streams == many(4));
    check!(right, "right arrow: {sent:?}");
    rig.key("end").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::SetStreams { streams, .. }] if *streams == many(128));
    check!(right, "End: {sent:?}");
    // A finished one has nothing to choose.
    rig.desk
        .update(&mut rig.cx, |desk, cx| desk.show(id(8), cx));
    rig.settle().await;
    check!(
        !rig.has("RadioGroup", "Streams per network")?,
        "a finished one still has streams"
    );
    rig.close()
}

pub async fn networks_are_hidden_and_shown(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        if design != Design::Switchboard {
            check!(
                !rig.has("Button", "Hide Wi-Fi")?,
                "{design:?}: the menu is open already"
            );
            rig.click("networks-button").await?;
        }
        check!(
            rig.has("Button", "Show vEthernet (WSL)")?,
            "{design:?}: no way to show it"
        );
        rig.click("hide-Wi-Fi").await?;
        let sent = rig.commands();
        let right = matches!(&sent[..], [Command::SetNetworkHidden { network, name: Some(name) }]
            if network.as_str() == "wifi" && name == "Wi-Fi");
        check!(right, "{design:?}: Hide sent {sent:?}");
        // The engine does it.
        let mut settings = rig.desk(|desk| desk.state().settings.clone());
        let prefs = &mut settings.settings.network_preferences;
        prefs.entry("wifi".into()).or_default().hidden = Some("Wi-Fi".into());
        rig.engine
            .fake
            .change(Change::Settings(Box::new(settings.clone())));
        rig.settle().await;
        check!(
            !rig.has("Button", "Hide Wi-Fi")?,
            "{design:?}: it is still listed"
        );
        check!(
            !rig.has("CheckBox", "Use Wi-Fi")?,
            "{design:?}: it is still in the details"
        );
        let focused = rig.focused()?;
        check!(
            focused.is_some(),
            "{design:?}: hiding a network lost the keyboard: {}",
            rig.told()
        );
        rig.click("show-Wi-Fi").await?;
        let sent = rig.commands();
        let right = matches!(&sent[..], [Command::SetNetworkHidden { network, name: None }]
            if network.as_str() == "wifi");
        check!(right, "{design:?}: Show sent {sent:?}");
        settings
            .settings
            .network_preferences
            .entry("wifi".into())
            .or_default()
            .hidden = None;
        rig.engine.fake.change(Change::Settings(Box::new(settings)));
        rig.settle().await;
        check!(
            rig.has("Button", "Hide Wi-Fi")?,
            "{design:?}: it doesn't come back"
        );
        rig.key("escape").await?;
        rig.wait(200).await;
    }
    rig.close()
}

pub async fn the_list_works_by_keyboard(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    let current = |rig: &Rig| rig.desk(multi_streams_app::desk::Desk::current);
    let ticks = |rig: &Rig| rig.desk(|desk| desk.chosen().len());
    let focused = rig.focused()?;
    check!(
        focused.as_deref() == Some("Downloads"),
        "it begins on {focused:?}"
    );
    check!(current(&rig) == Some(id(1)), "the first one isn't on show");
    rig.key("down").await?;
    check!(current(&rig) == Some(id(2)), "Down: {:?}", current(&rig));
    let nodes = rig.tree()?;
    let active: Vec<_> = nodes.iter().filter(|node| node.active).collect();
    let said = active.iter().any(|node| {
        node.label
            .as_deref()
            .is_some_and(|label| label.contains(SECOND))
    });
    check!(
        said,
        "the row with the keyboard isn't announced: {active:?}"
    );
    rig.key("up").await?;
    rig.key("space").await?;
    check!(ticks(&rig) == 1, "Space ticks {}", ticks(&rig));
    rig.key("shift-down").await?;
    check!(ticks(&rig) == 2, "Shift+Down ticks {}", ticks(&rig));
    rig.key("ctrl-a").await?;
    check!(ticks(&rig) == 9, "Ctrl+A ticks {}", ticks(&rig));
    rig.key("escape").await?;
    check!(ticks(&rig) == 0, "Escape leaves {}", ticks(&rig));
    rig.key("end").await?;
    check!(current(&rig) == Some(id(9)), "End: {:?}", current(&rig));
    check!(
        rig.says("old-installer.exe, ")?,
        "End doesn't bring the last row on screen"
    );
    rig.key("home").await?;
    check!(current(&rig) == Some(id(1)), "Home: {:?}", current(&rig));
    // Ctrl+click and Shift+click tick, a plain click shows.
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    rig.click_with(&format!("row-{SECOND}"), control).await?;
    check!(ticks(&rig) == 1, "Ctrl+click ticks {}", ticks(&rig));
    let shift = Modifiers {
        shift: true,
        ..Modifiers::default()
    };
    rig.click_with("row-music-archive.zip", shift).await?;
    check!(ticks(&rig) == 3, "Shift+click ticks {}", ticks(&rig));
    check!(
        rig.has("Toolbar", "Selection")?,
        "no toolbar for what is ticked"
    );
    rig.click("bar-Pause").await?;
    let sent = rig.commands();
    let pauses = sent
        .iter()
        .filter(|one| matches!(one, Command::Pause(_)))
        .count();
    check!(pauses == 3 && sent.len() == 3, "Pause for three: {sent:?}");
    rig.close()
}

pub async fn a_download_is_run_by_keyboard_alone(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    // From the list to Pause, with Tab only.
    rig.tab_to("Pause").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Pause(this)] if *this == id(1)),
        "Pause: {sent:?} {}",
        rig.told()
    );
    rig.tab_to("Use Wi-Fi").await?;
    rig.key("space").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::SetNetwork { on: false, .. }]),
        "Wi-Fi: {sent:?}"
    );
    // To the networks and back out.
    rig.key("ctrl-f").await?;
    let focused = rig.focused()?;
    check!(
        focused
            .as_deref()
            .is_some_and(|name| name.starts_with("Search")),
        "{focused:?}"
    );
    for _ in 0..12 {
        if rig
            .focused()?
            .is_some_and(|name| name.contains("3 networks"))
        {
            break;
        }
        rig.key("tab").await?;
    }
    rig.key("enter").await?;
    rig.wait(200).await;
    rig.tab_to("Hide Wi-Fi").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::SetNetworkHidden { .. }]),
        "Hide: {sent:?}"
    );
    rig.key("escape").await?;
    rig.wait(200).await;
    check!(
        !rig.has("Button", "Hide Wi-Fi")?,
        "Escape doesn't close the menu"
    );
    check!(
        rig.focused()?.is_some(),
        "the keyboard is nowhere after the menu"
    );
    rig.close()
}

pub async fn the_filter_and_the_search_narrow_the_list(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    let rows = |rig: &Rig| rig.desk(|desk| desk.listing().ids().count());
    check!(rows(&rig) == 9, "{} rows", rows(&rig));
    rig.click("filters-Finished 2").await?;
    check!(rows(&rig) == 2, "Finished: {} rows", rows(&rig));
    rig.click("filters-All 9").await?;
    rig.key("ctrl-f").await?;
    rig.type_text("zip").await?;
    check!(rows(&rig) == 2, "\"zip\": {} rows", rows(&rig));
    check!(
        !rig.has("Button", "Clear finished list")?,
        "a search could clear unseen ones"
    );
    rig.type_text("qqq").await?;
    check!(rows(&rig) == 0, "\"zipqqq\": {} rows", rows(&rig));
    rig.click("empty").await?;
    rig.close()
}

pub async fn removing_asks_first_and_again_for_what_failed(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.click(&format!("row-{SECOND}")).await?;
    rig.key("delete").await?;
    check!(rig.commands().is_empty(), "Delete acts before it has asked");
    let focused = rig.focused()?;
    check!(
        focused.as_deref() == Some("Keep"),
        "the safe button hasn't the keyboard: {focused:?}"
    );
    rig.key("escape").await?;
    rig.wait(300).await;
    check!(rig.commands().is_empty(), "Escape removes it");
    let focused = rig.focused()?;
    check!(
        focused.as_deref() == Some("Downloads"),
        "after the question: {focused:?}"
    );
    rig.key("delete").await?;
    rig.engine.refuse(Some(Error::other("The file is in use.")));
    rig.click("go").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Cancel(this)] if *this == id(2)),
        "{sent:?}"
    );
    check!(rig.says("The file is in use.")?, "a failure isn't told");
    rig.engine.refuse(None);
    rig.click("go").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Cancel(this)] if *this == id(2)),
        "again: {sent:?}"
    );
    rig.wait(300).await;
    check!(
        !rig.has("Button", "Keep")?,
        "the question stays open: {}",
        rig.told()
    );
    rig.engine.fake.change(Change::Removed(id(2)));
    rig.settle().await;
    check!(!rig.says(SECOND)?, "it is still listed");
    let current = rig.desk(multi_streams_app::desk::Desk::current);
    check!(
        current.is_some() && current != Some(id(2)),
        "nothing else is on show: {current:?}"
    );
    rig.close()
}

pub async fn clearing_the_finished_list_asks_first(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.click("filters-Finished 2").await?;
    rig.click("clear-finished").await?;
    check!(rig.commands().is_empty(), "it acts before it has asked");
    rig.click("go").await?;
    let sent = rig.commands();
    check!(matches!(&sent[..], [Command::ClearHistory]), "{sent:?}");
    rig.engine.fake.change(Change::History(Vec::new()));
    rig.wait(300).await;
    let rows = rig.desk(|desk| desk.listing().ids().count());
    check!(rows == 0, "{rows} rows are left");
    rig.close()
}

pub async fn a_refused_command_is_told(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.engine.refuse(Some(Error::other("The disk is full.")));
    rig.click("do-Pause").await?;
    rig.wait(200).await;
    check!(rig.says("The disk is full.")?, "a failed Pause isn't told");
    rig.engine.refuse(None);
    rig.key("escape").await?;
    rig.wait(300).await;
    check!(
        !rig.says("The disk is full.")?,
        "Escape doesn’t close it: {}",
        rig.told()
    );
    rig.click("do-Pause").await?;
    check!(rig.commands().len() == 2, "Pause is stuck");
    rig.close()
}

/// With an engine that never answers, the window goes on.
pub async fn nothing_waits_for_the_engine(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.engine.hold(true);
    let began = std::time::Instant::now();
    rig.click("do-Pause").await?;
    rig.click("streams-128").await?;
    rig.click("use-Wi-Fi").await?;
    rig.key("ctrl-n").await?;
    rig.type_text("https://files.test/a.bin").await?;
    rig.wait(200).await;
    check!(
        rig.says("Checking the link")?,
        "it isn't said that a link is being looked at"
    );
    rig.key("escape").await?;
    rig.wait(300).await;
    rig.click(&format!("row-{SECOND}")).await?;
    let took = began.elapsed();
    check!(
        rig.engine.held() == 4,
        "{} answers are held",
        rig.engine.held()
    );
    check!(took.as_secs() < 8, "it took {took:?}");
    check!(
        rig.desk(multi_streams_app::desk::Desk::current) == Some(id(2)),
        "the list is stuck: {}",
        rig.told()
    );
    rig.engine.release(None);
    rig.settle().await;
    check!(
        !rig.says("Checking the link")?,
        "a late answer opens the form again"
    );
    rig.close()
}

pub async fn a_drive_that_cannot_answer_is_not_asked_all_the_time(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    let asked = |rig: &Rig| {
        let sent = rig.engine.fake.take_commands();
        sent.iter()
            .filter(|one| matches!(one, Command::FreeSpace(_)))
            .count()
    };
    let desk = rig.desk.clone();
    rig.engine.set_free(None);
    rig.with(|_, cx| desk.update(cx, |desk, cx| desk.look_for_room(cx)))?;
    rig.settle().await;
    check!(rig.desk(|desk| desk.free().is_none()), "it is known");
    asked(&rig);
    for number in 0..50 {
        let mut download = held(&rig, 1)?;
        download.info.bytes_downloaded += number;
        tell(&rig, download);
        rig.sleep(5).await;
    }
    let times = asked(&rig);
    check!(times == 0, "50 updates asked {times} times");
    // The clock still does, and so does a finished download.
    rig.engine.set_free(Some(5 << 30));
    rig.with(|_, cx| desk.update(cx, |desk, cx| desk.look_for_room(cx)))?;
    rig.settle().await;
    check!(rig.desk(|desk| desk.free() == Some(5 << 30)), "not known");
    rig.close()
}

pub async fn a_gap_in_the_changes_is_mended(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    // The window hears of something the engine doesn’t hold, and then a change after a gap: it has to
    // ask for everything anew.
    rig.engine.fake.send_raw(&EngineEvent::Change {
        number: 1,
        change: Change::Removed(id(2)),
    });
    rig.settle().await;
    check!(!rig.says(SECOND)?, "a change in order isn’t followed");
    rig.engine.fake.send_raw(&EngineEvent::Change {
        number: 5,
        change: Change::Removed(id(1)),
    });
    rig.settle().await;
    check!(rig.says(FIRST)?, "a change after a gap was taken as it was");
    check!(
        rig.says(SECOND)?,
        "the window doesn’t ask for everything after a gap"
    );
    rig.engine.fake.change(Change::Removed(id(3)));
    rig.settle().await;
    check!(!rig.says(PAUSED)?, "nothing is followed after a gap");
    rig.close()
}

pub async fn notices_and_a_stopped_engine_show(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    let text = "The settings file was damaged, so the settings are new.";
    rig.engine
        .fake
        .change(Change::Notices(vec![scene::notice(1, text)]));
    let mut stuck = held(&rig, 1)?;
    stuck.info.networks[0].status = NetworkStatus::Failed(Error::http_status(503));
    tell(&rig, stuck);
    rig.settle().await;
    check!(rig.says(text)?, "the notice doesn't show");
    check!(rig.has("Button", "Dismiss")?, "it can't be dismissed");
    rig.tab_to("Dismiss").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(matches!(&sent[..], [Command::DismissNotice(_)]), "{sent:?}");
    let engine = rig.desk(|desk| desk.parts().engine.clone());
    engine.shutdown().await;
    rig.settle().await;
    check!(
        rig.says("Multi Streams has stopped working")?,
        "a stopped engine isn't told"
    );
    rig.close()
}
