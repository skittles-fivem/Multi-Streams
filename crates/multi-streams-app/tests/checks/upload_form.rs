//! What a review of the upload window found: each check fails without its mending.

use std::time::{Duration, Instant};

use gpui_kit::{AsyncApp, px};
use multi_streams_app::actions::Action;
use multi_streams_app::look::Design;
use multi_streams_types::engine::{Command, ServersCommand};
use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::ids::DownloadId;
use multi_streams_types::state::{DownloadStatus, NetworkStatus, StreamStatus, Transfer};
use multi_streams_types::upload::{DataPorts, Leftover};

use super::check;
use super::looks::picture;
use super::uploads::drop_files;
use crate::support::rig::{Outcome, Rig};
use crate::support::scene::{self, id, remote, server_id};

const FILE: &str = r"C:\Mine\game.pkg";
const FOLDER: &str = r"C:\Mine\pack";
const SIZES: [(i32, i32); 2] = [(1280, 840), (720, 620)];

/// Whether a part is above the buttons at the end of the form. The rig finds and clicks parts that
/// are scrolled away too, which nobody else can.
fn is_shown(rig: &mut Rig, part: &str) -> Outcome<bool> {
    let place = rig.place(part)?.ok_or_else(|| format!("no {part}"))?;
    let buttons = rig.place("cancel")?.ok_or("no buttons")?;
    Ok(place.bottom() <= buttons.top())
}

fn run(rig: &mut Rig, action: Action, of: DownloadId) {
    let (desk, inner) = (rig.desk.clone(), rig.cx.clone());
    inner.update(|cx| desk.update(cx, |desk, cx| desk.run(action, vec![of], cx)));
}

/// How often it is said.
fn count(rig: &mut Rig, words: &str) -> Outcome<usize> {
    let nodes = rig.tree()?.into_iter();
    let labels = nodes.filter_map(|node| node.label);
    Ok(labels.filter(|label| label.contains(words)).count())
}

async fn replace(rig: &mut Rig, field: &str, text: &str) -> Outcome {
    rig.tab_to(field).await?;
    rig.key("ctrl-a").await?;
    rig.type_text(text).await
}

pub async fn what_upload_asks_is_never_scrolled_away(cx: &mut AsyncApp) -> Outcome {
    for size in SIZES {
        let mut rig = Rig::open(scene::snapshot(), size, cx).await?;
        for design in Design::ALL {
            rig.wear(design, false);
            rig.settle().await;
            rig.engine.miss_folders(true);
            drop_files(&mut rig, &[FILE]).await?;
            rig.tab_to("Server address").await?;
            rig.type_text("192.168.1.50").await?;
            rig.commands();
            rig.click("upload").await?;
            rig.wait(200).await;
            check!(rig.says("isn’t on the server")?, "{}", rig.told());
            check!(
                is_shown(&mut rig, "make-folder")?,
                "{design:?} {size:?}: the question is out of sight: {:?}",
                rig.place("make-folder")?
            );
            let bottom = rig.place("upload")?.ok_or("no button")?.bottom();
            check!(bottom <= px(size.1 as f32), "{size:?}: {bottom:?}");
            picture(&mut rig, &format!("missing-{}-{}", design.number(), size.0)).await?;
            rig.key("escape").await?;
            rig.wait(300).await;
        }
        rig.close()?;
    }
    Ok(())
}

pub async fn the_forms_follow_the_keyboard(cx: &mut AsyncApp) -> Outcome {
    for size in SIZES {
        let mut rig = Rig::open(scene::with_uploads(), size, cx).await?;
        for design in Design::ALL {
            rig.wear(design, false);
            rig.settle().await;
            drop_files(&mut rig, &[FILE, FOLDER]).await?;
            // The longest form: with the fields of a server.
            rig.click("edit-server").await?;
            rig.wait(100).await;
            // Those of the kit, and our own rows of choices.
            for (name, part) in [
                ("If the name is taken", "if-exists-Ask"),
                ("Files at the same time", "files-at-once-1"),
                ("Check the whole file afterwards", "check-whole"),
                ("Use Wi-Fi", "over-Wi-Fi"),
            ] {
                rig.tab_to(name).await?;
                check!(
                    is_shown(&mut rig, part)?,
                    "{design:?} {size:?}: {name} has the keyboard out of sight"
                );
            }
            picture(&mut rig, &format!("bottom-{}-{}", design.number(), size.0)).await?;
            // And up again.
            rig.tab_to("Add files").await?;
            let top = rig.place("add-files")?.ok_or("no Add files")?.top();
            check!(
                top > px(60.),
                "{design:?} {size:?}: it stays below: {top:?}"
            );
            rig.key("escape").await?;
            rig.wait(300).await;
        }
        // The other forms that scroll do so, too.
        rig.key("ctrl-n").await?;
        rig.wait(300).await;
        rig.type_text("https://example.test/a.iso").await?;
        rig.wait(400).await;
        rig.tab_to("Streams per network").await?;
        check!(
            is_shown(&mut rig, "new-streams-Auto")?,
            "{size:?}: New download doesn’t follow"
        );
        rig.close()?;
    }
    Ok(())
}

pub async fn the_form_shows_that_it_goes_on(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    let buttons = rig.place("cancel")?.ok_or("no buttons")?;
    check!(
        buttons.top() > px(640.),
        "room is left unused below: {:?}",
        buttons.top()
    );
    rig.close()?;

    let mut rig = Rig::open(scene::snapshot(), SIZES[1], cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    let (last, end) = (rig.place("over-Ethernet")?, rig.place("cancel")?);
    check!(
        !is_shown(&mut rig, "over-Ethernet")?,
        "all of it fits: {last:?} {end:?}"
    );
    // Nobody has scrolled or moved the mouse, and still there is a bar at the right edge.
    rig.wait(2_600).await;
    let right = rig.place("upload")?.ok_or("no button")?.right();
    let field = rig.place("add-files")?.ok_or("no field")?;
    let drawn = rig.picture().await?;
    let scale = rig.hwnd.dpi() as f32 / 96.;
    let y = field.center().y.as_f32() * scale;
    let at = |x: f32| (x * scale) as usize;
    let edge = at(right.as_f32() - 13.)..at(right.as_f32());
    let mut colours: Vec<u32> = edge.map(|x| drawn.at(x, y as usize)).collect();
    colours.sort_unstable();
    colours.dedup();
    check!(colours.len() > 1, "no scroll bar: {colours:x?}");
    rig.close()
}

pub async fn why_a_server_was_not_reached_is_said_and_it_is_not_kept(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.tab_to("Server address").await?;
    rig.type_text("192.168.1.50").await?;
    rig.commands();
    for (kind, words) in [
        (
            ErrorKind::ConnectionRefused,
            "Nothing answers on port 2121 of 192.168.1.50. Is the FTP server running, and is the \
             port right? (ftpsrv 2121, etaHEN 1337)",
        ),
        (ErrorKind::HostNotFound, "There is no 192.168.1.50"),
        (ErrorKind::ConnectionTimedOut, "doesn’t answer on port 2121"),
    ] {
        rig.engine.be_unreachable(Some(Error::new(kind, "x")));
        rig.click("connect").await?;
        rig.settle().await;
        check!(rig.says(words)?, "{kind:?}: {}", rig.told());
    }
    let sent = rig.commands();
    let is_kept = |one: &Command| !matches!(one, Command::Servers(ServersCommand::Connect { .. }));
    check!(!sent.iter().any(is_kept), "{sent:?}");
    // A mistake in the address is told once.
    replace(&mut rig, "Server port", "99999").await?;
    let told = count(&mut rig, "The port is a number from 1 to 65535.")?;
    check!(told == 1, "told {told} times");
    rig.commands();
    rig.click("upload").await?;
    check!(rig.commands().is_empty(), "started with a wrong port");
    rig.close()
}

pub async fn a_saved_server_is_corrected_in_the_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("edit-server").await?;
    rig.wait(100).await;
    let at = rig.focused()?;
    check!(at.as_deref() == Some("Server address"), "{at:?}");
    rig.key("ctrl-a").await?;
    rig.type_text("192.168.1.99").await?;
    check!(rig.says("game.pkg")?, "the file is gone");
    rig.commands();
    rig.click("connect").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Servers(ServersCommand::Connect { id: Some(of), draft })]
            if *of == server_id(1) && draft.address.host == "192.168.1.99"
                && draft.name == "PS5"),
        "{sent:?}"
    );
    rig.key("escape").await?;
    rig.wait(300).await;

    // One typed anew that is there already isn't saved a second time.
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("server").await?;
    rig.wait(200).await;
    for _ in 0..3 {
        rig.key("down").await?;
    }
    rig.key("enter").await?;
    rig.wait(300).await;
    let at = rig.focused()?;
    check!(at.as_deref() == Some("Server address"), "{at:?}");
    rig.type_text("192.168.1.50").await?;
    rig.commands();
    rig.click("connect").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Servers(ServersCommand::Connect { id: Some(of), draft })]
            if *of == server_id(1) && draft.name == "PS5"),
        "{sent:?}"
    );
    rig.close()
}

pub async fn an_upload_without_a_connection_says_so(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    let at = state.downloads.iter().position(|held| held.id() == id(31));
    let held = &mut state.downloads[at.ok_or("no upload")?];
    held.info.speed = 0.0;
    held.info.networks[0].status = NetworkStatus::Unreachable;
    scene::details_of(held).files[0].old_writer = Some(DataPorts {
        local: 1,
        remote: 2,
    });
    if let Transfer::Upload(upload) = &mut held.transfer {
        upload.streams[0].status = StreamStatus::Retrying;
    }
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    rig.click("row-game-part-1.pkg").await?;
    check!(
        rig.says("game-part-1.pkg, Connecting, Can’t reach 127.0.0.1. Trying again · ")?,
        "the list keeps it to itself: {}",
        rig.told()
    );
    check!(
        rig.says("Can’t reach 127.0.0.1. Trying again. Is it on, and is its FTP server running?")?,
        "the details keep it to themselves: {}",
        rig.told()
    );
    picture(&mut rig, "away").await?;
    rig.close()
}

pub async fn what_a_failed_upload_left_can_be_deleted(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    let last = state.downloads.len() - 1;
    let mut full = scene::uploading(34, "full.pkg", 0.4);
    let partial = scene::details_of(&mut full).files[0]
        .partial_path()
        .ok_or("no unfinished file")?
        .to_string();
    state.downloads[last] = scene::quiet(
        full,
        DownloadStatus::Failed {
            error: Error::remote_full("127.0.0.1"),
            resumable: true,
        },
    );
    let mut rig = Rig::open(state, (1280, 840), cx).await?;
    run(&mut rig, Action::Remove, id(34));
    rig.wait(300).await;
    check!(
        rig.says(&partial)?,
        "nobody says that it is there: {}",
        rig.told()
    );
    rig.key("escape").await?;
    rig.wait(300).await;
    rig.commands();
    run(&mut rig, Action::StopUpload, id(34));
    rig.wait(300).await;
    check!(
        rig.says("Give up the upload of full.pkg?")? && rig.says(&partial)?,
        "{}",
        rig.told()
    );
    picture(&mut rig, "give-up").await?;
    rig.click("stop-delete").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::StopUpload { id: of, leftover: Leftover::Delete }]
            if *of == id(34)),
        "{sent:?}"
    );
    rig.close()
}

pub async fn thousands_of_files_do_not_hold_the_window_up(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    let paths: Vec<String> = (0..12_000)
        .map(|at| format!(r"C:\Mine\a folder with a long name\file-{at:05}.bin"))
        .collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let begun = Instant::now();
    drop_files(&mut rig, &paths).await?;
    rig.settle().await;
    let took = begun.elapsed();
    println!("    12,000 files took {took:?}");
    check!(rig.says("Together 12,000 files")?, "not all are read");
    // Each compared with each took 16 times what 3,000 did: over 8 seconds.
    check!(took < Duration::from_secs(4), "it took {took:?}");
    rig.close()?;

    // The list of a folder's files is put in order beside the window.
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    rig.engine.plan_files(200_000);
    run(&mut rig, Action::ShowFiles, id(33));
    let (mut longest, begun) = (Duration::ZERO, Instant::now());
    while rig.place("file-0")?.is_none() {
        check!(begun.elapsed() < Duration::from_secs(60), "no list");
        let turn = Instant::now();
        rig.sleep(5).await;
        longest = longest.max(turn.elapsed());
    }
    let all = begun.elapsed();
    println!("    200,000 names took {all:?}, the window stood still for {longest:?}");
    check!(
        longest < Duration::from_millis(400),
        "the window stood still for {longest:?} of {all:?}"
    );
    rig.close()
}

pub async fn the_lists_of_files_fit_a_low_window(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::with_uploads(), (720, 440), cx).await?;
    let height = rig.with(|window, _| window.viewport_size().height)?;
    check!(height <= px(441.), "it is {height:?} high");
    let is_there = |rig: &mut Rig, part: &str| -> Outcome {
        let place = rig.place(part)?.ok_or_else(|| format!("no {part}"))?;
        check!(place.bottom() <= height, "{part} is at {place:?}");
        Ok(())
    };
    rig.engine.plan_files(500);
    run(&mut rig, Action::ShowFiles, id(33));
    rig.wait(400).await;
    is_there(&mut rig, "files")?;
    is_there(&mut rig, "cancel")?;
    rig.key("escape").await?;
    rig.wait(300).await;
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("browse").await?;
    rig.wait(300).await;
    is_there(&mut rig, "use-folder")?;
    rig.close()
}

pub async fn the_files_of_a_folder_are_read_by_keyboard(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    rig.engine.plan_files(500);
    run(&mut rig, Action::ShowFiles, id(33));
    rig.wait(400).await;
    rig.tab_to("Close").await?;
    check!(rig.place("file-499")?.is_none(), "all are drawn at once");
    // The list is a stop of its own, and says which row the keyboard is on.
    rig.key("shift-tab").await?;
    rig.key("end").await?;
    let row = rig.place("file-499")?.ok_or("End doesn’t reach the last")?;
    let list = rig.place("files")?.ok_or("no list")?;
    check!(
        row.bottom() <= list.bottom() + px(1.),
        "{row:?} in {list:?}"
    );
    let row = rig.tree()?.into_iter().find(|node| node.focused);
    check!(
        row.as_ref()
            .is_some_and(|row| row.role == "ListBoxOption" || row.role == "ListBox"),
        "{row:?}"
    );
    rig.key("home").await?;
    rig.key("down").await?;
    check!(rig.place("file-0")?.is_some(), "Home doesn’t go back");
    rig.close()
}

pub async fn nothing_is_said_of_a_login_before_it_is_known(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    let open = "This server asks for no password";
    drop_files(&mut rig, &[FILE]).await?;
    check!(!rig.says(open)?, "said of no server at all");
    rig.tab_to("Server address").await?;
    rig.type_text("192.168.1.50").await?;
    let refused = Error::new(ErrorKind::LoginRefused, "x");
    rig.engine.be_unreachable(Some(refused));
    rig.click("connect").await?;
    rig.settle().await;
    check!(!rig.says(open)?, "said of one that wants a password");
    // Once it is known it is said.
    rig.engine.be_unreachable(None);
    rig.click("connect").await?;
    rig.settle().await;
    check!(rig.says(open)?, "{}", rig.told());
    rig.close()
}

pub async fn the_keyboard_is_never_lost(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("browse").await?;
    rig.wait(100).await;
    rig.click("new-folder").await?;
    rig.type_text("mine").await?;
    rig.key("enter").await?;
    rig.wait(200).await;
    // The arrow keys work at once: down twice is the second folder, which Enter opens.
    rig.commands();
    rig.key("down").await?;
    rig.key("enter").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::ListRemote(place)]
            if place.folder == remote("/data/games/mine/saves")),
        "{sent:?}, {:?} has the keyboard",
        rig.focused()?
    );
    rig.close()?;

    // A folder that can't be made takes its button away.
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    rig.engine.miss_folders(true);
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("upload").await?;
    rig.settle().await;
    rig.engine.refuse(Some(Error::other("No room")));
    rig.tab_to("Create the folder and upload").await?;
    rig.key("space").await?;
    rig.wait(200).await;
    check!(rig.says("No room")?, "{}", rig.told());
    let at = rig.focused()?;
    let at = at.as_deref();
    check!(
        at.is_some_and(|at| at.starts_with("Add to queue") || at == "Upload"),
        "{at:?} has the keyboard"
    );
    rig.close()
}

pub async fn a_silent_server_holds_nobody_up(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.tab_to("Server address").await?;
    rig.type_text("192.168.1.50").await?;
    rig.engine.hold(true);
    rig.click("connect").await?;
    rig.settle().await;
    check!(rig.says("Connecting…")?, "{}", rig.told());
    rig.click("stop-connecting").await?;
    check!(!rig.says("Connecting…")?, "it goes on");
    check!(rig.says("game.pkg")?, "the file is gone");
    // Its late answer means nothing any more.
    rig.engine.hold(false);
    rig.engine.release(None);
    rig.wait(200).await;
    check!(
        !rig.says("Connected to")? && rig.has("TextInput", "Server address")?,
        "{}",
        rig.told()
    );
    rig.close()?;

    // Stopping an upload goes on without its dialog, and still says what it couldn't do.
    let mut rig = Rig::open(scene::with_uploads(), (1280, 840), cx).await?;
    run(&mut rig, Action::StopUpload, id(31));
    rig.wait(300).await;
    let left = "/data/.game-part-1.pkg.part";
    rig.engine.leave_behind(Some(remote(left)));
    rig.engine.hold(true);
    rig.click("stop-delete").await?;
    rig.settle().await;
    rig.key("escape").await?;
    rig.wait(400).await;
    check!(rig.place("stop-delete")?.is_none(), "it can’t be closed");
    rig.engine.hold(false);
    rig.engine.release(None);
    rig.wait(400).await;
    check!(rig.says(left)?, "nobody says so: {}", rig.told());
    rig.close()
}
