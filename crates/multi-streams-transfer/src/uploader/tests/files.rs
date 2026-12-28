//! Names that are taken, sources that change, partials that others touched, and folders.

use super::*;

/// A rig whose upload was paused with this much there.
fn paused(at: u64) -> Rig {
    let mut rig = Rig::single(random(400_000, 30));
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(1);
    rig.watch = Box::new(move |now| now.info.bytes_downloaded + now.info.bytes_sent > at);
    assert_eq!(rig.go(), End::Paused);
    rig.watch = Box::new(|_| false);
    *rig.tricks.pace.lock().unwrap() = Duration::ZERO;
    assert!(rig.file().confirmed > 0);
    rig
}

fn taken(size: u64) -> End {
    End::Asked(QuestionKind::NameTaken {
        name: name("a.pkg"),
        is_folder: false,
        size: Some(size),
        modified: None,
    })
}

/// The question without its time, which the pretend server makes up.
fn plainly(end: End) -> End {
    match end {
        End::Asked(QuestionKind::NameTaken {
            name,
            is_folder,
            size,
            ..
        }) => End::Asked(QuestionKind::NameTaken {
            name,
            is_folder,
            size,
            modified: None,
        }),
        end => end,
    }
}

#[test]
fn a_name_that_is_taken_is_asked_about_and_never_replaced_without_a_yes() {
    let old = "the old one";
    let ask = || {
        let mut rig = Rig::single(random(100_000, 31));
        rig.server.put(&path("/data/a.pkg"), old);
        assert_eq!(plainly(rig.go()), taken(old.len() as u64));
        assert_eq!(
            rig.server.take_calls(),
            [""; 0],
            "nothing was sent before the answer"
        );
        rig
    };
    let kept = |rig: &Rig| {
        assert_eq!(
            rig.server.file(&path("/data/a.pkg")).unwrap(),
            old.as_bytes()
        );
    };

    let mut rig = ask();
    rig.server.put(&path("/data/a (1).pkg"), "x");
    rig.answer(Answer::KeepBoth);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a (2).pkg");
    kept(&rig);

    let mut rig = ask();
    rig.answer(Answer::Replace);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");

    let mut rig = ask();
    rig.answer(Answer::NewName(name("b.pkg")));
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/b.pkg");
    kept(&rig);

    let mut rig = ask();
    rig.answer(Answer::Skip);
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.ended, [(0, FileState::Skipped)]);
    assert_eq!(rig.download.info.total_bytes, 0);
    kept(&rig);
}

#[test]
fn a_name_taken_while_it_was_sent_is_asked_about_too() {
    for answer in [Answer::KeepBoth, Answer::Replace] {
        let mut rig = paused(100_000);
        rig.server.put(&path("/data/a.pkg"), "came in between");
        let handed = rig.tricks.handed.load(Ordering::SeqCst);
        assert_eq!(plainly(rig.go()), taken(15));
        let all = rig.tricks.handed.load(Ordering::SeqCst);
        assert!(all > handed);
        rig.answer(answer.clone());
        assert_eq!(rig.go(), End::AllEnded);
        assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), all, "sent once");
        match answer {
            Answer::Replace => rig.check_whole("/data/a.pkg"),
            _ => {
                rig.check_whole("/data/a (1).pkg");
                let other = rig.server.file(&path("/data/a.pkg")).unwrap();
                assert_eq!(other, "came in between".as_bytes());
            }
        }
    }
}

#[test]
fn a_changed_source_is_never_joined_to_the_old_part() {
    // Another content of the same size, and a longer one.
    for (seed, size) in [(99, 400_000), (30, 400_001)] {
        let mut rig = paused(100_000);
        std::thread::sleep(Duration::from_millis(20));
        rig.change_source(random(size, seed));
        assert_eq!(rig.go(), End::Asked(QuestionKind::SourceChanged));
        assert_eq!(
            rig.go(),
            End::Asked(QuestionKind::SourceChanged),
            "it stays so"
        );
        let old = rig.partial();
        let before = rig.server.file(&old);
        rig.answer(Answer::StartAgain);
        assert_eq!(rig.go(), End::AllEnded);
        rig.check_whole("/data/a.pkg");
        assert_eq!(rig.server.file(&old), before, "the old part is left alone");
        assert_eq!(rig.download.info.total_bytes, size);
    }
}

#[test]
fn a_source_written_anew_with_the_same_content_goes_on() {
    let mut rig = paused(150_000);
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
    let same = random(400_000, 30);
    rig.change_source(same);
    rig.restart();
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let sent = rig.tricks.handed.load(Ordering::SeqCst) - handed;
    assert_eq!(sent, 400_000 - handed);
}

#[test]
fn a_part_that_another_touched_is_asked_about() {
    type Touch = fn(&FakeServer, &RemotePath);
    let changes: [(Touch, QuestionKind); 4] = [
        (
            |server, at| drop(server.take(at)),
            QuestionKind::PartMissing,
        ),
        (|server, at| server.put(at, ""), QuestionKind::PartMissing),
        (
            |server, at| server.put(at, random(399_999, 77)),
            QuestionKind::PartChanged,
        ),
        (
            |server, at| server.put(at, random(50_000, 77)),
            QuestionKind::PartChanged,
        ),
    ];
    for (change, kind) in changes {
        let mut rig = paused(150_000);
        let at = rig.partial();
        change(&rig.server, &at);
        let handed = rig.tricks.handed.load(Ordering::SeqCst);
        assert_eq!(rig.go(), End::Asked(kind.clone()));
        assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), handed);
        rig.answer(Answer::StartAgain);
        assert_eq!(rig.go(), End::AllEnded, "{kind:?}");
        rig.check_whole("/data/a.pkg");
    }
    // One that is only shorter goes on from there.
    let mut rig = paused(150_000);
    let at = rig.partial();
    let mut data = rig.server.file(&at).unwrap();
    data.truncate(70_000);
    rig.server.put(&at, data);
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst) - handed, 330_000);
}

#[test]
fn a_server_that_will_not_rename_leaves_it_whole_and_asks() {
    let no = Error::new(ErrorKind::RemoteDenied, "550");
    let make = || {
        let mut rig = Rig::single(random(100_000, 32));
        rig.server.fault(Fault::NoRename(no.clone()));
        let end = rig.go();
        let partial = rig.file().partial_name.clone().unwrap();
        let kind = QuestionKind::RenameRefused {
            partial,
            error: no.clone(),
        };
        assert_eq!(end, End::Asked(kind));
        rig
    };
    let mut rig = make();
    let partial = rig.partial().to_string();
    rig.answer(Answer::LeaveAsIs);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole(&partial);
    assert_eq!(rig.file().final_path().to_string(), partial);

    let mut rig = make();
    rig.server.heal();
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst), 100_000);
}

#[test]
fn an_old_connection_that_cuts_it_late_is_warned_of_and_found_and_repaired() {
    let mut rig = Rig::single(random(400_000, 33));
    rig.server.fault(Fault::BreaksAfter {
        bytes: 90_000,
        unnoticed: true,
    });
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    let result = rig.result();
    assert!(result.old_writer && !result.is_settled());
    let look = CheckAgain::default();
    // Nothing has happened yet, and the warning stays.
    rig.uploader.check_again(look);
    assert_eq!(rig.go(), End::AllEnded);
    assert!(rig.result().old_writer);

    rig.server.old_writer_ends();
    rig.uploader.check_again(look);
    assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
    assert_eq!(rig.server.file(&path("/data/a.pkg")).unwrap().len(), 90_000);
    let handed = rig.tricks.handed.load(Ordering::SeqCst);
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.tricks.handed.load(Ordering::SeqCst) - handed, 310_000);

    // Started again, the server has none open any more, and the warning goes.
    let mut rig = Rig::single(random(400_000, 33));
    rig.server.fault(Fault::BreaksAfter {
        bytes: 90_000,
        unnoticed: true,
    });
    assert_eq!(rig.go(), End::AllEnded);
    rig.server.restart();
    rig.uploader.check_again(look);
    assert_eq!(rig.go(), End::AllEnded);
    assert!(!rig.result().old_writer);
}

fn many(count: usize, size: u64) -> Vec<(String, Vec<u8>)> {
    let file = |at: usize| (format!("sub{}/f{at}", at % 5), random(size, at as u64));
    (0..count).map(file).collect()
}

fn folder(files: &[(String, Vec<u8>)]) -> Rig {
    let files = files.iter();
    Rig::folder(files.map(|(name, data)| (&**name, data.clone())).collect())
}

fn check_all(rig: &Rig, files: &[(String, Vec<u8>)]) {
    for (name, data) in files {
        let there = rig.server.file(&path(&format!("/data/game/{name}")));
        assert!(there.as_ref() == Some(data), "{name}");
    }
    rig.check_untouched();
}

#[test]
fn a_folder_goes_over_with_as_many_at_once_as_wanted() {
    for (files_at_once, most) in [(1, 1), (6, 6), (200, 60)] {
        let files = many(60, 9_000);
        let mut rig = folder(&files);
        *rig.tricks.pace.lock().unwrap() = Duration::from_millis(20);
        let progress = rig.details().progress.as_mut().unwrap();
        progress.files_at_once =
            FilesAtOnce::Fixed(std::num::NonZeroU8::new(files_at_once).unwrap());
        if files_at_once == 1 {
            *rig.tricks.pace.lock().unwrap() = Duration::ZERO;
        }
        assert_eq!(rig.go(), End::AllEnded);
        check_all(&rig, &files);
        let at_once = rig.tricks.most_at_once.load(Ordering::SeqCst);
        assert!(at_once <= most, "{at_once} of {files_at_once}");
        assert!(at_once >= most.min(6), "{at_once} of {files_at_once}");
        let progress = rig.details().progress.clone().unwrap();
        assert_eq!((progress.done, progress.done_bytes), (60, 540_000));
        assert!(rig.details().files.is_empty());
        assert_eq!(rig.ended.len(), 60);
        assert_eq!(rig.download.info.bytes_downloaded, 540_000);
    }
}

#[test]
fn a_change_of_files_at_once_counts_at_once() {
    let files = many(40, 9_000);
    let mut rig = folder(&files);
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(5);
    let progress = rig.details().progress.as_mut().unwrap();
    progress.files_at_once = FilesAtOnce::Fixed(std::num::NonZeroU8::new(1).unwrap());
    rig.watch = Box::new(|now| now.info.bytes_downloaded > 20_000);
    let end = rig.go_and(|rig| {
        assert_eq!(rig.tricks.most_at_once.load(Ordering::SeqCst), 1);
        let files = FilesAtOnce::Fixed(std::num::NonZeroU8::new(8).unwrap());
        rig.details().progress.as_mut().unwrap().files_at_once = files;
        rig.call(|uploader, cx| uploader.files_at_once_changed(files, cx));
    });
    assert_eq!(end, End::AllEnded);
    assert!(rig.tricks.most_at_once.load(Ordering::SeqCst) > 4);
    check_all(&rig, &files);
}

#[test]
fn one_bad_file_stops_no_other_and_is_tried_again_when_asked() {
    let files = many(12, 9_000);
    let mut rig = folder(&files);
    rig.timings.give_back = Duration::from_millis(80);
    rig.restart();
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(20);
    let (source, away) = (rig.source(), rig.folder.join("away"));
    std::fs::rename(&source, &away).unwrap();
    let end = rig.go();
    // If it was the last one left, its place is given back instead.
    assert!(
        matches!(
            end,
            End::AllEnded | End::GaveBack(WaitReason::SourceMissing(_))
        ),
        "{end:?}"
    );
    std::fs::rename(&away, &source).unwrap();
    assert_eq!(rig.details().progress.as_ref().unwrap().done, 11);
    if end == End::AllEnded {
        assert_eq!(rig.details().progress.as_ref().unwrap().failed, 1);
        rig.call(|uploader, cx| uploader.retry_failed(cx));
        assert_eq!(rig.details().progress.as_ref().unwrap().failed, 0);
    }
    assert_eq!(rig.go(), End::AllEnded);
    check_all(&rig, &files);
    assert_eq!(rig.details().progress.as_ref().unwrap().done, 12);
}

#[test]
fn questions_of_a_folder_wait_for_the_others_and_come_one_by_one() {
    let files = many(10, 9_000);
    let mut rig = folder(&files);
    // Ask about each, but not about the folder.
    rig.server.put(&path("/data/game/sub0/f0"), "old");
    rig.server.put(&path("/data/game/sub3/f3"), "old");
    let top = End::Asked(QuestionKind::FolderTaken { name: name("game") });
    assert_eq!(rig.go(), top);
    assert_eq!(rig.server.take_calls(), [""; 0]);
    rig.answer(Answer::Merge(IfExists::Ask));
    let is_name = |end: &End| matches!(end, End::Asked(QuestionKind::NameTaken { .. }));
    let end = rig.go();
    assert!(is_name(&end), "{end:?}");
    assert_eq!(rig.details().progress.as_ref().unwrap().done, 8);
    rig.answer(Answer::Replace);
    let end = rig.go();
    assert!(is_name(&end), "{end:?}");
    rig.answer(Answer::Skip);
    assert_eq!(rig.go(), End::AllEnded);
    let progress = rig.details().progress.clone().unwrap();
    assert_eq!((progress.done, progress.skipped), (9, 1));
    assert_eq!(rig.download.info.total_bytes, 81_000);
    let old = rig.server.file(&path("/data/game/sub3/f3")).unwrap();
    assert_eq!(old, "old".as_bytes());
}

#[test]
fn a_folder_can_get_another_name() {
    let files = many(4, 900);
    let mut rig = folder(&files);
    rig.server.put(&path("/data/game/x"), "old");
    assert!(matches!(
        rig.go(),
        End::Asked(QuestionKind::FolderTaken { .. })
    ));
    rig.answer(Answer::NewName(name("game 2")));
    // As the manager does it to the plan that it keeps.
    rename_folder(&mut rig.plan, &path("/data"), &name("game 2"));
    assert_eq!(rig.go(), End::AllEnded);
    for (name, data) in &files {
        let there = rig.server.file(&path(&format!("/data/game 2/{name}")));
        assert_eq!(there.as_ref(), Some(data));
    }
    assert_eq!(rig.server.files().len(), 6);
}

#[test]
fn a_folder_paused_while_it_is_made_is_known_as_its_own() {
    let files = many(5, 9_000);
    for last in 0..5 {
        let mut rig = folder(&files);
        *rig.tricks.pace_reads.lock().unwrap() = Duration::from_millis(30);
        let (server, last) = (rig.server.clone(), path(&format!("/data/game/sub{last}")));
        rig.watch = Box::new(move |_| server.has(&last));
        assert_eq!(rig.go(), End::Paused);
        rig.watch = Box::new(|_| false);
        rig.restart();
        assert_eq!(rig.go(), End::AllEnded);
        check_all(&rig, &files);
    }
}

#[test]
fn a_folder_that_somebody_else_made_is_asked_about_until_there_is_an_answer() {
    let files = many(4, 900);
    let asks = |end: End| matches!(end, End::Asked(QuestionKind::FolderTaken { .. }));
    let mut rig = folder(&files);
    rig.server.put(&path("/data/game/x"), "old");
    rig.server.put(&path("/data/game 2/x"), "old");
    for _ in 0..2 {
        assert!(asks(rig.go()));
        rig.restart();
    }
    assert!(asks(rig.go()));
    rig.answer(Answer::NewName(name("game 2")));
    rename_folder(&mut rig.plan, &path("/data"), &name("game 2"));
    rig.save_now();
    rig.restart();
    assert!(asks(rig.go()), "the new name says nothing of this one");
    // A yes outlasts a restart.
    rig.answer(Answer::Merge(IfExists::Ask));
    rig.restart();
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.server.files().len(), 7);
}

#[test]
fn a_server_that_takes_only_a_few_gets_no_more() {
    let files = many(20, 9_000);
    let mut rig = folder(&files);
    rig.timings.progress = Duration::from_secs(600);
    rig.restart();
    *rig.tricks.pace.lock().unwrap() = Duration::from_millis(5);
    let progress = rig.details().progress.as_mut().unwrap();
    progress.files_at_once = FilesAtOnce::Fixed(std::num::NonZeroU8::new(8).unwrap());
    *rig.tricks.on_open.lock().unwrap() = Box::new(|count, _| {
        (count >= 3).then(|| SessionError::Refused {
            error: Error::other("421 Too many"),
            retry_after: None,
        })
    });
    assert_eq!(rig.go(), End::AllEnded);
    check_all(&rig, &files);
    assert!(rig.tricks.most_at_once.load(Ordering::SeqCst) <= 3);
    let opens = rig.tricks.opens.load(Ordering::SeqCst);
    assert!(opens < 30, "{opens}");
}

#[test]
fn a_full_server_stops_the_whole_folder() {
    let files = many(20, 9_000);
    let mut rig = folder(&files);
    let full = refusal(ErrorKind::RemoteFull);
    rig.tricks.write_errors.lock().unwrap().push(full);
    let End::Failed(error) = rig.go() else {
        panic!("it went on")
    };
    assert_eq!(error.kind(), ErrorKind::RemoteFull);
    assert_eq!(rig.go(), End::AllEnded);
    check_all(&rig, &files);
}

#[test]
fn finished_files_of_a_folder_are_checked_again_from_the_plan() {
    let files = many(6, 90_000);
    let mut rig = folder(&files);
    assert_eq!(rig.go(), End::AllEnded);
    rig.restart();
    let damaged = path("/data/game/sub2/f2");
    rig.server.write_at(&damaged, 10_000, &[0; 100]);
    let how = CheckAgain {
        whole: true,
        server_restarted: false,
    };
    rig.uploader.check_again(how);
    assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
    assert_eq!(rig.details().progress.as_ref().unwrap().done, 5);
    // Without an answer nothing is written, and it isn't forgotten either, not even by a restart.
    let calls = rig.server.take_calls();
    for _ in 0..2 {
        assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
        rig.restart();
    }
    assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
    let since = rig.server.take_calls();
    assert!(
        since.iter().all(|call| call.starts_with("make")),
        "{calls:?}, then {since:?}"
    );
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    check_all(&rig, &files);
    assert_eq!(rig.download.info.bytes_downloaded, 540_000);
    let calls = rig.server.take_calls();
    let on = "go on /data/game/sub2/f2 at 10000";
    assert_eq!(
        calls
            .iter()
            .filter(|call| !call.starts_with("make"))
            .collect::<Vec<_>>(),
        [on]
    );
}

#[test]
fn several_streams_for_one_file_are_refused() {
    let mut rig = Rig::single(random(10, 1));
    let refused = rig.call(|uploader, cx| uploader.set_streams(Streams::Auto, cx));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::InvalidRequest);
}

#[test]
fn a_file_that_is_finished_but_was_not_said_to_be_is_said_so_later() {
    let files = many(3, 9_000);
    let mut rig = folder(&files);
    let pause = |download: &Download| {
        let state::Transfer::Upload(upload) = &download.transfer else {
            unreachable!()
        };
        let mut files = upload.details.files.iter();
        files.any(|file| file.step == UploadStep::Done)
    };
    // Caught between the two messages, about which the rig has a say.
    rig.watch = Box::new(pause);
    assert_eq!(rig.go(), End::Paused);
    assert!(rig.ended.is_empty());
    rig.restart();
    rig.watch = Box::new(|_| false);
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.ended.len(), 3);
    check_all(&rig, &files);
    let calls = rig.server.take_calls();
    let creates = calls.iter().filter(|call| call.starts_with("create"));
    assert_eq!(creates.count(), 3, "none is sent twice");
}

#[test]
fn a_source_changed_before_anything_was_sent_is_simply_the_one_meant() {
    let mut rig = Rig::single(random(50_000, 40));
    std::thread::sleep(Duration::from_millis(20));
    rig.change_source(random(60_000, 41));
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
    assert_eq!(rig.download.info.total_bytes, 60_000);
}

#[test]
fn of_two_names_that_differ_only_in_case_neither_replaces_the_other() {
    let files =
        [("sub/A", 1), ("sub/a", 2)].map(|(name, seed)| (name.to_owned(), random(900, seed)));
    let mut plan = UploadPlan::default();
    for (name, _) in &files {
        plan.files.push(PlannedFile {
            source: multi_streams_types::fakes::source(1, 900),
            folder: path("/data"),
            name: super::rig::name(name.rsplit('/').next().unwrap()),
            state: FileState::Unfinished,
        });
    }
    assert_eq!(twins(&plan).len(), 2);
    plan.files[1].folder = path("/other");
    assert!(twins(&plan).is_empty());
}

#[test]
fn a_finished_file_that_was_cut_is_not_touched_without_an_answer() {
    let mut rig = Rig::single(random(100_000, 42));
    assert_eq!(rig.go(), End::AllEnded);
    let there = path("/data/a.pkg");
    let mut cut = random(100_000, 42);
    cut.truncate(60_000);
    rig.server.put(&there, cut.clone());
    rig.uploader.check_again(CheckAgain {
        whole: true,
        server_restarted: false,
    });
    for _ in 0..3 {
        assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
        assert_eq!(rig.server.file(&there).as_ref(), Some(&cut));
        rig.restart();
    }
    assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));
    rig.answer(Answer::GoOn);
    assert_eq!(rig.go(), End::AllEnded);
    rig.check_whole("/data/a.pkg");
}

#[test]
fn an_old_file_of_the_same_size_is_not_taken_for_the_new_one() {
    let new = random(100_000, 7);
    let mut old = new.clone();
    old[10_000..11_000].fill(9);
    for is_renamed in [false, true] {
        let mut rig = Rig::single(new.clone());
        rig.details().files[0].if_exists = IfExists::Replace;
        rig.save_now();
        rig.server.put(&path("/data/a.pkg"), old.clone());
        rig.watch = Box::new(|download| match &download.transfer {
            state::Transfer::Upload(upload) => upload.details.files[0].step == UploadStep::Renaming,
            _ => false,
        });
        rig.go();
        rig.watch = Box::new(|_| false);
        // Multi Streams is gone right after it had noted that it would rename. The console crashed, and lost
        // the unfinished file, or it had done it.
        let partial = rig
            .file()
            .folder
            .join(rig.file().partial_name.clone().unwrap());
        rig.server.take(&partial);
        let there = if is_renamed { &new } else { &old };
        rig.server.put(&path("/data/a.pkg"), there.clone());
        let file = &mut rig.details().files[0];
        (file.step, file.in_place, file.result) = (UploadStep::Renaming, false, None);
        rig.plan.files[0].state = FileState::Unfinished;
        rig.save_now();
        rig.restart();
        let expected = match is_renamed {
            true => End::AllEnded,
            false => End::Asked(QuestionKind::PartMissing),
        };
        assert_eq!(rig.go(), expected);
        assert!(rig.server.file(&path("/data/a.pkg")).as_ref() == Some(there));
        rig.check_untouched();
    }
}

#[test]
fn what_takes_the_name_of_a_replaced_file_is_asked_about() {
    // The server renames onto nothing that is there, so the old one is deleted first.
    let mut rig = Rig::single(random(100_000, 3));
    rig.details().files[0].if_exists = IfExists::Replace;
    rig.save_now();
    let target = path("/data/a.pkg");
    rig.server.put(&target, "old");
    rig.server
        .fault(Fault::NoRename(Error::new(ErrorKind::RemoteDenied, "No")));
    let server = rig.server.clone();
    let at = target.clone();
    *rig.tricks.on_remove.lock().unwrap() = Some(Box::new(move || {
        server.heal();
        server.put(&at, "another program’s");
    }));
    let end = rig.go();
    assert!(
        matches!(&end, End::Asked(QuestionKind::NameTaken { .. })),
        "{end:?}"
    );
    let there = rig.server.file(&target).unwrap();
    assert_eq!(there, "another program’s".as_bytes());
}

#[test]
fn a_file_that_changed_before_its_turn_is_known_as_what_was_sent() {
    let mut files = many(3, 90_000);
    let mut rig = folder(&files);
    std::thread::sleep(Duration::from_millis(20));
    files[1].1 = random(95_000, 77);
    std::fs::write(rig.folder.join(&files[1].0), &files[1].1).unwrap();
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.plan.files[1].source.size, 95_000);
    rig.restart();
    rig.uploader.check_again(CheckAgain {
        whole: true,
        server_restarted: false,
    });
    assert_eq!(rig.go(), End::AllEnded);
    for (at, (_, data)) in files.iter().enumerate() {
        let planned = &rig.plan.files[at];
        let there = planned.folder.join(planned.name.clone());
        assert!(rig.server.file(&there).as_ref() == Some(data));
        let FileState::Done { result, .. } = &planned.state else {
            panic!("{planned:?}");
        };
        assert_eq!(result.checked, Checked::WholeFile);
    }
}

/// A finished upload that an old connection may still have cut, with a gap that nobody knows of.
fn unsettled_with_a_gap() -> Rig {
    let mut rig = Rig::single(random(100_000, 42));
    assert_eq!(rig.go(), End::AllEnded);
    rig.server.write_at(&path("/data/a.pkg"), 10_000, &[0; 100]);
    let result = UploadResult {
        old_writer: true,
        ..rig.result()
    };
    rig.details().files[0].result = Some(result);
    let name = name("a.pkg");
    rig.plan.files[0].state = FileState::Done { name, result };
    rig.save_now();
    rig.timings.give_back = Duration::from_millis(60);
    rig.restart();
    rig.uploader.check_again(CheckAgain {
        whole: true,
        server_restarted: true,
    });
    rig
}

#[test]
fn a_check_that_compares_nothing_settles_nothing() {
    // Another program has it open: that is waited for, and then it is compared.
    let mut rig = unsettled_with_a_gap();
    let was = rig.result();
    let source = rig.source();
    let open = std::fs::OpenOptions::new().append(true).open(&source);
    let in_use = open.unwrap();
    assert_eq!(rig.go(), End::GaveBack(WaitReason::SourceInUse(source)));
    assert_eq!(rig.result(), was);
    drop(in_use);
    assert_eq!(rig.go(), End::Asked(QuestionKind::DamagedLater));

    // It is gone, or another: the user hears that, and nothing changes.
    for is_gone in [true, false] {
        let mut rig = unsettled_with_a_gap();
        let (was, source) = (rig.result(), rig.source());
        let kind = match is_gone {
            true => {
                std::fs::remove_file(&source).unwrap();
                ErrorKind::SourceMissing
            }
            false => {
                std::fs::write(&source, "another").unwrap();
                ErrorKind::SourceChanged
            }
        };
        assert_eq!(rig.go(), End::AllEnded);
        assert_eq!(rig.not_compared, [(1, kind)]);
        assert_eq!(rig.result(), was);
        assert!(!rig.result().is_settled());
    }

    // Nor does a server that lets nobody read say anything new.
    let mut rig = unsettled_with_a_gap();
    rig.server.fault(Fault::NoReading);
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.result().checked, Checked::SizeOnly);
}

#[test]
fn a_check_of_a_folder_leaves_a_file_done_that_it_waited_for_in_vain() {
    let files = many(3, 90_000);
    let mut rig = folder(&files);
    assert_eq!(rig.go(), End::AllEnded);
    rig.timings.give_back = Duration::from_millis(60);
    rig.restart();
    // The others take longer than this one is waited for.
    *rig.tricks.pace_reads.lock().unwrap() = Duration::from_millis(200);
    let first = rig.folder.join(&files[0].0);
    let in_use = std::fs::OpenOptions::new().append(true).open(first);
    rig.uploader.check_again(CheckAgain {
        whole: true,
        server_restarted: false,
    });
    assert_eq!(rig.go(), End::AllEnded);
    assert_eq!(rig.not_compared, [(1, ErrorKind::SourceInUse)]);
    let is_done = |file: &PlannedFile| matches!(file.state, FileState::Done { .. });
    assert!(rig.plan.files.iter().all(is_done));
    drop(in_use);
}

fn eight_at_once(rig: &mut Rig) {
    let progress = rig.details().progress.as_mut().unwrap();
    progress.files_at_once = FilesAtOnce::Fixed(std::num::NonZeroU8::new(8).unwrap());
}

#[test]
fn one_passing_refusal_does_not_keep_it_slow() {
    // Time passes, or it is paused and taken up again.
    for recover in [Duration::from_millis(20), Duration::from_secs(600)] {
        let files = many(40, 9_000);
        let mut rig = folder(&files);
        rig.timings.progress = Duration::from_secs(600);
        rig.timings.recover = recover;
        rig.restart();
        *rig.tricks.pace.lock().unwrap() = Duration::from_millis(10);
        eight_at_once(&mut rig);
        *rig.tricks.on_open.lock().unwrap() = Box::new(|count, _| {
            (count == 2).then(|| SessionError::Refused {
                error: Error::other("421 Too many"),
                retry_after: None,
            })
        });
        if recover > Duration::from_secs(1) {
            rig.watch = Box::new(|download| match &download.transfer {
                state::Transfer::Upload(upload) => {
                    upload.details.progress.as_ref().unwrap().done >= 6
                }
                _ => false,
            });
            assert_eq!(rig.go(), End::Paused);
            assert!(rig.uploader.ceiling.is_some());
            rig.tricks.most_at_once.store(0, Ordering::SeqCst);
            rig.watch = Box::new(|_| false);
        }
        assert_eq!(rig.go(), End::AllEnded);
        assert!(rig.uploader.ceiling.is_none());
        let most = rig.tricks.most_at_once.load(Ordering::SeqCst);
        assert!(most > 4, "{most}");
        check_all(&rig, &files);
    }
}
