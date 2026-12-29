//! Downloads the browser hands over, sent as the extension sends them.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::num::NonZeroU64;
use std::thread::sleep;

use multi_streams_bridge::EXTENSION_ID;
use multi_streams_http::SameFile;
use multi_streams_types::engine::{BrowserAccess, PendingLink};
use multi_streams_types::fakes::ShellCall;
use multi_streams_types::state::{NetworkPreference, NetworkPreferences};
use multi_streams_types::transfer::HostAction;
use serde_json::{Value, json};

use super::*;

const COOKIE: &str = "c00kie-of-mine";

/// With a bridge, at any port that is free.
fn reachable() -> Rig {
    Rig {
        browser_ports: vec![0],
        ..Rig::new()
    }
}

fn port(app: &mut App) -> u16 {
    app.until("the bridge", |s| s.browser != BrowserAccess::Closed);
    match app.state().browser {
        BrowserAccess::Open { port } => port,
        other => panic!("{other:?}"),
    }
}

fn post(port: u16, path: &str, body: &Value) -> std::io::Result<(u16, Value)> {
    let body = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(PATIENCE))?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: chrome-extension://{EXTENSION_ID}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all((head + &body).as_bytes())?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let status = answer.split(' ').nth(1).and_then(|s| s.parse().ok());
    let status = status.ok_or(std::io::ErrorKind::UnexpectedEof)?;
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    Ok((status, serde_json::from_str(body).unwrap_or(Value::Null)))
}

fn offer(number: u32) -> Value {
    json!({
        "url": url(number),
        "browser": {
            "cookies": [{ "name": "id", "value": COOKIE, "domain": "127.0.0.1",
                "hostOnly": true, "path": "/", "secure": false }],
            "referer": "https://files.test/list",
            "name": "Chrome",
        },
        "pageUrl": "https://files.test/list",
    })
}

fn add(port: u16, offer: &Value) -> String {
    let (status, answer) = post(port, "/add", offer).unwrap();
    assert_eq!(status, 200, "{answer}");
    answer["token"].as_str().unwrap().to_owned()
}

fn confirm(port: u16, token: &str) -> u16 {
    let answer = post(port, "/confirm", &json!({ "token": token }));
    answer.map_or(0, |(status, _)| status)
}

fn hand_over(port: u16, offer: &Value) {
    assert_eq!(confirm(port, &add(port, offer)), 200);
}

fn refusal(port: u16, offer: &Value) -> String {
    let (status, answer) = post(port, "/add", offer).unwrap();
    assert_eq!(status, 422, "{answer}");
    answer["reason"].as_str().unwrap().to_owned()
}

/// Until it is finished or shows as the only one.
fn only_finished(app: &mut App) -> FinishedDownload {
    app.until("one finished", |s| s.history.len() == 1);
    app.state().history[0].clone()
}

fn only_link(app: &mut App) -> PendingLink {
    app.until("the link", |s| !s.links.is_empty());
    assert_eq!(app.state().links.len(), 1);
    app.state().links[0].clone()
}

fn switch(on: bool) -> SettingsPatch {
    SettingsPatch {
        start_from_browser: Some(on),
        ..SettingsPatch::default()
    }
}

/// Fails once two blocks of it are in.
fn failed_halfway(rig: &Rig, app: &mut App) -> DownloadId {
    rig.http.hold(Some(2));
    let id = app.start(rig.request(1));
    app.until_blocks(id, 2);
    rig.http.fail_next(HostAction::FailDownload {
        error: Error::other("gone"),
        discard: false,
    });
    rig.http.hold(None);
    app.until_status(id, |s| matches!(s, DownloadStatus::Failed { .. }));
    app.settle();
    rig.http.take_calls();
    id
}

// --- starting by itself -------------------------------------------------------------------------

#[test]
fn a_download_from_the_browser_starts_by_itself_as_the_form_would_start_it() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let token = add(port, &offer(1));
    // Not before the browser has let go of it.
    app.settle();
    assert!(app.state().downloads.is_empty() && app.state().links.is_empty());
    rig.http.hold(Some(0));
    assert_eq!(confirm(port, &token), 200);
    app.until("it", |s| s.downloads.len() == 1);
    let download = app.state().downloads[0].clone();
    assert!(is_on(&download, "Wi-Fi") && is_on(&download, "Ethernet"));
    let Transfer::Http(http) = &download.transfer else {
        panic!("not HTTP");
    };
    assert_eq!(http.details.streams_per_network, Some(Streams::Auto));
    assert_eq!(http.details.from_browser.as_deref(), Some("Chrome"));
    rig.http.hold(None);
    app.until_finished(download.id());
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
    // Looked at once: some links work only once.
    assert_eq!(rig.http.take_looks(), [(url(1), true)]);
    // And at no time was there anything to ask the user, or to tell.
    assert!(app.state().links.is_empty() && app.state().notices.is_empty());
    // Asked again, as when the answer got lost, it says the same and starts nothing.
    assert_eq!(confirm(port, &token), 200);
    app.settle();
    assert_eq!(app.state().downloads.len() + app.state().history.len(), 1);
}

#[test]
fn a_name_that_explorer_would_act_on_is_made_harmless() {
    for (name, saved) in [
        ("movie.lnk", "movie.lnk.download"),
        ("x.library-ms", "x.library-ms.download"),
        ("x.searchConnector-ms", "x.searchConnector-ms.download"),
        ("desktop.ini", "_desktop.ini"),
        ("plain.zip", "plain.zip"),
    ] {
        let rig = reachable();
        let mut app = rig.start();
        let port = port(&mut app);
        let mut named = offer(1);
        named["fileName"] = json!(name);
        hand_over(port, &named);
        assert_eq!(only_finished(&mut app).info.file_name, saved);
        assert_eq!(names_in(&rig.out()), [saved]);
    }
}

#[test]
fn it_goes_to_the_folder_and_over_the_networks_that_are_set() {
    let rig = reachable();
    let folder = rig.out().join("from the browser");
    let mut app = rig.start();
    let port = port(&mut app);
    let off = NetworkPreference {
        off: true,
        ..NetworkPreference::default()
    };
    app.set(SettingsPatch {
        default_destination_dir: Some(Some(folder.clone())),
        destination_dir: Some(Some(rig.out().join("last"))),
        network_preferences: Some(NetworkPreferences::from([("Wi-Fi".into(), off.clone())])),
        ..SettingsPatch::default()
    });
    let mut named = offer(1);
    named["fileName"] = json!("Von der Seite: Größe.zip");
    rig.http.hold(Some(0));
    hand_over(port, &named);
    app.until("it", |s| s.downloads.len() == 1);
    let download = app.state().downloads[0].clone();
    assert!(!is_on(&download, "Wi-Fi") && is_on(&download, "Ethernet"));
    rig.http.hold(None);
    let finished = only_finished(&mut app);
    let path = finished.info.destination_path.clone().unwrap();
    assert_eq!(path.parent(), Some(&*folder));
    assert!(finished.info.file_name.ends_with("Größe.zip"));

    // With all of them off, one takes part all the same.
    let ethernet = off.clone();
    app.set(SettingsPatch {
        network_preferences: Some(NetworkPreferences::from([
            ("Wi-Fi".into(), off),
            ("Ethernet".into(), ethernet),
        ])),
        ..SettingsPatch::default()
    });
    hand_over(port, &offer(2));
    app.until("the second", |s| s.history.len() == 2);
}

#[test]
fn a_file_that_comes_in_one_go_takes_one_network() {
    let rig = reachable();
    let whole = Probe {
        supports_ranges: false,
        final_url: "http://127.0.0.1/signed?once".into(),
        ..probe(1, SIZE)
    };
    rig.http.set_probe(&url(1), Ok(whole));
    let mut app = rig.start();
    let port = port(&mut app);
    rig.http.hold(Some(0));
    hand_over(port, &offer(1));
    app.until("it", |s| s.downloads.len() == 1);
    let download = app.state().downloads[0].clone();
    let on = (download.info.networks.iter()).filter(|network| network.is_enabled());
    assert_eq!(on.count(), 1);
    assert_eq!(download.info.url, "http://127.0.0.1/signed?once");
    let Transfer::Http(http) = &download.transfer else {
        panic!("not HTTP");
    };
    assert_eq!(http.details.requested_url, Some(url(1)));
    assert_eq!(http.details.streams_per_network, None);
}

#[test]
fn many_links_at_once_all_come_and_wait_their_turn() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.at_once(2);
    rig.http.hold(Some(0));
    let hands: Vec<_> = (0..36)
        .map(|n| std::thread::spawn(move || hand_over(port, &offer(n % 12))))
        .collect();
    for hand in hands {
        hand.join().unwrap();
    }
    app.until("all of them", |s| s.downloads.len() == 36);
    let running = |s: &Snapshot| {
        let is_running = |d: &&Download| d.info.status == DownloadStatus::Downloading;
        s.downloads.iter().filter(is_running).count()
    };
    assert_eq!(running(app.state()), 2);
    rig.http.hold(None);
    app.until("the end of all", |s| s.history.len() == 36);
    assert_eq!(names_in(&rig.out()).len(), 36);
}

#[test]
fn outside_the_schedule_it_waits_in_the_queue() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.set(super::queue::schedule(1, 2));
    hand_over(port, &offer(1));
    app.until("it", |s| s.downloads.len() == 1);
    let status = &app.state().downloads[0].info.status;
    assert!(
        matches!(status, DownloadStatus::Queued { .. }),
        "{status:?}"
    );
}

// --- when it can't ------------------------------------------------------------------------------

#[test]
fn a_link_that_cant_start_waits_with_the_reason_and_what_was_found() {
    let rig = reachable();
    rig.http.set_probe(&url(1), Ok(probe(1, 1 << 60)));
    let mut app = rig.start();
    let port = port(&mut app);
    hand_over(port, &offer(1));
    let link = only_link(&mut app);
    let problem = link.problem.unwrap();
    assert!(problem.user_text().contains("disk space"), "{problem:?}");
    assert_eq!(link.url, url(1));
    assert_eq!(link.from_browser.as_deref(), Some("Chrome"));
    assert_eq!(link.signed_in_to.as_deref(), Some("files.test"));
    let found = link.probe.unwrap();
    assert_eq!(found, probe(1, 1 << 60));
    assert!(app.state().downloads.is_empty());
    assert_eq!(names_in(&rig.out()), [""; 0]);
    // The user makes room, so to speak, and presses the form's button.
    let mut request = rig.request(1);
    request.total_bytes = SIZE;
    let id = app.wait(app.engine.start(request, Some(link.id))).unwrap();
    let finished = app.until_finished(id);
    let multi_streams_types::state::Details::Http(details) = &finished.details else {
        panic!("not HTTP");
    };
    // The engine added the sign-in, which the window never had.
    assert_eq!(details.from_browser.as_deref(), Some("Chrome"));
    assert!(app.state().links.is_empty());
    assert_eq!(rig.http.take_looks().len(), 1);
    let again = app.wait(app.engine.start(rig.request(1), Some(link.id)));
    assert!(again.is_err(), "the link is gone");
}

#[test]
fn a_missing_drive_or_network_keeps_the_link_too() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let file = rig.out().join("in the way");
    fs::write(&file, "").unwrap();
    app.set(SettingsPatch {
        default_destination_dir: Some(Some(file.join("folder"))),
        ..SettingsPatch::default()
    });
    hand_over(port, &offer(1));
    let link = only_link(&mut app);
    assert!(link.problem.is_some());
    app.done(Command::DismissLink(link.id));
    app.until("none", |s| s.links.is_empty());

    app.set(SettingsPatch {
        default_destination_dir: Some(None),
        ..SettingsPatch::default()
    });
    rig.networks.set(Vec::new());
    app.done(Command::RefreshNetworks);
    hand_over(port, &offer(1));
    let problem = only_link(&mut app).problem.unwrap();
    assert!(problem.user_text().contains("network"), "{problem:?}");
    // A second one is shown beside it.
    hand_over(port, &offer(2));
    app.until("both", |s| s.links.len() == 2);
}

#[test]
fn a_network_without_data_left_is_not_used() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let used_up = NetworkPreference {
        data_limit: NonZeroU64::new(1),
        ..NetworkPreference::default()
    };
    app.set(SettingsPatch {
        network_preferences: Some(NetworkPreferences::from([("Wi-Fi".into(), used_up)])),
        ..SettingsPatch::default()
    });
    let limits = rig.limits.lock().unwrap().clone().unwrap();
    limits.take(&"Wi-Fi".into(), 10);
    rig.http.hold(Some(0));
    hand_over(port, &offer(1));
    app.until("it", |s| s.downloads.len() == 1);
    let download = app.state().downloads[0].clone();
    assert!(!is_on(&download, "Wi-Fi") && is_on(&download, "Ethernet"));
}

#[test]
fn with_starting_switched_off_the_link_waits_for_the_user() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.set(switch(false));
    hand_over(port, &offer(1));
    let link = only_link(&mut app);
    assert_eq!(link.problem, None);
    assert_eq!(link.probe, Some(probe(1, SIZE)));
    assert!(app.state().downloads.is_empty());
    // One without a sign-in says so.
    hand_over(port, &json!({ "url": url(2) }));
    app.until("both", |s| s.links.len() == 2);
    let plain = &app.state().links[1];
    assert_eq!((&plain.from_browser, &plain.signed_in_to), (&None, &None));
}

#[test]
fn a_link_that_waits_is_still_there_after_a_restart_with_its_sign_in() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.set(switch(false));
    hand_over(port, &offer(1));
    hand_over(port, &offer(2));
    // On the disk by the time the browser hears that it is safe, so a crash would not lose it.
    let saved = fs::read_to_string(rig.data().join("waiting.json")).unwrap();
    assert_eq!(saved.matches("fake:").count(), 2);
    app.until("both", |s| s.links.len() == 2);
    let before = app.state().links.clone();
    app.quit();

    let mut app = rig.start();
    assert!(app.state().links == before);
    app.done(Command::DismissLink(before[1].id));
    let id = app
        .wait(app.engine.start(rig.request(1), Some(before[0].id)))
        .unwrap();
    let finished = app.until_finished(id);
    let multi_streams_types::state::Details::Http(details) = &finished.details else {
        panic!("not HTTP");
    };
    assert_eq!(details.from_browser.as_deref(), Some("Chrome"));
    app.quit();
    assert!(rig.start().state().links.is_empty());
}

#[test]
fn without_its_settings_nothing_starts_until_the_user_has_seen_to_them() {
    for by_dismissing in [false, true] {
        let rig = reachable();
        fs::create_dir_all(rig.data()).unwrap();
        fs::write(rig.data().join("app-settings.json"), "{ damaged").unwrap();
        // At the launches after that one too, and though the app saves something by itself.
        for launch in 1..=2 {
            let mut app = rig.start();
            assert_eq!(app.state().notices.len(), 1);
            let port = port(&mut app);
            hand_over(port, &offer(launch));
            app.until("the link", |s| s.links.len() == launch as usize);
            let problem = app.state().links.last().unwrap().problem.clone().unwrap();
            assert!(problem.user_text().contains("settings"));
            assert!(app.state().downloads.is_empty() && app.state().history.is_empty());
            app.until("the extension to be noted", Snapshot::stays_for_browser);
            app.quit();
        }
        let mut app = rig.start();
        let first = port(&mut app);
        if by_dismissing {
            let notice = app.state().notices[0].id;
            app.done(Command::DismissNotice(notice));
        } else {
            app.set(SettingsPatch {
                were_lost: Some(false),
                ..SettingsPatch::default()
            });
        }
        // At once, and for good.
        hand_over(first, &offer(3));
        app.until("one finished", |s| s.history.len() == 1);
        app.quit();
        let mut app = rig.start();
        assert!(app.state().notices.is_empty());
        let port = port(&mut app);
        hand_over(port, &offer(4));
        app.until("two finished", |s| s.history.len() == 2);
        assert_eq!(app.state().links.len(), 2);
    }
}

// --- before the browser lets go -----------------------------------------------------------------

#[test]
fn a_refused_link_stays_with_the_browser_and_says_why() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    assert!(!refusal(port, &json!({ "url": "http://127.0.0.1/none" })).is_empty());
    let mut small = offer(1);
    small["minBytes"] = json!(SIZE + 1);
    assert!(refusal(port, &small).contains("smaller"));
    small["minBytes"] = json!(SIZE);
    add(port, &small);
    // Of a size nobody knows it can't be said.
    rig.http.set_probe(
        &url(2),
        Ok(Probe {
            total_bytes: None,
            ..probe(2, 0)
        }),
    );
    add(port, &json!({ "url": url(2), "minBytes": 5000 }));
    app.settle();
    assert!(app.state().downloads.is_empty() && app.state().links.is_empty());
}

#[test]
fn what_the_browser_asks_the_user_about_stays_there() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    for name in ["version.dll", "Version.DLL", "version.dll. ."] {
        let mut named = offer(1);
        named["fileName"] = json!(name);
        assert!(refusal(port, &named).contains("asks you"), "{name}");
    }
    // The server's own name for it, where the browser gives none.
    let library = Probe {
        suggested_file_name: "version.dll".into(),
        ..probe(2, SIZE)
    };
    rig.http.set_probe(&url(2), Ok(library));
    assert!(refusal(port, &offer(2)).contains("asks you"));
}

#[test]
fn a_file_that_isnt_the_one_the_browser_has_stays_there() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let of_kind = |kind: &str, size| Probe {
        content_type: Some(kind.into()),
        total_bytes: size,
        ..probe(1, 0)
    };
    let page = || of_kind("Text/HTML; charset=utf-8", None);
    let zip = || of_kind("application/zip", Some(5000));
    for (found, browsers, is_other) in [
        (page(), json!({ "mimeType": "application/zip" }), true),
        (
            page(),
            json!({ "mimeType": "application/zip", "totalBytes": 51 }),
            true,
        ),
        (page(), json!({ "fileName": "a.zip" }), true),
        (
            of_kind("application/xhtml+xml", None),
            json!({ "mimeType": "application/zip" }),
            true,
        ),
        (page(), json!({ "mimeType": "text/html" }), false),
        (page(), json!({ "fileName": "a.HTML" }), false),
        // From the menu.
        (page(), json!({}), false),
        (
            zip(),
            json!({ "mimeType": "application/zip", "totalBytes": 5001 }),
            true,
        ),
        (
            zip(),
            json!({ "mimeType": "application/zip", "totalBytes": 5000 }),
            false,
        ),
        (
            zip(),
            json!({ "mimeType": "application/octet-stream" }),
            false,
        ),
        (
            of_kind("application/zip", None),
            json!({ "totalBytes": 5000 }),
            false,
        ),
    ] {
        rig.http.set_probe(&url(1), Ok(found));
        let mut offer = offer(1);
        let more = browsers.as_object().unwrap().clone();
        offer.as_object_mut().unwrap().extend(more);
        let (status, answer) = post(port, "/add", &offer).unwrap();
        assert_eq!(status == 422, is_other, "{browsers}: {answer}");
    }
}

#[test]
fn a_look_without_end_is_given_up_and_changes_nothing() {
    let mut rig = reachable();
    rig.timings.browser.look = Duration::from_millis(200);
    let mut app = rig.start();
    let port = port(&mut app);
    rig.http.stall_looks(true);
    assert!(refusal(port, &offer(1)).contains("too long"));
    rig.http.stall_looks(false);
    hand_over(port, &offer(1));
    only_finished(&mut app);
}

// --- a failed download of the same file ---------------------------------------------------------

#[test]
fn a_failed_download_goes_on_with_the_link_if_its_bytes_are_the_same() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let id = failed_halfway(&rig, &mut app);
    hand_over(port, &offer(1));
    app.until_finished(id);
    assert_eq!(app.state().history.len(), 1);
    assert!(app.state().downloads.is_empty());
    assert_whole(&rig.out().join("file-1.bin"), SIZE);
    let calls = rig.http.take_calls();
    assert!(calls.iter().any(|call| call.starts_with("same_file")));
    // Neither for this was it looked at twice.
    assert_eq!(rig.http.take_looks().len(), 1);
}

#[test]
fn a_file_that_isnt_proven_the_same_is_a_download_of_its_own() {
    for same in [
        SameFile::Different,
        SameFile::Unknown(Error::other("no answer")),
    ] {
        let rig = reachable();
        let mut app = rig.start();
        let port = port(&mut app);
        let id = failed_halfway(&rig, &mut app);
        rig.http.set_same_file(same);
        hand_over(port, &offer(1));
        let new = only_finished(&mut app);
        assert_ne!(new.info.id, id);
        let status = &app.download(id).info.status;
        assert!(
            matches!(status, DownloadStatus::Failed { .. }),
            "{status:?}"
        );
        assert_eq!(app.state().links.len(), 0);
    }
}

#[test]
fn the_form_can_give_a_waiting_link_to_a_failed_download() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.set(switch(false));
    let id = failed_halfway(&rig, &mut app);
    hand_over(port, &offer(1));
    let link = only_link(&mut app);
    assert_eq!(link.failed_match, Some(id));
    let link = link.id;
    rig.http.set_same_file(SameFile::Different);
    let resume = Command::ResumeFromLink { link, id };
    assert!(app.send(resume.clone()).is_err());
    app.catch_up();
    assert_eq!(app.state().links.len(), 1, "it is still there to download");
    rig.http.set_same_file(SameFile::Same);
    app.done(resume.clone());
    app.until_finished(id);
    app.until("no link", |s| s.links.is_empty());
    assert_eq!(rig.http.take_looks().len(), 1);
    assert!(app.send(resume).is_err());
    // A magnet link was never looked at, so there is nothing to go on with.
    let magnet = multi_streams_types::engine::OfferedLink("magnet:?xt=1".into());
    let Ok(Reply::Offered(Some(link))) = app.send(Command::OfferLink(magnet)) else {
        panic!("not taken");
    };
    assert!(app.send(Command::ResumeFromLink { link, id }).is_err());
}

// --- the settings and the end -------------------------------------------------------------------

#[test]
fn that_there_is_an_extension_is_remembered() {
    let rig = reachable();
    let mut app = rig.start();
    let first = port(&mut app);
    assert!(!app.state().stays_for_browser());
    add(first, &offer(1));
    app.until("that it is known", Snapshot::stays_for_browser);
    app.quit();
    let mut app = rig.start();
    port(&mut app);
    assert!(app.state().stays_for_browser());
}

#[test]
fn ports_that_are_all_taken_show_and_are_tried_again() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut rig = reachable();
    rig.browser_ports = vec![taken.local_addr().unwrap().port()];
    let mut app = rig.start();
    app.until("that", |s| s.browser == BrowserAccess::PortsTaken);
    app.start(rig.request(1));
    drop(taken);
    app.until("the bridge", |s| {
        matches!(s.browser, BrowserAccess::Open { .. })
    });
    app.quit();
    let log = rig.log();
    assert_eq!(log.matches("are taken").count(), 1, "{log}");
}

#[test]
fn a_link_confirmed_as_the_app_quits_is_saved_or_goes_back() {
    // The end comes at another moment each time.
    for delay in 0..25 {
        let rig = reachable();
        let mut app = rig.start();
        let port = port(&mut app);
        let token = add(port, &offer(1));
        let hand = std::thread::spawn(move || confirm(port, &token));
        sleep(Duration::from_micros(delay * 400));
        app.quit();
        let is_confirmed = hand.join().unwrap() == 200;
        let app = rig.start();
        let state = app.state();
        let there = state.downloads.len() + state.history.len() + state.links.len();
        // Never neither. If the answer was cut off the browser may have it too.
        assert!(there == 1 || !is_confirmed, "after {delay}");
        assert!(there <= 1);
    }
}

#[test]
fn one_that_takes_long_to_start_isnt_lost_when_the_app_quits() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    rig.connector.hesitate(Duration::from_secs(8));
    let token = add(port, &offer(1));
    let began = Instant::now();
    assert_eq!(confirm(port, &token), 200);
    assert!(began.elapsed() < Duration::from_millis(1500), "it waited");
    // It is no matter of the user's as long as it may still start.
    app.settle();
    assert!(app.state().links.is_empty());
    app.quit();
    rig.connector.hesitate(Duration::ZERO);

    let mut app = rig.start();
    assert!(app.state().downloads.is_empty());
    let link = only_link(&mut app);
    let problem = link.problem.unwrap();
    assert!(problem.user_text().contains("closed before"), "{problem:?}");
    let id = app
        .wait(app.engine.start(rig.request(1), Some(link.id)))
        .unwrap();
    app.until_finished(id);
    app.quit();
    assert!(rig.start().state().links.is_empty());
}

#[test]
fn without_a_way_to_save_the_link_the_answer_waits_for_the_download() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    rig.secrets.refuse(true);
    rig.connector.hesitate(Duration::from_millis(500));
    let began = Instant::now();
    hand_over(port, &offer(1));
    assert!(began.elapsed() >= Duration::from_millis(500));
    only_finished(&mut app);
}

#[test]
fn a_browser_that_asks_as_the_app_quits_keeps_its_download() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    let token = add(port, &offer(1));
    rig.http.stall_looks(true);
    let hand = std::thread::spawn(move || post(port, "/add", &offer(2)));
    while !(rig.http.take_looks().iter()).any(|(link, _)| *link == url(2)) {
        sleep(Duration::from_millis(2));
    }
    app.quit();
    let answer = hand.join().unwrap();
    assert!(answer.is_err() || answer.unwrap().0 == 422);
    assert_ne!(confirm(port, &token), 200);
    let app = rig.start();
    assert!(app.state().downloads.is_empty() && app.state().history.is_empty());
}

// --- secrets ------------------------------------------------------------------------------------

#[test]
fn the_cookies_are_in_no_state_no_log_and_no_file() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    app.set(switch(false));
    hand_over(port, &offer(1));
    only_link(&mut app);
    app.set(switch(true));
    rig.http.set_probe(&url(3), Ok(probe(3, 1 << 60)));
    hand_over(port, &offer(3));
    app.until("the second link", |s| s.links.len() == 2);
    rig.http.hold(Some(0));
    hand_over(port, &offer(2));
    app.until("a download", |s| s.downloads.len() == 1);
    app.settle();
    let shown = format!("{:?}", app.state());
    assert!(!shown.contains(COOKIE));
    for link in &app.state().links {
        assert!(!format!("{:?}", link.probe).contains(COOKIE));
        assert!(!link.url.contains(COOKIE));
    }
    app.quit();
    let mut folders = vec![rig.data()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let held = fs::read(&path).unwrap();
                let held = String::from_utf8_lossy(&held);
                assert!(!held.contains(COOKIE), "{}", path.display());
            }
        }
    }
    let log = rig.log();
    assert!(!log.contains("SECRET"), "{log}");
}

#[test]
fn nothing_is_said_on_the_desktop() {
    let rig = reachable();
    let mut app = rig.start();
    let port = port(&mut app);
    rig.http.hold(Some(0));
    hand_over(port, &offer(1));
    app.until("it", |s| s.downloads.len() == 1);
    app.settle();
    let calls = rig.shell.take_calls();
    let is_toast = |call: &ShellCall| matches!(call, ShellCall::Toast(_));
    assert!(!calls.iter().any(is_toast), "{calls:?}");
}
