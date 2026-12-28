//! How sizes, speeds, times and links read on screen.
//!
//! Numbers are rounded as the original did, with halves going up: `format!` alone would send them
//! to the even digit.

use crate::host::{normal_host, normal_opaque_host};
use crate::schedule::{LocalDateTime, TimeStyle, TimeZone};
use crate::state::{
    Details, Download, DownloadNetwork, FinishedDownload, Peer, PeerStatus, SpeedUnit, Stream,
    StreamStatus, Transfer, UnixMillis,
};

const BYTE_UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
const BIT_UNITS: [&str; 5] = ["bps", "Kbps", "Mbps", "Gbps", "Tbps"];

/// `value`, which isn't negative, with one decimal or none, halves going up.
fn rounded(value: f64, one_decimal: bool) -> String {
    let fraction = value.fract();
    // Halfway cases a float can hold exactly: .5 for whole numbers, .25 and .75 for one decimal.
    // Only .25 needs help, as .75 goes up to an even digit anyway.
    if one_decimal {
        if fraction == 0.25 {
            return format!("{:.0}.3", value.trunc());
        }
        format!("{value:.1}")
    } else if fraction == 0.5 {
        format!("{:.0}", value.trunc() + 1.0)
    } else {
        format!("{value:.0}")
    }
}

/// `value`, which isn't negative, to two decimals. What counts is the number as stored, so 0.015,
/// kept as a little less, goes down.
fn two_decimals(value: f64) -> f64 {
    // The only halves a float holds exactly end in .125, .375, .625 or .875, and eight times one is
    // an odd whole number. Those go up; `format!` would send them to the even digit.
    let eighths = value * 8.0;
    if eighths.fract() == 0.0 && eighths % 2.0 == 1.0 {
        return (value * 100.0).ceil() / 100.0;
    }
    format!("{value:.2}").parse().unwrap_or(value)
}

/// An amount in the unit it reads best in.
struct Scaled {
    number: String,
    /// Which unit: 0 for the smallest.
    exponent: usize,
}

/// `amount` in the largest of five units, each `step` of the one before, that it fills. What would
/// round to a whole next unit is given in that one: "1.0 MB", never "1024.0 KB".
fn scale(amount: f64, step: f64, one_decimal: impl Fn(f64, usize) -> bool) -> Scaled {
    // Anything under one of the smallest unit (a slow speed averaged over a few seconds) is still
    // in that unit, not one below it.
    let mut exponent = 0;
    let mut divisor = 1.0;
    while exponent + 1 < BYTE_UNITS.len() && amount >= divisor * step {
        divisor *= step;
        exponent += 1;
    }
    let read = |divisor: f64, exponent| {
        let value = amount / divisor;
        rounded(value, one_decimal(value, exponent))
    };
    let mut number = read(divisor, exponent);
    if exponent + 1 < BYTE_UNITS.len() && number.parse::<f64>().is_ok_and(|shown| shown >= step) {
        divisor *= step;
        exponent += 1;
        number = read(divisor, exponent);
    }
    Scaled { number, exponent }
}

fn scale_bytes(bytes: f64) -> Scaled {
    let bytes = if bytes.is_finite() {
        bytes.max(0.0)
    } else {
        0.0
    };
    scale(bytes, 1024.0, |_, exponent| exponent > 0)
}

/// Bits count in thousands, as internet plans and speed tests do, not the 1024s of bytes.
fn scale_bits(bytes_per_second: f64) -> Scaled {
    let bits = bytes_per_second * 8.0;
    let bits = if bits.is_finite() { bits.max(0.0) } else { 0.0 };
    // Whole numbers from 100 up: Mbps runs about 8x the digits of MB/s, so "943.2" would only
    // jitter.
    scale(bits, 1000.0, |value, exponent| {
        exponent > 0 && value < 99.95
    })
}

/// A speed as its number, its unit, and how many bytes a second one of that unit is.
fn speed_parts(bytes_per_second: f64, unit: SpeedUnit) -> (String, String, f64) {
    // At most four steps, so the powers are exact.
    let power = |step: f64, exponent: usize| (0..exponent).fold(1.0, |size, _| size * step);
    match unit {
        SpeedUnit::Bytes => {
            let Scaled { number, exponent } = scale_bytes(bytes_per_second);
            let label = format!("{}/s", BYTE_UNITS[exponent]);
            (number, label, power(1024.0, exponent))
        }
        SpeedUnit::Bits => {
            let Scaled { number, exponent } = scale_bits(bytes_per_second);
            let label = BIT_UNITS[exponent].to_owned();
            (number, label, power(1000.0, exponent) / 8.0)
        }
    }
}

/// "1.5 KB". A float, as averages have fractions of a byte.
pub fn format_bytes(bytes: f64) -> String {
    let Scaled { number, exponent } = scale_bytes(bytes);
    format!("{number} {}", BYTE_UNITS[exponent])
}

/// "11.4 MB/s" or "91.2 Mbps".
pub fn format_speed(bytes_per_second: f64, unit: SpeedUnit) -> String {
    let (number, label, _) = speed_parts(bytes_per_second, unit);
    format!("{number} {label}")
}

/// A gridline of a speed axis.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeedTick {
    /// Bytes a second.
    pub value: f64,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeedAxis {
    /// The top of the axis, in bytes a second. Always above zero, so it can be divided by.
    pub top: f64,
    pub ticks: Vec<SpeedTick>,
}

/// A speed axis for speeds up to `max`: 2 or 3 gridlines at round steps (1, 2, 2.5 or 5 × 10ⁿ) in
/// the unit [`format_speed`] would read `max` in, the top one just clearing it, each labelled with
/// it.
pub fn speed_ticks(max: f64, unit: SpeedUnit) -> SpeedAxis {
    let empty = SpeedAxis {
        top: 1.0,
        ticks: Vec::new(),
    };
    if !max.is_finite() || max <= 0.0 {
        return empty;
    }
    let (_, label, size) = speed_parts(max, unit);
    let third = max / size / 3.0;
    let power = 10f64.powf(third.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0]
        .map(|round| round * power)
        .into_iter()
        .find(|step| *step >= third)
        .unwrap_or(10.0 * power);
    let count = (max / size / step).ceil();
    let top = count * step * size;
    // A speed so near zero, or so vast, that the arithmetic gives out has no axis worth drawing.
    if !top.is_finite() || top <= 0.0 {
        return empty;
    }
    // Each step is at least a third of the way up, so there are never many.
    let ticks = (1..=count as u32)
        .map(|at| {
            let value = two_decimals(f64::from(at) * step);
            SpeedTick {
                value: value * size,
                label: format!("{value} {label}"),
            }
        })
        .collect();
    SpeedAxis { top, ticks }
}

/// A speed someone set, as a round figure: whole from 10 up, never a trailing ".0". 58.7 Mbps
/// reads as something measured; 59 Mbps as something chosen.
pub fn format_speed_limit(bytes_per_second: f64, unit: SpeedUnit) -> String {
    let (number, label) = speed_limit_parts(bytes_per_second, unit);
    format!("{number} {label}")
}

fn speed_limit_parts(bytes_per_second: f64, unit: SpeedUnit) -> (String, String) {
    let (number, label, _) = speed_parts(bytes_per_second, unit);
    let number = match number.parse::<f64>() {
        Ok(value) if value >= 10.0 => rounded(value, false),
        _ => without_point_zero(&number).to_owned(),
    };
    (number, label)
}

fn without_point_zero(number: &str) -> &str {
    number.strip_suffix(".0").unwrap_or(number)
}

/// "11.7 of 50 GB": data used against a data limit, the unit said once when both share it. The
/// limit is a set figure, so no ".0" on it.
pub fn format_data_usage(used: u64, limit: u64) -> String {
    let max = scale_bytes(limit as f64);
    let max_number = without_point_zero(&max.number);
    let max_unit = BYTE_UNITS[max.exponent];
    let Scaled { number, exponent } = scale_bytes(used as f64);
    // Down, not to the nearest: 4.96 GB of a 5 GB limit would read "5.0 of 5 GB" while data was
    // left.
    let value = if exponent == 0 {
        number
    } else {
        let size = (0..exponent).fold(1.0, |size, _| size * 1024.0);
        format!("{:.1}", (used as f64 / size * 10.0).floor() / 10.0)
    };
    if exponent == max.exponent {
        format!("{value} of {max_number} {max_unit}")
    } else {
        format!(
            "{value} {} of {max_number} {max_unit}",
            BYTE_UNITS[exponent]
        )
    }
}

/// A speed against its limit, ("8.0", "10 MB/s") for "8.0 / 10 MB/s": the unit said once when both
/// share it. Split so the limit can be set in a quieter color. No speed reads "—".
pub fn format_speed_of_limit(
    bytes_per_second: f64,
    limit: f64,
    unit: SpeedUnit,
) -> (String, String) {
    let (max, max_label) = speed_limit_parts(limit, unit);
    let speed = if bytes_per_second > 0.0 {
        let (number, label, _) = speed_parts(bytes_per_second, unit);
        if label == max_label {
            number
        } else {
            format!("{number} {label}")
        }
    } else {
        "—".to_owned()
    };
    (speed, format!("{max} {max_label}"))
}

/// Time left: "59s", "1m 0s", "2h 5m", or "—" when there's no telling. Takes seconds as they are,
/// or a download's `time_left_seconds`.
pub fn format_eta(seconds: impl Into<Option<f64>>) -> String {
    let seconds = match seconds.into() {
        Some(seconds) if seconds.is_finite() && seconds > 0.0 => seconds,
        _ => return "—".to_owned(),
    };
    // Seconds round up, so anything past 59s is a minute: "1m 0s", never "60s".
    if seconds <= 59.0 {
        return format!("{:.0}s", seconds.ceil());
    }
    // A float too big for the integer becomes the largest one.
    let total = (seconds.round() as u64).max(60);
    let minutes = total / 60;
    if minutes < 60 {
        format!("{minutes}m {}s", total % 60)
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

/// m:ss, or h:mm:ss past an hour.
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "0:00".to_owned();
    }
    let total = seconds.round() as u64;
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// When something happened, as a list shows it: "Just now", "12 min ago", "Today 08:55",
/// "Yesterday 21:10", or the date.
pub fn format_when(
    time: UnixMillis,
    now: UnixMillis,
    zone: &dyn TimeZone,
    style: TimeStyle,
) -> String {
    let minutes = now.saturating_sub(time).div_euclid(60_000);
    if minutes < 1 {
        return "Just now".to_owned();
    }
    if minutes < 60 {
        return format!("{minutes} min ago");
    }
    let then = LocalDateTime::at(time, zone);
    // Days of the calendar, not spans of 24 hours: last night is yesterday.
    match LocalDateTime::at(now, zone).day_number() - then.day_number() {
        0 => format!("Today {}", style.padded_time(then.minute_of_day())),
        1 => format!("Yesterday {}", style.padded_time(then.minute_of_day())),
        _ => style.date(&then),
    }
}

/// "3 files", or "2 of 4 files" when only some were chosen.
pub fn describe_file_count(chosen: usize, total: usize) -> String {
    let files = if total == 1 { "file" } else { "files" };
    if chosen == total {
        format!("{total} {files}")
    } else {
        format!("{chosen} of {total} {files}")
    }
}

/// How much is in, out of 100.
pub fn format_percent(bytes_downloaded: u64, total_bytes: u64) -> u8 {
    if total_bytes == 0 {
        return 0;
    }
    // 100% only once every byte is in: rounding 99.6% up would claim a 10 GB file was done with
    // 40 MB still to go.
    if bytes_downloaded >= total_bytes {
        return 100;
    }
    let percent = (bytes_downloaded as f64 / total_bytes as f64 * 100.0).round();
    percent.min(99.0) as u8
}

// --- names, paths and links ---------------------------------------------------------------------

/// The last part of a path, whichever way its slashes lean.
pub fn file_name_from_path(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The folder a path is in, "." for a bare name. A root keeps its slash.
pub fn dirname_of(path: &str) -> &str {
    match path.rfind(['/', '\\']) {
        None => ".",
        Some(at) if at == 0 || (at == 2 && path.as_bytes()[1] == b':') => &path[..=at],
        Some(at) => &path[..at],
    }
}

/// Short uppercase file-type badge from a name's extension: "Xcode_16.2.xip" gives "XIP",
/// "photo.jpeg" "JPEG".
pub fn file_extension_badge(file_name: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((name, extension)) if !name.is_empty() && !extension.is_empty() => extension
            .chars()
            .take(4)
            .flat_map(char::to_uppercase)
            .collect(),
        _ => "FILE".to_owned(),
    }
}

/// Where a link's download comes from, in a word: its host, with the port if it's not the usual
/// one. A link that has none reads as "", and what isn't a link as itself, but for a login.
///
/// The host is as [`normal_host`] writes it, not as the link does: a name dressed up as another
/// must not pass for it here.
pub fn source_of(url: &str) -> String {
    host_of(url).unwrap_or_else(|| link_without_login(url))
}

/// A link as it may be shown: without the name and password it can carry, for every scheme.
///
/// One that makes no sense loses all that could be them, up to its last `@`.
pub fn link_without_login(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once(':') else {
        return url.to_owned();
    };
    let slashes = rest.len() - rest.trim_start_matches(['/', '\\', '\t', '\r', '\n']).len();
    let is_web = ["http", "https", "ws", "wss", "ftp"]
        .iter()
        .any(|web| scheme.trim().eq_ignore_ascii_case(web));
    if slashes == 0 && !is_web {
        // Such as a magnet link: nothing in it is a login.
        return url.to_owned();
    }
    let (slashes, rest) = rest.split_at(slashes);
    let may_hold_login = if host_of(url).is_some() {
        rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())
    } else {
        rest.len()
    };
    match rest[..may_hold_login].rfind('@') {
        Some(at) => format!("{scheme}:{slashes}{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

fn host_of(url: &str) -> Option<String> {
    // Browsers drop these from anywhere in a link.
    let link = url
        .trim_matches(|char: char| char <= ' ')
        .replace(['\t', '\r', '\n'], "");
    let (scheme, rest) = link.split_once(':')?;
    let well_formed = scheme.starts_with(|first: char| first.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|char| char.is_ascii_alphanumeric() || "+-.".contains(char));
    if !well_formed {
        return None;
    }
    let usual_port = match scheme.to_ascii_lowercase().as_str() {
        "http" | "ws" => "80",
        "https" | "wss" => "443",
        "ftp" => "21",
        _ => "",
    };
    let is_web = !usual_port.is_empty();
    let authority = if is_web {
        // Browsers read a web link with any number of slashes, leaning either way.
        rest.trim_start_matches(['/', '\\'])
    } else {
        match rest.strip_prefix("//") {
            Some(authority) => authority,
            None => return Some(String::new()),
        }
    };
    let end = authority.find(|char| matches!(char, '/' | '?' | '#') || (is_web && char == '\\'));
    let authority = &authority[..end.unwrap_or(authority.len())];
    // Never the name and password a link may carry.
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // The last colon starts the port, unless it's inside an IPv6 address's brackets.
    let (host, port) = match host.rsplit_once(':') {
        Some((name, port)) if !port.contains(']') => (name, port),
        _ => (host, ""),
    };
    let host = if is_web {
        normal_host(host)?
    } else if host.is_empty() && !authority.is_empty() {
        // A name or a port, and no host for them.
        return None;
    } else {
        normal_opaque_host(host)?
    };
    if port.is_empty() {
        return Some(host);
    }
    if !port.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    let number: u16 = port.parse().ok()?;
    Some(if number.to_string() == usual_port {
        host
    } else {
        format!("{host}:{number}")
    })
}

// --- what a download shows ----------------------------------------------------------------------

impl Download {
    /// Whether it is a folder of files: a torrent's own, an NZB's, or one that is sent.
    pub fn is_folder(&self) -> bool {
        match &self.transfer {
            Transfer::Torrent(torrent) => torrent.details.folder,
            Transfer::Nzb(_) => true,
            Transfer::Upload(upload) => upload.details.is_folder(),
            Transfer::Http(_) | Transfer::Telegram(_) => false,
        }
    }

    /// Its networks, each with the connections it has open over it.
    pub fn by_network(&self) -> Vec<NetworkGroup<'_>> {
        let connections = |network: &DownloadNetwork| {
            let streams = match &self.transfer {
                Transfer::Http(http) => &http.streams,
                Transfer::Nzb(nzb) => &nzb.streams,
                Transfer::Upload(upload) => &upload.streams,
                Transfer::Telegram(telegram) => &telegram.readers,
                Transfer::Torrent(torrent) => {
                    let peers = torrent.peers.iter();
                    return Connections::Peers(
                        peers.filter(|peer| peer.network == network.id).collect(),
                    );
                }
            };
            let streams = streams.iter();
            Connections::Streams(
                streams
                    .filter(|stream| stream.network == network.id)
                    .collect(),
            )
        };
        self.info
            .networks
            .iter()
            .map(|network| NetworkGroup {
                network,
                connections: connections(network),
            })
            .collect()
    }
}

impl FinishedDownload {
    /// Whether it is a folder of files: a torrent's own, an NZB's, or one that is sent.
    pub fn is_folder(&self) -> bool {
        match &self.details {
            Details::Torrent(torrent) => torrent.folder,
            Details::Nzb(_) => true,
            Details::Upload(upload) => upload.is_folder(),
            Details::Http(_) | Details::Telegram(_) => false,
        }
    }
}

/// A download's connections over one network.
#[derive(Debug, Clone, PartialEq)]
pub enum Connections<'a> {
    Streams(Vec<&'a Stream>),
    Peers(Vec<&'a Peer>),
}

/// One of a download's networks with its connections, as a row of its table shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkGroup<'a> {
    pub network: &'a DownloadNetwork,
    pub connections: Connections<'a>,
}

impl NetworkGroup<'_> {
    /// Whether the network is carrying bytes right now. Read from the connections' status rather
    /// than speed, so every view of a download agrees on which networks are live even between
    /// speed samples.
    pub fn is_active(&self) -> bool {
        match &self.connections {
            Connections::Streams(streams) => streams
                .iter()
                .any(|stream| matches!(stream.status, StreamStatus::Downloading(_))),
            Connections::Peers(peers) => peers
                .iter()
                .any(|peer| peer.status == PeerStatus::Receiving),
        }
    }
}

impl DownloadNetwork {
    /// Whether it's worth drawing in a download's charts and legends: it is in use, or it carried
    /// part of the file.
    pub fn is_in_play(&self) -> bool {
        self.is_enabled() || self.bytes_downloaded > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::tests::{new_york, new_york_time};
    use multi_streams_testkit::Random;

    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * MIB;
    use SpeedUnit::{Bits, Bytes};

    // --- e2e/format.spec.ts (the case about certificates is in error.rs) ---

    #[test]
    fn a_percentage_reads_100_only_once_every_byte_is_in() {
        let (mib, gib) = (1u64 << 20, 1u64 << 30);
        assert_eq!(format_percent(10 * gib - 5 * mib, 10 * gib), 99);
        assert_eq!(format_percent(999, 1000), 99);
        assert_eq!(format_percent(1000, 1000), 100);
        assert_eq!(format_percent(994, 1000), 99);
        assert_eq!(format_percent(500, 1000), 50);
        assert_eq!(format_percent(0, 0), 0);
    }

    #[test]
    fn less_than_a_byte_a_second_is_still_in_bytes() {
        assert_eq!(format_bytes(0.5), "1 B");
        assert_eq!(format_speed(1.0 / 3.0, Bytes), "0 B/s");
        assert_eq!(format_bytes(1536.0), "1.5 KB");
    }

    #[test]
    fn a_speed_axis_for_a_sub_byte_speed_is_finite() {
        let axis = speed_ticks(0.5, Bytes);
        assert!(axis.top.is_finite());
        assert!(axis.top >= 0.5);
        assert!(!axis.ticks.is_empty());
        for tick in &axis.ticks {
            assert!(tick.label.ends_with(" B/s"), "{}", tick.label);
        }
    }

    #[test]
    fn a_countdown_never_reads_60s() {
        assert_eq!(format_eta(0.2), "1s");
        assert_eq!(format_eta(58.2), "59s");
        assert_eq!(format_eta(59.01), "1m 0s");
        assert_eq!(format_eta(59.5), "1m 0s");
        assert_eq!(format_eta(61.0), "1m 1s");
    }

    // --- new ---

    #[test]
    fn sizes_round_halves_up_and_roll_over_to_the_next_unit() {
        for (bytes, text) in [
            (0.0, "0 B"),
            (-5.0, "0 B"),
            (f64::NAN, "0 B"),
            (f64::INFINITY, "0 B"),
            (2.5, "3 B"),
            (1023.0, "1023 B"),
            (1023.5, "1.0 KB"),
            (1024.0, "1.0 KB"),
            (1.25 * 1024.0, "1.3 KB"),
            (1.75 * 1024.0, "1.8 KB"),
            (MIB - 1.0, "1.0 MB"),
            (GIB, "1.0 GB"),
            (5000.0 * 1024.0 * GIB, "5000.0 TB"),
        ] {
            assert_eq!(format_bytes(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn bit_speeds_count_in_thousands_and_drop_decimals_from_100() {
        for (bits, text) in [
            (0.0, "0 bps"),
            (999.0, "999 bps"),
            (999.6, "1.0 Kbps"),
            (58.7e6, "58.7 Mbps"),
            (99.94e6, "99.9 Mbps"),
            (99.96e6, "100 Mbps"),
            (943.2e6, "943 Mbps"),
            (999.6e6, "1.0 Gbps"),
        ] {
            assert_eq!(format_speed(bits / 8.0, Bits), text, "{bits}");
        }
    }

    #[test]
    fn limits_read_as_round_figures() {
        assert_eq!(format_speed_limit(10.0 * MIB, Bytes), "10 MB/s");
        assert_eq!(format_speed_limit(2.0 * MIB, Bytes), "2 MB/s");
        assert_eq!(format_speed_limit(2.5 * MIB, Bytes), "2.5 MB/s");
        assert_eq!(format_speed_limit(58.7e6 / 8.0, Bits), "59 Mbps");

        let of = |speed: f64, limit: f64| format_speed_of_limit(speed * MIB, limit * MIB, Bytes);
        let pair = |speed: &str, limit: &str| (speed.to_owned(), limit.to_owned());
        assert_eq!(of(8.0, 10.0), pair("8.0", "10 MB/s"));
        assert_eq!(of(0.5, 10.0), pair("512.0 KB/s", "10 MB/s"));
        assert_eq!(of(0.0, 10.0), pair("—", "10 MB/s"));
    }

    #[test]
    fn data_usage_never_claims_the_limit_early() {
        let gib = |amount: f64| (amount * GIB) as u64;
        assert_eq!(format_data_usage(gib(11.7), gib(50.0)), "11.6 of 50 GB");
        assert_eq!(format_data_usage(gib(11.75), gib(50.0)), "11.7 of 50 GB");
        assert_eq!(format_data_usage(gib(4.96), gib(5.0)), "4.9 of 5 GB");
        assert_eq!(format_data_usage(gib(5.0), gib(5.0)), "5.0 of 5 GB");
        assert_eq!(format_data_usage(gib(0.5), gib(2.5)), "512.0 MB of 2.5 GB");
        assert_eq!(format_data_usage(0, gib(5.0)), "0 B of 5 GB");
    }

    #[test]
    fn a_speed_axis_has_round_steps_that_just_clear_the_top_speed() {
        let axis = speed_ticks(11.0 * MIB, Bytes);
        let labels: Vec<_> = axis.ticks.iter().map(|tick| tick.label.as_str()).collect();
        assert_eq!(labels, ["5 MB/s", "10 MB/s", "15 MB/s"]);
        assert_eq!(axis.top, 15.0 * MIB);
        let axis = speed_ticks(6.0e6 / 8.0, Bits);
        let labels: Vec<_> = axis.ticks.iter().map(|tick| tick.label.as_str()).collect();
        assert_eq!(labels, ["2 Mbps", "4 Mbps", "6 Mbps"]);
        for max in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let axis = speed_ticks(max, Bits);
            assert!(axis.ticks.is_empty() && axis.top == 1.0, "{max}");
        }
        for max in [f64::from_bits(1), f64::MIN_POSITIVE, f64::MAX] {
            let axis = speed_ticks(max, Bytes);
            assert!(axis.top > 0.0 && axis.top.is_finite(), "{axis:?}");
        }
    }

    #[test]
    fn a_gridline_is_rounded_as_it_is_stored() {
        // 3 x 0.005 is stored as a little less than 0.015.
        let axis = speed_ticks(0.0145, Bytes);
        assert_eq!(axis.ticks[2].label, "0.01 B/s");
        for (value, rounded) in [
            (0.125, 0.13),
            (0.375, 0.38),
            (0.625, 0.63),
            (2.5, 2.5),
            (1.005, 1.0),
            (0.0, 0.0),
            (1e300, 1e300),
        ] {
            assert_eq!(two_decimals(value), rounded, "{value}");
        }
    }

    #[test]
    fn any_speed_gets_a_readable_axis() {
        for seed in 0..5000 {
            let mut random = Random(seed);
            let fraction = random.below(1 << 30) as f64 / f64::from(1 << 30);
            let max = 10f64.powf(fraction * 17.0 - 2.0);
            for unit in [Bytes, Bits] {
                let axis = speed_ticks(max, unit);
                assert!(axis.top >= max * (1.0 - 1e-12), "{max}: {axis:?}");
                assert!((2..=4).contains(&axis.ticks.len()), "{max}: {axis:?}");
                assert!(axis.ticks.is_sorted_by(|a, b| a.value <= b.value));
            }
        }
    }

    #[test]
    fn a_larger_size_never_reads_as_less() {
        // Reading the text back must keep the order, across every rounding and unit change.
        let read = |text: &str| {
            let (number, unit) = text.split_once(' ').unwrap();
            let exponent = BYTE_UNITS.iter().position(|name| *name == unit).unwrap();
            number.parse::<f64>().unwrap() * 1024f64.powi(exponent as i32)
        };
        for seed in 0..5000 {
            let mut random = Random(seed);
            let size = 1u64 << random.below(48);
            let (a, b) = (random.below(size * 2), random.below(size * 2));
            let (low, high) = (a.min(b) as f64, a.max(b) as f64);
            let (low_text, high_text) = (format_bytes(low), format_bytes(high));
            assert!(read(&low_text) <= read(&high_text), "{low} {high}");
            assert!(!low_text.starts_with("1024"), "{low_text}");
        }
    }

    #[test]
    fn times_read_in_the_two_largest_units() {
        assert_eq!(format_eta(None), "—");
        assert_eq!(format_eta(Some(0.0)), "—");
        assert_eq!(format_eta(f64::NAN), "—");
        assert_eq!(format_eta(59.0), "59s");
        assert_eq!(format_eta(3599.6), "1h 0m");
        assert_eq!(format_eta(7500.0), "2h 5m");
        assert!(format_eta(f64::MAX).ends_with('m'));
        assert_eq!(format_duration(0.0), "0:00");
        assert_eq!(format_duration(65.4), "1:05");
        assert_eq!(format_duration(3725.0), "1:02:05");
        assert!(format_duration(f64::MAX).contains(':'));
    }

    #[test]
    fn a_time_reads_by_how_long_ago_it_was() {
        let zone = new_york();
        let now = new_york_time(2026, 3, 8, 12, 0);
        let when = |time| format_when(time, now, &zone, TimeStyle::International);
        assert_eq!(when(now), "Just now");
        assert_eq!(when(now + 5000), "Just now");
        assert_eq!(when(now - 59_999), "Just now");
        assert_eq!(when(now - 12 * 60_000), "12 min ago");
        assert_eq!(when(new_york_time(2026, 3, 8, 8, 55)), "Today 08:55");
        // Clocks went forward in between, so this was 23 hours before the same time today.
        assert_eq!(when(new_york_time(2026, 3, 7, 0, 5)), "Yesterday 00:05");
        assert_eq!(when(new_york_time(2026, 3, 6, 23, 59)), "6 Mar 2026");
        let us = |time| format_when(time, now, &zone, TimeStyle::Us);
        assert_eq!(us(new_york_time(2026, 3, 8, 8, 55)), "Today 08:55 AM");
        assert_eq!(us(new_york_time(2026, 3, 6, 12, 0)), "Mar 6, 2026");
        assert!(!when(i64::MIN).is_empty());
    }

    #[test]
    fn names_and_paths_are_taken_apart() {
        assert_eq!(file_name_from_path("C:\\a/b\\c.iso"), "c.iso");
        assert_eq!(file_name_from_path("c.iso"), "c.iso");
        for (path, folder) in [
            ("C:\\a\\b.iso", "C:\\a"),
            ("C:\\b.iso", "C:\\"),
            ("/b.iso", "/"),
            ("/a/b.iso", "/a"),
            ("b.iso", "."),
            ("é/b.iso", "é"),
        ] {
            assert_eq!(dirname_of(path), folder, "{path}");
        }
        for (name, badge) in [
            ("Xcode_16.2.xip", "XIP"),
            ("photo.jpeg", "JPEG"),
            ("a.torrent", "TORR"),
            ("a.éàüö!", "ÉÀÜÖ"),
            (".bashrc", "FILE"),
            ("name.", "FILE"),
            ("name", "FILE"),
        ] {
            assert_eq!(file_extension_badge(name), badge, "{name}");
        }
        assert_eq!(describe_file_count(3, 3), "3 files");
        assert_eq!(describe_file_count(1, 1), "1 file");
        assert_eq!(describe_file_count(2, 4), "2 of 4 files");
    }

    #[test]
    fn a_link_s_source_is_its_host() {
        for (url, source) in [
            ("https://Example.com/a.iso?x=1", "example.com"),
            ("https://example.com:443/a", "example.com"),
            ("http://example.com:8080", "example.com:8080"),
            ("http://user:pa:ss@example.com/a", "example.com"),
            ("http://[::1]:81/a", "[::1]:81"),
            ("http://[::1]/a", "[::1]"),
            ("https:\\\\example.com\\a", "example.com"),
            ("magnet:?xt=urn:btih:abc", ""),
            ("/tmp/a.torrent", "/tmp/a.torrent"),
            ("not a link", "not a link"),
            ("https://", "https://"),
            ("http://a:99999/", "http://a:99999/"),
            ("http://a:8o/", "http://a:8o/"),
            ("ftp://a:21/x", "a"),
            ("http://a b/x", "http://a b/x"),
            ("https://a<b/", "https://a<b/"),
            ("sftp://a b/x", "sftp://a b/x"),
            ("https://bücher.de/", "xn--bcher-kva.de"),
            ("http://ex%61mple.com/", "example.com"),
            ("http://0x7f.1/", "127.0.0.1"),
            ("http://exa\nmple.com\t/", "example.com"),
        ] {
            assert_eq!(source_of(url), source, "{url}");
        }
    }

    #[test]
    fn a_link_is_shown_without_its_login() {
        for (url, shown) in [
            ("http://me:pw@h/a@b?c@d", "http://h/a@b?c@d"),
            ("sftp://me@h:22/a", "sftp://h:22/a"),
            ("ftp:\\\\me:p@w@h\\a@b", "ftp:\\\\h\\a@b"),
            ("https://h/@name", "https://h/@name"),
            // None of these is a link anyone can open.
            ("http://me:pw@h:99999/", "http://h:99999/"),
            ("http://me:p/w@h:99999/", "http://h:99999/"),
            ("http:me:pw@h:99999/", "http:h:99999/"),
            (
                "magnet:?xt=urn:btih:abc&tr=a@b",
                "magnet:?xt=urn:btih:abc&tr=a@b",
            ),
            ("a name@home", "a name@home"),
        ] {
            assert_eq!(link_without_login(url), shown, "{url}");
            assert!(!source_of(url).contains("pw"), "{url}");
        }
    }
}
