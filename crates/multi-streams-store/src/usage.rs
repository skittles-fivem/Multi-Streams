//! `network-usage.json`: how much came in over each network this day, week and month.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use multi_streams_types::data_limits::data_period_key;
use multi_streams_types::error::Error;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::progress::LARGEST_SAVED;
use multi_streams_types::schedule::TimeZone;
use multi_streams_types::state::{DataLimitPeriod, UnixMillis};
use serde_json::{Value, json};

use crate::Loaded;
use crate::disk::Disk;
use crate::json::{Fields, Object, count};
use crate::json_file::{JsonFile, KeepCopy, Limits, Next, Shape};
use crate::settings::period_name;

const VERSION: u64 = 2;
const PERIODS: [DataLimitPeriod; 3] = [
    DataLimitPeriod::Day,
    DataLimitPeriod::Week,
    DataLimitPeriod::Month,
];

/// How many past days, weeks and months are kept.
const MOST_PAST: usize = 4;

/// The bytes counted in the current day, week and month, by local time. Counts every network,
/// whether or not it has a limit.
///
/// The last few periods are kept too. If the clock was wrong for a moment, its period isn't over, and
/// its count must not start again at 0: the user may pay for what comes in past a limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Usage {
    /// In the order of `PERIODS`.
    periods: [Counted; 3],
    /// Those in which anything was counted, the last one left at the end.
    past: [Vec<Counted>; 3],
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Counted {
    key: String,
    bytes: BTreeMap<NetworkId, u64>,
}

const fn place(period: DataLimitPeriod) -> usize {
    match period {
        DataLimitPeriod::Day => 0,
        DataLimitPeriod::Week => 1,
        DataLimitPeriod::Month => 2,
    }
}

impl Usage {
    /// Nothing counted yet.
    pub fn new(now: UnixMillis, zone: &dyn TimeZone) -> Self {
        Self {
            periods: PERIODS.map(|period| Counted {
                key: data_period_key(period, now, zone),
                bytes: BTreeMap::new(),
            }),
            past: Default::default(),
        }
    }

    /// Starts the periods that have changed again at 0, or at what was counted if they were left
    /// only a moment ago. Call it before each use, as the others don't look at the time. Returns
    /// whether any had changed.
    pub fn roll(&mut self, now: UnixMillis, zone: &dyn TimeZone) -> bool {
        let mut changed = false;
        let periods = self.periods.iter_mut().zip(&mut self.past);
        for ((counted, past), period) in periods.zip(PERIODS) {
            let key = data_period_key(period, now, zone);
            if key == counted.key {
                continue;
            }
            let known = past.iter().position(|other| other.key == key);
            let next = known.map(|at| past.remove(at));
            let next = next.unwrap_or_else(|| Counted {
                key,
                bytes: BTreeMap::new(),
            });
            keep(past, std::mem::replace(counted, next));
            changed = true;
        }
        changed
    }

    pub fn add(&mut self, network: &NetworkId, bytes: u64) {
        for counted in &mut self.periods {
            counted.add(network, bytes);
        }
    }

    pub fn used(&self, network: &NetworkId, period: DataLimitPeriod) -> u64 {
        let bytes = &self.periods[place(period)].bytes;
        bytes.get(network).copied().unwrap_or(0)
    }

    /// Every network anything was counted for.
    pub fn networks(&self) -> impl Iterator<Item = &NetworkId> {
        // The month holds every day's, but a week can reach into the month before.
        let mut ids: Vec<_> = self.periods.iter().flat_map(|c| c.bytes.keys()).collect();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter()
    }

    /// Adds what was saved, in the current periods and in past ones.
    pub(crate) fn add_saved(&mut self, saved: &Value) {
        let Some(saved) = saved.as_object() else {
            return;
        };
        // A newer version's counts are most likely in the same place. Missing them could cost the
        // user money; finding none is no worse than not looking.
        let is_current = saved.count("version") >= Some(VERSION);
        let periods = self.periods.iter_mut().zip(&mut self.past);
        for ((counted, past), period) in periods.zip(PERIODS) {
            let mut found = Vec::new();
            if is_current {
                let entry = saved
                    .object("periods")
                    .and_then(|periods| periods.object(period_name(period)));
                let older = entry.and_then(|entry| entry.list("past"));
                let older = older.unwrap_or_default().iter();
                let entries = older.filter_map(Value::as_object).chain(entry);
                found.extend(entries.map(|entry| (entry.text("key"), entry.object("bytes"))));
            } else if period == DataLimitPeriod::Month {
                // Releases before 2 counted only the month.
                found.push((saved.text("month"), saved.object("bytes")));
            }
            for (key, bytes) in found {
                let Some(key) = key else { continue };
                let mut of_past = None;
                let counted = if key == counted.key {
                    &mut *counted
                } else {
                    let known = past.iter().position(|other| other.key == key);
                    of_past.insert(match known {
                        Some(at) => past.remove(at),
                        None => Counted {
                            key: key.to_owned(),
                            bytes: BTreeMap::new(),
                        },
                    })
                };
                for (network, used) in bytes.into_iter().flatten() {
                    if let Some(used) = count(used) {
                        counted.add(&NetworkId::from(network.as_str()), used);
                    }
                }
                if let Some(of_past) = of_past {
                    keep(past, of_past);
                }
            }
        }
    }

    fn write(&self) -> Value {
        let periods: Object = PERIODS
            .iter()
            .zip(self.periods.iter().zip(&self.past))
            .map(|(period, (counted, past))| {
                let mut entry = counted.write();
                if !past.is_empty() {
                    entry["past"] = past.iter().map(Counted::write).collect();
                }
                (period_name(*period).to_owned(), entry)
            })
            .collect();
        json!({ "version": VERSION, "periods": periods })
    }
}

/// Keeps a period that is over, or seems to be.
fn keep(past: &mut Vec<Counted>, counted: Counted) {
    if counted.bytes.is_empty() {
        return;
    }
    past.push(counted);
    let too_many = past.len().saturating_sub(MOST_PAST);
    past.drain(..too_many);
}

impl Counted {
    fn write(&self) -> Value {
        let bytes = self.bytes.iter();
        let bytes: Object = bytes
            .map(|(network, used)| (network.to_string(), (*used).into()))
            .collect();
        json!({ "key": self.key, "bytes": bytes })
    }

    fn add(&mut self, network: &NetworkId, bytes: u64) {
        // More than can be read back would be dropped, and the count start again at 0.
        let add = |used: u64| used.saturating_add(bytes).min(LARGEST_SAVED);
        match self.bytes.get_mut(network) {
            Some(used) => *used = add(*used),
            None => {
                self.bytes.insert(network.clone(), add(0));
            }
        }
    }
}

pub struct UsageStore {
    file: JsonFile,
    /// The file couldn't be read: what it holds is added before it is written over.
    is_unread: AtomicBool,
}

impl UsageStore {
    pub(crate) fn new(folder: &Path, disk: Arc<dyn Disk>) -> Self {
        Self {
            file: JsonFile::new(
                folder.join("network-usage.json"),
                Shape::Object,
                Limits::USAGE,
                disk,
            ),
            is_unread: AtomicBool::new(false),
        }
    }

    /// What was counted. If the file can't be read just now, that is
    /// nothing, and the first save adds what the file has.
    pub fn load(&self, now: UnixMillis, zone: &dyn TimeZone) -> Loaded<Usage> {
        let mut usage = Usage::new(now, zone);
        let (saved, notice) = self.file.load();
        if let Some(saved) = &saved {
            usage.add_saved(saved);
        }
        let is_unread = matches!(notice, Some(crate::Notice::Unreadable { .. }));
        self.is_unread.store(is_unread, Ordering::Relaxed);
        Loaded {
            value: usage,
            notice,
        }
    }

    /// Saves the counts. Do so some 10 seconds after they change, and on quitting: a crash loses
    /// what came in since.
    pub fn save(&self, usage: &mut Usage) -> Result<(), Error> {
        let mut next = usage.clone();
        self.file.update(|current| {
            if self.is_unread.load(Ordering::Relaxed)
                && let Some(saved) = &current
            {
                next.add_saved(saved);
            }
            // A newer version may count more than this one keeps.
            let is_newer = current.as_ref().is_some_and(|saved| {
                let version = saved.get("version").and_then(Value::as_f64);
                version.is_some_and(|version| version > VERSION as f64)
            });
            Ok(Some(Next {
                value: next.write(),
                copy: if is_newer {
                    KeepCopy::AsItIs
                } else {
                    KeepCopy::No
                },
            }))
        })?;
        self.is_unread.store(false, Ordering::Relaxed);
        *usage = next;
        Ok(())
    }

    /// Starts one period of one network again at 0, and saves that. If it can't be saved, the
    /// count stays as it was.
    pub fn reset(
        &self,
        usage: &mut Usage,
        network: &NetworkId,
        period: DataLimitPeriod,
    ) -> Result<(), Error> {
        let mut next = usage.clone();
        // Takes in what is unread first, so that the reset covers it too.
        if self.is_unread.load(Ordering::Relaxed) {
            self.save(&mut next)?;
            *usage = next.clone();
        }
        next.periods[place(period)].bytes.remove(network);
        self.save(&mut next)?;
        *usage = next;
        Ok(())
    }
}
