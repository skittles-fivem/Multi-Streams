//! What a review of the window found, each so that it can't come back unseen.

use std::path::PathBuf;

use gpui_kit::{AsyncApp, Bounds, Modifiers, Pixels, px};
use multi_streams_app::look::{Contrast, Design};
use multi_streams_types::engine::{Change, Command};
use multi_streams_types::error::Error;
use multi_streams_types::state::{
    DownloadStatus, DownloadUpdate, ProxyConfig, ProxyType, SavedPassword, Streams,
};

use super::check;
use crate::support::access::Node;
use crate::support::rig::{Outcome, PROBE_AFTER, Rig};
use crate::support::scene::{self, id};

const FIRST: &str = "ubuntu-26.04-desktop-amd64.iso";

async fn open(size: (i32, i32), cx: &mut AsyncApp) -> Outcome<Rig> {
    Rig::open(scene::snapshot(), size, cx).await
}

pub async fn picture(rig: &mut Rig, name: &str) -> Outcome {
    let Ok(folder) = std::env::var("MULTI_STREAMS_PICTURES") else {
        return Ok(());
    };
    let folder = PathBuf::from(folder);
    std::fs::create_dir_all(&folder)?;
    if !rig.hwnd.is_visible() {
        rig.hwnd.show_quietly();
    }
    rig.wait(500).await;
    let picture = rig.picture().await?;
    picture.save(&folder.join(format!("{name}.png")))?;
    Ok(())
}

pub async fn the_small_details_keep_the_keyboard(cx: &mut AsyncApp) -> Outcome {
    for by_mouse in [false, true] {
        let mut rig = open((720, 620), cx).await?;
        if by_mouse {
            rig.click("row-blender-5.1-windows-x64.zip").await?;
        } else {
            rig.key("enter").await?;
        }
        check!(
            rig.has("Button", "Back to the list")?,
            "the details don’t open"
        );
        let focused = rig.focused()?;
        let is_there = |focused: &Option<String>| {
            focused
                .as_deref()
                .is_some_and(|name| name.starts_with("Details of "))
        };
        check!(is_there(&focused), "the keyboard is on {focused:?}");
        // A form opens and closes, and the keyboard comes back.
        rig.key("ctrl-n").await?;
        check!(rig.has("TextInput", "Link")?, "Ctrl+N does nothing");
        rig.key("escape").await?;
        rig.wait(400).await;
        let focused = rig.focused()?;
        check!(is_there(&focused), "after the form it is on {focused:?}");
        rig.tab_to("Streams per network").await?;
        rig.key("escape").await?;
        check!(rig.has("ListBox", "Downloads")?, "Esc doesn’t go back");
        let focused = rig.focused()?;
        check!(
            focused.as_deref() == Some("Downloads"),
            "back in the list it is on {focused:?}"
        );
        rig.key("enter").await?;
        rig.key("ctrl-f").await?;
        let focused = rig.focused()?;
        check!(
            focused.as_deref().is_some_and(|n| n.starts_with("Search")),
            "after Ctrl+F it is on {focused:?}"
        );
        rig.close()?;
    }
    Ok(())
}

pub async fn names_have_room_at_every_size(cx: &mut AsyncApp) -> Outcome {
    for size in [(1280, 809), (1120, 700), (720, 589)] {
        let mut rig = open(size, cx).await?;
        rig.wear(Design::Switchboard, false);
        rig.settle().await;
        let list = rig.place("list")?.ok_or("no list")?;
        for file in [FIRST, "holiday-video-4k.mkv"] {
            let name = rig.place(&format!("name-{file}"))?.ok_or("no name")?;
            let width = name.size.width;
            check!(width >= px(190.), "{size:?}: {file} has {width:?}");
            let button = rig.place(&format!("step-{file}"))?.ok_or("no button")?;
            check!(
                button.right() <= list.right(),
                "{size:?}: {file}'s button is beyond the list"
            );
        }
        for part in ["search", "filter", "new-download"] {
            let place = rig.place(part)?.ok_or("a part is missing")?;
            check!(
                place.right() <= list.right(),
                "{size:?}: {part} is beyond the list"
            );
        }
        picture(&mut rig, &format!("switchboard-{}", size.0)).await?;
        rig.close()?;
    }
    Ok(())
}

/// Windows names a label by its value. Without one there is nothing to read out.
fn unread(nodes: &[Node]) -> Vec<&Node> {
    let is_mute = |node: &&Node| node.role == "Label" && node.value != node.label;
    nodes.iter().filter(is_mute).collect()
}

pub async fn windows_is_told_every_text(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::snapshot();
    state.settings.settings.welcome_done = false;
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.wait(300).await;
    let nodes = rig.tree()?;
    check!(rig.says("Welcome")?, "no welcome: {}", rig.told());
    let labels = nodes.iter().filter(|node| node.role == "Label").count();
    check!(labels > 3, "only {labels} texts with the welcome");
    check!(unread(&nodes).is_empty(), "welcome: {:?}", unread(&nodes));
    rig.close()?;

    let mut rig = open((1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        let nodes = rig.tree()?;
        let has_speed = nodes
            .iter()
            .any(|node| node.role == "Label" && node.label.as_deref().is_some_and(is_a_speed));
        check!(has_speed, "{design:?}: no speed: {}", rig.told());
        check!(
            unread(&nodes).is_empty(),
            "{design:?}: {:?}",
            unread(&nodes)
        );
    }
    for form in ["ctrl-n", "ctrl-,"] {
        rig.key(form).await?;
        rig.wait(300).await;
        let nodes = rig.tree()?;
        check!(unread(&nodes).is_empty(), "{form}: {:?}", unread(&nodes));
        rig.key("escape").await?;
        rig.wait(400).await;
    }
    rig.close()
}

fn is_a_speed(text: &str) -> bool {
    text.contains("speed") && text.contains("MB/s")
}

pub async fn a_failed_download_is_not_timed_on(cx: &mut AsyncApp) -> Outcome {
    let facts = |nodes: Vec<Node>| -> Vec<String> {
        let labels = nodes.into_iter().filter_map(|node| node.label);
        let timed = |label: &String| {
            ["Elapsed:", "Average:"]
                .iter()
                .any(|name| label.starts_with(name))
        };
        labels.filter(timed).collect()
    };
    let mut state = scene::snapshot();
    let error = Error::http_status(500);
    let status = DownloadStatus::Failed {
        error,
        resumable: true,
    };
    let mut held = scene::stopped(scene::running(1, "lost.bin", 0.3), status);
    held.info.started_at = scene::NOW - 2 * 86_400_000;
    state.downloads = vec![held];
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    let shown = facts(rig.tree()?);
    check!(shown.is_empty(), "a failed one shows {shown:?}");
    rig.close()?;
    let mut rig = open((1280, 840), cx).await?;
    let shown = facts(rig.tree()?);
    check!(shown.len() == 2, "a running one shows {shown:?}");
    rig.close()
}

pub async fn keys_leave_what_is_not_listed_alone(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    rig.key("ctrl-f").await?;
    rig.type_text("blender").await?;
    rig.tab_to("Downloads").await?;
    rig.key("space").await?;
    let (current, chosen) = rig.desk(|desk| (desk.current(), desk.chosen().clone()));
    check!(chosen.is_empty(), "Space ticked {chosen:?}");
    check!(current == Some(id(2)), "the keyboard's row is {current:?}");
    rig.key("space").await?;
    let chosen = rig.desk(|desk| desk.chosen().clone());
    check!(
        chosen.len() == 1 && chosen.contains(&id(2)),
        "then Space ticked {chosen:?}"
    );
    rig.close()
}

/// A place in the list that belongs to no download.
fn beside(tick: Bounds<Pixels>) -> gpui_kit::Point<Pixels> {
    gpui_kit::point(tick.right() + px(150.), tick.center().y)
}

pub async fn a_menu_is_only_for_what_was_clicked(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    let heading = rig.place("tick-Paused")?.ok_or("no heading")?;
    rig.right_click(beside(heading)).await?;
    let menu = rig.menu()?;
    check!(menu.is_empty(), "a heading has the menu {menu:?}");
    // The room below the rows, which there is with one download on show.
    rig.key("ctrl-f").await?;
    rig.type_text("blender").await?;
    let list = rig.place("list")?.ok_or("no list")?;
    let below = gpui_kit::point(list.center().x, list.bottom() - px(8.));
    rig.right_click(below).await?;
    let menu = rig.menu()?;
    check!(menu.is_empty(), "the room below has the menu {menu:?}");
    let row = rig
        .place("row-blender-5.1-windows-x64.zip")?
        .ok_or("no row")?;
    rig.right_click(row.center()).await?;
    let menu = rig.menu()?;
    check!(
        menu.iter().any(|item| item == "Cancel download"),
        "a row has the menu {menu:?}"
    );
    rig.close()
}

pub async fn both_menu_keys_open_the_menu(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    for key in ["shift-f10", "menu"] {
        rig.key(key).await?;
        rig.wait(200).await;
        let menu = rig.menu()?;
        check!(
            menu.iter().any(|item| item == "Cancel download"),
            "{key} opens {menu:?}"
        );
        rig.key("escape").await?;
        rig.wait(200).await;
        check!(rig.menu()?.is_empty(), "{key}: Esc doesn’t close it");
    }
    rig.close()
}

pub async fn headings_are_reached_by_tab(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 1000), cx).await?;
    rig.wear(Design::Switchboard, false);
    rig.settle().await;
    rig.tab_to("Select all that are finished").await?;
    rig.key("space").await?;
    let chosen = rig.desk(|desk| desk.chosen().clone());
    check!(
        chosen.len() == 2 && chosen.contains(&id(8)) && chosen.contains(&id(9)),
        "Space on the box ticked {chosen:?}"
    );
    rig.key("space").await?;
    rig.tab_to("Clear finished list").await?;
    rig.key("enter").await?;
    rig.wait(300).await;
    let asks = rig.tree()?.iter().any(|node| node.role.contains("Dialog"));
    check!(asks, "Enter on Clear finished list doesn’t ask");
    rig.close()
}

pub async fn the_page_is_out_of_reach_behind_a_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    let is_row = |part: &(String, String)| part.1.starts_with(FIRST);
    let is_pause = |part: &&(String, String)| part.0 == "Button" && part.1 == "Pause";
    let seen = rig.seen_from_outside().await?;
    check!(seen.iter().any(is_row), "no list from outside: {seen:?}");
    check!(
        seen.iter().any(|part| is_pause(&part)),
        "no button: {seen:?}"
    );
    // Texts have their words, which our own tree can't tell.
    let mute = seen
        .iter()
        .filter(|(kind, name)| kind == "Text" && name.is_empty());
    check!(mute.count() == 0, "texts without words: {seen:?}");
    check!(
        seen.iter()
            .any(|(kind, name)| kind == "Text" && is_a_speed(name)),
        "no speed from outside: {seen:?}"
    );
    rig.key("ctrl-n").await?;
    rig.type_text("https://files.test/tool.zip").await?;
    rig.wait(PROBE_AFTER.as_millis() as u64 + 300).await;
    let seen = rig.seen_from_outside().await?;
    let streams = seen
        .iter()
        .filter(|(_, name)| name == "128 streams")
        .count();
    check!(
        streams == 1,
        "128 streams is there {streams} times: {seen:?}"
    );
    check!(
        !seen.iter().any(is_row) && !seen.iter().any(|part| is_pause(&part)),
        "the page is still there behind the form: {seen:?}"
    );
    rig.key("escape").await?;
    rig.wait(400).await;
    let seen = rig.seen_from_outside().await?;
    check!(
        seen.iter().any(is_row),
        "the page doesn’t come back: {seen:?}"
    );
    rig.close()
}

pub async fn enter_on_a_choice_does_not_send_the_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    rig.key("ctrl-n").await?;
    rig.type_text("https://files.test/tool.zip").await?;
    rig.wait(PROBE_AFTER.as_millis() as u64 + 80).await;
    rig.commands();
    rig.tab_to("Streams per network").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(sent.is_empty(), "Enter on the streams sends {sent:?}");
    check!(rig.has("TextInput", "Link")?, "Enter closed the form");
    rig.key("escape").await?;
    rig.wait(400).await;
    rig.key("ctrl-,").await?;
    rig.tab_to("Settings pages").await?;
    rig.key("enter").await?;
    rig.wait(400).await;
    let is_open = rig.has("Button", "Save")?;
    check!(is_open, "Enter on the pages closed the settings");
    rig.close()
}

pub async fn quick_arrows_go_on_from_the_last_pick(cx: &mut AsyncApp) -> Outcome {
    let asked = |rig: &Rig| -> Vec<Streams> {
        let sent = rig.commands();
        let streams = sent.iter().filter_map(|command| match command {
            Command::SetStreams { streams, .. } => Some(*streams),
            _ => None,
        });
        streams.collect()
    };
    let mut rig = open((1280, 840), cx).await?;
    rig.tab_to("Streams per network").await?;
    rig.commands();
    rig.engine.hold(true);
    for _ in 0..3 {
        rig.key("right").await?;
    }
    let sent = asked(&rig);
    check!(
        sent == Streams::CHOICES[1..4],
        "three presses ask for {sent:?}"
    );
    // The engine agrees, but its news of it never says 16: then what it says counts.
    rig.engine.hold(false);
    rig.engine.release(None);
    rig.wait(100).await;
    let is_on = |rig: &mut Rig, name: &str| -> Outcome<bool> {
        let node = rig.node("RadioButton", name)?.ok_or("no such choice")?;
        Ok(node.toggled.as_deref() == Some("True"))
    };
    check!(is_on(&mut rig, "16 streams")?, "the pick isn’t shown");
    let mut held = rig.desk(|desk| desk.state().downloads[0].clone());
    held.seq += 1;
    rig.engine
        .fake
        .change(Change::Download(Box::new(DownloadUpdate {
            seq: held.seq,
            total_blocks: held.transfer.block_count(),
            info: held.info.clone(),
            transfer: held.transfer.clone(),
        })));
    rig.wait(100).await;
    check!(is_on(&mut rig, "Auto")?, "it isn’t given up for the news");
    // Refused, it goes back at once.
    rig.engine.refuse(Some(Error::other("No.")));
    rig.key("right").await?;
    rig.wait(100).await;
    check!(is_on(&mut rig, "Auto")?, "a refused pick stays");
    rig.close()
}

pub async fn places_count_downloads_only(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 1000), cx).await?;
    let nodes = rig.tree()?;
    let rows = nodes.iter().filter(|node| node.role == "ListBoxOption");
    let places: Vec<_> = rows
        .map(|row| (row.place.as_deref(), row.of.as_deref()))
        .collect();
    check!(places.len() > 4, "only {places:?}");
    for (at, place) in places.iter().enumerate() {
        let number = (at + 1).to_string();
        check!(
            *place == (Some(number.as_str()), Some("9")),
            "row {number} says it is {place:?}"
        );
    }
    rig.close()
}

pub async fn a_long_network_name_stays_off_the_chart(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::snapshot();
    let long = "vEthernet (Default Switch for everything)";
    for download in &mut state.downloads {
        for network in download.info.networks.iter_mut().take(1) {
            network.label = long.into();
        }
    }
    if let Some(found) = &mut state.networks.found {
        found[0].display_name = long.into();
    }
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        let chip = rig.place("comparison")?.ok_or("no chip")?;
        let chart = rig.place("chart")?.ok_or("no chart")?;
        check!(
            !chip.intersects(&chart),
            "{design:?}: {chip:?} lies over the chart at {chart:?}"
        );
        check!(chip.right() <= px(1280.), "{design:?}: beyond the edge");
        picture(&mut rig, &format!("chip-{}", design.number())).await?;
    }
    rig.close()
}

pub async fn the_speeds_take_the_room_where_there_are_no_chunks(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 1000), cx).await?;
    for (filter, file, has_chunks) in [
        ("Finished 2", "node-v26.2.0-x64.msi", false),
        ("In progress 5", "dataset-2026-part-3.tar.zst", true),
    ] {
        rig.wear(Design::Harbour, false);
        rig.settle().await;
        rig.click(&format!("filters-{filter}")).await?;
        rig.settle().await;
        rig.click(&format!("row-{file}")).await?;
        for design in [Design::Harbour, Design::Skyline] {
            rig.wear(design, false);
            rig.settle().await;
            let chart = rig.place("chart")?.ok_or("no chart")?;
            check!(
                (chart.size.height < px(80.)) == has_chunks,
                "{design:?}: {file}'s chart is {chart:?}"
            );
            check!(
                rig.place("blocks")?.is_some() == has_chunks,
                "{design:?}: {file}'s chunks"
            );
            picture(&mut rig, &format!("room-{}-{has_chunks}", design.number())).await?;
        }
    }
    rig.close()
}

pub async fn a_finished_chart_is_told_as_one(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 1000), cx).await?;
    check!(
        rig.says("over the last minute. Currently ")?,
        "running: {}",
        rig.told()
    );
    rig.click("filters-Finished 2").await?;
    rig.click("row-node-v26.2.0-x64.msi").await?;
    rig.settle().await;
    check!(!rig.says("Currently ")?, "finished: {}", rig.told());
    let words = "over the last minute of the download. Fastest ";
    check!(rig.says(words)?, "finished: {}", rig.told());
    rig.close()
}

pub async fn no_limit_is_on_and_off_again(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("any-at-once").await?;
    check!(rig.says("No limit")?, "not without a limit");
    for name in [
        "Decrease how many run at the same time",
        "Increase how many run at the same time",
    ] {
        let button = rig.node("Button", name)?;
        let button = button.ok_or_else(|| format!("no {name:?}: {}", rig.told()))?;
        check!(!button.clickable, "{name} can be pressed without a limit");
    }
    rig.click("any-at-once").await?;
    check!(rig.says("2 at once")?, "off isn’t 2: {}", rig.told());
    rig.close()
}

pub async fn it_says_when_networks_cannot_be_used(cx: &mut AsyncApp) -> Outcome {
    const WORDS: &str = "Only your default network can be used.";
    let mut rig = open((1280, 840), cx).await?;
    check!(!rig.says(WORDS)?, "said although they can be");
    rig.close()?;
    let mut state = scene::snapshot();
    state.networks.can_pin = false;
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    check!(rig.says(WORDS)?, "not said: {}", rig.told());
    rig.click("cannot-pin-read").await?;
    check!(!rig.says(WORDS)?, "it can’t be put away");
    rig.close()
}

pub async fn it_says_that_links_are_checked_without_a_proxy(cx: &mut AsyncApp) -> Outcome {
    const FORM: &str = "The link itself is checked over Windows’ usual connection";
    const NETWORK: &str = "that goes over Windows’ usual connection, without a proxy.";
    let mut rig = open((1280, 840), cx).await?;
    rig.key("ctrl-n").await?;
    let has_proxy = rig.desk(|desk| {
        let kept = &desk.settings().network_preferences;
        kept.values()
            .any(|kept| kept.proxy.as_ref().is_some_and(|proxy| proxy.enabled))
    });
    check!(rig.says(FORM)? == has_proxy, "with a proxy: {has_proxy}");
    rig.close()?;

    let mut state = scene::snapshot();
    let wifi = state
        .settings
        .settings
        .network_preferences
        .entry("wifi".into())
        .or_default();
    wifi.proxy = Some(ProxyConfig {
        enabled: true,
        kind: ProxyType::Socks5,
        host: "127.0.0.1".into(),
        port: 1080,
        username: None,
        password: SavedPassword::None,
    });
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.key("ctrl-n").await?;
    check!(rig.says(FORM)?, "New download: {}", rig.told());
    rig.key("escape").await?;
    rig.wait(400).await;
    rig.click("networks-button").await?;
    rig.click("edit-Wi-Fi").await?;
    rig.wait(400).await;
    check!(rig.says(NETWORK)?, "Edit network: {}", rig.told());
    rig.close()
}

pub async fn downloading_again_keeps_the_entry_until_then(cx: &mut AsyncApp) -> Outcome {
    let lost = || {
        let mut state = scene::snapshot();
        for download in &mut state.downloads {
            if download.info.id == id(6) {
                download.info.url = "https://mirror.test/signed?once=1".into();
                if let multi_streams_types::state::Transfer::Http(http) = &mut download.transfer {
                    http.details.requested_url = Some("https://files.test/nightly.7z".into());
                }
            }
        }
        state
    };
    let mut rig = Rig::open(lost(), (1280, 1000), cx).await?;
    let again = async |rig: &mut Rig| -> Outcome {
        rig.click("filters-Needs attention 2").await?;
        rig.click("row-nightly-build.7z").await?;
        rig.commands();
        rig.click("do-Download again").await?;
        rig.wait(PROBE_AFTER.as_millis() as u64 + 300).await;
        Ok(())
    };
    again(&mut rig).await?;
    let sent = rig.commands();
    let is_probe = |command: &Command| match command {
        Command::Probe(link) => link.url == "https://files.test/nightly.7z",
        _ => false,
    };
    check!(
        !sent.is_empty() && sent.iter().all(is_probe),
        "opening the form sends {sent:?}"
    );
    rig.click("cancel").await?;
    rig.wait(400).await;
    let sent = rig.commands();
    check!(
        !sent.iter().any(|c| matches!(c, Command::Remove { .. })),
        "Cancel sends {sent:?}"
    );

    // With another link typed in, it is another download.
    again(&mut rig).await?;
    rig.key("ctrl-a").await?;
    rig.type_text("https://files.test/other.zip").await?;
    rig.wait(PROBE_AFTER.as_millis() as u64 + 80).await;
    rig.commands();
    rig.click("download").await?;
    rig.wait(300).await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Start { .. }, ..]),
        "another link sends {sent:?}"
    );
    rig.close()?;

    let mut rig = Rig::open(lost(), (1280, 1000), cx).await?;
    again(&mut rig).await?;
    rig.commands();
    rig.click("download").await?;
    rig.wait(300).await;
    let sent = rig.commands();
    let is_right = matches!(
        &sent[..],
        [Command::Remove { id: gone, recycle: false }, Command::Start { .. }, ..] if *gone == id(6)
    );
    check!(is_right, "Download sends {sent:?}");
    rig.close()
}

pub async fn high_contrast_has_the_users_colours(cx: &mut AsyncApp) -> Outcome {
    const COLOURS: Contrast = Contrast {
        window: 0x000000,
        text: 0xffff00,
        highlight: 0x00ffff,
        on_highlight: 0x101010,
    };
    let size = (1280, 840);
    let mut rig = Rig::open_in(scene::snapshot(), size, None, || Some(COLOURS), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        let look = rig
            .cx
            .read_global(|look: &multi_streams_app::look::Look, _| *look);
        let is = |colour: gpui_kit::Hsla, hex: u32| {
            let (now, wanted) = (colour.to_rgb(), gpui_kit::rgb(hex));
            (now.r - wanted.r).abs() < 0.01
                && (now.g - wanted.g).abs() < 0.01
                && (now.b - wanted.b).abs() < 0.01
        };
        let is_right = is(look.page, COLOURS.window)
            && is(look.main.surface, COLOURS.window)
            && is(look.main.ink, COLOURS.text)
            && is(look.main.soft, COLOURS.text)
            && is(look.bad, COLOURS.text)
            && is(look.accent, COLOURS.highlight)
            && is(look.on_accent, COLOURS.on_highlight);
        check!(is_right && look.dark, "{design:?} has colours of its own");
        picture(&mut rig, &format!("contrast-{}", design.number())).await?;
    }
    rig.close()
}

/// Ctrl with a click ticks, and the menu of a ticked row is for all of them.
pub async fn the_menu_of_a_ticked_row_is_for_all_ticked(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open((1280, 840), cx).await?;
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    rig.click_with("row-holiday-video-4k.mkv", control).await?;
    rig.click_with(&format!("tick-{FIRST}"), Modifiers::default())
        .await?;
    let row = rig.place(&format!("row-{FIRST}"))?.ok_or("no row")?;
    rig.right_click(row.center()).await?;
    let menu = rig.menu()?;
    check!(
        menu.iter().any(|item| item.contains('2')),
        "for two it is {menu:?}"
    );
    rig.close()
}
