//! The download on show: its speed, its networks, its blocks, and the live Streams picker.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::base::ElementExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::live_region::LiveRegion;
use gpui_kit::component::menu::DropdownMenu as _;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, Pixels, Role, SharedString, Window, div, px,
};
use multi_streams_types::display_path::to_display_path;
use multi_streams_types::format::{
    Connections, format_bytes, format_duration, format_speed, format_speed_limit,
    link_without_login,
};
use multi_streams_types::ids::{DownloadId, NetworkId};
use multi_streams_types::remote::FilesAtOnce;
use multi_streams_types::state::{
    DownloadStatus, NetworkStatus, SpeedUnit, Stream, StreamStatus, Streams, Transfer,
};

use crate::actions::{Action, main_actions, offers};
use crate::charts::{BlockGrid, Cell, Ends, Pen, Series, Shape, SpeedChart, cells};
use crate::item::{elapsed_seconds, plain};
use crate::list::{action_icon, shares, state_colour};
use crate::look::{Design, Inks, Look};
use crate::networks::{
    comparisons, is_about_server, proxy_name, share_text, status_text, waiting_text,
};
use crate::ui::{
    Choice, Picker, bar, caption, column, failure, icon_button, mark, note, picker, read_as,
    remember, row, said, soft, soft_said, warning,
};
use crate::uploads::{
    count_text, files_choices, files_word, folder_result, question_text, question_title,
    result_text, software_text, subject,
};
use crate::window::{Shell, fill_menu};

/// How many streams of one network are listed one by one. The rest are counted.
const MOST_STREAMS: usize = 128;

struct NetworkView {
    id: NetworkId,
    name: String,
    colour: Hsla,
    status: NetworkStatus,
    enabled: bool,
    /// Its state in a word, or nothing while it is simply running.
    state: Option<&'static str>,
    error: Option<String>,
    speed: String,
    limited_to: Option<String>,
    share: String,
    part: f32,
    bytes: String,
    streams: Vec<String>,
    stream_count: usize,
    proxy: Option<String>,
}

/// How high the speeds are next to the chunks.
const STRIP: Pixels = px(58.);

/// Everything the parts below show of one download, read from the engine's state once a frame.
struct View {
    id: DownloadId,
    name: String,
    state: &'static str,
    state_colour: Hsla,
    is_running: bool,
    is_unfinished: bool,
    is_done: bool,
    speed_name: String,
    speed: String,
    facts: Vec<(&'static str, String)>,
    summary: String,
    percent: Option<u8>,
    shares: Vec<(Hsla, f32)>,
    failure: Option<(String, String)>,
    warnings: Vec<String>,
    /// An id, a name, and where: what the lines at the end say.
    places: Vec<(&'static str, &'static str, String)>,
    /// What an upload asks, in full.
    question: Option<(&'static str, String)>,
    /// What a finished upload can be relied on for, and whether that is enough.
    result: Option<(String, bool)>,
    /// How many files of a folder are sent at the same time.
    files_at_once: Option<FilesAtOnce>,
    is_single_upload: bool,
    networks: Vec<NetworkView>,
    /// What networks brought that are hidden now.
    hidden: Option<String>,
    comparison: Option<(String, String)>,
    /// `None` when the file can't be split.
    streams: Option<Streams>,
    running_streams: usize,
    series: Vec<(String, Hsla, Vec<f64>)>,
    ends: Ends,
    unit: SpeedUnit,
    cells: Rc<[Cell]>,
    colours: Rc<BTreeMap<NetworkId, (Hsla, String)>>,
    chunk_words: String,
    main_actions: Vec<Action>,
    working: Option<Action>,
}

impl View {
    fn is_upload(&self) -> bool {
        self.is_single_upload || self.files_at_once.is_some()
    }
}

impl Shell {
    fn view(&self, look: &Look, inks: &Inks, cx: &Context<Self>) -> Option<View> {
        let desk = self.desk.read(cx);
        let item = desk.current_item()?;
        let (info, unit) = (item.info(), desk.unit());
        let now = desk.now();
        let faces = desk.faces();
        let settings = desk.settings();
        let is_running = item.is_unfinished() && info.status == DownloadStatus::Downloading;
        let upload = item.upload();
        let is_paused = matches!(info.status, DownloadStatus::Paused { .. });
        let seconds = elapsed_seconds(info, now.wall);
        let average = match seconds {
            Some(seconds) if seconds > 0.0 => info.bytes_downloaded as f64 / seconds,
            _ => 0.0,
        };

        let shown = |id: &NetworkId| faces.get(id).filter(|face| !face.hidden);
        let mut networks = Vec::new();
        let mut hidden_bytes = 0;
        let groups = item
            .live()
            .map(|held| held.by_network())
            .unwrap_or_default();
        for network in &info.networks {
            let Some(face) = shown(&network.id) else {
                hidden_bytes += network.bytes_downloaded;
                continue;
            };
            let streams: Vec<&Stream> = groups
                .iter()
                .find(|group| group.network.id == network.id)
                .map(|group| match &group.connections {
                    Connections::Streams(streams) => streams.clone(),
                    Connections::Peers(_) => Vec::new(),
                })
                .unwrap_or_default();
            let limit = face.preference.speed_limit.filter(|_| is_running);
            let (speed, limited_to) = match limit {
                Some(limit) => {
                    let limit = limit.get() as f64;
                    (
                        format_speed(network.speed, unit),
                        Some(format_speed_limit(limit, unit)),
                    )
                }
                None if is_running && network.speed > 0.0 => {
                    (format_speed(network.speed, unit), None)
                }
                None => ("—".to_owned(), None),
            };
            let proxy = face.preference.proxy.as_ref().filter(|proxy| proxy.enabled);
            networks.push(NetworkView {
                id: network.id.clone(),
                name: face.name.clone(),
                colour: inks.swatch(face.swatch),
                enabled: network.is_enabled(),
                state: status_text(network),
                error: match &network.status {
                    NetworkStatus::Failed(error) => Some(plain(error.user_text())),
                    _ => None,
                },
                status: network.status.clone(),
                speed,
                limited_to,
                share: share_text(network.bytes_downloaded, info.bytes_downloaded),
                part: network.bytes_downloaded as f32 / item.wanted_bytes().max(1) as f32,
                bytes: format_bytes(network.bytes_downloaded as f64),
                stream_count: streams.len(),
                streams: streams
                    .iter()
                    .take(MOST_STREAMS)
                    .enumerate()
                    .map(|(index, stream)| stream_text(index, stream, item.is_upload(), unit))
                    .collect(),
                proxy: proxy.map(|proxy| format!("PROXY · {}", proxy_name(proxy.kind))),
            });
        }

        let compared: Vec<(String, f64, u64)> = info
            .networks
            .iter()
            .filter_map(|network| {
                let name = shown(&network.id)?.name.clone();
                Some((name, network.speed, network.bytes_downloaded))
            })
            .collect();
        let compared = if is_paused {
            Vec::new()
        } else {
            comparisons(&compared)
        };
        let by_speed = is_running && info.networks.iter().any(|network| network.speed > 0.0);
        let comparison = (!compared.is_empty()).then(|| {
            let (name, times) = &compared[self.compared % compared.len()];
            let mut tip = if by_speed {
                format!("Total speed is {times:.1}× faster than {name} alone")
            } else {
                format!("In all it is {times:.1}× compared to {name} alone")
            };
            if compared.len() > 1 {
                tip.push_str(" (click to toggle)");
            }
            (format!("{times:.1}× {} alone", short_name(name)), tip)
        });

        let http = item.http();
        let mut facts = Vec::new();
        if item.is_done() {
            facts.push(("Size", format_bytes(info.bytes_downloaded as f64)));
            facts.extend(seconds.map(|seconds| ("Time", format_duration(seconds))));
        } else {
            facts.extend(seconds.map(|seconds| ("Elapsed", format_duration(seconds))));
            if let Some(left) = item.time_left().filter(|_| is_running) {
                facts.push(("Left", left));
            }
            facts.extend(seconds.map(|_| ("Average", format_speed(average, unit))));
        }
        if let Some(upload) = upload {
            if !item.is_done() && info.bytes_sent > 0 {
                facts.push(("On its way", format_bytes(info.bytes_sent as f64)));
            }
            if let Some(progress) = &upload.progress {
                let over = progress.done + progress.skipped + progress.failed;
                let files = format!("{} of {}", count_text(over), count_text(progress.total));
                facts.push(("Files", files));
            }
            if let Some(greeting) = &upload.greeting {
                facts.push(("Server", software_text(greeting)));
            }
            let stops: usize = upload
                .files
                .iter()
                .map(|file| file.resume_points.len())
                .sum();
            if stops > 0 {
                facts.push(("Interrupted", stops.to_string()));
            }
        }
        if let Some(peak) = info.peak_speed {
            facts.push(("Peak", format_speed(peak, unit)));
        }
        if item.is_done() {
            let used = info
                .networks
                .iter()
                .filter(|network| network.bytes_downloaded > 0);
            facts.push(("Networks", used.count().to_string()));
            if let Some(http) = http {
                facts.push(("Most streams", http.peak_streams.to_string()));
            }
        }
        let retries: u32 = info.networks.iter().map(|network| network.retries).sum();
        if retries > 0 {
            facts.push(("Retries", retries.to_string()));
        }

        let mut warnings = Vec::new();
        let host = item.host();
        match item.stalled() {
            // For an upload the server is meant more often than the network, and it is one's own.
            Some(why)
                if item
                    .live()
                    .and_then(waiting_text)
                    .is_none_or(is_about_server) =>
            {
                warnings.push(match why.starts_with("Connecting") {
                    true => format!("{why}…"),
                    false => format!("{why}. Is it on, and is its FTP server running?"),
                });
            }
            _ => warnings.extend(item.live().and_then(waiting_text).map(str::to_owned)),
        }
        if let Some(upload) = upload.filter(|_| !item.is_done()) {
            let waiting = upload.waiting.as_ref().filter(|_| !is_running);
            warnings.extend(waiting.map(|waiting| plain(&waiting.reason.text(&host))));
            if upload.files.iter().any(|file| file.old_writer.is_some()) {
                warnings.push(format!(
                    "An old connection may still be open on {host} and change the file. Restarting \
                     the FTP server there ends it."
                ));
            }
        }
        if matches!(info.status, DownloadStatus::Queued { .. }) {
            warnings.extend(desk.schedule_wait());
        }
        if is_running && http.is_some_and(|http| http.disk_limited) {
            warnings
                .push("Your drive can’t save any faster, so this download is going slower.".into());
        }
        // What was just picked shows at once, before the engine has answered.
        let streams = http
            .and_then(|http| http.streams_per_network)
            .map(|streams| desk.asked_streams(info.id).unwrap_or(streams));
        if item.is_unfinished() && http.is_some() && streams.is_none() {
            warnings.push(if info.total_bytes == 0 {
                "Uses one connection. The file size is unknown.".into()
            } else {
                "Uses one connection. This server doesn’t support parallel downloads.".into()
            });
        }

        let order: Vec<NetworkId> = info
            .networks
            .iter()
            .map(|network| network.id.clone())
            .collect();
        let (cells, count, block_size) = match item.live().map(|held| &held.transfer) {
            Some(Transfer::Http(http)) if http.blocks.len() > 1 => (
                cells(&http.blocks, &order),
                http.blocks.len(),
                http.details.block_size,
            ),
            _ => (Vec::new(), 0, 0),
        };
        let colours = order.iter().map(|id| {
            let look = shown(id).map(|face| (inks.swatch(face.swatch), face.name.clone()));
            let look = look.unwrap_or_else(|| (inks.soft, "Hidden networks".into()));
            (id.clone(), look)
        });

        // The hidden ones are one grey line, so that the total still adds up.
        let mut series: Vec<(String, Hsla, Vec<f64>)> = Vec::new();
        let mut unseen: Vec<f64> = Vec::new();
        for id in &order {
            let Some(samples) = info.speed_history.get(id) else {
                continue;
            };
            if let Some(face) = shown(id) {
                series.push((face.name.clone(), inks.swatch(face.swatch), samples.clone()));
            } else {
                unseen.resize(unseen.len().max(samples.len()), 0.0);
                for (sum, speed) in unseen.iter_mut().zip(samples) {
                    *sum += speed;
                }
            }
        }
        if unseen.iter().any(|speed| *speed > 0.0) {
            series.push(("Hidden networks".into(), inks.soft, unseen));
        }

        let limit = settings.speed_limit_now().map(|limit| {
            let limit = format_speed_limit(limit.get() as f64, unit);
            let word = if settings.slow_mode {
                "Slow mode"
            } else {
                "Limit"
            };
            format!(" · {word} {limit}")
        });
        let speed = if item.is_done() {
            format_speed(average, unit)
        } else if is_running {
            format_speed(info.speed, unit)
        } else {
            "—".into()
        };
        let percent = item.percent();
        let summary = match percent.filter(|_| !item.is_done()) {
            Some(percent) => format!("{percent}% · {}", item.amounts()),
            None if item.is_done() => String::new(),
            None => item.amounts(),
        };
        Some(View {
            id: item.id(),
            name: item.name(),
            state: item.state_word(),
            state_colour: state_colour(item, look),
            is_running,
            is_unfinished: item.is_unfinished(),
            is_done: item.is_done(),
            speed_name: if item.is_done() {
                "Average speed".into()
            } else {
                format!("Total speed{}", limit.unwrap_or_default())
            },
            speed,
            facts,
            summary,
            percent,
            shares: shares(item, &faces, look, inks),
            failure: item.failure().map(|text| {
                let progress = upload.and_then(|upload| upload.progress.as_ref());
                let partly = progress.filter(|progress| progress.failed > 0);
                if let Some(progress) = partly {
                    return (folder_result(progress), text);
                }
                let title = match info.status {
                    _ if item.is_upload() => "Upload failed",
                    DownloadStatus::Cancelled => "Download cancelled",
                    _ => "Download failed",
                };
                (title.into(), text)
            }),
            warnings,
            places: {
                let link = plain(&link_without_login(&info.url));
                let shown =
                    |path: &PathBuf| plain(&to_display_path(&path.to_string_lossy(), desk.home()));
                let mut places = Vec::new();
                if let Some(upload) = upload {
                    let word = if item.is_done() {
                        "Uploaded to"
                    } else {
                        "Uploading to"
                    };
                    places.push(("link", word, link));
                    places.extend(upload.source().map(|path| ("path", "From", shown(path))));
                    let partial = upload.files.first().filter(|_| !upload.is_folder());
                    let partial = partial.and_then(|file| file.partial_path());
                    let is_stopped = item.is_unfinished() && !is_running;
                    if let Some(partial) = partial.filter(|_| is_stopped) {
                        let partial = plain(&partial.to_string());
                        places.push(("partial", "Until it is whole", partial));
                    } else if item.is_failed()
                        && let [first, more @ ..] = &item.left_there()[..]
                    {
                        let more = match more.len() {
                            0 => String::new(),
                            more => format!(" and {more} more"),
                        };
                        let text = format!("{first}{more}");
                        places.push(("partial", "Unfinished on the server", text));
                    }
                } else {
                    let word = if item.is_done() {
                        "Saved to"
                    } else {
                        "Saving to"
                    };
                    let path = info.destination_path.as_ref();
                    places.extend(path.map(|path| ("path", word, shown(path))));
                    places.push(("link", "From", link));
                }
                places
            },
            question: item.question().and_then(|question| {
                let (file, sent) = subject(upload?, question);
                let text = question_text(&question.kind, &host, &file, sent);
                Some((question_title(&question.kind), text))
            }),
            result: upload
                .filter(|_| item.is_done())
                .map(|upload| (result_text(upload), !item.is_unsure())),
            files_at_once: upload
                .filter(|_| item.is_unfinished())
                .and_then(|upload| upload.progress.as_ref())
                .map(|progress| desk.asked_files(info.id).unwrap_or(progress.files_at_once)),
            is_single_upload: item.is_unfinished()
                && upload.is_some_and(|upload| !upload.is_folder()),
            networks,
            hidden: (hidden_bytes > 0).then(|| {
                let share = share_text(hidden_bytes, info.bytes_downloaded);
                format!("{} · {share}", format_bytes(hidden_bytes as f64))
            }),
            comparison,
            streams: streams.filter(|_| item.is_unfinished()),
            running_streams: groups
                .iter()
                .map(|group| match &group.connections {
                    Connections::Streams(streams) => streams
                        .iter()
                        .filter(|stream| stream.claim().is_some())
                        .count(),
                    Connections::Peers(_) => 0,
                })
                .sum(),
            series,
            ends: match (item.is_done() || item.is_failed(), is_running) {
                (true, _) => Ends::End,
                (_, true) => Ends::Now,
                _ => Ends::Pause,
            },
            unit,
            chunk_words: format!("{count} chunks · {} each", format_bytes(block_size as f64)),
            cells: cells.into(),
            colours: Rc::new(colours.collect()),
            main_actions: main_actions(item),
            working: desk.working(item.id()),
        })
    }

    // --- the parts ------------------------------------------------------------------------------

    fn title(&self, view: &View, look: &Look, inks: &Inks) -> AnyElement {
        column()
            .min_w_0()
            .child(
                div()
                    .id("current-name")
                    .role(Role::Heading)
                    .aria_label(view.name.clone())
                    .truncate()
                    .font_family(look.display)
                    .text_size(px(18.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(view.name.clone()),
            )
            .child(
                row()
                    .gap(px(8.))
                    .text_size(look.small)
                    .text_color(inks.soft)
                    .child(
                        LiveRegion::new("current-state", view.state)
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            // On the band of look 3 the page's own state colours are too dark.
                            .text_color(if inks.surface == look.main.surface {
                                view.state_colour
                            } else {
                                inks.ink
                            }),
                    )
                    .child(div().truncate().child(view.summary.clone())),
            )
            .into_any_element()
    }

    fn actions(&self, view: &View, cx: &mut Context<Self>) -> AnyElement {
        let id = view.id;
        let buttons = view.main_actions.iter().enumerate().map(|(index, action)| {
            let action = *action;
            let working = view.working == Some(action);
            let label = if working {
                action.working()
            } else {
                action.label()
            };
            let button = Button::new(SharedString::from(action.label()))
                .label(label)
                .icon(action_icon(action))
                .loading(working)
                .disabled(view.working.is_some())
                .when(index == 0, |this| this.primary())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.desk
                        .update(cx, |desk, cx| desk.run(action, vec![id], cx));
                }));
            div()
                .child(button)
                .on_prepaint(remember(format!("do-{}", action.label())))
        });
        let buttons: Vec<_> = buttons.collect();
        let desk = self.desk.clone();
        let more = icon_button(
            "more",
            IconName::Ellipsis,
            format!("More actions for {}", view.name),
        )
        .dropdown_menu(move |menu, _, cx| {
            let groups = {
                let desk = desk.read(cx);
                offers(&desk.items(&[id]))
            };
            fill_menu(menu, &groups, &desk)
        });
        row()
            .flex_none()
            .gap(px(8.))
            .children(buttons)
            .child(div().child(more).on_prepaint(remember("more")))
            .into_any_element()
    }

    fn troubles(&self, view: &View, look: &Look) -> Option<AnyElement> {
        let failed = view.failure.as_ref().map(|(title, text)| {
            column()
                .child(
                    said(title.clone())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(look.bad),
                )
                .child(failure("failure", text, look))
        });
        let asked = view.question.as_ref().map(|(title, text)| {
            column()
                .child(
                    said(*title)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(look.warn),
                )
                .child(note("question", text.clone(), look))
        });
        let result = view.result.as_ref().map(|(text, is_enough)| {
            if *is_enough {
                note("result", text.clone(), look)
            } else {
                warning("result", text.clone(), look)
            }
        });
        if failed.is_none() && asked.is_none() && result.is_none() && view.warnings.is_empty() {
            return None;
        }
        let words = view.warnings.join(" ");
        let warned = (!words.is_empty()).then(|| warning("waiting", words, look));
        Some(
            column()
                .gap(px(4.))
                .children(failed)
                .children(asked)
                .children(warned)
                .children(result)
                .into_any_element(),
        )
    }

    fn speed(
        &self,
        view: &View,
        look: &Look,
        inks: &Inks,
        size: f32,
        roomy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let news = self.desk.read(cx).news().map(str::to_owned);
        let chip = view.comparison.clone().map(|(text, tip)| {
            Button::new("comparison")
                .label(text)
                .outline()
                .xsmall()
                .accessibility_label(tip.clone())
                .tooltip(tip)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.compared = this.compared.wrapping_add(1);
                    cx.notify();
                }))
        });
        let chip = chip.map(|chip| div().child(chip).on_prepaint(remember("comparison")));
        // Next to the number only where even a long name fits there.
        let (beside, below) = if roomy { (chip, None) } else { (None, chip) };
        column()
            .flex_none()
            .child(caption(view.speed_name.clone(), look, inks))
            .child(
                row()
                    .gap(px(10.))
                    .child(
                        read_as(
                            div().id("speed"),
                            format!("{}: {}", view.speed_name, view.speed),
                        )
                        .font_family(look.display)
                        .text_size(px(size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(view.speed.clone()),
                    )
                    .children(beside),
            )
            .children(below.map(|chip| div().flex().child(chip)))
            .child(
                // Always there, so that nothing jumps when there is something to say.
                div()
                    .h(px(18.))
                    .text_size(look.small)
                    .text_color(inks.soft)
                    .truncate()
                    .children(news.map(|text| div().id("news-text").child(text))),
            )
            .into_any_element()
    }

    fn facts(&self, view: &View, look: &Look, inks: &Inks) -> AnyElement {
        div()
            .flex()
            .flex_wrap()
            .gap_x(px(18.))
            .gap_y(px(4.))
            .children(view.facts.iter().map(|(name, value)| {
                read_as(column().id(*name), format!("{name}: {value}"))
                    .child(soft(*name, look).text_color(inks.soft))
                    .child(div().font_family(look.figures).child(value.clone()))
            }))
            .into_any_element()
    }

    fn chart(
        &self,
        view: &View,
        look: &Look,
        inks: &Inks,
        height: Option<Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let fastest = (0..multi_streams_types::state::SPEED_HISTORY_SECONDS)
            .map(|slot| {
                let at =
                    |samples: &Vec<f64>| samples.iter().rev().nth(slot).copied().unwrap_or(0.0);
                view.series
                    .iter()
                    .map(|(_, _, samples)| at(samples))
                    .sum::<f64>()
            })
            .fold(0.0, f64::max);
        let fastest = format_speed(fastest, view.unit);
        let chart = SpeedChart {
            shape: match look.design {
                Design::Harbour => Shape::Bands,
                Design::Switchboard => Shape::Lines,
                Design::Skyline => Shape::Bars,
            },
            inks: *inks,
            series: view
                .series
                .iter()
                .map(|(name, colour, samples)| Series {
                    name: name.clone(),
                    // Only the lines are faded: the words above them are to be read.
                    colour: if view.is_running || view.is_done {
                        *colour
                    } else {
                        colour.opacity(0.45)
                    },
                    samples: samples.clone(),
                })
                .collect(),
            ends: view.ends,
            unit: view.unit,
            pen: Pen {
                font: look.font.into(),
                size: px(11.),
            },
        };
        div()
            .id("chart")
            .role(Role::Image)
            .aria_label(view.ends.told(&view.speed, &fastest))
            .flex_none()
            .w_full()
            .map(|this| match height {
                Some(height) => this.h(height),
                None => this.h_full(),
            })
            .on_mouse_move(cx.listener(|this, _, _, cx| this.redraw_soon(cx)))
            .on_hover(cx.listener(|this, _, _, cx| this.redraw_soon(cx)))
            .child(chart)
            .on_prepaint(remember("chart"))
            .into_any_element()
    }

    /// Auto, 4 to 128: a change reaches a running download at once.
    fn streams(
        &self,
        view: &View,
        look: &Look,
        inks: &Inks,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if let Some(files) = view.files_at_once {
            return Some(self.files(view, files, look, inks, window, cx));
        }
        if view.is_single_upload {
            let text = "One file uses one connection. This server can’t take a file in several \
                        pieces.";
            return Some(
                soft_said(text, look)
                    .text_color(inks.soft)
                    .into_any_element(),
            );
        }
        let current = view.streams?;
        let choices = stream_choices(current);
        let (desk, id) = (self.desk.clone(), view.id);
        let control = Picker {
            id: "streams",
            name: "Streams per network".into(),
            focus: self.streams_focus.clone(),
            choices: choices
                .iter()
                .map(|streams| stream_choice(*streams, *streams == current))
                .collect(),
            enabled: true,
        };
        let control = picker(control, look, inks, window, cx, move |index, _, cx| {
            let streams = choices[index];
            desk.update(cx, |desk, cx| desk.set_streams(id, streams, cx));
        });
        Some(
            column()
                .gap(px(5.))
                .child(
                    row()
                        .gap(px(8.))
                        .child(caption("Streams", look, inks))
                        .child(
                            soft_said(
                                format!("per network · {} running", view.running_streams),
                                look,
                            )
                            .text_color(inks.soft),
                        ),
                )
                .child(div().flex().child(control))
                .into_any_element(),
        )
    }

    /// How many files of a folder go at the same time, changed while it runs.
    fn files(
        &self,
        view: &View,
        current: FilesAtOnce,
        look: &Look,
        inks: &Inks,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let choices = files_choices();
        let (desk, id) = (self.desk.clone(), view.id);
        let control = Picker {
            id: "files-now",
            name: "Files at the same time".into(),
            focus: self.streams_focus.clone(),
            choices: choices
                .iter()
                .map(|files| Choice::new(files_word(*files), *files == current))
                .collect(),
            enabled: true,
        };
        let control = picker(control, look, inks, window, cx, move |index, _, cx| {
            let files = choices[index];
            desk.update(cx, |desk, cx| desk.set_files(id, files, cx));
        });
        column()
            .gap(px(5.))
            .child(
                row()
                    .gap(px(8.))
                    .child(caption("Files at the same time", look, inks))
                    .child(
                        soft_said(format!("{} running", view.running_streams), look)
                            .text_color(inks.soft),
                    ),
            )
            .child(div().flex().child(control))
            .into_any_element()
    }

    fn network_rows(&self, view: &View, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let inks = look.main;
        let rows = view
            .networks
            .iter()
            .map(|network| self.network_row(view, network, look, cx));
        let rows: Vec<AnyElement> = rows.collect();
        let hidden = view.hidden.clone().map(|text| {
            row()
                .id("hidden-networks")
                .role(Role::ListItem)
                .aria_label(format!("Hidden networks, {text}"))
                .justify_between()
                .py(px(6.))
                .text_color(inks.soft)
                .child("Hidden networks")
                .child(div().font_family(look.figures).child(text))
        });
        let title = if view.is_done {
            "Contribution by network"
        } else {
            "Networks"
        };
        column()
            .id("download-networks")
            .role(Role::List)
            .aria_label(title)
            .child(caption(title, look, &inks))
            .children(rows)
            .children(hidden)
            .into_any_element()
    }

    fn network_row(
        &self,
        view: &View,
        network: &NetworkView,
        look: &Look,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.main;
        let key = network.id.as_str().to_owned();
        let id = |part: &str| SharedString::from(format!("{part}-{key}"));
        let name = network.name.clone();
        let mut words = Vec::new();
        words.extend(network.state.map(str::to_owned));
        words.push(format!("{} · {}", network.bytes, network.share));
        words.extend(network.proxy.clone());
        words.extend(
            network
                .limited_to
                .as_ref()
                .map(|most| format!("Limited to {most}")),
        );
        let state_colour = match network.status {
            NetworkStatus::Failed(_) | NetworkStatus::Unreachable => look.bad,
            NetworkStatus::LimitReached => look.warn,
            _ => inks.soft,
        };
        let said = format!("{name}, {}, {}", network.speed, words.join(", "));

        let (download, for_switch) = (view.id, network.id.clone());
        let switch = view.is_unfinished.then(|| {
            Checkbox::new(id("use"))
                .accessibility_label(format!("Use {name}"))
                .checked(network.enabled)
                .on_change(cx.listener(move |this, on: &bool, _, cx| {
                    let (network, on) = (for_switch.clone(), *on);
                    this.desk
                        .update(cx, |desk, cx| desk.set_network(download, network, on, cx));
                }))
        });
        let (for_edit, for_fold) = (network.id.clone(), network.id.clone());
        let edit = icon_button(id("edit-here"), IconName::Pencil, format!("Edit {name}")).on_click(
            cx.listener(move |this, _, window, cx| {
                this.open_edit_network(for_edit.clone(), window, cx);
            }),
        );
        let open = self.unfolded.contains(&network.id);
        let count = match (network.stream_count, view.is_upload()) {
            (1, false) => "1 stream".to_owned(),
            (count, false) => format!("{count} streams"),
            (1, true) => "1 file".to_owned(),
            (count, true) => format!("{count} files"),
        };
        let fold = (network.stream_count > 0).then(|| {
            Button::new(id("fold"))
                .label(count.clone())
                .icon(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .ghost()
                .xsmall()
                .accessibility_label(format!(
                    "{} {count} of {name}",
                    if open { "Hide the" } else { "Show the" }
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.unfolded.remove(&for_fold) {
                        this.unfolded.insert(for_fold.clone());
                    }
                    cx.notify();
                }))
        });
        let streams = open.then(|| {
            column()
                .pl(px(30.))
                .text_size(look.small)
                .text_color(inks.soft)
                .font_family(look.figures)
                .children(
                    network
                        .streams
                        .iter()
                        .map(|text| crate::ui::said(text.clone()).truncate()),
                )
        });
        let error = network.error.clone();
        column()
            .id(id("part"))
            .role(Role::ListItem)
            .aria_label(match &error {
                Some(error) => format!("{said}, {error}"),
                None => said,
            })
            .py(px(6.))
            .border_b_1()
            .border_color(inks.line.opacity(0.6))
            .gap(px(4.))
            .child(
                row()
                    .gap(px(9.))
                    .children(switch.map(|switch| {
                        div()
                            .flex_none()
                            .child(switch)
                            .on_prepaint(remember(format!("use-{name}")))
                    }))
                    .child(
                        mark(look, network.colour)
                            .when(!network.enabled, |this| this.opacity(0.35)),
                    )
                    .child(
                        column()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(name.clone()),
                            )
                            .child(
                                soft(words.join(" · "), look)
                                    .truncate()
                                    .text_color(state_colour),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .font_family(look.figures)
                            .child(network.speed.clone()),
                    )
                    .children(fold.map(|fold| {
                        div()
                            .flex_none()
                            .child(fold)
                            .on_prepaint(remember(format!("fold-{name}")))
                    }))
                    .child(edit),
            )
            .child(bar(
                &[(network.colour, network.part)],
                px(4.),
                inks.empty,
                look.radius,
            ))
            .children(error.map(|error| {
                div()
                    .text_size(look.small)
                    .text_color(look.bad)
                    .child(error)
            }))
            .children(streams)
            .into_any_element()
    }

    fn blocks(
        &self,
        view: &View,
        look: &Look,
        inks: &Inks,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if view.cells.is_empty() {
            return None;
        }
        let colours = view.colours.clone();
        let grey = inks.soft;
        let grid = BlockGrid {
            cells: view.cells.clone(),
            colour: Rc::new(move |id| {
                colours
                    .get(id)
                    .cloned()
                    .unwrap_or_else(|| (grey, "Another network".into()))
            }),
            inks: *inks,
            radius: match look.design {
                Design::Switchboard => px(0.),
                _ => px(2.),
            },
            pen: Pen {
                font: look.font.into(),
                size: px(11.),
            },
            summary: view.chunk_words.clone(),
        };
        let done = view
            .percent
            .map_or(String::new(), |percent| format!(", {percent}% done"));
        Some(
            column()
                .size_full()
                .gap(px(4.))
                .child(caption("Chunks", look, inks))
                .child(
                    div()
                        .id("blocks")
                        .role(Role::Image)
                        .aria_label(format!("{}{done}", view.chunk_words))
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .on_mouse_move(cx.listener(|this, _, _, cx| this.redraw_soon(cx)))
                        .on_hover(cx.listener(|this, _, _, cx| this.redraw_soon(cx)))
                        .child(grid)
                        .on_prepaint(remember("blocks")),
                )
                .into_any_element(),
        )
    }

    /// The chunks, or the speeds in their place for a file that isn't fetched in chunks.
    fn chunks_or_chart(
        &self,
        view: &View,
        look: &Look,
        inks: &Inks,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.blocks(view, look, inks, cx)
            .unwrap_or_else(|| self.chart(view, look, inks, None, cx))
    }

    fn places(&self, view: &View, look: &Look, inks: &Inks) -> AnyElement {
        let line = |id: &'static str, name: &'static str, text: &str| {
            read_as(row().id(id), format!("{name}: {text}"))
                .gap(px(6.))
                .text_size(look.small)
                .child(div().flex_none().text_color(inks.soft).child(name))
                .child(div().truncate().child(text.to_owned()))
        };
        column()
            .gap(px(2.))
            .children(
                view.places
                    .iter()
                    .map(|(id, name, text)| line(id, name, text)),
            )
            .into_any_element()
    }

    fn progress(&self, view: &View, look: &Look, inks: &Inks, height: f32) -> AnyElement {
        let bar = bar(&view.shares, px(height), inks.empty, look.radius);
        div()
            .id("progress")
            .role(Role::ProgressIndicator)
            .aria_label(format!("Progress of {}", view.name))
            .aria_numeric_value(f64::from(view.percent.unwrap_or(0)))
            .aria_min_numeric_value(0.)
            .aria_max_numeric_value(100.)
            .w_full()
            .child(bar)
            .into_any_element()
    }

    // --- put together, one way for each look ----------------------------------------------------

    /// One below the other: Switchboard's right side, and every look in a small window.
    pub(crate) fn details_column(
        &mut self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.main;
        let Some(view) = self.view(look, &inks, cx) else {
            return note("no-details", "Pick a download to see more of it.", look);
        };
        column()
            .gap(px(14.))
            .child(self.title(&view, look, &inks))
            .child(self.actions(&view, cx))
            .children(self.troubles(&view, look))
            .when(!view.is_done, |this| {
                this.child(self.progress(&view, look, &inks, 8.))
            })
            .child(self.speed(&view, look, &inks, 30., false, cx))
            .child(self.chart(&view, look, &inks, Some(STRIP), cx))
            .child(self.facts(&view, look, &inks))
            .children(self.streams(&view, look, &inks, window, cx))
            .child(self.network_rows(&view, look, cx))
            .children(
                self.blocks(&view, look, &inks, cx)
                    .map(|blocks| div().h(px(260.)).child(blocks)),
            )
            .child(self.places(&view, look, &inks))
            .into_any_element()
    }

    /// Harbour's card below the list.
    pub(crate) fn details_across(
        &mut self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.main;
        let Some(view) = self.view(look, &inks, cx) else {
            return div().into_any_element();
        };
        let has_chunks = !view.cells.is_empty();
        let left = column()
            .min_h_full()
            .gap(px(8.))
            .child(self.speed(&view, look, &inks, 32., false, cx))
            .when(has_chunks, |this| {
                this.child(self.chart(&view, look, &inks, Some(STRIP), cx))
            })
            .child(self.facts(&view, look, &inks))
            .child(div().flex_1())
            .child(self.places(&view, look, &inks));
        let left = crate::ui::scroller("speed-and-places")
            .w(px(260.))
            // Room for the scroll bar.
            .pr(px(12.))
            .flex_none()
            .h_full()
            .child(left);
        let middle = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(self.chunks_or_chart(&view, look, &inks, cx));
        let right = crate::ui::scroller("parts")
            .w(px(388.))
            .pr(px(14.))
            .flex_none()
            .h_full()
            .child(
                column()
                    .gap(px(12.))
                    .children(self.streams(&view, look, &inks, window, cx))
                    .child(self.network_rows(&view, look, cx)),
            );
        column()
            .size_full()
            .gap(px(12.))
            .child(
                row()
                    .flex_none()
                    .gap(px(14.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.title(&view, look, &inks)),
                    )
                    .child(self.actions(&view, cx)),
            )
            .children(self.troubles(&view, look))
            .when(!view.is_done, |this| {
                this.child(self.progress(&view, look, &inks, 8.))
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(20.))
                    .child(left)
                    .child(middle)
                    .child(right),
            )
            .into_any_element()
    }

    /// Skyline's band across the top.
    pub(crate) fn details_band(
        &mut self,
        look: &Look,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let inks = look.band;
        let Some(view) = self.view(look, &inks, cx) else {
            return div().into_any_element();
        };
        let left = column()
            .w(px(470.))
            .flex_none()
            .gap(px(6.))
            .child(self.title(&view, look, &inks))
            .child(self.speed(&view, look, &inks, 40., true, cx))
            .children(self.streams(&view, look, &inks, window, cx));
        column()
            .flex_none()
            .h(px(262.))
            .px(px(20.))
            .py(px(14.))
            .gap(px(10.))
            .bg(inks.surface)
            .text_color(inks.ink)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap(px(24.))
                    .child(left)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.chunks_or_chart(&view, look, &inks, cx)),
                    ),
            )
            .when(!view.is_done, |this| {
                this.child(self.progress(&view, look, &inks, 10.))
            })
            .into_any_element()
    }

    /// Skyline's card next to the list.
    pub(crate) fn details_side(&mut self, look: &Look, cx: &mut Context<Self>) -> AnyElement {
        let inks = look.main;
        let Some(view) = self.view(look, &inks, cx) else {
            return div().into_any_element();
        };
        column()
            .gap(px(14.))
            .child(self.actions(&view, cx))
            .children(self.troubles(&view, look))
            .when(!view.cells.is_empty(), |this| {
                this.child(self.chart(&view, look, &inks, Some(STRIP), cx))
            })
            .child(self.facts(&view, look, &inks))
            .child(self.network_rows(&view, look, cx))
            .child(self.places(&view, look, &inks))
            .into_any_element()
    }
}

/// What the picker offers, with the count in force among it even if it is another one.
pub fn stream_choices(current: Streams) -> Vec<Streams> {
    let mut choices = Streams::CHOICES.to_vec();
    if !choices.contains(&current) {
        choices.push(current);
        choices.sort_by_key(|streams| streams.picked().unwrap_or(0));
    }
    choices
}

/// "128", but read aloud as "128 streams".
pub fn stream_choice(streams: Streams, on: bool) -> Choice {
    let word = stream_word(streams);
    let name = match streams {
        Streams::Auto => word.clone(),
        Streams::Fixed(_) => format!("{word} streams"),
    };
    Choice::new(word, on).named(name)
}

pub fn stream_word(streams: Streams) -> String {
    streams
        .picked()
        .map_or_else(|| "Auto".into(), |count| count.to_string())
}

/// A name short enough for the chip next to the speed, whose tip has all of it.
fn short_name(name: &str) -> String {
    const MOST: usize = 20;
    if name.chars().count() <= MOST {
        return name.to_owned();
    }
    let start: String = name.chars().take(MOST - 1).collect();
    format!("{}…", start.trim_end())
}

/// "#3 · Chunk #41 · 4.2 MB/s".
/// An upload's says which file it sends.
fn stream_text(index: usize, stream: &Stream, is_upload: bool, unit: SpeedUnit) -> String {
    let piece = if is_upload { "File" } else { "Chunk" };
    let state = match stream.status {
        StreamStatus::Downloading(_) if stream.speed > 0.0 => format_speed(stream.speed, unit),
        StreamStatus::Downloading(_) => "Connecting…".into(),
        StreamStatus::Pending => "Idle".into(),
        StreamStatus::Retrying => "Retrying…".into(),
        StreamStatus::Paused => "Paused".into(),
        StreamStatus::Completed => "Done".into(),
        StreamStatus::Cancelled => "Stopped".into(),
    };
    let chunk = stream
        .claim()
        .map(|claim| format!(" · {piece} #{}", claim.block + 1))
        .unwrap_or_default();
    format!("#{}{chunk} · {state}", index + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picker_always_shows_the_count_in_force() {
        let words = |streams| -> Vec<String> {
            stream_choices(streams)
                .into_iter()
                .map(stream_word)
                .collect()
        };
        let usual = ["Auto", "4", "8", "16", "32", "64", "128"];
        assert_eq!(words(Streams::Auto), usual);
        assert_eq!(words(Streams::fixed(128).unwrap()), usual);
        let own = ["Auto", "4", "8", "12", "16", "32", "64", "128"];
        assert_eq!(words(Streams::fixed(12).unwrap()), own);
    }
}
