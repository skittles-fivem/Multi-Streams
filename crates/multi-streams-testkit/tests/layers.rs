//! The crates only depend downwards, as section 6.1 of the design notes draws them.

use std::process::Command;

use serde_json::Value;

const TESTKIT: &str = "multi-streams-testkit";

/// The drawing, top line first. A crate may use those on the lines below its own, and none beside
/// it. The test kit is on no line: any crate's tests may use it, nothing else may, and it uses
/// none of them.
const LAYERS: &[&[&str]] = &[
    &["multi-streams-app"],
    &["multi-streams-windows"],
    &["multi-streams-engine"],
    &[
        "multi-streams-bridge",
        "multi-streams-http",
        "multi-streams-torrent",
        "multi-streams-usenet",
        "multi-streams-telegram",
        "multi-streams-ftp",
        "multi-streams-sftp",
    ],
    &["multi-streams-transfer"],
    &["multi-streams-fsio"],
    &["multi-streams-store"],
    &["multi-streams-net"],
    &["multi-streams-types"],
];

/// Crates that may use fewer than their line allows. The engine and multi-streams-windows don't know each
/// other: a trait is between them. The bridge talks to the browser, and has no business with what
/// downloads or with the network.
const ONLY: &[(&str, &[&str])] = &[
    ("multi-streams-windows", &["multi-streams-types"]),
    (
        "multi-streams-bridge",
        &["multi-streams-store", "multi-streams-types"],
    ),
];

#[derive(Debug)]
struct Dependency {
    from: String,
    to: String,
    /// Used by its tests alone.
    dev: bool,
}

/// Why `from` may not use `to`.
fn refusal(Dependency { from, to, dev }: &Dependency) -> Option<&'static str> {
    let line = |name: &str| LAYERS.iter().position(|layer| layer.contains(&name));
    if from == TESTKIT {
        return Some("the test kit uses no other crate");
    }
    if to == TESTKIT {
        return (!dev).then_some("the test kit is for tests only");
    }
    let (Some(above), Some(below)) = (line(from), line(to)) else {
        return Some("not in the drawing: add it to the spec and to LAYERS");
    };
    if above >= below {
        return Some("not on a lower line");
    }
    let only = ONLY.iter().find(|(name, _)| name == from);
    only.filter(|(_, allowed)| !allowed.contains(&to.as_str()))
        .map(|_| "it may use less than its line allows: see ONLY")
}

/// The crates of this workspace, and what they use of each other, as cargo itself reads them:
/// dependencies for tests, build scripts and single platforms too.
fn workspace() -> (Vec<String>, Vec<Dependency>) {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--offline", "--no-deps", "--format-version=1"])
        .arg("--manifest-path")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let metadata: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut crates = Vec::new();
    let mut dependencies = Vec::new();
    for package in metadata["packages"].as_array().unwrap() {
        let from = package["name"].as_str().unwrap();
        crates.push(from.to_owned());
        for dependency in package["dependencies"].as_array().unwrap() {
            // One from a folder is our own; the others have a registry.
            if dependency.get("path").is_some_and(Value::is_string) {
                dependencies.push(Dependency {
                    from: from.to_owned(),
                    to: dependency["name"].as_str().unwrap().to_owned(),
                    dev: dependency["kind"] == "dev",
                });
            }
        }
    }
    (crates, dependencies)
}

#[test]
fn crates_only_depend_downwards() {
    let (crates, dependencies) = workspace();
    // It did read them.
    assert!(crates.len() >= 5, "{crates:?}");
    assert!(
        dependencies
            .iter()
            .any(|d| d.from == "multi-streams-http" && d.to == "multi-streams-types")
    );
    for name in &crates {
        let drawn = name == TESTKIT || LAYERS.iter().any(|layer| layer.contains(&name.as_str()));
        assert!(drawn, "{name} is not in the drawing");
    }
    let refused: Vec<String> = dependencies
        .iter()
        .filter_map(|dependency| Some(format!("{dependency:?}: {}", refusal(dependency)?)))
        .collect();
    assert!(refused.is_empty(), "{refused:#?}");
}

#[test]
fn a_dependency_that_is_not_downwards_is_refused() {
    let allowed = |from: &str, to: &str, dev| {
        let (from, to) = (from.to_owned(), to.to_owned());
        refusal(&Dependency { from, to, dev }).is_none()
    };
    for dev in [false, true] {
        assert!(allowed("multi-streams-app", "multi-streams-windows", dev));
        assert!(allowed("multi-streams-app", "multi-streams-engine", dev));
        assert!(allowed(
            "multi-streams-engine",
            "multi-streams-torrent",
            dev
        ));
        assert!(allowed("multi-streams-http", "multi-streams-fsio", dev));
        assert!(allowed("multi-streams-ftp", "multi-streams-transfer", dev));
        assert!(allowed("multi-streams-transfer", "multi-streams-net", dev));
        assert!(allowed("multi-streams-http", "multi-streams-types", dev));
        assert!(allowed("multi-streams-windows", "multi-streams-types", dev));

        // Upwards, for its tests as well.
        assert!(!allowed("multi-streams-store", "multi-streams-http", dev));
        assert!(!allowed("multi-streams-types", "multi-streams-net", dev));
        assert!(!allowed(
            "multi-streams-transfer",
            "multi-streams-http",
            dev
        ));
        // Beside it.
        assert!(!allowed("multi-streams-ftp", "multi-streams-http", dev));
        assert!(!allowed("multi-streams-torrent", "multi-streams-http", dev));
        assert!(!allowed("multi-streams-types", "multi-streams-types", dev));
        // Neither knows the other.
        assert!(!allowed(
            "multi-streams-engine",
            "multi-streams-windows",
            dev
        ));
        assert!(!allowed(
            "multi-streams-windows",
            "multi-streams-engine",
            dev
        ));
        assert!(allowed("multi-streams-engine", "multi-streams-bridge", dev));
        assert!(allowed("multi-streams-bridge", "multi-streams-store", dev));
        assert!(!allowed("multi-streams-bridge", "multi-streams-net", dev));
        assert!(!allowed(
            "multi-streams-bridge",
            "multi-streams-engine",
            dev
        ));
        // Not in the drawing.
        assert!(!allowed("multi-streams-http", "multi-streams-new", dev));
        assert!(!allowed("multi-streams-new", "multi-streams-types", dev));
        assert!(!allowed(TESTKIT, "multi-streams-types", dev));
    }
    assert!(allowed("multi-streams-types", TESTKIT, true));
    assert!(!allowed("multi-streams-types", TESTKIT, false));
}
