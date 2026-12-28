//! 200 uploads, each broken off again and again in ways that only its seed decides: what the server
//! had is lost or full of holes, old connections end when it suits them, the server starts again,
//! and Multi Streams is paused or killed.

use super::*;

/// What the user would say to each question. Only what was really lost begins again.
fn answer(rig: &mut Rig, kind: &QuestionKind, again: &mut u32) {
    match kind {
        QuestionKind::DamagedLater => rig.answer(Answer::GoOn),
        QuestionKind::PartMissing | QuestionKind::PartChanged | QuestionKind::KeepsChanging => {
            *again += 1;
            rig.answer(Answer::StartAgain);
        }
        // Its own damaged one has the name by now.
        QuestionKind::NameTaken { .. } if *again > 0 => rig.answer(Answer::Replace),
        other => panic!("{other:?}"),
    }
}

fn cut_to_pieces(seed: u64) {
    let mut random = Random(seed);
    let size = random.within(1, 500_000);
    let mut data = super::rig::random(size, seed);
    // A cut in zeros can't be seen where the file has zeros itself.
    for _ in 0..random.below(4) {
        let at = random.below(size) as usize;
        let end = (at + random.within(1, 80_000) as usize).min(data.len());
        data[at..end].fill(0);
    }
    let mut rig = Rig::single(data.clone());
    rig.details().check_whole = random.below(4) == 0;
    *rig.tricks.pace.lock().unwrap() = Duration::from_micros(random.below(3) * 300);
    let cuts = random.within(1, 8);
    for _ in 0..cuts {
        rig.server.fault(Fault::BreaksAfter {
            bytes: random.within(1, size.max(40_000) / 2),
            unnoticed: random.below(2) == 0,
        });
        if random.below(3) == 0 {
            rig.server.fault(Fault::LosesTail(random.within(1, 30_000)));
        }
    }
    let mut events = Random(seed ^ 0xabcd);
    let starts = rig.tricks.starts.clone();
    *rig.tricks.on_open.lock().unwrap() = Box::new(move |count, server| {
        if count > 60 {
            return None;
        }
        match events.below(14) {
            0 => server.old_writer_ends(),
            1 => {
                server.restart();
                starts.fetch_add(1, Ordering::SeqCst);
                // The console went down hard: the last part is there, and is partly holes.
                let files = server.files();
                let partial = files.iter().find(|file| file.ends_with(".multi-part"));
                if let Some(partial) = partial.map(|file| path(file)) {
                    let end = server.file(&partial).unwrap().len() as u64;
                    let from = end - events.within(0, end.min(60_000));
                    let to = events.within(from, end);
                    server.write_at(&partial, from, &vec![0; (to - from) as usize]);
                }
            }
            2 => return Some(broken()),
            3 => {
                return Some(SessionError::Busy {
                    error: Error::other("busy"),
                    retry_after: None,
                });
            }
            _ => {}
        }
        None
    });
    let (mut again, mut stops) = (0, 0);
    loop {
        if stops < 5 && random.below(3) == 0 {
            rig.tricks
                .fuse
                .store(random.within(1, 60) as i64, Ordering::SeqCst);
        } else if stops < 8 && random.below(3) == 0 {
            let at = random.below(size);
            rig.watch = Box::new(move |now| now.info.bytes_downloaded + now.info.bytes_sent > at);
        }
        let end = rig.go();
        rig.watch = Box::new(|_| false);
        rig.tricks.fuse.store(-1, Ordering::SeqCst);
        stops += 1;
        assert!(stops < 60, "seed {seed}: {end:?}");
        match end {
            End::AllEnded => break,
            End::Killed => rig.restart(),
            End::Paused => {}
            End::Asked(kind) => answer(&mut rig, &kind, &mut again),
            other => panic!("seed {seed}: {other:?}"),
        }
    }
    let calls = rig.server.take_calls();
    let begun = calls.iter().filter(|call| call.starts_with("create"));
    assert!(begun.count() as u32 <= 1 + again, "seed {seed}: {calls:?}");

    // What it says now has to be true, and stay so if nothing is said against it.
    let is_whole = |rig: &Rig| rig.server.file(&path("/data/a.pkg")).unwrap() == data;
    let result = rig.result();
    if result.is_settled() {
        assert!(is_whole(&rig), "seed {seed}: {result:?}");
    }
    rig.server.old_writer_ends();
    if !is_whole(&rig) {
        assert!(!result.is_settled(), "seed {seed}: {result:?}");
        let how = CheckAgain {
            whole: true,
            server_restarted: true,
        };
        rig.uploader.check_again(how);
        let asked = End::Asked(QuestionKind::DamagedLater);
        assert_eq!(rig.go(), asked, "seed {seed}");
        // What was before the cut is only sure with this.
        rig.details().check_whole = true;
        rig.answer(Answer::GoOn);
        loop {
            match rig.go() {
                End::AllEnded => break,
                End::Asked(kind) => answer(&mut rig, &kind, &mut again),
                other => panic!("seed {seed}: {other:?}"),
            }
        }
    }
    assert!(is_whole(&rig), "seed {seed}");
    rig.check_untouched();
}

fn seeds(from: u64) {
    for seed in from..from + 25 {
        cut_to_pieces(seed);
    }
}

macro_rules! cuts {
    ($($name:ident: $from:expr,)*) => {$(
        #[test]
        fn $name() {
            seeds($from);
        }
    )*};
}

cuts! {
    cut_0_to_24: 0,
    cut_25_to_49: 25,
    cut_50_to_74: 50,
    cut_75_to_99: 75,
    cut_100_to_124: 100,
    cut_125_to_149: 125,
    cut_150_to_174: 150,
    cut_175_to_199: 175,
}
