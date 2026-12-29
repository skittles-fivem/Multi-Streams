//! Links that run out, and links the user puts in place of others.

use std::sync::Arc;

use multi_streams_http::{NewLink, SameFile};
use multi_streams_types::state::{BrowserContext, FileValidators, Streams};

use crate::origin::{Fault, Origin, content};
use crate::rig::{MIB, Rig, Setup, Tap, ms};

fn link(url: String) -> NewLink {
    NewLink {
        url,
        browser: None,
        only: None,
    }
}

fn streams(count: u32) -> Setup {
    Setup {
        streams: Streams::fixed(count).unwrap(),
        ..Setup::default()
    }
}

/// Serves only requests for the path last given out.
fn signed(origin: &Origin, valid: &'static str) {
    origin.rule(move |request| {
        if request.path == valid {
            Fault::Ok
        } else {
            Fault::Status(403)
        }
    });
}

#[test]
fn a_link_that_runs_out_midway_is_renewed_once_for_all_streams() {
    let origin = Origin::new(2 * MIB as usize).shared_rate(4 * MIB);
    let mut rig = Rig::new(&origin, streams(8));
    let fresh = origin.url("/new");
    rig.refresh = Box::new(move |_| Some(link(fresh.clone())));
    rig.start();
    rig.until("some of it", |rig| {
        rig.download.info.bytes_downloaded > 500_000
    });
    signed(&origin, "/new");
    rig.finish(&origin.file().content);
    assert_eq!(rig.refreshes, [origin.url("/file.bin")]);
    // Being turned away for this is nobody's failure.
    assert_eq!(rig.retries(), 0);
    let refused = origin.log().iter().filter(|e| e.fault != Fault::Ok).count();
    assert!(refused <= 8, "each stream learnt of it once: {refused}");
}

#[test]
fn a_link_that_ran_out_while_paused_is_renewed() {
    let origin = Origin::new(2 * MIB as usize).shared_rate(4 * MIB);
    let mut rig = Rig::new(&origin, streams(4));
    let fresh = origin.url("/new");
    rig.refresh = Box::new(move |_| Some(link(fresh.clone())));
    rig.start();
    rig.until("some of it", |rig| {
        rig.download.info.bytes_downloaded > 500_000
    });
    rig.pause();
    let kept = rig.download.info.bytes_downloaded;
    signed(&origin, "/new");
    rig.start();
    rig.finish(&origin.file().content);
    assert_eq!(rig.refreshes.len(), 1);
    assert!(origin.sent() < 2 * MIB + 600_000, "{kept} was kept");
}

#[test]
fn a_dead_link_without_another_is_asked_about_once() {
    let origin = Origin::new(500_000);
    origin.rule(|_| Fault::Status(410));
    let mut rig = Rig::new(&origin, streams(4));
    rig.start();
    let (error, discard) = rig.fails();
    assert!(error.is_link_refused(), "{error:?}");
    assert_eq!(
        error.user_text(),
        "This link no longer works. Paste a new link to continue."
    );
    assert!(!discard);
    assert_eq!(rig.refreshes.len(), 1);
    // The next run may ask again.
    rig.set_status(
        &"Wi-Fi".into(),
        multi_streams_types::state::NetworkStatus::On,
    );
    rig.start();
    rig.fails();
    assert_eq!(rig.refreshes.len(), 2);
}

#[test]
fn a_fresh_link_that_is_refused_from_the_start_is_not_renewed_again() {
    let origin = Origin::new(500_000);
    origin.rule(|_| Fault::Status(401));
    let mut rig = Rig::new(&origin, streams(4));
    let fresh = origin.url("/new");
    rig.refresh = Box::new(move |_| Some(link(fresh.clone())));
    rig.start();
    let (error, _) = rig.fails();
    assert!(error.is_link_refused());
    assert_eq!(rig.refreshes, [origin.url("/file.bin")]);
}

#[test]
fn a_link_can_run_out_again_once_it_has_served_something() {
    let origin = Origin::new(3 * MIB as usize).shared_rate(6 * MIB);
    let mut rig = Rig::new(&origin, streams(4));
    let urls = [origin.url("/1"), origin.url("/2")];
    let mut next = urls.clone().into_iter();
    rig.refresh = Box::new(move |_| next.next().map(link));
    rig.start();
    rig.until("a third", |rig| {
        rig.download.info.bytes_downloaded > 1_000_000
    });
    signed(&origin, "/1");
    rig.until("two thirds", |rig| {
        rig.download.info.bytes_downloaded > 2_000_000
    });
    signed(&origin, "/2");
    rig.finish(&origin.file().content);
    assert_eq!(rig.refreshes, [origin.url("/file.bin"), urls[0].clone()]);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_pause_does_not_wait_for_a_fresh_link_and_a_late_one_is_kept() {
    let origin = Origin::new(500_000);
    signed(&origin, "/new");
    let mut rig = Rig::new(&origin, streams(4));
    // The manager's answer takes longer than the run: here it comes by hand.
    let old = origin.url("/file.bin");
    rig.keeps_quiet = true;
    rig.start();
    rig.until("it asked", |rig| !rig.refreshes.is_empty());
    rig.pause();
    let fresh = link(origin.url("/new"));
    rig.call(|transfer, cx| transfer.link_refreshed(&old, Some(fresh), cx));
    rig.start();
    rig.finish(&origin.file().content);
    assert_eq!(rig.refreshes.len(), 1);
}

#[test]
fn a_link_to_the_same_file_is_told_from_one_to_another() {
    let origin = Origin::new(MIB as usize).shared_rate(4 * MIB);
    let mut rig = Rig::new(&origin, streams(2));
    // Nothing on the disk: nothing speaks against it, and nobody is asked.
    assert_eq!(rig.same_file(&origin.url("/file.bin")), SameFile::Same);
    assert_eq!(origin.log().len(), 0);
    rig.start();
    // Enough blocks that the start of the first is among what is compared.
    rig.until("some of it", |rig| {
        let blocks = &rig.state().blocks;
        let begun = blocks.iter().filter(|block| block.downloaded() > 0);
        blocks[0].downloaded() > 50_000 && begun.count() >= 8
    });
    rig.pause();

    // Whatever it is called there.
    let same = Origin::serving(origin.file().content, Some("\"else\""));
    assert_eq!(rig.same_file(&same.url("/a")), SameFile::Same);
    // One byte in a sample is enough.
    let mut other = origin.file().content.to_vec();
    other[100] ^= 1;
    let other = Origin::serving(other.into(), Some("\"v1\""));
    assert_eq!(rig.same_file(&other.url("/a")), SameFile::Different);
    let mut longer = origin.file().content.to_vec();
    longer.push(0);
    let longer = Origin::serving(longer.into(), Some("\"v1\""));
    assert_eq!(rig.same_file(&longer.url("/a")), SameFile::Different);

    let refusing = Origin::new(MIB as usize);
    refusing.rule(|_| Fault::Status(404));
    let answer = rig.same_file(&refusing.url("/a"));
    assert!(matches!(answer, SameFile::Unknown(_)), "{answer:?}");
    // One that ignores ranges can't be compared either.
    refusing.rule(|_| Fault::IgnoreRange);
    let answer = rig.same_file(&refusing.url("/a"));
    assert!(matches!(answer, SameFile::Unknown(_)), "{answer:?}");
}

#[test]
fn a_link_the_user_puts_in_goes_on_from_where_it_was() {
    let origin = Origin::new(2 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(&origin, streams(2));
    rig.start();
    rig.until("half", |rig| rig.download.info.bytes_downloaded > MIB);
    rig.pause();
    origin.rule(|_| Fault::Status(404));
    let new = Origin::serving(origin.file().content, Some("\"v1\""));
    let missing = 2 * MIB - rig.download.info.bytes_downloaded;
    rig.transfer.use_link(link(new.url("/there")));
    rig.start();
    rig.finish(&origin.file().content);
    assert_eq!(new.sent(), missing);
}

#[test]
fn a_link_the_user_insists_on_brings_its_own_label() {
    let origin = Origin::new(2 * MIB as usize).shared_rate(8 * MIB);
    let mut rig = Rig::new(&origin, streams(2));
    rig.start();
    rig.until("half", |rig| rig.download.info.bytes_downloaded > MIB);
    rig.pause();
    let done = rig
        .state()
        .blocks
        .iter()
        .filter(|b| b.is_completed())
        .count();
    let new = Origin::serving(origin.file().content, Some("\"v9\""));
    let insisted = NewLink {
        only: Some(FileValidators {
            etag: Some("\"v9\"".into()),
            last_modified: None,
        }),
        ..link(new.url("/there"))
    };
    rig.force_link(insisted, 4);
    rig.start();
    rig.finish(&origin.file().content);
    // Four finished blocks and all begun ones came again, and no sample was needed.
    let blocks = rig.state().blocks.len();
    assert_eq!(new.log().len(), blocks - (done - 4));

    // From then on the old label is the wrong one.
    let origin = Origin::new(500_000);
    let mut rig = Rig::new(&origin, streams(2));
    let insisted = NewLink {
        only: Some(FileValidators {
            etag: Some("\"v9\"".into()),
            last_modified: None,
        }),
        ..link(origin.url("/there"))
    };
    rig.transfer.use_link(insisted);
    origin.set_file(content(500_000, 3), Some("\"v1\""));
    rig.start();
    rig.fails();
}

#[test]
fn all_streams_wait_for_one_answer_about_their_link() {
    let origin = Origin::new(500_000);
    signed(&origin, "/new");
    let mut rig = Rig::new(&origin, streams(4));
    rig.keeps_quiet = true;
    rig.start();
    rig.run_for(ms(300));
    assert_eq!(origin.log().len(), 4, "nobody asks the dead link again");
    let old = origin.url("/file.bin");
    assert_eq!(rig.refreshes, std::slice::from_ref(&old));
    let fresh = link(origin.url("/new"));
    rig.call(|transfer, cx| transfer.link_refreshed(&old, Some(fresh), cx));
    rig.finish(&origin.file().content);
    assert_eq!(rig.retries(), 0);
}

#[test]
fn a_browsers_download_isnt_sent_into_the_own_network_after_its_check_either() {
    let router = Origin::new(300_000);
    let site = Origin::new(300_000);
    let to = router.url("/apply?dns=evil");
    site.rule(move |_| Fault::Redirect(to.clone()));
    let tap = Arc::new(Tap::default());
    tap.inner
        .seem("site.test", "203.0.113.9:80".parse().unwrap());
    let setup = Setup {
        url: Some(format!("http://site.test:{}/x", site.address().port())),
        browser: Some(BrowserContext::default()),
        ..streams(2)
    };
    let mut rig = Rig::over(&site, setup, tap);
    rig.start();
    let (error, _) = rig.fails();
    assert!(error.user_text().contains("own network"), "{error:?}");
    assert!(router.log().is_empty());
}
