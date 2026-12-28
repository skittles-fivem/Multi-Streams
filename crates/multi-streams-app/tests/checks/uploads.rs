//! Uploads: the form, the servers, what is asked, and what is shown of them.

use std::path::PathBuf;

use gpui_kit::{AsyncApp, ExternalPaths, FileDropEvent, Modifiers, PlatformInput, point, px};
use multi_streams_app::dialogs::new_upload::LOOK_FOR;
use multi_streams_app::listing::Filter;
use multi_streams_app::look::Design;
use multi_streams_types::engine::{Change, Command, ServersCommand, Snapshot};
use multi_streams_types::error::Error;
use multi_streams_types::remote::FilesAtOnce;
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::DownloadStatus;
use multi_streams_types::upload::{
    Answer, CheckAgain, IfExists, Leftover, QuestionKind, UploadRequest,
};

use super::check;
use super::looks::{nameless, picture};
use crate::support::rig::{Outcome, Rig};
use crate::support::scene::{self, id, remote, server_id};

const FILE: &str = r"C:\Mine\game.pkg";
const FOLDER: &str = r"C:\Mine\pack";

async fn open(state: Snapshot, cx: &mut AsyncApp) -> Outcome<Rig> {
    Rig::open(state, (1280, 840), cx).await
}

/// Lets files go over the window, as Explorer does.
pub async fn drop_files(rig: &mut Rig, paths: &[&str]) -> Outcome {
    let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let size = rig.with(|window, _| window.viewport_size())?;
    let position = point(size.width / 2., size.height / 2.);
    let paths = ExternalPaths(paths.into());
    for event in [
        FileDropEvent::Entered { position, paths },
        FileDropEvent::Pending { position },
        FileDropEvent::Submit { position },
    ] {
        // Each by itself, as from Windows: what one leaves to be done is done before the next.
        rig.with(|window, cx| {
            window.draw(cx).clear(cx);
            window.dispatch_event(PlatformInput::FileDrop(event), cx);
        })?;
    }
    rig.wait(350).await;
    Ok(())
}

/// Chooses one that may be further down than the window shows.
async fn show(rig: &mut Rig, name: &str) -> Outcome {
    let group = match name {
        "unsure.pkg" | "sent.pkg" => Filter::Finished,
        "taken.pkg" | "full.pkg" => Filter::Attention,
        _ => Filter::InProgress,
    };
    let desk = rig.desk.clone();
    rig.with(|_, cx| desk.update(cx, |desk, cx| desk.set_filter(group, cx)))?;
    rig.click(&format!("row-{name}")).await
}

fn starts(sent: &[Command]) -> Vec<UploadRequest> {
    let starts = sent.iter().filter_map(|command| match command {
        Command::StartUpload(request) => Some((**request).clone()),
        _ => None,
    });
    starts.collect()
}

fn no_password_in(rig: &mut Rig, password: &str) -> Outcome {
    // A field that says it is for a password draws dots and tells nobody what is in it.
    let nodes = rig.tree()?;
    let open = nodes.iter().find(|node| {
        let is_for_one = node
            .label
            .as_deref()
            .is_some_and(|label| label.ends_with("assword"));
        node.role.contains("Input") && is_for_one && node.role != "PasswordInput"
    });
    check!(open.is_none(), "a password is typed in the open: {open:?}");
    check!(!rig.says(password)?, "the password is told to everybody");
    let values = rig.told();
    check!(!values.contains(password), "the password is on show");
    Ok(())
}

pub async fn the_upload_button_is_there_at_every_size(cx: &mut AsyncApp) -> Outcome {
    for size in [(1280, 840), (720, 620)] {
        let mut rig = Rig::open(scene::with_uploads(), size, cx).await?;
        for design in Design::ALL {
            rig.wear(design, false);
            rig.settle().await;
            for place in ["new-upload", "new-download"] {
                let at = rig.place(place)?;
                let at = at.ok_or_else(|| format!("{design:?} {size:?}: no {place}"))?;
                check!(
                    at.right() <= px(size.0 as f32) && at.size.width > px(40.),
                    "{design:?} {size:?}: {place} is cut off: {at:?}"
                );
            }
            check!(rig.has("Button", "New upload")?, "{design:?}: no button");
            rig.click("new-upload").await?;
            rig.wait(300).await;
            check!(
                rig.focused()?.as_deref() == Some("Add files"),
                "{design:?}: the form begins on {:?}",
                rig.focused()?
            );
            for place in ["add-files", "add-folder", "cancel", "upload"] {
                let at = rig.place(place)?;
                let at = at.ok_or_else(|| format!("{design:?} {size:?}: no {place}"))?;
                check!(
                    at.bottom() <= px(size.1 as f32) && at.right() <= px(size.0 as f32),
                    "{design:?} {size:?}: {place} is beyond the edge: {at:?}"
                );
            }
            let nodes = rig.tree()?;
            let bare = nameless(&nodes);
            check!(
                bare.is_empty(),
                "{design:?}: parts without a name: {bare:?}"
            );
            picture(&mut rig, &format!("upload-{}-{}", design.number(), size.0)).await?;
            rig.key("escape").await?;
            rig.wait(300).await;
        }
        rig.close()?;
    }
    Ok(())
}

pub async fn a_first_upload_to_a_console(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::snapshot(), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    check!(rig.has("TextInput", "Server address")?, "{}", rig.told());
    check!(
        rig.says("game.pkg")?,
        "the file isn't listed: {}",
        rig.told()
    );
    // Both of a PS5's servers are named, with their ports.
    check!(
        rig.says("ftpsrv")? && rig.says("2121")? && rig.says("etaHEN")? && rig.says("1337")?,
        "no word about the ports: {}",
        rig.told()
    );
    picture(&mut rig, "upload-first").await?;
    check!(
        rig.focused()?.as_deref() == Some("Server address"),
        "the keyboard is on {:?}",
        rig.focused()?
    );
    rig.commands();
    // Without an address it doesn't start.
    rig.key("enter").await?;
    check!(starts(&rig.commands()).is_empty(), "started to nowhere");

    rig.type_text("192.168.1.50").await?;
    rig.click("port-etahen").await?;
    rig.tab_to("Server password").await?;
    rig.type_text("hunter2").await?;
    no_password_in(&mut rig, "hunter2")?;
    rig.click("connect").await?;
    rig.settle().await;
    let sent = rig.commands();
    // Nothing is saved before it has answered.
    let [Command::Servers(ServersCommand::Connect { id: None, draft })] = &sent[..] else {
        return Err(format!("Connect sent {sent:?}").into());
    };
    check!(
        draft.address.host == "192.168.1.50" && draft.address.port == 1337,
        "{:?}",
        draft.address
    );
    check!(
        matches!(&draft.password, Some(PasswordChange::Set(_))),
        "the password got lost"
    );
    check!(
        !format!("{sent:?}").contains("hunter2"),
        "the password is in what gets logged"
    );
    check!(rig.says("Connected to ftpsrv")?, "{}", rig.told());
    no_password_in(&mut rig, "hunter2")?;

    // The engine tells of the new server, and the upload goes to it.
    let mut server = scene::servers().remove(1);
    server.id = server_id(9);
    rig.engine.fake.change(Change::Servers(vec![server]));
    rig.settle().await;
    rig.click("upload").await?;
    rig.wait(300).await;
    let sent = rig.commands();
    let started = starts(&sent);
    let [request] = &started[..] else {
        return Err(format!("not one start: {sent:?}").into());
    };
    check!(request.source == *FILE, "{request:?}");
    check!(request.server == server_id(9), "{request:?}");
    check!(request.name.text() == "game.pkg", "{request:?}");
    // What the owner decided: ask about a name, and no whole check unless wanted.
    check!(
        request.if_exists == IfExists::Ask && !request.check_whole,
        "{request:?}"
    );
    // The console is at home on Ethernet, so the phone isn't tried.
    let networks: Vec<_> = request.networks.iter().map(|id| id.as_str()).collect();
    check!(networks == ["eth"], "over {networks:?}");
    check!(!rig.has("Button", "Add files")?, "the form stays open");
    rig.close()
}

pub async fn the_last_server_and_folder_come_back(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    // The last upload went to the console, whatever the names' order.
    state.history.clear();
    let mut rig = open(state, cx).await?;
    rig.key("ctrl-u").await?;
    rig.wait(350).await;
    drop_files(&mut rig, &[FOLDER]).await?;
    check!(
        rig.has("Button", "Server: PS5 · 192.168.1.50:2121")?,
        "{}",
        rig.told()
    );
    let folder = rig.node("TextInput", "Folder on the server")?;
    check!(folder.is_some(), "no folder: {}", rig.told());
    check!(rig.says("1,234 files")?, "{}", rig.told());
    check!(rig.says("won’t be sent")?, "{}", rig.told());
    rig.commands();

    // Another folder, picked on the server, is what the next one starts in.
    rig.click("browse").await?;
    rig.settle().await;
    let places: Vec<_> = rig
        .commands()
        .into_iter()
        .filter_map(|command| match command {
            Command::ListRemote(place) => Some(place.folder.to_string()),
            _ => None,
        })
        .collect();
    check!(places == ["/data/games"], "it lists {places:?}");
    check!(
        rig.has("ListBoxOption", "saves, Folder · 2026-12-26 16:00")? || rig.says("saves")?,
        "{}",
        rig.told()
    );
    picture(&mut rig, "upload-browse").await?;
    // Folders come first, by name.
    rig.key("enter").await?;
    rig.key("tab").await?;
    rig.click("use-folder").await?;
    rig.settle().await;
    rig.commands();
    rig.click("upload").await?;
    rig.wait(300).await;
    let sent = rig.commands();
    let started = starts(&sent);
    check!(started.len() == 1, "{sent:?}");
    check!(
        started[0].folder == remote("/data/games/Games"),
        "to {}",
        started[0].folder
    );
    let saved = sent.iter().find_map(|command| match command {
        Command::Servers(ServersCommand::Save { id, draft }) => Some((*id, draft)),
        _ => None,
    });
    let (saved, draft) = saved.ok_or("the folder isn’t remembered")?;
    check!(
        saved == Some(server_id(1)) && draft.start_folder == remote("/data/games/Games"),
        "{draft:?}"
    );
    check!(
        draft.password.is_none(),
        "remembering a folder touches the password"
    );
    rig.close()
}

pub async fn esc_leaves_the_servers_folders_first(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.click("browse").await?;
    check!(rig.place("use-folder")?.is_some(), "{}", rig.told());
    rig.key("escape").await?;
    rig.wait(300).await;
    check!(
        rig.place("use-folder")?.is_none() && rig.place("upload")?.is_some(),
        "Esc didn’t go back to the form: {}",
        rig.told()
    );
    rig.key("escape").await?;
    rig.wait(300).await;
    check!(rig.place("upload")?.is_none(), "Esc doesn’t close the form");
    rig.close()
}

pub async fn a_folder_that_is_missing_is_asked_about(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.engine.miss_folders(true);
    drop_files(&mut rig, &[FILE]).await?;
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        starts(&sent).is_empty()
            && !sent
                .iter()
                .any(|one| matches!(one, Command::MakeRemoteFolder(_))),
        "it went on by itself: {sent:?}"
    );
    check!(rig.says("isn’t on the server")?, "{}", rig.told());
    rig.click("make-folder").await?;
    rig.settle().await;
    let sent = rig.commands();
    let made = sent
        .iter()
        .position(|one| matches!(one, Command::MakeRemoteFolder(place) if place.folder == remote("/data/games")));
    let begun = sent
        .iter()
        .position(|one| matches!(one, Command::StartUpload(_)));
    check!(made.is_some() && made < begun, "{sent:?}");
    rig.close()?;

    // A console that sleeps is no reason to stop: the upload waits for it.
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.engine.be_unreachable(Some(Error::other("No answer")));
    drop_files(&mut rig, &[FILE]).await?;
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(starts(&sent).len() == 1, "{sent:?}");
    rig.close()?;

    // Nor is one that says nothing at all.
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FILE]).await?;
    rig.commands();
    rig.engine.hold(true);
    rig.click("upload").await?;
    rig.wait(300).await;
    check!(starts(&rig.commands()).is_empty(), "it didn’t look first");
    rig.engine.hold(false);
    rig.wait(LOOK_FOR.as_millis() as u64).await;
    let sent = rig.commands();
    check!(starts(&sent).len() == 1, "it waits for ever: {sent:?}");
    rig.close()
}

pub async fn what_cannot_be_read_is_not_started(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FILE, r"C:\Mine\gone.pkg"]).await?;
    check!(rig.says("Take out what can’t be read")?, "{}", rig.told());
    rig.commands();
    rig.key("enter").await?;
    rig.click("upload").await?;
    check!(starts(&rig.commands()).is_empty(), "started all the same");
    rig.click("drop-gone.pkg").await?;
    check!(!rig.says("Take out what can’t be read")?, "{}", rig.told());
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    check!(starts(&rig.commands()).len() == 1, "it doesn’t start now");
    rig.close()?;

    // A name no server takes has to be typed.
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[r"C:\Mine\odd.pkg"]).await?;
    rig.commands();
    rig.click("upload").await?;
    check!(starts(&rig.commands()).is_empty(), "started without a name");
    rig.click("remote-name").await?;
    rig.type_text("even/1").await?;
    rig.key("enter").await?;
    check!(starts(&rig.commands()).is_empty(), "a / got into a name");
    rig.key("backspace").await?;
    rig.key("backspace").await?;
    rig.key("enter").await?;
    rig.settle().await;
    let started = starts(&rig.commands());
    check!(
        started.len() == 1 && started[0].name.text() == "even",
        "{started:?}"
    );
    rig.close()
}

pub async fn two_of_one_name_are_told_of(cx: &mut AsyncApp) -> Outcome {
    let words = "Two of these are called";
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FILE, r"C:\Mine\other\game.pkg"]).await?;
    check!(rig.says(words)?, "{}", rig.told());
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    check!(starts(&rig.commands()).is_empty(), "started all the same");
    // One of them gets another name then.
    rig.tab_to("If the name is taken").await?;
    rig.key("right").await?;
    check!(!rig.says(words)?, "{}", rig.told());
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    check!(starts(&rig.commands()).len() == 2, "it doesn’t start now");
    rig.close()?;

    // Two folders would become one.
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FOLDER, r"C:\Mine\other\pack"]).await?;
    rig.tab_to("If the name is taken").await?;
    rig.key("right").await?;
    check!(rig.says(words)?, "{}", rig.told());
    rig.close()
}

pub async fn uploads_that_did_not_start_stay_in_the_form(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.engine.allow_starts(Some(1));
    drop_files(
        &mut rig,
        &[FILE, r"C:\Mine\second.pkg", r"C:\Mine\third.pkg"],
    )
    .await?;
    // The same file twice is one.
    drop_files(&mut rig, &[FILE]).await?;
    rig.commands();
    rig.click("upload").await?;
    rig.wait(200).await;
    check!(rig.says("The history can’t be written")?, "{}", rig.told());
    check!(
        rig.place("drop-game.pkg")?.is_none() && rig.place("drop-second.pkg")?.is_some(),
        "{}",
        rig.told()
    );
    rig.engine.allow_starts(None);
    rig.commands();
    rig.click("upload").await?;
    rig.wait(200).await;
    let started = starts(&rig.commands());
    let names: Vec<_> = started
        .iter()
        .map(|one| one.name.text().into_owned())
        .collect();
    // The first one isn't sent a second time.
    check!(names == ["second.pkg", "third.pkg"], "{names:?}");
    rig.close()
}

pub async fn many_uploads_are_asked_for_together(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    let paths: Vec<String> = (0..80).map(|n| format!(r"C:\Mine\{n:03}.pkg")).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    drop_files(&mut rig, &paths).await?;
    let names = |sent: &[Command]| -> Vec<String> {
        let sent = starts(sent).into_iter();
        sent.map(|start| start.name.text().into_owned()).collect()
    };
    rig.commands();
    rig.engine.hold(true);
    rig.click("upload").await?;
    // The look at the folder.
    rig.engine.release(None);
    rig.wait(200).await;
    let mut asked = names(&rig.commands());
    check!((2..=32).contains(&asked.len()), "{} at once", asked.len());
    // As one is answered, the next is asked for.
    rig.engine.release(Some(0));
    rig.wait(100).await;
    let next = names(&rig.commands());
    check!(next.len() == 1, "{next:?}");
    asked.extend(next);
    rig.engine.hold(false);
    // What is refused stays in the form, and no more are asked for after it.
    rig.engine.allow_starts(Some(0));
    rig.engine.release(None);
    rig.wait(300).await;
    let more = names(&rig.commands());
    check!(!more.is_empty() && more.len() <= 32, "{more:?}");
    asked.extend(more);
    check!(asked.is_sorted() && asked[0] == "000.pkg", "{asked:?}");
    check!(rig.says("The history can’t be written")?, "{}", rig.told());
    let left = rig.place("drop-000.pkg")?.is_none() && rig.place("drop-079.pkg")?.is_some();
    check!(left, "{}", rig.told());
    // The rest goes, and nothing twice.
    rig.engine.allow_starts(None);
    rig.click("upload").await?;
    rig.wait(500).await;
    let rest = names(&rig.commands());
    check!(rest.is_sorted() && rest.len() == 80 - 33, "{rest:?}");
    check!(
        rest.last().is_some_and(|last| last == "079.pkg"),
        "{rest:?}"
    );
    check!(!rig.has("Button", "Cancel")?, "the form is still there");
    rig.close()
}

pub async fn a_half_typed_server_is_not_thrown_away(cx: &mut AsyncApp) -> Outcome {
    let words = "This server isn’t saved yet";
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("page-Servers").await?;
    rig.click("add-server").await?;
    rig.type_text("192.168.7.7").await?;
    rig.click("page-General").await?;
    rig.commands();
    rig.click("save").await?;
    rig.wait(300).await;
    check!(rig.says(words)?, "{}", rig.told());
    check!(rig.commands().is_empty(), "something was sent");
    rig.click("save").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Servers(ServersCommand::Save { .. })]),
        "{sent:?}"
    );
    rig.wait(100).await;
    // One that was only looked at holds nobody up.
    rig.click("edit-server-PS5").await?;
    rig.click("page-General").await?;
    rig.click("save").await?;
    rig.wait(300).await;
    check!(!rig.has("Button", "Save")?, "{}", rig.told());
    rig.close()
}

pub async fn the_choices_reach_the_engine(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    drop_files(&mut rig, &[FOLDER]).await?;
    rig.tab_to("If the name is taken").await?;
    rig.key("right").await?;
    rig.tab_to("Files at the same time").await?;
    rig.key("right").await?;
    rig.tab_to("Check the whole file afterwards").await?;
    rig.key("space").await?;
    rig.tab_to("Use Wi-Fi").await?;
    rig.key("space").await?;
    rig.commands();
    rig.click("upload").await?;
    rig.settle().await;
    let started = starts(&rig.commands());
    let [request] = &started[..] else {
        return Err(format!("{started:?}, {}", rig.told()).into());
    };
    check!(request.if_exists == IfExists::KeepBoth, "{request:?}");
    check!(request.check_whole, "{request:?}");
    check!(request.files_at_once != FilesAtOnce::Auto, "{request:?}");
    check!(request.networks.len() == 2, "{request:?}");
    rig.close()
}

pub async fn a_question_is_answered(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    // It is told in the list and above it, and doesn't open by itself.
    rig.click("filters-Needs attention 1").await?;
    check!(rig.says("taken.pkg, Needs an answer")?, "{}", rig.told());
    check!(rig.place("answers")?.is_none(), "it popped up by itself");
    rig.click("asking-answer").await?;
    rig.wait(300).await;
    let nodes = rig.tree()?;
    let bare = nameless(&nodes);
    check!(bare.is_empty(), "parts without a name: {bare:?}");
    picture(&mut rig, "question-name").await?;
    // Keep both is chosen, so Enter loses nothing.
    rig.commands();
    rig.key("enter").await?;
    rig.wait(300).await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Answer { id: of, question, answer: Answer::KeepBoth }]
            if *of == id(34) && question.0 == 7),
        "{sent:?}"
    );
    check!(rig.place("answer")?.is_none(), "it stays open");
    rig.close()
}

pub async fn nothing_is_replaced_without_choosing_it(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    let last = state.downloads.len() - 1;
    state.downloads[last] = scene::asking(34, "taken.pkg", QuestionKind::CannotResume);
    let mut rig = open(state, cx).await?;
    rig.click("asking-answer").await?;
    rig.wait(300).await;
    rig.commands();
    // Starting from zero is never what Enter does by itself.
    rig.key("enter").await?;
    rig.click("answer").await?;
    let sent = rig.commands();
    check!(sent.is_empty(), "answered without a choice: {sent:?}");
    rig.close()?;

    // One that was settled elsewhere can't be answered any more.
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.click("asking-answer").await?;
    rig.wait(300).await;
    rig.engine.fake.change(Change::Removed(id(34)));
    rig.settle().await;
    check!(rig.says("settled meanwhile")?, "{}", rig.told());
    rig.commands();
    rig.click("answer").await?;
    rig.key("enter").await?;
    let sent = rig.commands();
    check!(sent.is_empty(), "answered for nothing: {sent:?}");
    rig.close()
}

pub async fn a_login_is_asked_for_and_not_shown(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    let last = state.downloads.len() - 1;
    let kind = QuestionKind::LogIn { refused: true };
    state.downloads[last] = scene::asking(34, "taken.pkg", kind);
    let mut rig = open(state, cx).await?;
    rig.click("asking-answer").await?;
    rig.wait(300).await;
    check!(
        rig.focused()?.as_deref() == Some("User"),
        "{:?}",
        rig.focused()?
    );
    rig.type_text("me").await?;
    rig.tab_to("Password").await?;
    rig.type_text("hunter2").await?;
    no_password_in(&mut rig, "hunter2")?;
    rig.commands();
    rig.key("enter").await?;
    rig.settle().await;
    let sent = rig.commands();
    let [
        Command::Answer {
            answer:
                Answer::LogIn {
                    user,
                    password,
                    remember,
                },
            ..
        },
    ] = &sent[..]
    else {
        return Err(format!("{sent:?}").into());
    };
    check!(user == "me" && !remember, "{sent:?}");
    check!(password.reveal() == "hunter2", "another password was sent");
    check!(!format!("{sent:?}").contains("hunter2"), "it can be logged");
    rig.close()
}

pub async fn stopping_says_what_becomes_of_the_file(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    show(&mut rig, "game-part-1.pkg").await?;
    rig.key("delete").await?;
    rig.wait(300).await;
    check!(
        rig.says("Stop uploading game-part-1.pkg?")? && rig.says("The file on this PC stays")?,
        "{}",
        rig.told()
    );
    picture(&mut rig, "stop").await?;
    rig.commands();
    // Enter right away keeps uploading.
    rig.key("enter").await?;
    rig.wait(300).await;
    check!(rig.commands().is_empty(), "Enter stopped it");
    check!(rig.place("stop-delete")?.is_none(), "it stays open");

    rig.engine
        .leave_behind(Some(remote("/data/game-part-1.pkg.part")));
    rig.key("delete").await?;
    rig.wait(300).await;
    rig.click("stop-delete").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::StopUpload { id: of, leftover: Leftover::Delete }]
            if *of == id(31)),
        "{sent:?}"
    );
    // It couldn't be deleted, and that is said, with the place.
    check!(rig.says("/data/game-part-1.pkg.part")?, "{}", rig.told());
    rig.close()
}

/// The first one's server may be asleep.
pub async fn several_are_stopped_at_once(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    show(&mut rig, "game-part-1.pkg").await?;
    let control = Modifiers {
        control: true,
        ..Modifiers::default()
    };
    for row in ["row-game-part-1.pkg", "row-pack"] {
        rig.click_with(row, control).await?;
    }
    rig.key("delete").await?;
    rig.wait(300).await;
    check!(rig.says("Stop 2 uploads?")?, "{}", rig.told());
    rig.engine.hold(true);
    rig.commands();
    rig.click("stop-delete").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(rig.engine.held() == 2 && sent.len() == 2, "{sent:?}");
    rig.engine.hold(false);
    rig.engine.release(None);
    rig.wait(300).await;
    check!(rig.place("stop-delete")?.is_none(), "it stays open");
    rig.close()
}

pub async fn uploads_never_get_what_is_for_downloads(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    for name in ["game-part-1.pkg", "sent.pkg", "pack", "taken.pkg"] {
        show(&mut rig, name).await?;
        let place = rig.place(&format!("row-{name}"))?;
        let place = place.ok_or_else(|| format!("{name} isn’t listed: {}", rig.told()))?;
        rig.right_click(place.center()).await?;
        let menu = rig.menu()?;
        check!(!menu.is_empty(), "{name} has no menu");
        for never in ["Recycle", "Delete", "Download", "Move", "Cancel"] {
            check!(
                !menu.iter().any(|entry| entry.contains(never)),
                "{name} offers {never}: {menu:?}"
            );
        }
        rig.key("escape").await?;
        rig.wait(200).await;
    }
    // Taking a finished one off the list touches no file.
    show(&mut rig, "sent.pkg").await?;
    rig.key("delete").await?;
    rig.wait(300).await;
    check!(rig.says("No file is deleted")?, "{}", rig.told());
    rig.close()
}

pub async fn details_never_say_more_than_is_known(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    for design in Design::ALL {
        rig.wear(design, design == Design::Skyline);
        show(&mut rig, "unsure.pkg").await?;
        let told = "Only a check of the whole file can rule out a gap";
        check!(rig.says(told)?, "{design:?}: {}", rig.told());
        picture(&mut rig, &format!("up-unsure-{}", design.number())).await?;
        show(&mut rig, "sent.pkg").await?;
        check!(!rig.says(told)?, "{}", rig.told());
        show(&mut rig, "waits-for-console.pkg").await?;
        check!(rig.says("127.0.0.1")?, "{design:?}: {}", rig.told());
        picture(&mut rig, &format!("up-waits-{}", design.number())).await?;
        show(&mut rig, "pack").await?;
        check!(
            rig.has("RadioGroup", "Files at the same time")?,
            "{design:?}: {}",
            rig.told()
        );
        picture(&mut rig, &format!("up-folder-{}", design.number())).await?;
        show(&mut rig, "taken.pkg").await?;
        picture(&mut rig, &format!("up-asks-{}", design.number())).await?;
        show(&mut rig, "game-part-1.pkg").await?;
        check!(
            rig.says("One file uses one connection")?,
            "{design:?}: {}",
            rig.told()
        );
        check!(
            !rig.has("RadioGroup", "Streams per network")?,
            "{design:?}: streams for an upload"
        );
        let nodes = rig.tree()?;
        let bare = nameless(&nodes);
        check!(
            bare.is_empty(),
            "{design:?}: parts without a name: {bare:?}"
        );
        picture(&mut rig, &format!("up-runs-{}", design.number())).await?;
    }
    rig.close()
}

pub async fn a_finished_one_is_checked_again(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    show(&mut rig, "unsure.pkg").await?;
    let place = rig.place("row-unsure.pkg")?.ok_or("no row")?;
    rig.right_click(place.center()).await?;
    let menu = rig.menu()?;
    check!(menu.iter().any(|entry| entry.contains("Check")), "{menu:?}");
    rig.key("escape").await?;
    rig.wait(200).await;
    rig.with(|_, _| ())?;
    let desk = rig.desk.clone();
    let inner = rig.cx.clone();
    inner.update(|cx| {
        desk.update(cx, |desk, cx| {
            desk.run(
                multi_streams_app::actions::Action::CheckAgain,
                vec![id(36)],
                cx,
            );
        });
    });
    rig.wait(300).await;
    // One with a doubt is looked at in full, but a restart is only believed if somebody says so.
    rig.commands();
    rig.click("check").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::CheckUpload { id: of, how: CheckAgain { whole: true, server_restarted: false } }]
            if *of == id(36)),
        "{sent:?}"
    );
    rig.close()
}

pub async fn a_folders_files_and_count(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    show(&mut rig, "pack").await?;
    rig.tab_to("Files at the same time").await?;
    rig.commands();
    rig.key("right").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::SetFilesAtOnce { id: of, .. }] if *of == id(33)),
        "{sent:?}"
    );
    let desk = rig.desk.clone();
    let inner = rig.cx.clone();
    inner.update(|cx| {
        desk.update(cx, |desk, cx| {
            desk.run(
                multi_streams_app::actions::Action::ShowFiles,
                vec![id(33)],
                cx,
            );
        });
    });
    rig.wait(300).await;
    check!(rig.says("/data/games/pack/lost.bin, ")?, "{}", rig.told());
    picture(&mut rig, "files").await?;
    rig.close()
}

pub async fn servers_are_kept_in_settings(cx: &mut AsyncApp) -> Outcome {
    let mut rig = open(scene::with_uploads(), cx).await?;
    rig.key("ctrl-,").await?;
    rig.click("page-Servers").await?;
    check!(
        rig.says("PS5, 192.168.1.50")? && rig.says("Password saved")?,
        "{}",
        rig.told()
    );
    let nodes = rig.tree()?;
    let bare = nameless(&nodes);
    check!(bare.is_empty(), "parts without a name: {bare:?}");
    picture(&mut rig, "servers").await?;
    rig.commands();

    // A test only looks. One that writes asks first.
    rig.click("test-PS5").await?;
    rig.settle().await;
    let sent = rig.commands();
    check!(
        matches!(
            &sent[..],
            [Command::Servers(ServersCommand::Test { write: None, .. })]
        ),
        "{sent:?}"
    );
    check!(rig.says("Connected to ftpsrv")?, "{}", rig.told());
    rig.click("test-uploads-PS5").await?;
    check!(rig.commands().is_empty(), "it wrote without asking");
    rig.click("yes-server").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Servers(ServersCommand::Test { write: Some(folder), .. })]
            if *folder == remote("/data/games")),
        "{sent:?}"
    );

    // Removing asks, too.
    rig.click("remove-server-Attic").await?;
    check!(rig.commands().is_empty(), "removed without asking");
    rig.click("no-server").await?;
    check!(rig.commands().is_empty(), "Cancel removes it");
    rig.click("remove-server-Attic").await?;
    rig.click("yes-server").await?;
    let sent = rig.commands();
    check!(
        matches!(&sent[..], [Command::Servers(ServersCommand::Remove(of))] if *of == server_id(2)),
        "{sent:?}"
    );

    // Enter in a field saves that server, and Settings stay open.
    rig.click("edit-server-PS5").await?;
    picture(&mut rig, "server-edit").await?;
    check!(
        rig.focused()?.as_deref() == Some("Server address"),
        "{:?}",
        rig.focused()?
    );
    rig.commands();
    rig.key("end").await?;
    rig.type_text("1").await?;
    rig.key("enter").await?;
    rig.settle().await;
    let sent = rig.commands();
    let [
        Command::Servers(ServersCommand::Save {
            id: Some(of),
            draft,
        }),
    ] = &sent[..]
    else {
        return Err(format!("{sent:?}").into());
    };
    check!(
        *of == server_id(1) && draft.address.host == "192.168.1.501"
            || draft.address.host == "192.168.1.50",
        "{draft:?}"
    );
    check!(rig.place("page-Servers")?.is_some(), "Settings closed");
    rig.close()
}

pub async fn a_failed_upload_says_so(cx: &mut AsyncApp) -> Outcome {
    let mut state = scene::with_uploads();
    let last = state.downloads.len() - 1;
    state.downloads[last] = scene::quiet(
        scene::uploading(34, "full.pkg", 0.4),
        DownloadStatus::Failed {
            error: Error::remote_full("127.0.0.1"),
            resumable: true,
        },
    );
    let mut rig = open(state, cx).await?;
    show(&mut rig, "full.pkg").await?;
    check!(
        rig.says("Upload failed")? && !rig.says("Download failed")?,
        "{}",
        rig.told()
    );
    rig.close()
}
