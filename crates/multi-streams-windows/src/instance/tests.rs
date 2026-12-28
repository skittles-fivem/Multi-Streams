use std::process;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};

use multi_streams_testkit::folder::{TestFolder, junction};

use super::*;
use crate::tests::identity;

const LONG: Duration = Duration::from_secs(20);

fn listener() -> (OnShellEvent, Receiver<Vec<String>>) {
    let (sender, launches) = mpsc::channel();
    let sender = Mutex::new(sender);
    let on_event = Arc::new(move |event| {
        let ShellEvent::SecondLaunch(arguments) = event else {
            panic!("{event:?}");
        };
        let _ = sender.lock().unwrap().send(arguments);
    });
    (on_event, launches)
}

fn unheard() -> OnShellEvent {
    Arc::new(|event| panic!("{event:?}"))
}

fn first(launch: Result<Launch, Error>) -> Instance {
    match launch.unwrap() {
        Launch::First(instance) => instance,
        Launch::Second => panic!("not the first"),
    }
}

fn is_second(launch: Result<Launch, Error>) -> bool {
    matches!(launch.unwrap(), Launch::Second)
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|&word| word.to_owned()).collect()
}

#[test]
fn a_second_start_hands_over_its_arguments_and_a_later_one_takes_over() {
    let folder = TestFolder::new();
    let identity = identity();
    let (on_event, launches) = listener();
    let running = first(Instance::claim(&identity, folder.path(), &[], on_event));
    let long = "x".repeat(32_000);
    for arguments in [
        words(&[]),
        words(&["https://example.com/a b?ü=漢", "", "--x"]),
        words(&[&long]),
    ] {
        let launch = Instance::claim(&identity, folder.path(), &arguments, unheard());
        assert!(is_second(launch));
        // It has arrived by the time the second start may end.
        assert_eq!(launches.try_recv().unwrap(), arguments);
    }
    drop(running);
    drop(first(Instance::claim(
        &identity,
        folder.path(),
        &[],
        unheard(),
    )));
}

#[test]
fn a_start_while_the_first_copy_quits_waits_and_takes_over() {
    let folder = TestFolder::new();
    let identity = identity();
    // It must hear of nothing: it couldn't act on it any more.
    let running = first(Instance::claim(&identity, folder.path(), &[], unheard()));
    running.stop_answering()();
    let quits = thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        drop(running);
    });
    let began = Instant::now();
    let link = words(&["multistreams://download?url=x"]);
    let next = Instance::claim(&identity, folder.path(), &link, unheard());
    drop(first(next));
    assert!(began.elapsed() >= Duration::from_millis(300));
    quits.join().unwrap();
}

#[test]
fn every_spelling_of_the_folder_is_the_same_copy_and_other_folders_are_not() {
    let folder = TestFolder::new();
    let identity = identity();
    // Not there yet at the first start, and there at the second.
    let data = folder.join("Data");
    let (on_event, launches) = listener();
    let _running = first(Instance::claim(&identity, &data, &[], on_event));
    let launch = Instance::claim(&identity, &folder.join("DATA"), &[], unheard());
    assert!(is_second(launch));
    assert!(launches.try_recv().is_ok());
    fs::create_dir(&data).unwrap();
    let link = folder.join("link");
    junction(&link, &data);
    let spellings = [
        data.clone(),
        fs::canonicalize(&data).unwrap(),
        PathBuf::from(data.to_str().unwrap().to_uppercase()),
        PathBuf::from(data.to_str().unwrap().replace('\\', "/") + "/"),
        folder.join("x").join("..").join("Data"),
        link,
    ];
    for spelling in spellings {
        let launch = Instance::claim(&identity, &spelling, &[], unheard());
        assert!(is_second(launch), "{spelling:?}");
        assert!(launches.try_recv().is_ok());
    }
    let other = Instance::claim(&identity, &folder.join("Data2"), &[], unheard());
    drop(first(other));
    let app = Instance::claim(&crate::tests::identity(), &data, &[], unheard());
    drop(first(app));
}

#[test]
fn of_many_starts_at_once_one_is_first_and_hears_of_all_others() {
    const STARTS: usize = 16;
    let folder = TestFolder::new();
    let identity = identity();
    let (on_event, launches) = listener();
    let together = std::sync::Barrier::new(STARTS);
    let running: Vec<Instance> = thread::scope(|scope| {
        let starts: Vec<_> = (0..STARTS)
            .map(|number| {
                let (identity, folder, on_event) = (&identity, folder.path(), on_event.clone());
                let together = &together;
                scope.spawn(move || {
                    let arguments = [number.to_string()];
                    together.wait();
                    match Instance::claim(identity, folder, &arguments, on_event).unwrap() {
                        Launch::First(instance) => Some(instance),
                        Launch::Second => None,
                    }
                })
            })
            .collect();
        let ended = starts.into_iter().map(|start| start.join().unwrap());
        ended.flatten().collect()
    });
    assert_eq!(running.len(), 1);
    let mut heard: Vec<_> = launches.try_iter().collect();
    heard.sort();
    heard.dedup();
    assert_eq!(heard.len(), STARTS - 1, "{heard:?}");
}

#[test]
fn nonsense_and_silence_do_not_keep_others_out() {
    let folder = TestFolder::new();
    let identity = identity();
    let (on_event, launches) = listener();
    let _running = first(Instance::claim(&identity, folder.path(), &[], on_event));
    let user = pipe::user().unwrap();
    let name = pipe_name(&identity, &user, folder.path()).unwrap();
    let until = Instant::now() + LONG;
    let visit = || loop {
        match pipe::open(&name) {
            Ok(pipe) => return pipe,
            Err(error) => assert!(Instant::now() < until, "{error}"),
        }
        thread::sleep(Duration::from_millis(5));
    };
    let huge = [MAGIC, u32::MAX.to_le_bytes()].concat();
    let cut = [MAGIC, 8_u32.to_le_bytes(), 9_u32.to_le_bytes(), *b"abcd"].concat();
    for nonsense in [b"GET / HTTP/1.1\r\n\r\n".as_slice(), &huge, &cut] {
        let pipe = visit();
        pipe.write_all(nonsense, until, None).unwrap();
        // Sent away without an answer.
        assert_eq!(pipe.read(&mut [0], until, None).unwrap_or(0), 0);
    }
    // One who says nothing, and stays.
    let silent = visit();
    let began = Instant::now();
    let arguments = words(&["after"]);
    let launch = Instance::claim(&identity, folder.path(), &arguments, unheard());
    assert!(is_second(launch));
    assert!(began.elapsed() >= VISIT / 2, "{:?}", began.elapsed());
    drop(silent);
    assert_eq!(launches.try_iter().collect::<Vec<_>>(), [arguments]);
}

#[test]
fn a_copy_that_does_not_answer_is_an_error_and_not_a_success() {
    let folder = TestFolder::new();
    let identity = identity();
    let user = pipe::user().unwrap();
    let name = pipe_name(&identity, &user, folder.path()).unwrap();
    let _stuck = pipe::create(&name, &user).unwrap();
    let some = Duration::from_millis(300);
    let launch = Instance::claim_within(some, &identity, folder.path(), &[], unheard());
    let error = launch.err().expect("nobody answered");
    assert!(error.user_text().contains(&identity.name), "{error}");
}

#[test]
fn a_pipe_of_another_user_is_told_nothing() {
    let name = format!(r"\\.\pipe\{}", identity().id);
    let user = pipe::user().unwrap();
    let pipe = pipe::create(&name, &user).unwrap();
    // It is this user's, and nobody else's.
    assert!(user.starts_with("S-1-5-"), "{user}");
    assert_eq!(pipe.owner().unwrap(), user);
    let until = Instant::now() + LONG;
    let error = hand_over(&name, "S-1-5-18", &words(&["secret"]), until).unwrap_err();
    assert!(error.to_string().contains("another user"), "{error}");
    pipe.accept(&Signal::lasting().unwrap()).unwrap_or(());
    // They left without a word.
    assert_eq!(pipe.read(&mut [0; 64], until, None).unwrap_or(0), 0);
    // And there can't be two of one name.
    assert!(pipe::create(&name, &user).is_err());
}

#[test]
fn the_name_stays_the_same_in_every_version() {
    // The published values.
    assert_eq!(fnv(b""), 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d);
    assert_eq!(fnv(b"a"), 0xd228_cb69_6f1a_8caf_7891_2b70_4e4a_8964);
}

#[test]
fn a_message_reads_back_only_whole() {
    let arguments = words(&["a", "", "ü"]);
    let message = pack(&arguments).unwrap();
    assert_eq!(unpack(&message[8..]).unwrap(), arguments);
    assert_eq!(unpack(&[]).unwrap(), words(&[]));
    for end in 9..message.len() {
        // Cut between two arguments it is only shorter; the length before it catches that.
        let cut = unpack(&message[8..end]);
        assert!(cut.is_none_or(|cut| cut.len() < 3), "{end}");
    }
    assert!(unpack(&[1, 0, 0, 0, 0xff]).is_none(), "not UTF-8");
    assert!(pack(&["x".repeat(LARGEST)]).is_none());
}

/// How the test below tells its other processes which instance to claim.
const HELPER: &str = "MULTI_STREAMS_TEST_INSTANCE";

/// Another copy of the app, as a process of its own. It says what it is, and stays if it is first.
#[test]
#[ignore = "another test starts it"]
fn helper_process() {
    let Ok(given) = std::env::var(HELPER) else {
        return;
    };
    let (id, folder) = given.split_once('|').unwrap();
    let identity = AppIdentity {
        id: id.to_owned(),
        ..identity()
    };
    let arguments = [process::id().to_string()];
    let launch = Instance::claim(&identity, Path::new(folder), &arguments, unheard()).unwrap();
    match launch {
        Launch::First(_instance) => {
            println!("[first]");
            // Until it is killed, or the test is gone.
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        Launch::Second => println!("[second]"),
    }
}

#[test]
fn it_works_between_processes_and_a_crash_leaves_the_place_free() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    let folder = TestFolder::new();
    let identity = identity();
    let start = || {
        let mut helper = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("instance::tests::helper_process")
            .env(
                HELPER,
                format!("{}|{}", identity.id, folder.path().display()),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(helper.stdout.take().unwrap()).lines();
        let said = lines.find_map(|line| {
            let line = line.unwrap();
            ["[first]", "[second]"]
                .into_iter()
                .find(|said| line.contains(said))
        });
        (helper, said.expect("an answer"))
    };
    let kill = |mut helper: Child| {
        let _ = helper.kill();
        helper.wait().unwrap();
    };

    let (on_event, launches) = listener();
    let running = first(Instance::claim(&identity, folder.path(), &[], on_event));
    let (helper, said) = start();
    assert_eq!(said, "[second]");
    assert_eq!(launches.try_recv().unwrap(), [helper.id().to_string()]);
    kill(helper);
    drop(running);

    let (helper, said) = start();
    assert_eq!(said, "[first]");
    kill(helper);
    drop(first(Instance::claim(
        &identity,
        folder.path(),
        &[],
        unheard(),
    )));
}
