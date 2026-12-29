use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};

use gpui_kit::AsyncApp;
use multi_streams_app::desk::{Entry, Registration};
use multi_streams_app::look::Design;
use multi_streams_testkit::folder::{TestFolder, names_in};
use multi_streams_types::engine::{BrowserAccess, Change, Command, LinkId, PendingLink};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::fakes::ShellCall;
use multi_streams_types::state::{
    FileValidators, Probe, ProbeSource, StartRequest, StartSource, Streams,
};

use super::check;
use super::reviewed::picture;
use crate::support::rig::{Outcome, PROBE_AFTER, Rig};
use crate::support::scene::{self, id};

const LINK: &str = "https://files.test/tool.zip";

async fn open(cx: &mut AsyncApp) -> Outcome<Rig> {
    Rig::open(scene::snapshot(), (1280, 840), cx).await
}

/// Until what was typed has been looked at.
async fn looked(rig: &Rig) {
    rig.wait(PROBE_AFTER.as_millis() as u64 + 80).await;
}

async fn new_download(rig: &mut Rig, link: &str) -> Outcome {
    rig.key("ctrl-n").await?;
    rig.type_text(link).await?;
    looked(rig).await;
    Ok(())
}

/// The one start that was asked for.
fn start(rig: &Rig) -> Outcome<(StartRequest, Option<LinkId>)> {
    let sent = rig.commands();
    let mut starts = sent.iter().filter_map(|command| match command {
        Command::Start { request, link } => Some(((**request).clone(), *link)),
        _ => None,
    });
    match (starts.next(), starts.next()) {
        (Some(one), None) => Ok(one),
        _ => Err(format!("not one start: {sent:?}").into()),
    }
}

fn probes(sent: &[Command]) -> Vec<&str> {
    let probes = sent.iter().filter_map(|command| match command {
        Command::Probe(link) => Some(link.url.as_str()),
        _ => None,
    });
    probes.collect()
}

pub async fn a_new_download_by_keyboard(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-n").await?;
    let focused = rig.focused()?;
    check!(
        focused.as_deref() == Some("Link"),
        "the form begins on {focused:?}"
    );
    rig.type_text(LINK).await?;
    looked(&rig).await;
    // Leave the phone out, take 64 streams.
    rig.tab_to("Use Phone").await?;
    rig.key("space").await?;
    rig.tab_to("Streams per network").await?;
    for _ in 0..5 {
        rig.key("right").await?;
    }
    rig.tab_to("Download").await.or_else(|error| {
        // With downloads running, it says that this one waits.
        if error.to_string().contains("Add to queue") {
            Ok(())
        } else {
            Err(error)
        }
    })?;
    rig.with(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })?;
    rig.commands();
    rig.click("download").await?;
    let (request, link) = start(&rig)?;
    check!(request.url == LINK && link.is_none(), "{request:?}");
    let networks: Vec<&str> = request.networks.iter().map(|id| id.as_str()).collect();
    check!(networks == ["eth", "wifi"], "networks: {networks:?}");
    let StartSource::Http(http) = &request.source else {
        return Err("not a web download".into());
    };
    check!(
        Streams::fixed(64) == Ok(http.streams),
        "streams: {:?}",
        http.streams
    );
    check!(
        request.suggested_file_name == "tool.zip",
        "{}",
        request.suggested_file_name
    );
    rig.wait(300).await;
    check!(!rig.has("TextInput", "Link")?, "the form stays open");
    // And it opens again, after a start and after Cancel.
    for _ in 0..2 {
        rig.key("ctrl-n").await?;
        check!(
            rig.has("TextInput", "Link")?,
            "the form doesn’t open a second time"
        );
        rig.click("cancel").await?;
        rig.wait(300).await;
        check!(!rig.has("TextInput", "Link")?, "Cancel doesn’t close it");
    }
    rig.close()?;

    // Enter in the link starts it as well.
    let mut rig = open(cx).await?;
    new_download(&mut rig, LINK).await?;
    rig.commands();
    rig.key("enter").await?;
    start(&rig)?;
    rig.close()
}

pub async fn a_link_is_looked_at_once_after_the_typing(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-n").await?;
    rig.type_text(LINK).await?;
    looked(&rig).await;
    let sent = rig.commands();
    let seen = probes(&sent);
    // Drawing the window for each letter can take longer than the wait after it, so an earlier
    // part of the link may have been looked at, but never each letter.
    check!(seen.last() == Some(&LINK), "{seen:?}");
    check!(seen.len() <= 4, "looked at {} times: {seen:?}", seen.len());
    rig.wait(300).await;
    let sent = rig.commands();
    check!(
        sent.is_empty(),
        "looked at again without a change: {sent:?}"
    );
    rig.close()?;

    let mut rig = open(cx).await?;
    new_download(&mut rig, "ftp://files.test/a").await?;
    let sent = rig.commands();
    check!(
        probes(&sent).is_empty(),
        "looked at something that isn't a web link: {sent:?}"
    );
    check!(
        rig.says("Paste a link that starts with")?,
        "it isn't said what is wrong"
    );
    rig.close()?;

    let mut rig = open(cx).await?;
    new_download(&mut rig, "https://files.test/missing").await?;
    let go = rig
        .node("Button", "Add to queue")?
        .or(rig.node("Button", "Download")?);
    let go = go.ok_or("no button to start with")?;
    check!(!go.clickable, "a link that leads nowhere can be started");
    rig.close()
}

pub async fn a_late_answer_about_an_old_link_is_dropped(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.hold(true);
    new_download(&mut rig, "https://files.test/old").await?;
    let first = rig.engine.held();
    check!(first > 0, "nothing was asked");
    rig.type_text("er.zip").await?;
    looked(&rig).await;
    let second = rig.engine.held();
    check!(second > first, "the new link isn't looked at");
    // The new one's answer comes first, the old one's after it.
    rig.engine.release(Some(second - 1));
    rig.settle().await;
    for at in 0..first {
        rig.engine.release(Some(at));
    }
    rig.settle().await;
    rig.engine.hold(false);
    rig.engine.release(None);
    rig.commands();
    rig.click("download").await?;
    let (request, _) = start(&rig)?;
    check!(request.url.ends_with("/older.zip"), "{}", request.url);
    check!(
        request.suggested_file_name == "older.zip",
        "{}",
        request.suggested_file_name
    );
    rig.close()
}

pub async fn a_name_of_ones_own_stays(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    new_download(&mut rig, LINK).await?;
    rig.click("file-name").await?;
    rig.key("ctrl-a").await?;
    rig.type_text("mine.zip").await?;
    rig.commands();
    rig.click("download").await?;
    let (request, _) = start(&rig)?;
    check!(
        request.suggested_file_name == "mine.zip",
        "{}",
        request.suggested_file_name
    );
    rig.close()
}

pub async fn too_little_room_stops_a_start(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.set_free(Some(1 << 30));
    new_download(&mut rig, LINK).await?;
    check!(rig.says("Not enough disk space")?, "it isn't said");
    rig.commands();
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(sent.is_empty(), "started all the same: {sent:?}");
    rig.close()
}

pub async fn a_link_of_one_stream_takes_one_network(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    new_download(&mut rig, "https://files.test/single.bin").await?;
    let choices = rig.tree()?;
    // The one behind the form is the running download's; the form has none of its own.
    let pickers = choices.iter().filter(|node| {
        node.role == "RadioGroup" && node.label.as_deref() == Some("Streams per network")
    });
    check!(
        pickers.count() <= 1,
        "streams can be picked for a single connection"
    );
    rig.click("chip-Phone").await?;
    rig.commands();
    rig.click("download").await?;
    let (request, _) = start(&rig)?;
    let networks: Vec<&str> = request.networks.iter().map(|id| id.as_str()).collect();
    check!(networks == ["usb"], "networks: {networks:?}");
    rig.close()
}

pub async fn a_refused_start_keeps_the_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    new_download(&mut rig, LINK).await?;
    rig.engine
        .refuse(Some(Error::other("The folder can’t be written to.")));
    rig.click("download").await?;
    check!(
        rig.says("The folder can’t be written to.")?,
        "it isn't told"
    );
    check!(rig.has("TextInput", "Link")?, "the form is gone");
    rig.engine.refuse(None);
    rig.commands();
    rig.click("download").await?;
    start(&rig)?;
    rig.close()
}

fn pending(number: u64, url: &str) -> PendingLink {
    PendingLink {
        id: LinkId(number),
        url: url.into(),
        from_browser: Some("Firefox".into()),
        signed_in_to: Some("files.test".into()),
        probe: None,
        problem: None,
        failed_match: None,
    }
}

pub async fn links_from_outside_open_the_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.links(vec![pending(1, LINK)]);
    rig.wait(200).await;
    check!(
        rig.says("From Firefox")?,
        "a link from the browser opens nothing: {}",
        rig.told()
    );
    let sent = rig.commands();
    let started = sent
        .iter()
        .any(|command| matches!(command, Command::Start { .. }));
    check!(!started, "it starts by itself");
    rig.click("download").await?;
    let (_, link) = start(&rig)?;
    check!(
        link == Some(LinkId(1)),
        "the engine isn't told which link: {link:?}"
    );
    rig.wait(300).await;
    // The engine's word that it is gone may come late.
    check!(
        !rig.has("TextInput", "Link")?,
        "the same link opens the form again"
    );
    rig.engine.links(Vec::new());
    rig.settle().await;

    // One that fits a failed download offers to go on with that.
    let mut again = pending(2, "https://files.test/again");
    again.failed_match = Some(id(5));
    rig.engine.links(vec![again]);
    rig.wait(200).await;
    rig.commands();
    rig.click("resume-it").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::ResumeFromLink { link: LinkId(2), id: this }]
        if *this == id(5));
    check!(right, "{sent:?}");
    rig.close()
}

pub async fn a_link_that_came_behind_settings_shows_once_they_close(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-,").await?;
    rig.engine.links(vec![pending(1, LINK)]);
    rig.wait(300).await;
    check!(rig.has("Button", "Save")?, "the settings are gone");
    check!(!rig.says("From Firefox")?, "two forms at once");
    rig.key("escape").await?;
    rig.wait(500).await;
    check!(rig.says("From Firefox")?, "no form: {}", rig.told());
    // And once it is dealt with there is no end of forms.
    rig.key("escape").await?;
    rig.wait(500).await;
    check!(!rig.has("TextInput", "Link")?, "it opens again");
    rig.close()
}

pub async fn room_that_is_made_is_noticed(cx: &mut AsyncApp) -> Outcome {
    let words = "Not enough disk space";
    let mut rig = open(cx).await?;
    rig.engine.set_free(Some(1 << 30));
    new_download(&mut rig, LINK).await?;
    check!(rig.says(words)?, "it isn't said");
    rig.wait(5200).await;
    check!(rig.says(words)?, "it isn't said any more");
    rig.engine.set_free(Some(500 << 30));
    rig.wait(5200).await;
    check!(!rig.says(words)?, "{}", rig.told());
    rig.commands();
    rig.click("download").await?;
    start(&rig)?;
    rig.close()
}

/// As on a small screen with large scaling, where the window can't be any higher.
pub async fn every_part_is_in_reach_in_a_low_window(cx: &mut AsyncApp) -> Outcome {
    let size = (720, 440);
    let mut rig = Rig::open(scene::snapshot(), size, cx).await?;
    let height = rig.with(|window, _| window.viewport_size().height)?;
    check!(height <= gpui_kit::px(441.), "it is {height:?} high");
    let is_there = |rig: &mut Rig, part: &str| -> Outcome {
        let place = rig.place(part)?.ok_or_else(|| format!("no {part}"))?;
        check!(place.bottom() <= height, "{part} is at {place:?}");
        Ok(())
    };
    is_there(&mut rig, "settings")?;
    rig.engine.set_free(Some(1 << 30));
    new_download(&mut rig, LINK).await?;
    check!(rig.says("Not enough disk space")?, "{}", rig.told());
    is_there(&mut rig, "download")?;
    rig.key("escape").await?;
    rig.wait(300).await;
    rig.key("ctrl-,").await?;
    rig.wait(300).await;
    is_there(&mut rig, "save")?;
    rig.close()
}

pub async fn a_changed_link_lets_go_of_the_one_handed_over(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.links(vec![pending(1, LINK)]);
    rig.wait(200).await;
    rig.click("link-field").await?;
    rig.key("end").await?;
    rig.type_text("x").await?;
    looked(&rig).await;
    check!(
        !rig.says("From Firefox")?,
        "an edited link still has the browser's sign-in"
    );
    let sent = rig.commands();
    let dropped = sent
        .iter()
        .any(|one| matches!(one, Command::DismissLink(LinkId(1))));
    check!(dropped, "{sent:?}");
    rig.click("download").await?;
    let (_, link) = start(&rig)?;
    check!(
        link.is_none(),
        "the edited link gets that sign-in: {link:?}"
    );
    rig.close()
}

/// One that the browser let go of and that couldn't start by itself.
fn from_browser(number: u64) -> PendingLink {
    PendingLink {
        probe: Some(Probe {
            requested_url: LINK.into(),
            final_url: "https://store.test/x?pass=once".into(),
            supports_ranges: true,
            total_bytes: Some(3 << 30),
            suggested_file_name: "report.zip".into(),
            content_type: None,
            validators: FileValidators::default(),
            source: ProbeSource::Http,
        }),
        problem: Some(Error::new(ErrorKind::DiskFull, "")),
        ..pending(number, LINK)
    }
}

pub async fn a_link_of_the_browsers_is_not_looked_at_again(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.links(vec![from_browser(1), from_browser(2)]);
    rig.wait(200).await;
    for words in ["couldn’t start by itself", "enough space", "From Firefox"] {
        check!(rig.says(words)?, "no {words:?}: {}", rig.told());
    }
    check!(
        !rig.says("once")?,
        "it shows where the link led: {}",
        rig.told()
    );
    picture(&mut rig, "from-browser").await?;
    rig.click("next-link").await?;
    rig.commands();
    rig.engine
        .refuse(Some(Error::other("The folder can’t be written to.")));
    rig.click("download").await?;
    check!(rig.says("can’t be written to")?, "{}", rig.told());
    let (request, link) = start(&rig)?;
    check!(link == Some(LinkId(1)), "{link:?}");
    check!(
        request.url == "https://store.test/x?pass=once"
            && request.suggested_file_name == "report.zip",
        "not what was found: {request:?}"
    );
    let StartSource::Http(http) = &request.source else {
        return Err("not a web download".into());
    };
    check!(
        http.requested_url.as_deref() == Some(LINK) && http.browser.is_none(),
        "{http:?}"
    );
    rig.engine.refuse(None);
    rig.click("download").await?;
    let sent = rig.commands();
    check!(probes(&sent).is_empty(), "looked at again: {sent:?}");
    // The other one takes its place, and has not been looked at either.
    rig.engine.links(vec![from_browser(2)]);
    rig.wait(500).await;
    check!(rig.says("From Firefox")?, "{}", rig.told());
    let sent = rig.commands();
    check!(probes(&sent).is_empty(), "looked at again: {sent:?}");
    rig.close()
}

pub async fn an_edited_link_of_the_browsers_is_looked_at_anew(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.engine.links(vec![from_browser(1)]);
    rig.wait(200).await;
    rig.click("link-field").await?;
    rig.key("end").await?;
    rig.type_text("x").await?;
    looked(&rig).await;
    let sent = rig.commands();
    let edited = format!("{LINK}x");
    check!(probes(&sent) == [edited.as_str()], "{sent:?}");
    let dropped = sent
        .iter()
        .any(|one| matches!(one, Command::DismissLink(LinkId(1))));
    check!(dropped, "{sent:?}");
    check!(!rig.says("couldn’t start by itself")?, "{}", rig.told());
    rig.click("download").await?;
    let (request, link) = start(&rig)?;
    check!(
        request.url == edited && link.is_none(),
        "{link:?}, {request:?}"
    );
    rig.close()
}

pub async fn the_browser_is_set_up_from_the_settings(cx: &mut AsyncApp) -> Outcome {
    let data = TestFolder::new();
    let folder = data.join("Chrome extension");
    let mut rig = open(cx).await?;
    let to = folder.clone();
    rig.desk
        .update(&mut rig.cx, |desk, _| desk.parts.extension_folder = to);
    rig.key("ctrl-,").await?;
    rig.click("page-Browser").await?;
    for words in [
        "hasn’t connected yet",
        "chrome://extensions",
        "Developer mode",
        "Load unpacked",
    ] {
        check!(rig.says(words)?, "no {words:?}: {}", rig.told());
    }
    check!(!folder.exists(), "it is written before anyone asks");
    rig.desktop.take_calls();
    rig.click("get-extension").await?;
    rig.wait(400).await;
    check!(
        rig.says("open in Explorer")?,
        "it isn't told: {}",
        rig.told()
    );
    let names = names_in(&folder);
    check!(
        names.iter().any(|name| name == "manifest.json"),
        "{names:?}"
    );
    let calls = rig.desktop.take_calls();
    let shown = calls
        .iter()
        .any(|call| matches!(call, ShellCall::Reveal(path) if *path == folder));
    check!(shown, "the folder isn't shown: {calls:?}");
    picture(&mut rig, "settings-browser").await?;
    // It is on until it is switched off, and that is kept only on Save.
    let name = "Start downloads from the browser right away";
    let switch = rig.node("Switch", name)?.ok_or("no switch")?;
    check!(switch.toggled.as_deref() == Some("True"), "{switch:?}");
    rig.commands();
    rig.click("start-from-browser").await?;
    check!(rig.commands().is_empty(), "it is saved before Save");
    rig.click("save").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::UpdateSettings(patch)]
        if patch.start_from_browser == Some(false) && patch.browser_extension_used.is_none());
    check!(right, "{sent:?}");
    rig.close()?;

    // A folder that can't be written to.
    std::fs::remove_dir_all(&folder)?;
    std::fs::write(&folder, "in the way")?;
    let mut rig = open(cx).await?;
    rig.desk
        .update(&mut rig.cx, |desk, _| desk.parts.extension_folder = folder);
    rig.key("ctrl-,").await?;
    rig.click("page-Browser").await?;
    rig.click("get-extension").await?;
    rig.wait(400).await;
    check!(
        !rig.says("open in Explorer")?,
        "it says that it worked: {}",
        rig.told()
    );
    rig.close()
}

pub async fn the_settings_say_whether_the_browser_reaches_it(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::snapshot();
    state.browser = BrowserAccess::Open { port: 19388 };
    state.settings.settings.browser_extension_used = true;
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("page-Browser").await?;
    check!(rig.says("has connected")?, "{}", rig.told());
    rig.engine
        .fake
        .change(Change::Browser(BrowserAccess::PortsTaken));
    rig.wait(100).await;
    check!(rig.says("other programs use ports")?, "{}", rig.told());
    rig.close()
}

pub async fn saving_says_that_lost_settings_are_right_again(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::snapshot();
    state.settings.settings.were_lost = true;
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.key("ctrl-,").await?;
    rig.commands();
    rig.click("save").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::UpdateSettings(patch)]
        if patch.were_lost == Some(false));
    check!(right, "{sent:?}");
    rig.close()
}

pub async fn settings_are_saved_only_on_save(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("total-limit").await?;
    rig.key("escape").await?;
    rig.wait(300).await;
    check!(rig.commands().is_empty(), "closing the settings saves them");
    rig.key("ctrl-,").await?;
    rig.click("total-limit").await?;
    rig.click("amount-Limit total speed").await?;
    rig.key("ctrl-a").await?;
    rig.type_text("12").await?;
    rig.click("save").await?;
    let sent = rig.commands();
    let [Command::UpdateSettings(patch)] = &sent[..] else {
        return Err(format!("{sent:?}").into());
    };
    let limit = patch.speed_limit.flatten().map(std::num::NonZeroU64::get);
    check!(limit == Some(12 << 20), "{limit:?}");
    check!(
        patch.theme.is_none() && patch.network_preferences.is_none(),
        "too much: {patch:?}"
    );
    rig.wait(300).await;
    check!(
        !rig.has("Button", "Save")?,
        "the settings stay open: {}",
        rig.told()
    );
    // One network's limits.
    rig.key("ctrl-,").await?;
    rig.click("page-Ethernet").await?;
    rig.click("data-limit").await?;
    rig.click("amount-Limit data").await?;
    rig.key("ctrl-a").await?;
    rig.type_text("3").await?;
    rig.click("save").await?;
    let sent = rig.commands();
    let [Command::UpdateSettings(patch)] = &sent[..] else {
        return Err(format!("{sent:?}").into());
    };
    let all = patch
        .network_preferences
        .as_ref()
        .ok_or("no network was changed")?;
    let limit = all.get("eth").and_then(|one| one.data_limit);
    check!(
        limit.is_some_and(|limit| limit.get() == 3 << 30),
        "{limit:?}"
    );
    let hidden = all.get("vm").is_some_and(|one| one.hidden.is_some());
    check!(hidden, "the other networks' settings were lost");
    rig.close()
}

pub async fn any_number_of_downloads_may_run_at_once(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-,").await?;
    let before = rig.desk(|desk| desk.settings().downloads_at_once.get());
    for _ in 0..5 {
        rig.click("more-at-once").await?;
    }
    let shown = format!("{} at once", before + 5);
    check!(rig.says(&shown)?, "not {shown}: {}", rig.told());
    rig.click("any-at-once").await?;
    check!(rig.says("No limit")?, "it isn't told: {}", rig.told());
    // Nothing is more than that.
    rig.click("more-at-once").await?;
    rig.commands();
    rig.click("save").await?;
    let sent = rig.commands();
    let [Command::UpdateSettings(patch)] = &sent[..] else {
        return Err(format!("not one change of the settings: {sent:?}").into());
    };
    check!(
        patch
            .downloads_at_once
            .is_some_and(|most| most.is_unlimited()),
        "it isn't without a limit: {patch:?}"
    );
    rig.close()
}

pub async fn settings_that_make_no_sense_cannot_be_saved(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("total-limit").await?;
    rig.click("amount-Limit total speed").await?;
    rig.key("ctrl-a").await?;
    rig.type_text("0").await?;
    let save = rig.node("Button", "Save")?.ok_or("no Save")?;
    check!(!save.clickable, "a limit of 0 can be saved");
    rig.key("enter").await?;
    check!(rig.commands().is_empty(), "Enter saves it");
    rig.click("total-limit").await?;
    // A schedule without a day.
    rig.click("page-Schedule").await?;
    rig.click("schedule-on").await?;
    for day in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"] {
        if rig.has("CheckBox", &full_name(day))?
            && rig
                .node("CheckBox", &full_name(day))?
                .is_some_and(|node| node.toggled.as_deref() == Some("True"))
        {
            rig.click(&format!("day-{day}")).await?;
        }
    }
    let save = rig.node("Button", "Save")?.ok_or("no Save")?;
    check!(!save.clickable, "a schedule without a day can be saved");
    check!(
        rig.says("Check schedule times")?,
        "it isn't said what is wrong"
    );
    rig.click("day-Tue").await?;
    let save = rig.node("Button", "Save")?.ok_or("no Save")?;
    check!(save.clickable, "a schedule of one day can't be saved");
    rig.close()
}

fn full_name(day: &str) -> String {
    let rest = match day {
        "Tue" => "sday",
        "Wed" => "nesday",
        "Thu" => "rsday",
        "Sat" => "urday",
        _ => "day",
    };
    format!("{day}{rest}")
}

pub async fn settings_that_are_refused_stay_open(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("total-limit").await?;
    rig.engine
        .refuse(Some(Error::other("The settings couldn’t be saved.")));
    rig.click("save").await?;
    check!(
        rig.says("The settings couldn’t be saved.")?,
        "it isn't told"
    );
    check!(
        rig.has("Button", "Save")?,
        "the settings close, and what was typed is lost"
    );
    rig.close()
}

/// Pretends to be Windows.
#[derive(Default)]
struct Pretend(Mutex<(Vec<Entry>, bool, u32)>);

impl Registration for Pretend {
    fn is_on(&self, entry: Entry) -> Result<bool, Error> {
        // Away from the window's thread, or a slow Windows would freeze it.
        let name = std::thread::current().name().map(str::to_owned);
        assert_ne!(
            name.as_deref(),
            Some("main"),
            "Windows is asked on the window's thread"
        );
        Ok(self.0.lock().unwrap().0.contains(&entry))
    }

    fn set(&self, entry: Entry, on: bool) -> Result<(), Error> {
        let mut held = self.0.lock().unwrap();
        if held.1 {
            return Err(Error::other("Windows said no."));
        }
        held.0.retain(|other| *other != entry);
        held.0.extend(on.then_some(entry));
        Ok(())
    }

    fn add_shortcut(&self) -> Result<(), Error> {
        self.0.lock().unwrap().2 += 1;
        Ok(())
    }
}

pub async fn windows_entries_change_at_once(cx: &mut AsyncApp) -> Outcome {
    let windows = Arc::new(Pretend::default());
    let state = scene::snapshot();
    let mut rig = Rig::open_with(state, (1280, 840), Some(windows.clone()), cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("page-Appearance & Windows").await?;
    let name = "Start Multi Streams when I sign in to Windows";
    let switch = rig
        .node("Switch", name)?
        .ok_or("no switch for starting with Windows")?;
    check!(
        switch.toggled.as_deref() == Some("False"),
        "it is on at first: {switch:?}"
    );
    rig.click("startup").await?;
    rig.wait(100).await;
    check!(
        windows.0.lock().unwrap().0 == [Entry::Startup],
        "Windows wasn't told"
    );
    let switch = rig.node("Switch", name)?.ok_or("the switch is gone")?;
    check!(
        switch.toggled.as_deref() == Some("True"),
        "it doesn't show: {switch:?}"
    );
    windows.0.lock().unwrap().1 = true;
    rig.click("open-links").await?;
    rig.wait(100).await;
    check!(rig.says("Windows said no.")?, "a refusal isn't told");
    let switch = rig
        .node("Switch", "Open multistreams:// links with this app")?
        .ok_or("no switch")?;
    check!(
        switch.toggled.as_deref() == Some("False"),
        "it shows as on: {switch:?}"
    );
    rig.close()
}

pub async fn the_look_is_chosen_and_kept(cx: &mut AsyncApp) -> Outcome {
    // Saved by an earlier run, it is on from the start.
    let mut state = scene::snapshot();
    state.settings.settings.look = NonZeroU8::new(2);
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    let on = rig.desk(multi_streams_app::desk::Desk::design);
    check!(on == Design::Switchboard, "it begins with {on:?}");
    rig.key("ctrl-,").await?;
    rig.click("page-Appearance & Windows").await?;
    for design in [Design::Skyline, Design::Harbour] {
        rig.commands();
        rig.click(&format!("look-{} {}", design.number(), design.name()))
            .await?;
        rig.wait(150).await;
        let on = rig.desk(multi_streams_app::desk::Desk::design);
        check!(on == design, "{on:?} is on, not {design:?}");
        let sent = rig.commands();
        let kept = matches!(&sent[..], [Command::UpdateSettings(patch)]
            if patch.look == Some(NonZeroU8::new(design.number())));
        check!(kept, "{design:?} isn't kept: {sent:?}");
    }
    rig.close()
}

pub async fn a_network_is_edited(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.click("networks-button").await?;
    rig.click("edit-Wi-Fi").await?;
    rig.wait(200).await;
    let focused = rig.focused()?;
    check!(
        focused.is_some_and(|name| name.contains("ame")),
        "it begins elsewhere"
    );
    rig.key("ctrl-a").await?;
    rig.type_text("Home").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    let [Command::UpdateSettings(patch)] = &sent[..] else {
        return Err(format!("{sent:?}").into());
    };
    let all = patch
        .network_preferences
        .as_ref()
        .ok_or("nothing was changed")?;
    let name = all.get("wifi").and_then(|one| one.custom_name.clone());
    check!(name.as_deref() == Some("Home"), "{name:?}");
    let limit = all.get("wifi").and_then(|one| one.speed_limit);
    check!(limit.is_some(), "its limit was lost");
    rig.close()
}

pub async fn a_broken_link_is_replaced(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(cx).await?;
    rig.desk
        .update(&mut rig.cx, |desk, cx| desk.show(id(5), cx));
    rig.settle().await;
    rig.click("do-Fix link").await?;
    rig.type_text("https://files.test/new.exe").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    let right = matches!(&sent[..], [Command::Relink { id: this, link, force: false }]
        if *this == id(5) && link.url == "https://files.test/new.exe");
    check!(right, "{sent:?}");
    rig.wait(300).await;
    check!(!rig.says("Paste a new link for")?, "the form stays open");
    rig.close()
}

pub async fn the_welcome_comes_first(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::snapshot();
    state.settings.settings.welcome_done = false;
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.engine.links(vec![pending(1, LINK)]);
    rig.wait(200).await;
    check!(rig.says("Anmol Kapil")?, "no welcome: {}", rig.told());
    check!(
        !rig.has("TextInput", "Link")?,
        "a link pushes in front of the welcome"
    );
    rig.key("escape").await?;
    rig.wait(300).await;
    if rig.says("Anmol Kapil")? {
        rig.click("start").await?;
        rig.wait(300).await;
    }
    let sent = rig.commands();
    let saved = sent.iter().any(
        |one| matches!(one, Command::UpdateSettings(patch) if patch.welcome_done == Some(true)),
    );
    check!(saved, "the welcome comes again next time: {sent:?}");
    check!(
        rig.has("TextInput", "Link")?,
        "the link that waited doesn't come after it"
    );
    let _ = Change::Links(Vec::new());
    rig.close()
}
