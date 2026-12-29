//! The program itself, its extension in a real Chrome and a server of files, all on this PC. What
//! drives Chrome is in Python: extension/tests/app.py, which can be run by itself too.

use std::path::Path;
use std::process::{Command, ExitCode, Stdio};

use multi_streams_testkit::folder::TestFolder;

const NAME: &str = "a_click_in_chrome_ends_in_exactly_one_place";
/// What the script ends with when it can't run here.
const SKIPPED: i32 = 77;

fn main() -> ExitCode {
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    if !wanted.is_empty() && !wanted.iter().any(|word| NAME.contains(word.as_str())) {
        return ExitCode::SUCCESS;
    }
    let is_new_enough = "import sys; sys.exit(sys.version_info < (3, 12))";
    let python = Command::new("python")
        .args(["-c", is_new_enough])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !python.is_ok_and(|status| status.success()) {
        println!("test {NAME} ... skipped: it needs Python 3.12");
        return ExitCode::SUCCESS;
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extension/tests/app.py");
    let work = TestFolder::new();
    // Another copy can be named, to check the very file that is handed out.
    let copy = std::env::var_os("MULTI_STREAMS_TEST_PROGRAM");
    let program = copy.unwrap_or(env!("CARGO_BIN_EXE_multi-streams").into());
    let status = Command::new("python")
        .arg(script)
        .arg("--program")
        .arg(program)
        .arg("--work")
        .arg(work.path())
        .status();
    match status.map(|status| status.code()) {
        Ok(Some(0)) => println!("test {NAME} ... ok"),
        Ok(Some(SKIPPED)) => println!("test {NAME} ... skipped"),
        ended => {
            println!("test {NAME} ... FAILED ({ended:?})");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
