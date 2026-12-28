//! One file, from its start to its name, with everything as it should be or nearly.

use super::*;

#[test]
fn a_file_goes_over_whole_and_gets_its_name() {
    for size in [0, 1, 5_000, 64 * KIB, 300_001] {
        let mut rig = Rig::single(random(size, 1));
        assert_eq!(rig.go(), End::AllEnded, "{size}");
        rig.check_whole("/data/a.pkg");
        assert_eq!(rig.server.files(), ["/data/a.pkg", "/data/other.txt"]);
        let result = rig.result();
        assert_eq!(result.text("PS5"), "Uploaded. Size and last part checked.");
        assert!(result.is_settled());
        let info = &rig.download.info;
        assert_eq!((info.bytes_downloaded, info.bytes_sent), (size, 0));
        assert_eq!(info.networks[0].bytes_downloaded, size);
        // What was sent and what was read back.
        let tail = size.min(4 * KIB);
        assert_eq!(rig.limits.taken(&"Wi-Fi".into()), size + tail);
        assert_eq!(rig.arrived, size);
        let calls = rig.server.take_calls();
        assert!(calls[0].starts_with("create /data/.a.pkg."), "{calls:?}");
        assert!(calls[1].ends_with(" to /data/a.pkg"), "{calls:?}");
        assert_eq!(calls.len(), 2);
    }
}

#[test]
fn what_the_server_has_shows_before_the_end() {
    let mut rig = Rig::single(random(400_000, 2));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    assert_eq!(rig.go(), End::AllEnded);
    assert!(rig.seen_confirmed.len() > 4, "{:?}", rig.seen_confirmed);
    assert!(rig.seen_confirmed.is_sorted());
}

#[test]
fn a_paused_upload_goes_on_where_it_was_and_knows_no_old_connection() {
    let mut rig = Rig::single(random(400_000, 3));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    for step in 1..4 {
        rig.watch = Box::new(move |download| {
            download.info.bytes_downloaded + download.info.bytes_sent > step * 90_000
        });
        assert_eq!(rig.go(), End::Paused);
        let file = rig.file();
        assert!(file.confirmed > 0);
        assert_eq!(file.confirmed, file.sent_mark, "it ended well");
        assert_eq!(file.old_writer, None);
        assert_eq!(rig.download.info.bytes_sent, 0);
        // Once in the same process, once in another.
        if step == 2 {
            rig.restart();
        }
    }
    rig.watch = Box::new(|_| false);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), 400_000);
    assert!(rig.result().interrupted && !rig.result().old_writer);
}

#[test]
fn a_refused_save_stops_it_before_the_mark() {
    let mut rig = Rig::single(random(400_000, 4));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    rig.watch = Box::new(|now| now.info.bytes_downloaded + now.info.bytes_sent > 10_000);
    assert_eq!(rig.go(), End::Paused);
    let mark = rig.file().sent_mark;
    rig.watch = Box::new(|_| false);
    let full = Error::new(ErrorKind::DiskFull, "x");
    rig.no_saving = Some(full.clone());
    // The rig itself checks that no byte passes the mark that it has saved.
    assert_eq!(rig.go(), End::Failed(full));
    assert_eq!(rig.server.file(&rig.partial()).unwrap().len() as u64, mark);
    rig.no_saving = None;
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");

    // The same for the hashes, which come before each mark but the first: until then nothing was sent
    // that they could vouch for.
    let mut rig = Rig::single(random(100_000, 4));
    let gone = Error::new(ErrorKind::DiskFailure, "x");
    rig.hashes.fail_with(Some(gone.clone()));
    assert_eq!(rig.go(), End::Failed(gone));
    let first = rig.sizes.mark;
    assert!(rig.tricks.handed.load(Ordering::SeqCst) <= first);
    assert_eq!(rig.file().sent_mark, first);
}

/// Many small files wait for the disk more than for anything else.
#[test]
fn a_small_file_is_not_saved_more_often_than_it_needs() {
    let mut rig = Rig::single(random(10_000, 4));
    assert!(rig.sizes.mark > 10_000);
    let before = rig.saves;
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    // Before it is sent, before it gets its name, and once when the upload is over.
    let saves = rig.saves - before;
    assert!(saves <= 3, "{saves} saves");
    assert_eq!(rig.hashes.syncs(), 0);
}

#[test]
fn a_whole_file_check_finds_what_a_tail_would_not() {
    for whole in [false, true] {
        let mut rig = Rig::single(random(400_000, 5));
        rig.details().check_whole = whole;
        // A gap far from the end, made as the last word is said.
        *rig.tricks.cut_after_write.lock().unwrap() = Some(400_000);
        let mut done = false;
        let server = rig.server.clone();
        rig.watch = Box::new(move |download| {
            let state::Transfer::Upload(upload) = &download.transfer else {
                unreachable!()
            };
            let file = &upload.details.files[0];
            if file.step == UploadStep::Checking && !done {
                done = true;
                if let Some(partial) = file.partial_path().filter(|path| server.has(path)) {
                    server.write_at(&partial, 100_000, &[0; 5_000]);
                }
            }
            false
        });
        assert_eq!(rig.go(), End::AllEnded);
        if whole {
            rig.check_whole("/data/a.pkg");
            assert_eq!(rig.result().checked, Checked::WholeFile);
        } else {
            assert_eq!(rig.result().checked, Checked::ResumePoints);
        }
    }
}

#[test]
fn a_server_that_lets_nobody_read_is_believed_for_the_size_only() {
    let mut rig = Rig::single(random(300_000, 6));
    rig.server.fault(Fault::NoReading);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.result().checked, Checked::SizeOnly);

    let mut rig = Rig::single(random(300_000, 6));
    rig.server.fault(Fault::NoReading);
    rig.server.fault(Fault::BreaksAfter {
        bytes: 100_000,
        unnoticed: false,
    });
    assert_eq!(rig.go(), End::Asked(QuestionKind::CannotReadBack));
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.result().checked, Checked::SizeOnly);
    let again = rig.tricks.handed.load(Ordering::SeqCst) - handed;
    assert_eq!(again, 200_000, "from where it was, not from 0");
}

#[test]
fn a_false_word_and_a_lost_one_are_both_seen_through() {
    let mut rig = Rig::single(random(300_000, 7));
    *rig.tricks.cut_after_write.lock().unwrap() = Some(123_456);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");

    let mut rig = Rig::single(random(300_000, 7));
    rig.tricks.lose_last_word.store(true, Ordering::SeqCst);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), 300_000);
}

#[test]
fn a_server_that_is_full_or_refuses_stops_it_and_it_goes_on_later() {
    for kind in [ErrorKind::RemoteFull, ErrorKind::RemoteDenied] {
        let mut rig = Rig::single(random(300_000, 8));
        rig.server.fault(Fault::BreaksAfter {
            bytes: 90_000,
            unnoticed: false,
        });
        let tricks = Arc::downgrade(&rig.tricks);
        *rig.tricks.on_open.lock().unwrap() = Box::new(move |count, _| {
            if count == 1 {
                let tricks = tricks.upgrade().unwrap();
                tricks.write_errors.lock().unwrap().push(refusal(kind));
            }
            None
        });
        let End::Failed(error) = rig.go() else {
            panic!("it went on")
        };
        assert_eq!(error.kind(), kind);
        assert_eq!(rig.file().confirmed, 90_000);
        assert_eq!(rig.go(), End::AllEnded);
        rig.check_whole("/data/a.pkg");
        assert_eq!(
            rig.server
                .take_calls()
                .iter()
                .filter(|c| c.starts_with("create"))
                .count(),
            1
        );
    }
}

#[test]
fn a_server_that_only_adds_to_the_end_is_gone_on_with_there() {
    let mut rig = Rig::single(random(300_000, 9));
    rig.server.fault(Fault::BreaksAfter {
        bytes: 90_000,
        unnoticed: false,
    });
    rig.tricks.only_adds.store(true, Ordering::SeqCst);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn a_server_that_will_not_resume_is_never_sent_the_start_again_by_itself() {
    let mut rig = Rig::single(random(300_000, 9));
    rig.server.fault(Fault::BreaksAfter {
        bytes: 90_000,
        unnoticed: false,
    });
    rig.tricks.no_resume.store(true, Ordering::SeqCst);
    assert_eq!(rig.go(), End::Asked(QuestionKind::CannotResume));
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::Asked(QuestionKind::CannotResume));
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), handed);
    let old = rig.partial();
    rig.answer(Answer::StartAgain);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert!(
        rig.server.has(&old),
        "nothing is deleted that wasn’t asked for"
    );

    // The same from its reply. One can be passing, two are not.
    for refusals in [1, 2] {
        let mut rig = Rig::single(random(300_000, 9));
        rig.server.fault(Fault::BreaksAfter {
            bytes: 90_000,
            unnoticed: false,
        });
        let tricks = Arc::downgrade(&rig.tricks);
        *rig.tricks.on_open.lock().unwrap() = Box::new(move |count, _| {
            if (1..=refusals).contains(&count) {
                let tricks = tricks.upgrade().unwrap();
                let no = refusal(ErrorKind::CannotResume);
                *tricks.write_errors.lock().unwrap() = vec![no];
            }
            None
        });
        let mut quick = rig.timings;
        quick.progress = PAUSE;
        rig.timings = quick;
        rig.restart();
        let expected = match refusals {
            1 => End::AllEnded,
            _ => End::Asked(QuestionKind::CannotResume),
        };
        assert_eq!(rig.go(), expected);
    }
}

/// Longer than any test: no second session is opened then.
const PAUSE: Duration = Duration::from_secs(600);

#[test]
fn a_login_that_is_refused_is_tried_once_and_asked_for() {
    let files: Vec<_> = ["a", "b", "c", "d"].map(|n| (n, random(50_000, 10))).into();
    let mut rig = Rig::folder(files);
    let mut login = ServerLogin {
        address: ServerAddress::ftp("127.0.0.1", 2121),
        password: Some(multi_streams_types::state::Secret::new("right")),
    };
    rig.server.wants(login.clone());
    let asked = End::Asked(QuestionKind::LogIn { refused: true });
    assert_eq!(rig.go(), asked);
    assert_eq!(rig.tricks.refused.load(Ordering::SeqCst), 1);
    rig.uploader.use_login(login.clone());
    rig.answer(Answer::LogIn {
        user: String::new(),
        password: multi_streams_types::state::Secret::new("right"),
        remember: false,
    });
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(2);
    // It changes in the middle, with several files under way and all their lines cut.
    let server = rig.server.clone();
    login.password = Some(multi_streams_types::state::Secret::new("new"));
    let new = login.clone();
    let mut is_changed = false;
    rig.watch = Box::new(move |download| {
        if !is_changed && download.info.bytes_sent > 20_000 {
            is_changed = true;
            server.wants(new.clone());
            for _ in 0..3 {
                server.fault(Fault::BreaksAfter {
                    bytes: 1,
                    unnoticed: false,
                });
            }
        }
        false
    });
    let before = rig.tricks.refused.load(Ordering::SeqCst);
    let end = rig.go();
    // Files can have been over before the change.
    if end == asked {
        let refused = rig.tricks.refused.load(Ordering::SeqCst) - before;
        assert!(refused <= 3, "{refused}");
        rig.uploader.use_login(login);
        assert_eq!(rig.go(), End::AllEnded);
    }
    assert_eq!(rig.ended.len(), 4);
}

#[test]
fn one_that_waits_gives_its_place_back_and_says_what_for() {
    let mut rig = Rig::single(random(100_000, 11));
    rig.timings.give_back = Duration::from_millis(60);
    rig.server.fault(Fault::Closed(broken()));
    rig.restart();
    let end = rig.go();
    assert!(
        matches!(end, End::GaveBack(WaitReason::Server(_))),
        "{end:?}"
    );
    assert_eq!(
        rig.download.info.networks[0].status,
        NetworkStatus::Unreachable
    );
    assert!(rig.download.info.networks[0].retries > 0);
    rig.server.heal();
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.download.info.networks[0].status, NetworkStatus::On);

    let mut rig = Rig::single(random(100_000, 11));
    rig.timings.give_back = Duration::from_millis(60);
    rig.restart();
    let source = rig.source();
    let writer = std::fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap();
    assert_eq!(
        rig.go(),
        End::GaveBack(WaitReason::SourceInUse(source.clone()))
    );
    drop(writer);
    let away = rig.folder.join("away");
    std::fs::rename(&source, &away).unwrap();
    assert_eq!(
        rig.go(),
        End::GaveBack(WaitReason::SourceMissing(source.clone()))
    );
    std::fs::rename(&away, &source).unwrap();
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn a_network_that_does_not_get_there_gets_nothing_and_one_switched_off_is_left() {
    let mut rig = Rig::single(random(400_000, 12));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    let phone = DownloadNetwork::new(&network("Phone", 2), true);
    rig.download.info.networks.insert(0, phone);
    let is_first = AtomicBool::new(true);
    *rig.tricks.on_open.lock().unwrap() =
        Box::new(move |_, _| is_first.swap(false, Ordering::SeqCst).then(broken));
    let networks = |rig: &Rig| -> Vec<u64> {
        let networks = rig.download.info.networks.iter();
        networks.map(|network| network.bytes_downloaded).collect()
    };
    rig.watch = Box::new(|download| download.info.bytes_downloaded > 100_000);
    assert_eq!(rig.go(), End::Paused);
    assert_eq!(networks(&rig)[0], 0);
    let first = networks(&rig)[1];
    assert!(first > 100_000);

    // The Wi-Fi is switched off in the middle.
    let mut is_off = false;
    let mut rig = rig;
    rig.download.info.networks[0].status = NetworkStatus::Off;
    rig.watch = Box::new(|download| download.info.bytes_downloaded > 200_000);
    assert_eq!(rig.go(), End::Paused);
    rig.download.info.networks[0].status = NetworkStatus::On;
    rig.download.info.networks[1].status = NetworkStatus::Off;
    rig.watch = Box::new(move |_| std::mem::take(&mut is_off));
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(networks(&rig).iter().sum::<u64>(), 400_000);
    assert!(networks(&rig)[0] > 0);
}

#[test]
fn a_network_switched_off_under_way_hands_the_file_to_another() {
    let mut rig = Rig::single(random(600_000, 13));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    let phone = DownloadNetwork::new(&network("Phone", 2), true);
    rig.download.info.networks.push(phone);
    rig.watch = Box::new(|download| download.info.bytes_downloaded > 100_000);
    // Not by a pause: the rig only stops to change the list, and the run goes on.
    let end = rig.go_and(|rig| {
        rig.download.info.networks[0].status = NetworkStatus::Off;
        rig.call(|uploader, cx| uploader.reconcile(cx));
    });
    assert_eq!(end, End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let shares: Vec<_> = rig
        .download
        .info
        .networks
        .iter()
        .map(|n| n.bytes_downloaded)
        .collect();
    assert!(shares[0] > 100_000 && shares[1] > 100_000, "{shares:?}");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), 600_000);
    assert_eq!(rig.file().old_writer, None);
}

#[test]
fn a_wake_with_reconnect_drops_the_line_and_goes_on() {
    let mut rig = Rig::single(random(600_000, 14));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    rig.watch = Box::new(|download| download.info.bytes_downloaded > 100_000);
    let end = rig.go_and(|rig| {
        rig.call(|uploader, cx| {
            uploader.system_resumed(cx);
            uploader.wake(&NetworkFilter::All, true, cx);
        });
    });
    assert_eq!(end, End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert!(rig.result().interrupted);
}

#[test]
fn it_works_at_its_real_sizes() {
    // More than one mark, one block and one last part.
    let size = (64 << 20) + 5_000;
    let mut rig = Rig::at_real_size(size);
    rig.watch = Box::new(|now| now.info.bytes_downloaded > 20 << 20);
    assert_eq!(rig.go(), End::Paused);
    rig.watch = Box::new(|_| false);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), size);
    assert!(rig.hashes.syncs() >= 1);
}

/// Broken off at 200000, and with this done to the server before it is reached again.
fn broken_off(change: impl Fn(&FakeServer) + Send + 'static, unnoticed: bool) -> Rig {
    let mut rig = Rig::single(random(400_000, 15));
    // No second look, so that the second session is the one that goes on.
    rig.timings.progress = PAUSE;
    rig.restart();
    rig.server.fault(Fault::BreaksAfter {
        bytes: 200_000,
        unnoticed,
    });
    let starts = rig.tricks.starts.clone();
    *rig.tricks.on_open.lock().unwrap() = Box::new(move |count, server| {
        if count == 1 {
            change(server);
            starts.fetch_add(1, Ordering::SeqCst);
            let partial = server.files().into_iter().next().unwrap();
            // Further from its end than is looked at after a mere break.
            server.write_at(&path(&partial), 150_000, &[0; 100]);
        }
        None
    });
    rig
}

#[test]
fn a_hole_from_a_crash_of_the_server_is_found_and_filled() {
    let mut rig = broken_off(FakeServer::restart, true);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let calls = rig.server.take_calls();
    assert!(calls[1].ends_with(" at 150000"), "{calls:?}");
    let result = rig.result();
    assert!(result.restart_seen && !result.old_writer, "{result:?}");
    assert!(!result.is_settled());

    // The same without a sign that it was started again: it is taken as possible.
    let mut rig = broken_off(|_| (), true);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let result = rig.result();
    assert!(!result.restart_seen && result.suspect && result.old_writer);
}

#[test]
fn a_cut_that_hides_in_zeros_of_the_file_is_found_behind_them() {
    let mut data = random(400_000, 16);
    data[100_000..150_000].fill(0);
    let mut rig = Rig::single(data);
    rig.server.fault(Fault::BreaksAfter {
        bytes: 100_500,
        unnoticed: true,
    });
    *rig.tricks.cut_at.lock().unwrap() = Some((250_000, 100_500));
    *rig.tricks.pace.lock().unwrap() = Duration::from_micros(200);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    assert!(handed > 600_000, "it was repaired: {handed}");
}

#[test]
fn a_false_word_is_not_believed_where_nobody_may_read() {
    let mut rig = Rig::single(random(300_000, 17));
    rig.server.fault(Fault::NoReading);
    *rig.tricks.cut_after_write.lock().unwrap() = Some(123_456);
    assert_eq!(rig.go(), End::Asked(QuestionKind::CannotReadBack));
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn a_login_alone_is_no_progress() {
    // Everyone gets in, and nothing is taken.
    let mut rig = Rig::single(random(100_000, 11));
    rig.timings.give_back = Duration::from_millis(60);
    rig.restart();
    let busy = SessionError::Busy {
        error: Error::other("450 Not now"),
        retry_after: None,
    };
    *rig.tricks.never_writes.lock().unwrap() = Some(busy);
    let end = rig.go();
    assert!(
        matches!(end, End::GaveBack(WaitReason::Server(_))),
        "{end:?}"
    );
    assert!(rig.tricks.opens.load(Ordering::SeqCst) > 2);
    *rig.tricks.never_writes.lock().unwrap() = None;
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn a_line_that_breaks_now_and_then_keeps_its_place_as_long_as_it_gets_on() {
    let mut rig = Rig::single(random(600_000, 12));
    rig.timings.give_back = Duration::from_millis(400);
    rig.timings.retry = [Duration::from_millis(30); 5];
    rig.restart();
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(10);
    for _ in 0..25 {
        rig.server.fault(Fault::BreaksAfter {
            bytes: 20_000,
            unnoticed: false,
        });
    }
    let began = Instant::now();
    assert_eq!(rig.go(), End::AllEnded);
    assert!(began.elapsed() > 2 * rig.timings.give_back);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn what_went_well_for_long_is_not_given_up_at_its_first_break() {
    let now = Instant::now();
    let after = |seconds| now + Duration::from_secs(seconds);
    let patience = Duration::from_secs(120);
    let mut stuck = Stuck::default();
    stuck.waits(now, patience);
    stuck.trying = Some(after(5));
    stuck.waits(after(100), patience);
    assert_eq!(stuck.since, Some(now));
    // Nobody may have seen how far it had come.
    stuck.trying = Some(after(130));
    stuck.waits(after(900), patience);
    assert_eq!(stuck.since, Some(after(900)));
}

#[test]
fn a_name_that_is_always_called_taken_is_not_tried_without_end() {
    let mut rig = Rig::single(random(100_000, 11));
    *rig.tricks.never_writes.lock().unwrap() = Some(refusal(ErrorKind::RemoteExists));
    let End::Failed(error) = rig.go() else {
        panic!("it went on");
    };
    assert_eq!(error.kind(), ErrorKind::RemoteExists);
    // Once or twice can be chance.
    *rig.tricks.never_writes.lock().unwrap() = None;
    let taken = [(); 2].map(|()| refusal(ErrorKind::RemoteExists));
    rig.tricks.write_errors.lock().unwrap().extend(taken);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn a_login_refused_to_the_second_session_is_not_tried_again_by_the_first() {
    let mut rig = Rig::single(random(600_000, 13));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(10);
    // The password was changed after the first login. Only who looks how far it is notices, until the
    // line breaks.
    *rig.tricks.on_open.lock().unwrap() = Box::new(|count, server| {
        if count == 0 {
            return None;
        }
        server.fault(Fault::BreaksAfter {
            bytes: 10_000,
            unnoticed: false,
        });
        Some(SessionError::Login(Error::login_refused("127.0.0.1")))
    });
    // A write asks for its faults as it begins, so there is one from the start.
    rig.server.fault(Fault::BreaksAfter {
        bytes: 100_000,
        unnoticed: false,
    });
    let refused = true;
    assert_eq!(rig.go(), End::Asked(QuestionKind::LogIn { refused }));
    assert_eq!(rig.tricks.refused.load(Ordering::SeqCst), 1);
}

#[test]
fn a_file_that_waits_for_its_next_mark_is_not_saved_as_if_it_had_ended_well() {
    let mut rig = Rig::single(random(400_000, 14));
    // The next mark takes long, so all that may be sent is there before it is saved. What it allows
    // takes a while too, or hardly anybody would see it under way.
    rig.hashes.sync_takes(Duration::from_millis(400));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let own = seen.clone();
    rig.watch = Box::new(move |download| {
        if let state::Transfer::Upload(upload) = &download.transfer {
            let file = &upload.details.files[0];
            if file.step == UploadStep::Sending {
                own.lock().unwrap().push((file.confirmed, file.sent_mark));
            }
        }
        false
    });
    assert_eq!(rig.go(), End::AllEnded);
    let seen = seen.lock().unwrap();
    let is_under_way = |(confirmed, mark): &(u64, u64)| *confirmed > 0 && confirmed < mark;
    assert!(seen.iter().any(is_under_way), "{seen:?}");
    // To a later start this would say that the connection had ended well.
    let as_if_ended =
        |(confirmed, mark): &(u64, u64)| *confirmed > 0 && confirmed == mark && *mark < 400_000;
    assert!(!seen.iter().any(as_if_ended), "{seen:?}");
}
