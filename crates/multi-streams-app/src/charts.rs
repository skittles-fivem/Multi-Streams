//! The speed chart and the grid of blocks, drawn by our own elements. Each draws its own readout
//! for the place the mouse is at, so that a mouse move needs no new texts from the window.

use std::panic::Location;
use std::rc::Rc;

use gpui_kit::{
    App, Bounds, Corners, Element, ElementId, GlobalElementId, Hsla, InspectorElementId, LayoutId,
    PathBuilder, Pixels, Point, SharedString, Style, TextAlign, TextRun, Window, fill, font,
    linear_color_stop, linear_gradient, point, px, quad, relative, size, transparent_black,
};
use multi_streams_types::format::{SpeedAxis, format_bytes, format_speed, speed_ticks};
use multi_streams_types::ids::NetworkId;
use multi_streams_types::state::{Block, SPEED_HISTORY_SECONDS, SpeedUnit, UnitStatus};

use crate::look::Inks;

/// How many seconds the chart shows, whatever it has.
const SLOTS: usize = SPEED_HISTORY_SECONDS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    /// Networks stacked as soft bands, so the top edge is the total.
    Bands,
    /// One line per network, nothing filled.
    Lines,
    /// One bar per two seconds, networks stacked.
    Bars,
}

/// What the right edge of the chart is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ends {
    Now,
    Pause,
    End,
}

impl Ends {
    fn at(self) -> &'static str {
        match self {
            Self::Now => "Now",
            Self::Pause => "Pause",
            Self::End => "End",
        }
    }

    /// The chart's title.
    pub fn title(self) -> &'static str {
        match self {
            Self::Now => "Speed, last 60 seconds",
            Self::Pause => "Speed, last 60 seconds before the pause",
            Self::End => "Speed, last 60 seconds before the end",
        }
    }

    /// What is read aloud in place of the chart. Only a running download has a speed now.
    pub fn told(self, speed: &str, fastest: &str) -> String {
        match self {
            Self::Now => format!(
                "Combined speed over the last minute. Currently {speed}, fastest {fastest}."
            ),
            Self::Pause => {
                format!("Combined speed over the last minute before the pause. Fastest {fastest}.")
            }
            Self::End => {
                format!("Combined speed over the last minute of the download. Fastest {fastest}.")
            }
        }
    }

    fn before(self, seconds: usize) -> String {
        match (self, seconds) {
            (_, 0) => self.at().into(),
            (Self::Now, _) => format!("{seconds}s ago"),
            (Self::Pause, _) => format!("{seconds}s before the pause"),
            (Self::End, _) => format!("{seconds}s before the end"),
        }
    }
}

/// How to write small text on a canvas.
#[derive(Clone)]
pub struct Pen {
    pub font: SharedString,
    pub size: Pixels,
}

impl Pen {
    /// Returns how wide it came out.
    fn write(
        &self,
        text: impl Into<SharedString>,
        colour: Hsla,
        at: Point<Pixels>,
        align: TextAlign,
        window: &mut Window,
        cx: &mut App,
    ) -> Pixels {
        let text = text.into();
        let run = TextRun {
            len: text.len(),
            font: font(self.font.clone()),
            color: colour,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window
            .text_system()
            .shape_line(text, self.size, &[run], None);
        let left = match align {
            TextAlign::Right => at.x - line.width,
            TextAlign::Center => at.x - line.width / 2.,
            _ => at.x,
        };
        // A label that can't be drawn isn't worth stopping the window for.
        let _ = line.paint(
            point(left, at.y),
            self.size * 1.3,
            TextAlign::Left,
            None,
            window,
            cx,
        );
        line.width
    }
}

/// One network's line of the chart.
pub struct Series {
    pub name: String,
    pub colour: Hsla,
    /// One a second, the newest last. There can be fewer than the chart has room for.
    pub samples: Vec<f64>,
}

impl Series {
    /// Its speed in a slot. `None` before it was measured.
    fn at(&self, slot: usize) -> Option<f64> {
        let missing = SLOTS.saturating_sub(self.samples.len());
        let skipped = self.samples.len().saturating_sub(SLOTS);
        let index = slot.checked_sub(missing)? + skipped;
        let speed = self.samples.get(index).copied()?;
        Some(if speed.is_finite() {
            speed.max(0.0)
        } else {
            0.0
        })
    }
}

/// The last minute of every network in use.
pub struct SpeedChart {
    pub shape: Shape,
    pub inks: Inks,
    pub series: Vec<Series>,
    pub ends: Ends,
    pub unit: SpeedUnit,
    pub pen: Pen,
}

pub struct ChartFrame {
    axis: SpeedAxis,
    plot: Bounds<Pixels>,
    pointer: Option<Point<Pixels>>,
}

/// The first slot anything was measured in, if there are two or more to draw.
fn first_slot(series: &[Series]) -> Option<usize> {
    let longest = series.iter().map(|line| line.samples.len()).max()?;
    (longest >= 2).then(|| SLOTS.saturating_sub(longest))
}

/// What the readout says for a place along the chart: when, and each network's speed.
fn readout(series: &[Series], ends: Ends, unit: SpeedUnit, along: f32) -> Option<Vec<String>> {
    let slot = (along.clamp(0.0, 1.0) * (SLOTS - 1) as f32).round() as usize;
    let speeds: Vec<(&str, f64)> = series
        .iter()
        .filter_map(|line| Some((line.name.as_str(), line.at(slot)?)))
        .collect();
    if speeds.is_empty() {
        return None;
    }
    let mut lines = vec![ends.before(SLOTS - 1 - slot)];
    for (name, speed) in &speeds {
        lines.push(format!("{name} {}", format_speed(*speed, unit)));
    }
    if speeds.len() > 1 {
        let total: f64 = speeds.iter().map(|(_, speed)| speed).sum();
        lines.push(format!("Total {}", format_speed(total, unit)));
    }
    Some(lines)
}

impl SpeedChart {
    fn highest(&self) -> f64 {
        let value = |slot: usize| self.series.iter().filter_map(move |line| line.at(slot));
        (0..SLOTS)
            .map(|slot| match self.shape {
                Shape::Lines => value(slot).fold(0.0, f64::max),
                _ => value(slot).sum(),
            })
            .fold(0.0, f64::max)
    }

    fn paint_series(&self, frame: &ChartFrame, window: &mut Window) {
        let Some(first) = first_slot(&self.series) else {
            return;
        };
        let plot = frame.plot;
        let height = |value: f64| plot.size.height * (value / frame.axis.top).min(1.0) as f32;
        if self.shape == Shape::Bars {
            return self.paint_bars(plot, first, height, window);
        }
        let step = plot.size.width / (SLOTS - 1) as f32;
        let place = |slot: usize, value: f64| {
            point(
                plot.left() + step * slot as f32,
                plot.bottom() - height(value),
            )
        };
        let mut floor = vec![0f64; SLOTS];
        for line in &self.series {
            let upper: Vec<f64> = (0..SLOTS)
                .map(|slot| line.at(slot).unwrap_or_default() + floor[slot])
                .collect();
            if self.shape == Shape::Bands {
                let mut band = PathBuilder::fill();
                band.move_to(place(first, floor[first]));
                for (slot, value) in upper.iter().enumerate().skip(first) {
                    band.line_to(place(slot, *value));
                }
                for slot in (first..SLOTS).rev() {
                    band.line_to(place(slot, floor[slot]));
                }
                band.close();
                if let Ok(path) = band.build() {
                    let wash = linear_gradient(
                        180.,
                        linear_color_stop(line.colour.opacity(0.42), 0.),
                        linear_color_stop(line.colour.opacity(0.14), 1.),
                    );
                    window.paint_path(path, wash);
                }
            }
            let mut edge = PathBuilder::stroke(px(1.75));
            edge.move_to(place(first, upper[first]));
            for (slot, value) in upper.iter().enumerate().skip(first + 1) {
                edge.line_to(place(slot, *value));
            }
            if let Ok(path) = edge.build() {
                window.paint_path(path, line.colour);
            }
            if self.shape == Shape::Bands {
                floor = upper;
            }
        }
    }

    fn paint_bars(
        &self,
        plot: Bounds<Pixels>,
        first: usize,
        height: impl Fn(f64) -> Pixels,
        window: &mut Window,
    ) {
        const EACH: usize = 2;
        let step = plot.size.width / SLOTS as f32;
        for start in (0..SLOTS)
            .step_by(EACH)
            .filter(|start| start + EACH > first)
        {
            let mean = |line: &Series| {
                let values = (start..start + EACH).filter_map(|slot| line.at(slot));
                values.sum::<f64>() / EACH as f64
            };
            let last = self
                .series
                .iter()
                .rposition(|line| height(mean(line)) >= px(1.));
            let mut bottom = plot.bottom();
            for (index, line) in self.series.iter().enumerate() {
                let tall = height(mean(line));
                if tall < px(1.) {
                    continue;
                }
                // Two pixels of background keep stacked parts apart.
                let shown = (tall - px(2.)).max(px(1.));
                let area = Bounds::new(
                    point(plot.left() + step * start as f32, bottom - shown),
                    size((step * EACH as f32 - px(3.)).max(px(1.)), shown),
                );
                let radius = if Some(index) == last { px(3.) } else { px(0.) };
                window.paint_quad(fill(area, line.colour).corner_radii(Corners {
                    top_left: radius,
                    top_right: radius,
                    ..Default::default()
                }));
                bottom -= tall;
            }
        }
    }

    /// Points at a moment and says what the speeds were.
    fn paint_pointer(&self, frame: &ChartFrame, window: &mut Window, cx: &mut App) {
        let Some(pointer) = frame.pointer else {
            return;
        };
        let plot = frame.plot;
        let along = (pointer.x - plot.left()) / plot.size.width;
        let Some(lines) = readout(&self.series, self.ends, self.unit, along) else {
            return;
        };
        let last = (SLOTS - 1) as f32;
        let x = plot.left() + plot.size.width * ((along * last).round() / last);
        let upright = Bounds::new(point(x, plot.top()), size(px(1.), plot.size.height));
        window.paint_quad(fill(upright, self.inks.soft));

        let longest = lines.iter().map(|line| line.chars().count()).max();
        let row = self.pen.size * 1.45;
        let wide = self.pen.size * (longest.unwrap_or(0) as f32 * 0.62) + px(16.);
        let tall = row * lines.len() as f32 + px(8.);
        let left = if along < 0.5 {
            x + px(6.)
        } else {
            x - px(6.) - wide
        };
        let card = Bounds::new(point(left, plot.top()), size(wide, tall));
        window.paint_quad(quad(
            card,
            px(4.),
            self.inks.surface,
            px(1.),
            self.inks.line,
            Default::default(),
        ));
        for (index, line) in lines.into_iter().enumerate() {
            let colour = if index == 0 {
                self.inks.soft
            } else {
                self.inks.ink
            };
            let at = point(left + px(8.), plot.top() + px(4.) + row * index as f32);
            self.pen
                .write(line, colour, at, TextAlign::Left, window, cx);
        }
    }
}

fn fill_parent() -> Style {
    let mut style = Style::default();
    style.size.width = relative(1.).into();
    style.size.height = relative(1.).into();
    style
}

impl Element for SpeedChart {
    type RequestLayoutState = ();
    type PrepaintState = ChartFrame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(fill_parent(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) -> ChartFrame {
        let axis = speed_ticks(self.highest(), self.unit);
        let under = self.pen.size * 1.6;
        // The numbers get their own strip, so they never cover the data.
        let longest = axis.ticks.iter().map(|tick| tick.label.len()).max();
        let side = self.pen.size * (longest.unwrap_or(0) as f32 * 0.6) + px(6.);
        let plot = Bounds::new(
            point(bounds.left() + side, bounds.top()),
            size(
                (bounds.size.width - side).max(px(1.)),
                (bounds.size.height - under).max(px(1.)),
            ),
        );
        let pointer = Some(window.mouse_position()).filter(|at| plot.contains(at));
        ChartFrame {
            axis,
            plot,
            pointer,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        frame: &mut ChartFrame,
        window: &mut Window,
        cx: &mut App,
    ) {
        let plot = frame.plot;
        let rule = |y: Pixels| Bounds::new(point(plot.left(), y), size(plot.size.width, px(1.)));
        let level = |value: f64| plot.bottom() - plot.size.height * (value / frame.axis.top) as f32;
        for tick in &frame.axis.ticks {
            window.paint_quad(fill(rule(level(tick.value)), self.inks.line.opacity(0.7)));
        }
        self.paint_series(frame, window);
        window.paint_quad(fill(rule(plot.bottom()), self.inks.line));
        for tick in &frame.axis.ticks {
            let y = level(tick.value).max(plot.top() + self.pen.size * 0.4);
            let at = point(plot.left() - px(8.), y - self.pen.size * 0.65);
            let label = tick.label.clone();
            let soft = self.inks.soft;
            self.pen
                .write(label, soft, at, TextAlign::Right, window, cx);
        }
        let under = plot.bottom() + px(4.);
        for (part, text, align) in [
            (0.0, self.ends.before(SLOTS), TextAlign::Left),
            (1.0, self.ends.at().into(), TextAlign::Right),
        ] {
            let at = point(plot.left() + plot.size.width * part, under);
            self.pen.write(text, self.inks.soft, at, align, window, cx);
        }
        self.paint_pointer(frame, window, cx);
    }
}

// --- the blocks ---------------------------------------------------------------------------------

/// One cell of the grid: a block or, of a very big file, a few in a row.
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    /// Whose colour it has. `None` for nobody, or for one that isn't known any more.
    pub network: Option<NetworkId>,
    /// From 0 to 1.
    pub filled: f32,
    /// The blocks in it, from the first to the last.
    pub blocks: (usize, usize),
    pub bytes: u64,
    /// 0 when it isn't known.
    pub size: u64,
}

/// The most cells that are drawn. More would be smaller than anyone can see.
pub const MOST_CELLS: usize = 1_600;

/// Makes the cells. The networks are in the order that decides a tie.
pub fn cells<S: UnitStatus>(blocks: &[Block<S>], order: &[NetworkId]) -> Vec<Cell> {
    let each = blocks.len().div_ceil(MOST_CELLS).max(1);
    blocks
        .chunks(each)
        .enumerate()
        .map(|(at, part)| {
            let bytes: u64 = part.iter().map(Block::downloaded).sum();
            let size: u64 = part.iter().map(|block| block.size().unwrap_or(0)).sum();
            let brought = |id: &NetworkId| -> u64 {
                part.iter().map(|block| block.progress.share_of(id)).sum()
            };
            let mut best: Option<(&NetworkId, u64)> = None;
            for id in order {
                let bytes = brought(id);
                if bytes > best.map_or(0, |(_, most)| most) {
                    best = Some((id, bytes));
                }
            }
            // Nothing has arrived yet: the one that is at it.
            let first = part.iter().find_map(|block| {
                let busy = !block.is_done() && block.network.is_some();
                block.network.as_ref().filter(|_| busy && bytes == 0)
            });
            let done = part.iter().all(Block::is_completed);
            let filled = match (done, size) {
                (true, _) => 1.0,
                (false, 0) => 0.0,
                (false, size) => (bytes as f64 / size as f64).min(0.99) as f32,
            };
            Cell {
                network: best.map(|(id, _)| id).or(first).cloned(),
                // Something is always seen of a block that has begun.
                filled: if bytes > 0 { filled.max(0.06) } else { filled },
                blocks: (at * each, at * each + part.len() - 1),
                bytes,
                size,
            }
        })
        .collect()
}

/// A network's colour and name.
pub type ColourOf = Rc<dyn Fn(&NetworkId) -> (Hsla, String)>;

/// Every block of the file, coloured by the network that fetched most of it.
pub struct BlockGrid {
    pub cells: Rc<[Cell]>,
    pub colour: ColourOf,
    pub inks: Inks,
    pub radius: Pixels,
    pub pen: Pen,
    /// What the line below says while the mouse is elsewhere.
    pub summary: String,
}

/// The largest cell, in pixels, at which all of them fit. Never bigger than `most`.
pub fn fit(count: usize, width: f32, height: f32, most: f32) -> f32 {
    let holds = |pitch: f32| {
        let (across, down) = ((width / pitch).floor(), (height / pitch).floor());
        (across * down) as usize >= count
    };
    let mut pitch = (width * height / count.max(1) as f32).sqrt().min(most);
    while pitch > 1.0 && !holds(pitch) {
        pitch -= 0.05;
    }
    pitch.max(1.0)
}

/// "Chunk #3 · 1.2 MB of 8.0 MB · Wi-Fi".
fn cell_text(cell: &Cell, name: Option<&str>) -> String {
    let (first, last) = cell.blocks;
    let which = if first == last {
        format!("Chunk #{}", first + 1)
    } else {
        format!("Chunks #{} to #{}", first + 1, last + 1)
    };
    let mut parts = vec![which];
    parts.push(match (cell.bytes, cell.size) {
        (0, _) if name.is_none() => "queued".into(),
        (bytes, 0) => format_bytes(bytes as f64),
        (bytes, size) => format!(
            "{} of {}",
            format_bytes(bytes as f64),
            format_bytes(size as f64)
        ),
    });
    parts.extend(name.map(str::to_owned));
    parts.join(" · ")
}

pub struct GridFrame {
    across: usize,
    step: Pixels,
    down: Pixels,
    grid: Bounds<Pixels>,
}

impl Element for BlockGrid {
    type RequestLayoutState = ();
    type PrepaintState = GridFrame;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(fill_parent(), [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut Window,
        _: &mut App,
    ) -> GridFrame {
        let words = self.pen.size * 1.6;
        let tall = (bounds.size.height - words).max(px(1.));
        let (width, height) = (bounds.size.width.as_f32(), tall.as_f32());
        let pitch = fit(self.cells.len(), width, height, 22.);
        let across = (width / pitch).floor().max(1.0) as usize;
        GridFrame {
            across,
            // Spread what is left over, so that the grid ends flush with its box.
            step: bounds.size.width / across as f32,
            down: px(pitch),
            grid: Bounds::new(bounds.origin, size(bounds.size.width, tall)),
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        frame: &mut GridFrame,
        window: &mut Window,
        cx: &mut App,
    ) {
        let grid = frame.grid;
        // Whole screen pixels, so that every gap is as wide as the next.
        let scale = window.scale_factor();
        let snap = |at: Pixels| px((at.as_f32() * scale).round() / scale);
        let gap = px(scale.round().max(1.) / scale);
        let radius = self.radius;
        let paint = |window: &mut Window, area: Bounds<Pixels>, colour: Hsla| {
            let none = transparent_black();
            window.paint_quad(quad(area, radius, colour, px(0.), none, Default::default()));
        };
        let mouse = window.mouse_position();
        let mut pointed = None;
        for (index, cell) in self.cells.iter().enumerate() {
            let column = (index % frame.across) as f32;
            let row = (index / frame.across) as f32;
            let at = point(
                snap(grid.left() + frame.step * column),
                snap(grid.top() + frame.down * row),
            );
            let end = point(
                snap(grid.left() + frame.step * (column + 1.)),
                snap(grid.top() + frame.down * (row + 1.)),
            );
            if Bounds::from_corners(at, end).contains(&mouse) {
                pointed = Some(cell);
            }
            let area = Bounds::from_corners(at, point(end.x - gap, end.y - gap));
            let colour = cell.network.as_ref().map(|id| (self.colour)(id).0);
            match colour.or((cell.bytes > 0).then_some(self.inks.soft)) {
                Some(colour) if cell.filled >= 1.0 => paint(window, area, colour),
                Some(colour) => {
                    // On its way: a tint, filling from the bottom.
                    paint(window, area, colour.opacity(0.28));
                    let part = area.size.height * cell.filled;
                    let rising = Bounds::new(
                        point(at.x, area.bottom() - part),
                        size(area.size.width, part),
                    );
                    paint(window, rising, colour);
                }
                None => paint(window, area, self.inks.empty),
            }
        }
        let words = match pointed {
            Some(cell) => {
                let name = cell.network.as_ref().map(|id| (self.colour)(id).1);
                cell_text(cell, name.as_deref())
            }
            None => self.summary.clone(),
        };
        let at = point(bounds.left(), grid.bottom() + px(3.));
        self.pen
            .write(words, self.inks.soft, at, TextAlign::Left, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chart_and_its_axis_end_at_the_same_time() {
        assert_eq!(Ends::Now.title(), "Speed, last 60 seconds");
        for (ends, words) in [
            (Ends::Pause, "before the pause"),
            (Ends::End, "before the end"),
        ] {
            assert!(ends.title().ends_with(words), "{}", ends.title());
            assert!(ends.before(60).ends_with(words), "{}", ends.before(60));
            assert!(!ends.told("9", "10").contains("Currently"));
        }
        assert!(
            Ends::Now
                .told("9", "10")
                .contains("Currently 9, fastest 10")
        );
    }
    use multi_streams_types::layout::plan_blocks;
    use multi_streams_types::state::{BlockStatus, FileBlock};

    fn line(name: &str, samples: Vec<f64>) -> Series {
        Series {
            name: name.into(),
            colour: transparent_black(),
            samples,
        }
    }

    #[test]
    fn samples_end_at_the_right_edge() {
        let short = line("a", vec![1.0, 2.0]);
        assert_eq!(short.at(57), None);
        assert_eq!(short.at(58), Some(1.0));
        assert_eq!(short.at(59), Some(2.0));
        let long = line("a", (0..70).map(f64::from).collect());
        assert_eq!(long.at(0), Some(10.0));
        assert_eq!(long.at(59), Some(69.0));
        assert_eq!(line("a", vec![f64::NAN, -1.0]).at(59), Some(0.0));
        assert_eq!(first_slot(&[line("a", vec![1.0])]), None);
        assert_eq!(first_slot(&[short]), Some(58));
    }

    #[test]
    fn the_readout_speaks_only_where_something_was_measured() {
        let series = [line("A", vec![1024.0; 10]), line("B", vec![2048.0; 10])];
        let read = |along| readout(&series, Ends::Now, SpeedUnit::Bytes, along);
        assert_eq!(read(0.5), None);
        assert_eq!(
            read(1.0).unwrap(),
            ["Now", "A 1.0 KB/s", "B 2.0 KB/s", "Total 3.0 KB/s"]
        );
        assert_eq!(read(0.95).unwrap()[0], "3s ago");
        let paused = readout(&series[..1], Ends::Pause, SpeedUnit::Bytes, 1.0).unwrap();
        assert_eq!(paused, ["Pause", "A 1.0 KB/s"]);
    }

    fn blocks(count: u64) -> Vec<FileBlock> {
        plan_blocks(count * 100, 100).unwrap()
    }

    #[test]
    fn a_cell_has_the_colour_of_who_brought_most() {
        let (a, b): (NetworkId, NetworkId) = ("a".into(), "b".into());
        let mut held = blocks(5);
        held[0].progress.credit(&b, 60);
        held[0].progress.credit(&a, 40);
        held[0].status = BlockStatus::Completed;
        held[1].progress.credit(&b, 10);
        held[1].progress.credit(&a, 10);
        held[2].network = Some(b.clone());
        // Someone who isn't there any more.
        held[3].progress.credit(&"gone".into(), 1);
        let made = cells(&held, &[a.clone(), b.clone()]);
        let owners: Vec<_> = made.iter().map(|cell| cell.network.clone()).collect();
        // A tie goes to the first in order.
        assert_eq!(owners, [Some(b.clone()), Some(a), Some(b), None, None]);
        let filled: Vec<f32> = made.iter().map(|cell| cell.filled).collect();
        assert_eq!(filled, [1.0, 0.2, 0.0, 0.06, 0.0]);
    }

    #[test]
    fn a_very_big_file_shares_cells() {
        let mut held = blocks(100_000);
        held[99_999].progress.credit(&"a".into(), 50);
        let made = cells(&held, &["a".into()]);
        assert!(made.len() <= MOST_CELLS);
        assert_eq!(made.last().unwrap().blocks.1, 99_999);
        assert_eq!(made.last().unwrap().network, Some("a".into()));
        let mut next = 0;
        for cell in &made {
            assert_eq!(cell.blocks.0, next);
            next = cell.blocks.1 + 1;
        }
        assert!(cell_text(&made[0], None).starts_with("Chunks #1 to #"));
    }

    #[test]
    fn a_block_with_one_byte_missing_is_not_full() {
        let mut held = blocks(1);
        held[0].progress.credit(&"a".into(), 100);
        // Not checked yet.
        assert!(cells(&held, &["a".into()])[0].filled < 1.0);
        assert!(cells::<BlockStatus>(&[], &[]).is_empty());
    }

    #[test]
    fn all_cells_fit_their_box() {
        for (count, width, height) in [
            (1_536, 320., 150.),
            (1_600, 1200., 40.),
            (1_600, 280., 60.),
            (3, 900., 90.),
        ] {
            let pitch = fit(count, width, height, 22.);
            let across = (width / pitch).floor() as usize;
            let rows = count.div_ceil(across);
            assert!(rows as f32 * pitch <= height + 0.01, "{count} {width}");
            assert!(pitch > 2.0 && pitch <= 22.);
        }
    }
}
