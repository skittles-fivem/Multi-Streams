//! Drives the real window in this process: accessibility, clicks, keys and pixels.
//!
//! GPUI's own test tools need its `test-support` feature, whose crates are not in the lock file. So
//! this uses public GPUI calls only: `dispatch_event`, which finds what is under the pointer as for
//! a real mouse, and the accessibility tree that GPUI hands to Windows. The window is never on the
//! desktop: first hidden, then beyond its edge.
//!
//! `cargo test --test window -- list` runs only the parts with "list" in their name. With
//! `MULTI_STREAMS_PICTURES` set to a folder, pictures of the window are left there.

mod checks;
mod support;

use std::process::ExitCode;

use gpui_kit::QuitMode;

fn main() -> ExitCode {
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with('-'))
        .collect();
    let failed = std::rc::Rc::new(std::cell::Cell::new(true));
    let result = failed.clone();
    gpui_kit::application()
        .with_assets(multi_streams_app::ui::Icons)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            cx.spawn(async move |cx| {
                let (passed, lost) = checks::all(&wanted, cx).await;
                println!("test result: {passed} passed; {} failed", lost.len());
                for name in &lost {
                    println!("  FAILED {name}");
                }
                result.set(!lost.is_empty());
                // GPUI may end the process itself after quitting, so a failure is told by then.
                if !lost.is_empty() {
                    std::process::exit(1);
                }
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
    if failed.get() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
