//! The three looks, each light and dark, and the colours of the networks.
//!
//! The owner has not picked one yet: which one is shown is the single setting [`Design`]. They
//! differ in layout, type and density, not only in colour.

use std::collections::BTreeMap;
use std::num::NonZeroU8;

use gpui_kit::component::scroll::ScrollbarMode;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{App, Global, Hsla, Pixels, black, px, rgb};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{NetworkKind, NetworkPreferences};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Design {
    /// Calm and roomy, close to Windows 11: list above, details below.
    #[default]
    Harbour = 1,
    /// Dense and exact: networks on the left, list in the middle, details on the right.
    Switchboard = 2,
    /// One big number: the current download on a coloured band, tall rows beneath.
    Skyline = 3,
}

impl Design {
    pub const ALL: [Self; 3] = [Self::Harbour, Self::Switchboard, Self::Skyline];

    pub fn number(self) -> u8 {
        self as u8
    }

    /// The one the settings name. The first for none, and for one only a newer version has.
    pub fn chosen(number: Option<NonZeroU8>) -> Self {
        let number = number.map_or(0, NonZeroU8::get);
        let mut all = Self::ALL.into_iter();
        all.find(|design| design.number() == number)
            .unwrap_or_default()
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Harbour => "Harbour",
            Self::Switchboard => "Switchboard",
            Self::Skyline => "Skyline",
        }
    }

    /// The hue a kind of network gets by itself. The others take what is free.
    fn hue(self, kind: NetworkKind) -> Option<Swatch> {
        let [wifi, usb, ethernet] = match self {
            Self::Harbour => [Swatch::Teal, Swatch::Amber, Swatch::Steel],
            Self::Switchboard => [Swatch::Steel, Swatch::Coral, Swatch::Violet],
            Self::Skyline => [Swatch::Steel, Swatch::Rose, Swatch::Amber],
        };
        match kind {
            NetworkKind::Wifi => Some(wifi),
            NetworkKind::Usb => Some(usb),
            NetworkKind::Ethernet => Some(ethernet),
            NetworkKind::Bridge | NetworkKind::Other => None,
        }
    }
}

/// A colour a network can have. Saved by [`Swatch::id`]; each look has its own shade of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Swatch {
    Teal,
    Amber,
    Steel,
    Rose,
    Violet,
    Lime,
    Cyan,
    Coral,
}

impl Swatch {
    pub const ALL: [Self; 8] = [
        Self::Teal,
        Self::Amber,
        Self::Steel,
        Self::Rose,
        Self::Violet,
        Self::Lime,
        Self::Cyan,
        Self::Coral,
    ];

    /// The original's names, so that its saved colours keep their meaning.
    pub fn id(self) -> &'static str {
        match self {
            Self::Teal => "teal",
            Self::Amber => "amber",
            Self::Steel => "steel",
            Self::Rose => "rose",
            Self::Violet => "violet",
            Self::Lime => "lime",
            Self::Cyan => "cyan",
            Self::Coral => "coral",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|swatch| swatch.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Teal => "Green",
            Self::Amber => "Amber",
            Self::Steel => "Blue",
            Self::Rose => "Rose",
            Self::Violet => "Violet",
            Self::Lime => "Lime",
            Self::Cyan => "Cyan",
            Self::Coral => "Orange",
        }
    }
}

/// One colour for every network: what the user picked, then its kind's own hue if that is free,
/// then the first free one. Networks are taken in the order of their ids, so that the answer
/// doesn't depend on which came first.
pub fn network_colours(
    design: Design,
    networks: &BTreeMap<NetworkId, NetworkKind>,
    preferences: &NetworkPreferences,
) -> BTreeMap<NetworkId, Swatch> {
    let mut colours = BTreeMap::new();
    let picked = |id: &NetworkId| {
        let id = preferences.get(id)?.color_id.as_deref()?;
        Swatch::from_id(id)
    };
    for id in networks.keys() {
        if let Some(swatch) = picked(id) {
            colours.insert(id.clone(), swatch);
        }
    }
    let is_free = |colours: &BTreeMap<NetworkId, Swatch>, swatch| {
        !colours.values().any(|used| *used == swatch)
    };
    for (id, kind) in networks {
        if let Some(hue) = design.hue(*kind)
            && !colours.contains_key(id)
            && is_free(&colours, hue)
        {
            colours.insert(id.clone(), hue);
        }
    }
    for (at, id) in networks.keys().enumerate() {
        if !colours.contains_key(id) {
            let free = Swatch::ALL
                .into_iter()
                .find(|swatch| is_free(&colours, *swatch))
                .unwrap_or(Swatch::ALL[at % Swatch::ALL.len()]);
            colours.insert(id.clone(), free);
        }
    }
    colours
}

/// Ink and lines for one kind of surface.
#[derive(Clone, Copy)]
pub struct Inks {
    pub surface: Hsla,
    pub line: Hsla,
    pub ink: Hsla,
    pub soft: Hsla,
    /// The part of a bar or grid that has not arrived.
    pub empty: Hsla,
    /// In the order of [`Swatch::ALL`].
    swatches: [Hsla; 8],
}

impl Inks {
    pub fn swatch(&self, swatch: Swatch) -> Hsla {
        self.swatches[swatch as usize]
    }
}

/// Windows' own colours, as `0xrrggbb`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Contrast {
    pub window: u32,
    pub text: u32,
    pub highlight: u32,
    pub on_highlight: u32,
}

#[derive(Clone, Copy)]
pub struct Look {
    pub design: Design,
    pub dark: bool,
    /// In Windows' high contrast mode, with its colours.
    pub contrast: bool,
    pub page: Hsla,
    pub main: Inks,
    /// The band behind the current download. Same as `main` except in Skyline.
    pub band: Inks,
    pub accent: Hsla,
    pub on_accent: Hsla,
    pub good: Hsla,
    pub warn: Hsla,
    pub bad: Hsla,
    pub hover: Hsla,
    pub chosen: Hsla,
    pub radius: Pixels,
    pub row: Pixels,
    pub text: Pixels,
    pub small: Pixels,
    pub font: &'static str,
    pub display: &'static str,
    pub figures: &'static str,
}

impl Global for Look {}

const LIGHT: [u32; 8] = [
    0x0b8a72, 0xd9730d, 0x5566c9, 0xb5525a, 0x6c5ac4, 0x5b8a1e, 0x0e7d93, 0xc4572a,
];
const DARK: [u32; 8] = [
    0x2fa88c, 0xd08a2e, 0x7d8fe0, 0xc97b7b, 0x9c8fd6, 0xa3c66a, 0x6db8c9, 0xd99168,
];

fn inks(surface: u32, line: u32, ink: u32, soft: u32, empty: u32, swatches: [u32; 8]) -> Inks {
    let colour = |hex: u32| rgb(hex).into();
    Inks {
        surface: colour(surface),
        line: colour(line),
        ink: colour(ink),
        soft: colour(soft),
        empty: colour(empty),
        swatches: swatches.map(colour),
    }
}

/// The set with some shades of its own.
fn with(mut set: [u32; 8], own: [(Swatch, u32); 3]) -> [u32; 8] {
    for (swatch, hex) in own {
        set[swatch as usize] = hex;
    }
    set
}

impl Look {
    pub fn new(design: Design, dark: bool) -> Self {
        let pick =
            |light: u32, night: u32| -> Hsla { rgb(if dark { night } else { light }).into() };
        let good = pick(0x146b3d, 0x5cc48d);
        let warn = pick(0x855300, 0xe0b04a);
        let bad = pick(0xc42b2b, 0xf08a8a);
        match design {
            Design::Harbour => {
                let main = if dark {
                    inks(0x22262a, 0x363c42, 0xe9edef, 0xa7b0b6, 0x343a40, DARK)
                } else {
                    inks(0xffffff, 0xdfe4e6, 0x1b2326, 0x566269, 0xe3e8ea, LIGHT)
                };
                Self {
                    design,
                    dark,
                    contrast: false,
                    page: pick(0xf1f4f5, 0x1a1d20),
                    main,
                    band: main,
                    accent: pick(0x0b7a66, 0x3cb898),
                    on_accent: pick(0xffffff, 0x06231b),
                    good,
                    warn,
                    bad,
                    hover: pick(0xf4f7f8, 0x2a2f34),
                    chosen: pick(0xe2f1ee, 0x213c38),
                    radius: px(8.),
                    row: px(50.),
                    text: px(14.),
                    small: px(12.),
                    font: "Segoe UI",
                    display: "Segoe UI",
                    figures: "Segoe UI",
                }
            }
            Design::Switchboard => {
                use Swatch::{Coral, Steel, Violet};
                let main = if dark {
                    let own = [(Steel, 0x4a9be8), (Coral, 0xd9822b), (Violet, 0xa57be0)];
                    let set = with(DARK, own);
                    inks(0x17191c, 0x31363b, 0xe6e8ea, 0x9ba3aa, 0x2b3035, set)
                } else {
                    let own = [(Steel, 0x0f6fc4), (Coral, 0xc2570c), (Violet, 0x7a4fc0)];
                    let set = with(LIGHT, own);
                    inks(0xfbfbfa, 0xcdd1d3, 0x16191c, 0x555d63, 0xe0e3e4, set)
                };
                Self {
                    design,
                    dark,
                    contrast: false,
                    page: pick(0xe9ebec, 0x0f1113),
                    main,
                    band: main,
                    // Colour is kept for networks and states, so the main button is ink.
                    accent: pick(0x16191c, 0xe6e8ea),
                    on_accent: pick(0xfbfbfa, 0x17191c),
                    good,
                    warn,
                    bad,
                    hover: pick(0xf0f2f2, 0x1f2226),
                    chosen: pick(0xdde8f2, 0x1d2f40),
                    radius: px(2.),
                    row: px(26.),
                    text: px(12.5),
                    small: px(11.),
                    font: "Segoe UI",
                    display: "Cascadia Mono",
                    figures: "Cascadia Mono",
                }
            }
            Design::Skyline => {
                use Swatch::{Amber, Rose, Steel};
                let main = if dark {
                    let own = [(Steel, 0x8088ff), (Rose, 0xe0557f), (Amber, 0xb88a1c)];
                    let set = with(DARK, own);
                    inks(0x1c1a2e, 0x34314e, 0xeceaf8, 0xaaa6c8, 0x35324f, set)
                } else {
                    let own = [(Steel, 0x4340cf), (Rose, 0xd8436f), (Amber, 0xc98500)];
                    let set = with(LIGHT, own);
                    inks(0xffffff, 0xe0deef, 0x1d1a3a, 0x5f5b80, 0xe6e4f3, set)
                };
                // On a dark band in both modes, so both use the lighter set.
                let own = [(Steel, 0x868dff), (Rose, 0xe85a86), (Amber, 0xb98d22)];
                let surface = if dark { 0x25224a } else { 0x221f5c };
                let set = with(DARK, own);
                Self {
                    design,
                    dark,
                    contrast: false,
                    page: pick(0xf3f2fa, 0x131222),
                    main,
                    band: inks(surface, 0x4a4688, 0xffffff, 0xc3c0e6, 0x3a3672, set),
                    accent: pick(0x4340cf, 0x8f96ff),
                    on_accent: pick(0xffffff, 0x14122b),
                    good,
                    warn,
                    bad,
                    hover: pick(0xf7f6fd, 0x242139),
                    chosen: pick(0xe9e8fb, 0x2c2952),
                    radius: px(12.),
                    row: px(58.),
                    text: px(14.),
                    small: px(12.),
                    font: "Segoe UI",
                    display: "Bahnschrift",
                    figures: "Bahnschrift",
                }
            }
        }
    }

    /// The same layout in the few colours the user has picked in Windows.
    pub fn in_contrast(self, colours: Contrast) -> Self {
        let colour = |hex: u32| -> Hsla { rgb(hex).into() };
        let (ground, text) = (colour(colours.window), colour(colours.text));
        let dark = ground.l < 0.5;
        let main = Inks {
            surface: ground,
            line: text,
            ink: text,
            soft: text,
            empty: ground,
            swatches: if dark { DARK } else { LIGHT }.map(colour),
        };
        Self {
            dark,
            contrast: true,
            page: ground,
            main,
            band: main,
            accent: colour(colours.highlight),
            on_accent: colour(colours.on_highlight),
            // A word is always next to these.
            good: text,
            warn: text,
            bad: text,
            // What is chosen has a mark at its side or a tick.
            hover: ground,
            chosen: ground,
            ..self
        }
    }

    /// Installs this look for our own drawing and for the kit's controls.
    pub fn install(self, cx: &mut App) {
        let mode = if self.dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        Theme::change(mode, None, cx);
        Theme::update(cx, |theme| {
            let main = self.main;
            theme.font_family = self.font.into();
            theme.font_size = self.text;
            theme.radius = self.radius;
            theme.radius_lg = self.radius;
            theme.shadow = false;
            // Not only while something scrolls: it is what says that there is more below.
            theme.scrollbar_mode = ScrollbarMode::Always;
            // The surface of dialogs too, so the text on it is what `Inks` promises.
            theme.background = main.surface;
            theme.foreground = main.ink;
            theme.border = main.line;
            theme.input = main.soft.opacity(0.7);
            theme.muted = main.empty;
            theme.muted_foreground = main.soft;
            theme.popover = main.surface;
            theme.popover_foreground = main.ink;
            theme.accent = self.chosen;
            theme.accent_foreground = main.ink;
            theme.ring = self.accent;
            theme.caret = main.ink;
            theme.link = self.accent;
            theme.switch = main.soft.opacity(0.7);
            theme.overlay = black().opacity(if self.dark { 0.55 } else { 0.35 });
            theme.primary = self.accent;
            theme.primary_hover = self.accent.opacity(0.88);
            theme.primary_active = self.accent.opacity(0.76);
            theme.primary_foreground = self.on_accent;
            theme.button_primary = self.accent;
            theme.button_primary_hover = self.accent.opacity(0.88);
            theme.button_primary_active = self.accent.opacity(0.76);
            theme.button_primary_foreground = self.on_accent;
            let danger = self.bad;
            let on_danger = if self.dark {
                self.page
            } else {
                rgb(0xffffff).into()
            };
            theme.danger = danger;
            theme.danger_foreground = on_danger;
            theme.button_danger = danger;
            theme.button_danger_hover = danger.opacity(0.88);
            theme.button_danger_active = danger.opacity(0.76);
            theme.button_danger_foreground = on_danger;
            theme.table = main.surface;
            theme.table_head = main.surface;
            theme.table_head_foreground = main.soft;
            theme.table_row_border = main.line.opacity(0.6);
            theme.table_hover = self.hover;
            theme.table_active = self.chosen;
            theme.table_active_border = self.accent;
        });
        cx.set_global(self);
        cx.refresh_windows();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Rgba;
    use multi_streams_types::state::NetworkPreference;

    fn contrast(a: Hsla, b: Hsla) -> f32 {
        let light = |colour: Hsla| {
            let Rgba { r, g, b, .. } = colour.into();
            let part = |c: f32| {
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * part(r) + 0.7152 * part(g) + 0.0722 * part(b)
        };
        let (a, b) = (light(a), light(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_look_is_readable() {
        for design in Design::ALL {
            for dark in [false, true] {
                let look = Look::new(design, dark);
                for inks in [look.main, look.band] {
                    for ink in [inks.ink, inks.soft] {
                        assert!(contrast(ink, inks.surface) >= 4.5, "{design:?} {dark}");
                    }
                    for swatch in Swatch::ALL {
                        let seen = contrast(inks.swatch(swatch), inks.surface);
                        assert!(seen >= 3.0, "{design:?} {dark} {swatch:?}: {seen}");
                    }
                }
                for state in [look.good, look.warn, look.bad] {
                    for under in [look.main.surface, look.chosen, look.hover] {
                        assert!(contrast(state, under) >= 4.5, "{design:?} {dark}");
                    }
                }
                for under in [look.page, look.chosen, look.hover] {
                    assert!(contrast(look.main.soft, under) >= 4.5, "{design:?} {dark}");
                }
                assert!(contrast(look.on_accent, look.accent) >= 4.5);
                let on_danger = if dark {
                    look.page
                } else {
                    rgb(0xffffff).into()
                };
                assert!(contrast(on_danger, look.bad) >= 4.5, "{design:?} {dark}");
            }
        }
    }

    #[test]
    fn a_look_is_saved_as_its_number() {
        assert_eq!(Design::chosen(None), Design::Harbour);
        for design in Design::ALL {
            assert_eq!(Design::chosen(NonZeroU8::new(design.number())), design);
        }
        assert_eq!(Design::chosen(NonZeroU8::new(4)), Design::Harbour);
    }

    fn networks(list: &[(&str, NetworkKind)]) -> BTreeMap<NetworkId, NetworkKind> {
        list.iter()
            .map(|(id, kind)| ((*id).into(), *kind))
            .collect()
    }

    #[test]
    fn networks_get_the_picked_colour_then_their_kinds_then_a_free_one() {
        use NetworkKind::{Bridge, Ethernet, Usb, Wifi};
        let list = networks(&[
            ("a", Usb),
            ("b", Usb),
            ("c", Wifi),
            ("d", Ethernet),
            ("e", Bridge),
        ]);
        let mut preferences = NetworkPreferences::new();
        // It takes Wi-Fi's own hue.
        let picked = NetworkPreference {
            color_id: Some("teal".into()),
            ..Default::default()
        };
        preferences.insert("d".into(), picked);
        let colours = network_colours(Design::Harbour, &list, &preferences);
        assert_eq!(colours["d"], Swatch::Teal);
        assert_eq!(colours["a"], Swatch::Amber);
        assert_eq!(colours["b"], Swatch::Steel);
        assert_eq!(colours["c"], Swatch::Rose);
        assert_eq!(colours["e"], Swatch::Violet);

        // One that is no colour of ours counts as none.
        preferences.get_mut("d").unwrap().color_id = Some("#fff".into());
        let colours = network_colours(Design::Harbour, &list, &preferences);
        assert_eq!(colours["d"], Swatch::Steel);
        assert_eq!(colours["c"], Swatch::Teal);
    }

    #[test]
    fn colours_repeat_only_once_all_are_used() {
        let ids: Vec<String> = (0..10).map(|at| format!("n{at}")).collect();
        let list: Vec<(&str, NetworkKind)> = ids
            .iter()
            .map(|id| (id.as_str(), NetworkKind::Wifi))
            .collect();
        for design in Design::ALL {
            let colours = network_colours(design, &networks(&list), &NetworkPreferences::new());
            assert_eq!(colours.len(), 10);
            let mut used: Vec<Swatch> = colours.values().copied().collect();
            used.sort();
            used.dedup();
            assert_eq!(used.len(), 8);
        }
    }
}
