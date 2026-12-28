//! Reads GPUI's own dump of the accessibility tree, the data Windows hands to Narrator.

use gpui_kit::{App, Window};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    pub role: String,
    pub label: Option<String>,
    /// Windows reads a label's name from here.
    pub value: Option<String>,
    /// Its place in a set and how many there are.
    pub place: Option<String>,
    pub of: Option<String>,
    pub toggled: Option<String>,
    /// Whether a screen reader is offered a click, which a disabled control is not.
    pub clickable: bool,
    /// Whether the keyboard is on it.
    pub focused: bool,
    /// Whether it is the row, or other part, that what has the keyboard points at.
    pub active: bool,
    /// Whether a screen reader can do anything with it, a click or another thing.
    pub usable: bool,
}

/// Every node of a fresh frame. Empty until something has asked for accessibility.
pub fn nodes(window: &mut Window, cx: &mut App) -> Vec<Node> {
    window.refresh();
    window.draw(cx).clear(cx);
    window
        .debug_a11y_tree_json()
        .map(|text| read(&text))
        .unwrap_or_default()
}

/// The dump is pretty-printed JSON with one value per line. Reading it line by line
/// avoids adding a JSON crate for one helper.
fn read(text: &str) -> Vec<Node> {
    let mut nodes: Vec<Node> = Vec::new();
    let (mut focus, mut active) = (String::new(), String::new());
    let mut name = String::new();
    for line in text.lines() {
        if line.trim() == "\"on_action\": ["
            && let Some(node) = nodes.last_mut()
        {
            node.usable = true;
        }
        if line.trim().trim_end_matches(',') == "\"Click\""
            && let Some(node) = nodes.last_mut()
        {
            node.clickable = true;
        }
        let Some((key, value)) = line.trim().split_once(": ") else {
            continue;
        };
        let string = || {
            let value = value.strip_suffix(',').unwrap_or(value);
            let inside = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
            inside.unwrap_or(value).replace("\\\"", "\"")
        };
        if value == "{" {
            name = key.trim_matches('"').to_owned();
        } else if key == "\"gpui_focus\"" {
            focus = string();
        } else if key == "\"active_descendant_focus\"" {
            active = string();
        } else if key == "\"accesskit_id\"" {
            nodes.push(Node {
                focused: name == focus,
                active: name == active,
                ..Node::default()
            });
        } else if let Some(node) = nodes.last_mut() {
            match key {
                "\"role\"" => node.role = string(),
                "\"label\"" => node.label = Some(string()),
                "\"value\"" => node.value = Some(string()),
                "\"position_in_set\"" => node.place = Some(string()),
                "\"size_of_set\"" => node.of = Some(string()),
                "\"toggled\"" => node.toggled = Some(string()),
                _ => {}
            }
        }
    }
    nodes
}
