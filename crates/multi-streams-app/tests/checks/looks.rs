use std::path::PathBuf;

use gpui_kit::AsyncApp;
use multi_streams_app::look::Design;

use super::check;
use crate::support::access::Node;
use crate::support::rig::{Outcome, Rig};
use crate::support::scene;
use crate::support::win::cpu_time;

/// Everything somebody can do something with says what it is.
pub fn nameless(nodes: &[Node]) -> Vec<&Node> {
    let bare = |node: &&Node| {
        let has_name = node
            .label
            .as_deref()
            .is_some_and(|label| !label.trim().is_empty());
        let matters = node.usable
            || [
                "Button",
                "RadioButton",
                "RadioGroup",
                "CheckBox",
                "Switch",
                "ListBox",
                "Image",
                "ListBoxOption",
                "TextInput",
                "Dialog",
                "Tab",
                "TabList",
            ]
            .contains(&node.role.as_str());
        matters && !has_name
    };
    nodes.iter().filter(bare).collect()
}

pub async fn everything_has_a_name_in_every_look(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    for design in Design::ALL {
        rig.wear(design, false);
        rig.settle().await;
        let nodes = rig.tree()?;
        check!(nodes.len() > 60, "{design:?}: only {} nodes", nodes.len());
        let bare = nameless(&nodes);
        check!(
            bare.is_empty(),
            "{design:?} has parts without a name: {bare:?}"
        );
        for (role, name) in [
            ("Button", "Pause"),
            ("Button", "New download"),
            ("Button", "Settings (Ctrl+,)"),
            ("RadioGroup", "Streams per network"),
            ("RadioButton", "Auto"),
            ("RadioButton", "128 streams"),
            ("CheckBox", "Use Ethernet"),
            ("ListBox", "Downloads"),
        ] {
            let there = nodes
                .iter()
                .any(|node| node.role == role && node.label.as_deref() == Some(name));
            let near: Vec<_> = nodes.iter().filter(|node| node.role == role).collect();
            check!(there, "{design:?} lacks {role} {name:?}, has {near:?}");
        }
        let row = rig.says("ubuntu-26.04-desktop-amd64.iso, Downloading")?;
        check!(row, "{design:?}: the first row doesn't say what it is");
        check!(
            !rig.says("secret")?,
            "{design:?} shows the password in a link"
        );
        check!(
            !rig.says("\u{202e}")?,
            "{design:?} lets a name turn the text around"
        );
    }
    // The menus and forms, too.
    for (open, close) in [("ctrl-n", "escape"), ("ctrl-,", "escape")] {
        rig.key(open).await?;
        let nodes = rig.tree()?;
        let bare = nameless(&nodes);
        check!(bare.is_empty(), "{open}: parts without a name: {bare:?}");
        check!(
            nodes.iter().any(|node| node.role.contains("Dialog")),
            "{open} opens nothing"
        );
        rig.key(close).await?;
        rig.wait(300).await;
    }
    rig.close()
}

pub async fn the_small_window_shows_one_part_at_a_time(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (720, 620), cx).await?;
    for design in Design::ALL {
        rig.wear(design, true);
        rig.settle().await;
        check!(rig.has("ListBox", "Downloads")?, "{design:?}: no list");
        check!(
            !rig.has("RadioGroup", "Streams per network")?,
            "{design:?}: details, too"
        );
        rig.click("row-blender-5.1-windows-x64.zip").await?;
        check!(
            rig.has("RadioGroup", "Streams per network")?,
            "{design:?}: no details"
        );
        check!(
            !rig.has("ListBox", "Downloads")?,
            "{design:?}: the list stayed"
        );
        picture(&mut rig, &format!("small-{}", design.number())).await?;
        rig.click("back").await?;
        check!(rig.has("ListBox", "Downloads")?, "{design:?}: no way back");
        let focused = rig.focused()?;
        check!(
            focused.as_deref() == Some("Downloads"),
            "the keyboard is on {focused:?}"
        );
    }
    rig.close()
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
    rig.picture()
        .await?
        .save(&folder.join(format!("{name}.png")))?;
    Ok(())
}

pub async fn every_look_is_drawn_light_and_dark(cx: &mut AsyncApp) -> Outcome {
    let mut rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.hwnd.show_quietly();
    rig.resize((1280, 840));
    let mut seen = Vec::new();
    for design in Design::ALL {
        for dark in [false, true] {
            rig.wear(design, dark);
            rig.wait(600).await;
            let drawn = rig.picture().await?;
            check!(
                !drawn.is_blank(),
                "{design:?}, dark: {dark}: nothing is drawn"
            );
            // The status bar's left end, where there is no text.
            let ground = drawn.at(4, drawn.height - 6);
            let light = (ground & 0xff) + (ground >> 8 & 0xff) + (ground >> 16 & 0xff);
            check!(
                (light < 300) == dark,
                "{design:?}, dark: {dark}: the ground is {ground:06x}"
            );
            seen.push((design, dark, ground));
            let word = if dark { "dark" } else { "light" };
            picture(&mut rig, &format!("look-{}-{word}", design.number())).await?;
        }
    }
    for (key, name) in [("ctrl-n", "new-download"), ("ctrl-,", "settings")] {
        for dark in [false, true] {
            rig.wear(Design::Harbour, dark);
            rig.key(key).await?;
            if key == "ctrl-n" {
                rig.type_text("https://files.test/ubuntu-26.04.iso").await?;
                rig.wait(300).await;
            }
            picture(
                &mut rig,
                &format!("{name}-{}", if dark { "dark" } else { "light" }),
            )
            .await?;
            if key == "ctrl-," {
                for page in ["Ethernet", "Schedule", "Servers", "Appearance & Windows"] {
                    if rig.click(&format!("page-{page}")).await.is_ok() {
                        picture(&mut rig, &format!("{name}-{page}-{dark}")).await?;
                    }
                }
            }
            rig.key("escape").await?;
            rig.wait(300).await;
        }
    }
    rig.close()
}

pub async fn a_window_nobody_touches_does_not_redraw(cx: &mut AsyncApp) -> Outcome {
    let rig = Rig::open(scene::snapshot(), (1280, 840), cx).await?;
    rig.hwnd.show_quietly();
    rig.sleep(1500).await;
    let before = cpu_time();
    rig.sleep(3000).await;
    let used = cpu_time() - before;
    println!("    idle for 3 s with 10 downloads on show: {used:?} of processor time");
    check!(
        used.as_millis() < 300,
        "it used {used:?} in 3 s without a change"
    );
    rig.close()
}
