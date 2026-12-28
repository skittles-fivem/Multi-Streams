//! A download's plan and progress in its manifest. Whether they fit each other is for
//! [`multi_streams_types::progress`] to say, when the blocks are laid out again.

use multi_streams_types::ids::NetworkId;
use multi_streams_types::progress::{LARGEST_SAVED, SavedBlocks, SavedColumn, SavedPlan};
use serde_json::{Value, json};

use crate::json::{Fields, Object, count};

/// The plan in a saved state, whose fields for the unit's size and count are named by the kind.
/// `None` if any of it isn't a whole number from 0 up.
pub(crate) fn read_plan(state: &Object, unit: Option<&str>, units: &Value) -> Option<SavedPlan> {
    Some(SavedPlan {
        total_bytes: state.count("totalBytes")?,
        unit_bytes: match unit {
            Some(unit) => state.count(unit)?,
            None => 0,
        },
        units: count(units)?,
    })
}

fn read_bytes(column: &Value) -> Option<Vec<u64>> {
    column.as_array()?.iter().map(count).collect()
}

/// What stands for progress that isn't there or isn't progress: one unreadable column. None at all
/// would say that nothing came in, which with `complete` means a file that is whole and empty.
fn unreadable() -> Vec<SavedColumn> {
    vec![SavedColumn {
        network: NetworkId::from(""),
        bytes: None,
    }]
}

/// As version 7 has it: `{"<network id>": [bytes, …]}`.
pub(crate) fn read_old(manifest: &Object) -> SavedBlocks {
    let columns = manifest.object("progress").map(|columns| {
        let columns = columns.iter();
        columns
            .map(|(network, column)| SavedColumn {
                network: NetworkId::from(network.as_str()),
                bytes: read_bytes(column),
            })
            .collect()
    });
    SavedBlocks {
        columns: columns.unwrap_or_else(unreadable),
        complete: manifest.flag("complete") == Some(true),
    }
}

/// As this app has it: a list, which keeps the order the networks first delivered in. An entry
/// that names no network still counts as an unreadable column.
pub(crate) fn read(manifest: &Object) -> SavedBlocks {
    let columns = manifest.list("progress").map(|columns| {
        let columns = columns.iter();
        columns
            .map(|column| {
                let column = column.as_object();
                let network = column.and_then(|column| column.text("network"));
                SavedColumn {
                    network: NetworkId::from(network.unwrap_or_default()),
                    bytes: network
                        .and(column)
                        .and_then(|column| read_bytes(column.get("bytes")?)),
                }
            })
            .collect()
    });
    SavedBlocks {
        columns: columns.unwrap_or_else(unreadable),
        complete: manifest.flag("complete") == Some(true),
    }
}

/// Whether [`read`] would give back all of it.
pub(crate) fn can_be_read(saved: &SavedBlocks) -> bool {
    let mut bytes = saved.columns.iter().flat_map(|column| &column.bytes);
    bytes.all(|bytes| bytes.iter().all(|bytes| *bytes <= LARGEST_SAVED))
}

pub(crate) fn write(saved: &SavedBlocks) -> Value {
    let columns = saved.columns.iter();
    columns
        .map(|column| json!({ "network": column.network.as_str(), "bytes": column.bytes }))
        .collect()
}
