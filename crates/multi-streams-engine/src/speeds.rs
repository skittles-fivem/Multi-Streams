//! Speeds, the best speed, and the time left (02, 5.3).

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use multi_streams_types::ids::{NetworkId, StreamId};
use multi_streams_types::state::{
    Download, DownloadInfo, SPEED_HISTORY_SECONDS, StreamStatus, Transfer, UnixMillis,
};
use multi_streams_types::transfer::Arrived;

/// Bytes come in bursts, so a speed is an average over this long.
const WINDOW: Duration = Duration::from_secs(3);

/// The best speed is one held for this long: a burst at the start isn't what the line can do.
const PEAK: Duration = Duration::from_secs(5);

/// How far the time left moves toward a new estimate in a second. Down faster than up, so that a
/// download that speeds up shows it at once, while a wobble doesn't add minutes.
const LESS_TIME: f64 = 0.3;
const MORE_TIME: f64 = 0.1;

#[derive(Default)]
struct Meter {
    total: u64,
    readings: VecDeque<(Instant, u64)>,
}

impl Meter {
    /// Bytes a second as of `now`. What came before the first reading is where it starts from.
    fn read(&mut self, now: Instant) -> f64 {
        self.readings.push_back((now, self.total));
        while self.readings.len() > 2 && now.duration_since(self.readings[1].0) >= WINDOW {
            self.readings.pop_front();
        }
        let (since, bytes) = self.readings[0];
        // Over a second at least, or one burst between two quick readings would look like a speed
        // the line never had.
        (self.total - bytes) as f64 / now.duration_since(since).as_secs_f64().max(1.0)
    }
}

/// One run's speeds. They are read only on the run's own clock, never as bytes arrive: between two
/// readings it doesn't matter where the bursts fall.
pub(crate) struct Meters {
    streams: BTreeMap<StreamId, Meter>,
    networks: BTreeMap<NetworkId, Meter>,
    read_at: Instant,
    sampled_at: Instant,
}

impl Meters {
    pub fn new(now: Instant) -> Self {
        Self {
            streams: BTreeMap::new(),
            networks: BTreeMap::new(),
            read_at: now,
            sampled_at: now,
        }
    }

    pub fn arrived(&mut self, arrived: &Arrived) {
        self.streams.entry(arrived.stream).or_default().total += arrived.bytes;
        let network = self.networks.entry(arrived.network.clone()).or_default();
        network.total += arrived.bytes;
    }

    /// Those that anything came over.
    pub fn networks_used(&self) -> impl Iterator<Item = NetworkId> + '_ {
        let used = self.networks.iter().filter(|(_, meter)| meter.total > 0);
        used.map(|(id, _)| id.clone())
    }

    /// Brings the speeds and the time left up to date.
    pub fn read(&mut self, download: &mut Download, now: Instant) {
        let streams = match &mut download.transfer {
            Transfer::Http(http) => Some(&mut http.streams),
            Transfer::Upload(upload) => Some(&mut upload.streams),
            _ => None,
        };
        if let Some(streams) = streams {
            for stream in &mut *streams {
                // Read moving or not, so that its window is never stale when it moves again.
                let speed = self.streams.entry(stream.id).or_default().read(now);
                let is_moving = matches!(stream.status, StreamStatus::Downloading(_));
                stream.speed = if is_moving { speed } else { 0.0 };
            }
            let live = |id: &StreamId| streams.iter().any(|stream| stream.id == *id);
            self.streams.retain(|id, _| live(id));
        }
        let info = &mut download.info;
        info.speed = 0.0;
        for network in &mut info.networks {
            let meter = self.networks.entry(network.id.clone()).or_default();
            network.speed = meter.read(now);
            info.speed += network.speed;
        }
        let elapsed = now.duration_since(self.read_at).as_secs_f64();
        self.read_at = now;
        info.time_left_seconds = (info.total_bytes > 0 && info.speed > 0.0).then(|| {
            let left = info.total_bytes.saturating_sub(info.bytes_downloaded);
            smooth(info.time_left_seconds, elapsed, left as f64 / info.speed)
        });
    }

    /// Whether a second has gone by since this last said so.
    pub fn is_sample_due(&mut self, now: Instant) -> bool {
        let is_due = now.duration_since(self.sampled_at) >= Duration::from_secs(1);
        if is_due {
            self.sampled_at = now;
        }
        is_due
    }
}

/// The time left, `elapsed` seconds after it was `before`, given a fresh estimate.
fn smooth(before: Option<f64>, elapsed: f64, estimate: f64) -> f64 {
    let expected = before.map_or(0.0, |before| before - elapsed);
    // The first, or far less than expected as a slow start picks up: taken as it is.
    if expected <= 0.0 || estimate <= expected / 2.0 {
        return estimate;
    }
    let share: f64 = if estimate < expected {
        LESS_TIME
    } else {
        MORE_TIME
    };
    expected + (estimate - expected) * (1.0 - (1.0 - share).powf(elapsed))
}

/// Nothing is moving any more.
pub(crate) fn clear_speeds(download: &mut Download) {
    let info = &mut download.info;
    info.speed = 0.0;
    info.time_left_seconds = None;
    for network in &mut info.networks {
        network.speed = 0.0;
        network.upload_speed = 0.0;
    }
    let streams = match &mut download.transfer {
        Transfer::Http(http) => {
            http.details.disk_limited = false;
            &mut http.streams[..]
        }
        Transfer::Upload(upload) => &mut upload.streams[..],
        _ => &mut [],
    };
    for stream in streams {
        stream.speed = 0.0;
    }
}

/// Nothing of an upload is on its way any more, whatever its transfer still says.
pub(crate) fn end_upload_streams(download: &mut Download) {
    let Transfer::Upload(upload) = &mut download.transfer else {
        return;
    };
    for stream in &mut upload.streams {
        if stream.claim().is_some() {
            stream.status = StreamStatus::Paused;
        }
    }
    download.info.bytes_sent = 0;
    for network in &mut download.info.networks {
        network.bytes_sent = 0;
    }
}

/// Adds each network's speed to the graph, one value a second. A new network starts with zeros and
/// one that left gets zeros, so that all lines are as long as each other.
pub(crate) fn sample_speeds(info: &mut DownloadInfo) {
    let history = &mut info.speed_history;
    let length = history.values().map(Vec::len).max().unwrap_or(0);
    for network in &info.networks {
        let is_new = !history.contains_key(&network.id);
        if is_new {
            history.insert(network.id.clone(), vec![0.0; length]);
        }
    }
    for (id, line) in history {
        let network = info.networks.iter().find(|network| network.id == *id);
        line.push(network.map_or(0.0, |network| network.speed));
        let excess = line.len().saturating_sub(SPEED_HISTORY_SECONDS);
        line.drain(..excess);
    }
}

/// How far a download was, and when, for the best speed. Lasts from run to run.
#[derive(Default)]
pub(crate) struct Peak(VecDeque<(Instant, u64)>);

impl Peak {
    /// A run begins. The time since the last one isn't time downloading, so the readings move up:
    /// a stretch can go across a pause.
    pub fn resume(&mut self, now: Instant, bytes: u64) {
        let paused = self.0.back().map(|(last, _)| now.duration_since(*last));
        for (time, _) in &mut self.0 {
            *time += paused.unwrap_or_default();
        }
        if self.0.back().is_none_or(|(_, last)| *last != bytes) {
            self.0.push_back((now, bytes));
        }
    }

    /// Raises the best speed to that of the last few seconds, read from the bytes themselves, and to
    /// the average, which no best can be below.
    pub fn sample(&mut self, info: &mut DownloadInfo, now: Instant, wall: UnixMillis) {
        let bytes = info.bytes_downloaded;
        self.0.push_back((now, bytes));
        while self.0.len() > 1 && now.duration_since(self.0[1].0) >= PEAK {
            self.0.pop_front();
        }
        let (since, first) = self.0[0];
        let stretch = now.duration_since(since);
        if stretch < PEAK {
            return;
        }
        // Blocks can be taken back, so there may be fewer bytes than there were.
        let held = bytes.saturating_sub(first) as f64 / stretch.as_secs_f64();
        let paused = i64::try_from(info.total_paused_ms).unwrap_or(i64::MAX);
        let running = wall
            .saturating_sub(info.started_at)
            .saturating_sub(paused)
            .max(0) as f64
            / 1000.0;
        let average = if running >= PEAK.as_secs_f64() {
            bytes as f64 / running
        } else {
            0.0
        };
        info.peak_speed = Some(info.peak_speed.unwrap_or(0.0).max(held).max(average));
    }

    /// The speed from start to finish: the best of a download too short to have another.
    pub fn overall(&self) -> Option<f64> {
        let ((start, first), (end, last)) = (self.0.front()?, self.0.back()?);
        let seconds = end.duration_since(*start).as_secs_f64();
        (seconds > 0.0).then(|| last.saturating_sub(*first) as f64 / seconds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_net::fakes::network;
    use multi_streams_types::fakes::download;
    use multi_streams_types::state::DownloadNetwork;

    const SECOND: Duration = Duration::from_secs(1);

    fn on(names: &[&str]) -> Download {
        let mut download = download(1, 0);
        let networks = names.iter().zip(1..);
        download.info.networks = networks
            .map(|(name, last)| DownloadNetwork::new(&network(name, last), true))
            .collect();
        download
    }

    #[test]
    fn a_speed_is_what_came_in_over_three_seconds_and_never_a_burst() {
        let mut download = on(&["Wi-Fi", "Phone"]);
        let start = Instant::now();
        let mut meters = Meters::new(start);
        meters.read(&mut download, start);
        let arrive = |meters: &mut Meters, network: &str, bytes| {
            meters.arrived(&Arrived {
                stream: StreamId(0),
                network: network.into(),
                bytes,
            });
        };
        arrive(&mut meters, "Wi-Fi", 1000);
        // A few milliseconds later it still counts as over a second.
        meters.read(&mut download, start + Duration::from_millis(5));
        assert_eq!(download.info.speed, 1000.0);
        for second in 1..=10 {
            arrive(&mut meters, "Wi-Fi", 500);
            arrive(&mut meters, "Phone", 100);
            meters.read(&mut download, start + SECOND * second);
        }
        assert_eq!(download.info.networks[0].speed, 500.0);
        assert_eq!(download.info.networks[1].speed, 100.0);
        assert_eq!(download.info.speed, 600.0);
        assert!(download.info.time_left_seconds.is_some());
        meters.read(&mut download, start + SECOND * 20);
        meters.read(&mut download, start + SECOND * 21);
        assert_eq!(download.info.speed, 0.0);
        assert_eq!(download.info.time_left_seconds, None);
    }

    #[test]
    fn the_time_left_falls_faster_than_it_rises() {
        assert_eq!(smooth(None, 1.0, 100.0), 100.0);
        assert!((smooth(Some(101.0), 1.0, 90.0) - 97.0).abs() < 1e-9);
        assert!((smooth(Some(101.0), 1.0, 110.0) - 101.0).abs() < 1e-9);
        assert_eq!(smooth(Some(101.0), 1.0, 50.0), 50.0);
        // The same over one long step as over two short ones.
        let halves = smooth(Some(smooth(Some(101.0), 0.5, 90.5)), 0.5, 90.0);
        assert!((halves - 97.0).abs() < 0.2, "{halves}");
    }

    #[test]
    fn every_line_of_the_graph_is_as_long_as_the_others() {
        let mut download = on(&["Wi-Fi"]);
        for second in 0..70 {
            if second == 65 {
                let phone = DownloadNetwork::new(&network("Phone", 2), true);
                download.info.networks = vec![phone];
            }
            download.info.networks[0].speed = f64::from(second);
            sample_speeds(&mut download.info);
        }
        let history = &download.info.speed_history;
        assert!(history.values().all(|l| l.len() == SPEED_HISTORY_SECONDS));
        assert_eq!(history["Phone"][54..], [0.0, 65.0, 66.0, 67.0, 68.0, 69.0]);
        assert_eq!(history["Wi-Fi"][54..], [64.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn the_best_speed_goes_across_pauses_and_is_never_below_the_average() {
        let mut download = on(&["Wi-Fi"]);
        let info = &mut download.info;
        let start = Instant::now();
        let mut peak = Peak::default();
        peak.resume(start, 0);
        for second in 1..=3 {
            info.bytes_downloaded += 100;
            peak.sample(info, start + SECOND * second, i64::from(second) * 1000);
        }
        // Three seconds are no stretch yet.
        assert_eq!(info.peak_speed, None);
        assert_eq!(peak.overall(), Some(100.0));
        // An hour's pause is not time downloading.
        info.total_paused_ms = 3_600_000;
        let again = start + SECOND * 3603;
        peak.resume(again, info.bytes_downloaded);
        for second in 1..=2 {
            info.bytes_downloaded += 100;
            let wall = 3_603_000 + i64::from(second) * 1000;
            peak.sample(info, again + SECOND * second, wall);
        }
        assert_eq!(info.peak_speed, Some(100.0));
    }
}
