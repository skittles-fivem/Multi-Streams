//! Downloads that the browser hands over, to the program itself in the tray.

use std::time::Duration;

use multi_streams_testkit::folder::TestFolder;

use super::*;
use crate::support::browser::Browser;
use crate::support::win::shows_a_window;

const PORT: &str = "MULTI_STREAMS_BROWSER_PORT";

/// Has the program in this folder save to `out`, which is not the user's own folder.
fn save_here(folder: &TestFolder, change: impl FnOnce(&mut SettingsPatch)) {
    let run = Run::over(folder.path());
    let mut patch = SettingsPatch {
        welcome_done: Some(true),
        default_destination_dir: Some(Some(run.out.clone())),
        ..SettingsPatch::default()
    };
    change(&mut patch);
    run.set(patch);
    run.quit();
}

/// The program, once the browser can reach it.
fn in_the_tray(folder: &TestFolder, browser: Browser) -> Running {
    let mut program = program(folder.path());
    program.arg(format!("--browser-port={}", browser.port));
    let mut running = Running(program.spawn().unwrap());
    let began = Instant::now();
    while !browser.finds_the_app() {
        assert_eq!(running.0.try_wait().unwrap(), None, "it ended");
        assert!(began.elapsed() < PATIENCE, "the browser never finds it");
        thread::sleep(Duration::from_millis(20));
    }
    running
}

fn until_there(file: &Path) {
    let began = Instant::now();
    while !file.exists() {
        assert!(began.elapsed() < PATIENCE, "no {}", file.display());
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn twenty_from_the_browser_arrive_by_themselves_and_no_window_comes() {
    let _alone = alone();
    let size = 3 * MIB + 7;
    let server = Server::start(0, size).unwrap();
    let folder = TestFolder::new();
    save_here(&folder, |_| {});
    let browser = Browser::at_a_free_port();
    let mut running = in_the_tray(&folder, browser);
    let clicks: Vec<_> = (0..20)
        .map(|n| {
            let url = server.url(n, &format!("file-{n}.bin"));
            thread::spawn(move || browser.confirm(&browser.add(&url).unwrap()))
        })
        .collect();
    for click in clicks {
        assert!(click.join().unwrap(), "the browser had to keep one");
    }
    for n in 0..20 {
        let file = folder.join("out").join(format!("file-{n}.bin"));
        until_there(&file);
        assert_whole(&file, n, size);
        assert!(!shows_a_window(running.0.id()), "a window came");
    }
    assert!(
        running.end().is_some_and(|code| code == 0),
        "it didn't quit"
    );
    let run = Run::over(folder.path());
    assert!(run.state().settings.settings.browser_extension_used);
    assert!(run.state().downloads.is_empty() && run.state().links.is_empty());
    assert_eq!(run.state().history.len(), 20);
    run.quit();
    assert_eq!(names_in(&folder.join("out")).len(), 20);
}

/// The browser has cancelled its copy by the time it confirms. So once it hears yes, the app must
/// have the download, whatever happens to it from then on.
#[test]
fn killed_while_the_browser_confirms_one_of_them_still_has_it() {
    let _alone = alone();
    let server = Server::start(0, 64 * MIB).unwrap();
    server.set_rate(1 << 10);
    let folder = TestFolder::new();
    save_here(&folder, |_| {});
    let mut handed_over = Vec::new();
    for n in 0..12 {
        let browser = Browser::at_a_free_port();
        let mut running = in_the_tray(&folder, browser);
        let name = format!("file-{n}.bin");
        let token = browser.add(&server.url(n, &name)).unwrap();
        let answer = thread::spawn(move || browser.confirm(&token));
        thread::sleep(Duration::from_millis(n * 4));
        running.0.kill().unwrap();
        running.0.wait().unwrap();
        if answer.join().unwrap() {
            handed_over.push(name);
        }
    }
    println!("{} of 12 were handed over", handed_over.len());
    let run = Run::over(folder.path());
    let mut held = run.told_names();
    // Those that weren't downloads yet wait for the user.
    let links = run.state().links.iter();
    held.extend(links.map(|link| link.probe.as_ref().unwrap().suggested_file_name.clone()));
    for name in handed_over {
        assert!(held.contains(&name), "nobody has {name}: {held:?}");
    }
    run.quit();
}

#[test]
#[ignore = "it is started by another test, to be killed"]
fn the_one_that_the_browser_reaches() {
    let (Some(folder), Ok(port)) = (env::var_os(FOLDER), env::var(PORT)) else {
        return;
    };
    let _run = Run::reached(Path::new(&folder), vec![port.parse().unwrap()], |_| {});
    // Should nobody kill it.
    thread::sleep(2 * PATIENCE);
}

/// With starting right away switched off it is the user who starts it, and until then nobody else has
/// it. The engine without its window, as the window would come up.
#[test]
fn a_link_that_waits_for_the_user_outlives_a_kill() {
    let _others = among_others();
    let size = MIB;
    let server = Server::start(0, size).unwrap();
    let folder = TestFolder::new();
    save_here(&folder, |patch| patch.start_from_browser = Some(false));
    let browser = Browser::at_a_free_port();
    let mut child = Running(
        Program::new(env::current_exe().unwrap())
            .args(["--exact", "browser::the_one_that_the_browser_reaches"])
            .arg("--ignored")
            .env(FOLDER, folder.path())
            .env(PORT, browser.port.to_string())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let began = Instant::now();
    while !browser.finds_the_app() {
        assert!(began.elapsed() < PATIENCE, "the browser never finds it");
        thread::sleep(Duration::from_millis(20));
    }
    let token = browser.add(&server.url(9, "nine.bin")).unwrap();
    assert!(browser.confirm(&token));
    child.0.kill().unwrap();
    child.0.wait().unwrap();

    let mut run = Run::over(folder.path());
    let link = run.state().links[0].clone();
    let probe = link.probe.unwrap();
    assert_eq!(probe.suggested_file_name, "nine.bin");
    let id = run.start_found(probe, Streams::Auto, Some(link.id));
    assert_whole(&run.until_finished(id), 9, size);
    assert!(run.state().links.is_empty());
    run.quit();
}
