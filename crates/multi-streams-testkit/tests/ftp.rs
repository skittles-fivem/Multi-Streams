//! Each test starts servers of its own on free ports, so all can run at once.

use multi_streams_testkit::ftp::Flavor::*;
use multi_streams_testkit::ftp::*;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const SECS: Duration = Duration::from_secs(10);

fn server(name: &str, flavor: Flavor) -> Handle {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{flavor:?}"));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    start(Config::new(flavor, root)).unwrap()
}

/// A plain FTP client that keeps the reply texts.
struct Client {
    read: BufReader<TcpStream>,
    write: TcpStream,
}

impl Client {
    fn raw(port: u16) -> Client {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(SECS)).unwrap();
        s.set_nodelay(true).unwrap();
        Client {
            read: BufReader::new(s.try_clone().unwrap()),
            write: s,
        }
    }
    fn new(h: &Handle) -> Client {
        let mut c = Client::raw(h.port());
        assert!(c.reply().contains("220 "));
        c
    }
    /// One whole reply, or "" if the connection ended.
    fn reply(&mut self) -> String {
        let mut all = String::new();
        loop {
            let mut line = String::new();
            if self.read.read_line(&mut line).unwrap_or(0) == 0 {
                return String::new();
            }
            all += &line;
            if line.as_bytes().get(3) == Some(&b' ') && line.as_bytes()[0].is_ascii_digit() {
                return all;
            }
        }
    }
    fn cmd(&mut self, line: &str) -> String {
        let _ = self.write.write_all(format!("{line}\r\n").as_bytes());
        self.reply().trim_end().to_string()
    }
    fn pasv(&mut self) -> TcpStream {
        let r = self.cmd("PASV");
        let inside = r.split(['(', ')']).nth(1).unwrap_or_else(|| panic!("{r}"));
        let v: Vec<u16> = inside.split(',').map(|x| x.parse().unwrap()).collect();
        let s = TcpStream::connect(("127.0.0.1", v[4] * 256 + v[5])).unwrap();
        s.set_read_timeout(Some(SECS)).unwrap();
        s
    }
    /// PASV, REST (if not 0), then the command, then the data. Gives the last reply.
    fn put(&mut self, command: &str, rest: u64, data: &[u8]) -> String {
        let mut d = self.pasv();
        if rest > 0 {
            assert!(self.cmd(&format!("REST {rest}")).starts_with("350"));
        }
        let first = self.cmd(command);
        if !first.starts_with("150") {
            return first;
        }
        let _ = d.write_all(data);
        let _ = d.shutdown(Shutdown::Write);
        // Not dropped before the reply, so that unread bytes cannot reset it.
        let r = self.reply().trim_end().to_string();
        drop(d);
        r
    }
    fn get(&mut self, command: &str, rest: u64) -> (Vec<u8>, String) {
        let mut d = self.pasv();
        if rest > 0 {
            assert!(self.cmd(&format!("REST {rest}")).starts_with("350"));
        }
        let first = self.cmd(command);
        let mut v = Vec::new();
        if !first.starts_with("150") {
            return (v, first);
        }
        let _ = d.read_to_end(&mut v);
        (v, self.reply().trim_end().to_string())
    }
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n as u64)
        .map(|i| (i.wrapping_mul(0x9E3779B97F4A7C15) >> 56) as u8)
        .collect()
}

/// (after a complete upload, after a broken data connection)
fn words(f: Flavor) -> (&'static str, &'static str) {
    match f {
        FtpSrv023 => ("226 Data transfer complete", "550 Connection reset by peer"),
        EtaHen25b => (
            "226 Closing data connection. Requested file action successful.",
            "426 Connection closed; transfer aborted.",
        ),
    }
}

#[test]
fn ftpsrv_reply_texts() {
    let h = server("texts", FtpSrv023);
    let mut c = Client::raw(h.port());
    let hello = c.reply();
    assert!(
        hello.starts_with("220-Welcome to ftpsrv.elf running on pid "),
        "{hello}"
    );
    assert!(
        hello.contains("220-Version: v0.23 ") && hello.ends_with("\r\n220 Service is ready\r\n")
    );
    fs::write(h.root().join("f"), b"abc").unwrap();
    for (say, hear) in [
        ("USER anonymous", "230 User logged in"),
        ("PASS x", "502 Command not recognized"),
        ("EPSV", "502 Command not recognized"),
        ("MDTM f", "502 Command not recognized"),
        ("SYST", "215 UNIX Type: L8"),
        ("type I", "200 Type set to I"),
        ("TYPE X", "501 Invalid argument to TYPE"),
        ("TYPE I", "200 Type set to I"),
        ("NOOP", "200 NOOP OK"),
        ("SIZE f", "213 3"),
        ("SIZE none", "550 No such file or directory"),
        ("SIZE", "501 Usage: SIZE <FILENAME>"),
        ("REST", "501 Usage: REST <OFFSET>"),
        ("REST 5", "350 REST OK"),
        ("MKD d", "226 Directory created"),
        ("MKD d", "550 File exists"),
        ("MKD x/y", "550 No such file or directory"),
        ("CWD f", "550 No such directory"),
        ("CWD d", "250 OK"),
        ("PWD", "257 \"//d\""),
        ("CDUP", "250 OK"),
        ("CDUP", "250 OK"),
        ("PWD", "257 \"/\""),
        ("RNFR f", "350 Awaiting new name"),
        ("RNTO d/g", "226 Path renamed"),
        ("RNFR f", "550 No such file or directory"),
        ("RMD d", "550 Directory not empty"),
        ("SITE CHMOD 777 d/g", "200 OK"),
        ("DELE d/g", "226 File deleted"),
        ("DELE d", "226 File deleted"),
        ("XSEM", "502 Command not implemented"),
        (
            "FEAT",
            "211-Features:\r\n MLSD\r\n KILL\r\n MTRW\r\n SELF\r\n211 End",
        ),
        ("STOR", "501 Usage: STOR <FILENAME>"),
        ("STOR nofolder/x", "550 No such file or directory"),
        ("PORT 1,2,3,4,5,6", "500 Illegal PORT command"),
        ("STOR nopasv", "150 Opening data transfer"),
    ] {
        assert_eq!(c.cmd(say), hear, "{say}");
    }
    assert_eq!(c.reply(), "550 Bad file descriptor\r\n");
    assert_eq!(c.cmd("QUIT"), "221 Goodbye");
    assert_eq!(c.reply(), "");
}

#[test]
fn etahen_reply_texts() {
    let h = server("texts", EtaHen25b);
    let mut c = Client::raw(h.port());
    assert_eq!(c.reply(), "220 FTP server 1.0A for PS5 by LM.\r\n");
    fs::write(h.root().join("f"), b"abc").unwrap();
    let gone = "550 Requested action not taken. File unavailable.";
    let ok = "250 Requested file action okay, completed.";
    let bad_arg = "501 Syntax error in arguments.";
    for (say, hear) in [
        ("USER anonymous", "230 User logged in, proceed."),
        ("USER", bad_arg),
        (
            "PASS x",
            "202 Command not implemented, superfluous at this site.",
        ),
        ("EPSV", "502 Command not implemented."),
        ("SYST", "215 UNIX Type: L8"),
        ("NOOP x", bad_arg),
        ("type i", "200 Command okay."),
        ("TYPE L 8", "200 Command okay."),
        ("TYPE X", "504 Command not implemented for that parameter."),
        ("SIZE f", "213 3"),
        ("SIZE none", gone),
        ("REST x", bad_arg),
        ("REST 5", "350 Resuming at 5."),
        ("MKD d", "257 \"/d\" created."),
        ("MKD d", gone),
        ("CWD d", ok),
        ("PWD", "257 \"/d\" is the current directory."),
        ("CWD ..", ok),
        ("CDUP", "200 Command okay."),
        (
            "RNFR f",
            "350 Requested file action pending further information.",
        ),
        ("RNTO /d/g", ok),
        ("RNFR f", gone),
        ("RMD d", "550 Directory not empty."),
        ("SITE CHMOD 777 d/g", ok),
        ("DELE d/g", ok),
        ("DELE d", gone),
        ("RMD d", ok),
        ("STOR nofolder/x", gone),
        (
            "STOR nopasv",
            "150 File status okay; about to open data connection.",
        ),
    ] {
        assert_eq!(c.cmd(say), hear, "{say}");
    }
    assert_eq!(c.reply(), "425 Can't open data connection.\r\n");
    let feat = c.cmd("FEAT");
    assert!(
        feat.starts_with("211-Extensions:\r\n MDTM\r\n MLST type*;size*;unique;modify*;"),
        "{feat}"
    );
    assert!(feat.contains("\r\n REST STREAM\r\n") && feat.ends_with("\r\n SIZE\r\n211 END"));
    assert_eq!(c.cmd("QUIT"), "221 Service closing control connection.");
    assert_eq!(c.reply(), "");
}

#[test]
fn upload_continue_and_read_back() {
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("continue", f);
        let data = bytes(300_000);
        let mut c = Client::new(&h);
        c.cmd("TYPE I");
        assert_eq!(c.put("STOR /a b.bin", 0, &data[..100_000]), words(f).0);
        assert_eq!(c.cmd("SIZE /a b.bin"), "213 100000");
        // REST + STOR, stepping back a little; then APPE.
        assert_eq!(
            c.put("STOR /a b.bin", 90_000, &data[90_000..200_000]),
            words(f).0
        );
        assert_eq!(c.put("APPE /a b.bin", 0, &data[200_000..]), words(f).0);
        assert!(fs::read(h.root().join("a b.bin")).unwrap() == data);
        let (tail, r) = c.get("RETR /a b.bin", 299_000);
        assert!(tail == data[299_000..] && r.starts_with("226"), "{r}");
        assert!(c.get("RETR /a b.bin", 0).0 == data);

        let n = h.counters();
        assert_eq!((n.bytes_received, n.bytes_sent), (310_000, 301_000));
        assert_eq!(
            (
                n.connections,
                n.data_connections,
                n.count("STOR"),
                n.count("REST")
            ),
            (1, 5, 2, 2)
        );
        let starts: Vec<_> = n
            .uploads
            .iter()
            .map(|u| (u.start, u.received, u.end))
            .collect();
        use UploadEnd::Complete as C;
        assert_eq!(
            starts,
            [(0, 100_000, C), (90_000, 110_000, C), (200_000, 100_000, C)]
        );
    }
}

#[test]
fn rest_details_differ() {
    // ftpsrv: REST lasts until the next transfer. The file is cut at the end of the stream.
    let h = server("rest", FtpSrv023);
    let file = h.root().join("f");
    fs::write(&file, b"0123456789").unwrap();
    let mut c = Client::new(&h);
    c.cmd("REST 4");
    c.cmd("NOOP");
    assert_eq!(c.put("STOR f", 0, b"ab"), words(FtpSrv023).0);
    assert_eq!(fs::read(&file).unwrap(), b"0123ab");
    // APPE uses the REST offset in place of the end.
    c.put("APPE f", 1, b"Z");
    assert_eq!(fs::read(&file).unwrap(), b"0Z");
    // Behind the end: a hole of zeros.
    c.put("STOR f", 4, b"x");
    assert_eq!(fs::read(&file).unwrap(), b"0Z\0\0x");
    c.cmd("TYPE A");
    assert_eq!(c.cmd("STOR f"), "504 STOR in ASCII mode is not supported");
    c.cmd("TYPE I");
    assert_eq!(c.get("RETR f", 9).1, "550 Input/output error");
    // One PASV serves for several transfers: the listening socket stays.
    let port = {
        let r = c.cmd("PASV");
        let v: Vec<u16> = r
            .split(['(', ')'])
            .nth(1)
            .unwrap()
            .split(',')
            .map(|x| x.parse().unwrap())
            .collect();
        v[4] * 256 + v[5]
    };
    for t in [b"one", b"two"] {
        assert!(c.cmd("STOR g").starts_with("150"));
        TcpStream::connect(("127.0.0.1", port))
            .unwrap()
            .write_all(t)
            .unwrap();
        assert_eq!(c.reply().trim_end(), words(FtpSrv023).0);
        assert_eq!(fs::read(h.root().join("g")).unwrap(), t);
    }

    // etaHEN: any other command forgets REST, and the file is cut at the start.
    let h = server("rest", EtaHen25b);
    let file = h.root().join("f");
    fs::write(&file, b"0123456789").unwrap();
    let mut c = Client::new(&h);
    assert_eq!(
        c.put("STOR f", 11, b"x"),
        "451 Requested action aborted. Local error in processing."
    );
    assert_eq!(fs::read(&file).unwrap(), b"0123456789");
    let mut d = c.pasv();
    c.cmd("REST 4");
    assert!(c.cmd("STOR f").starts_with("150"));
    assert_eq!(fs::metadata(&file).unwrap().len(), 4, "cut before any data");
    d.write_all(b"ab").unwrap();
    drop(d);
    c.reply();
    assert_eq!(fs::read(&file).unwrap(), b"0123ab");
    // APPE does not look at REST. ASCII mode makes no difference.
    c.cmd("TYPE A");
    c.put("APPE f", 1, b"\r\nZ");
    assert_eq!(fs::read(&file).unwrap(), b"0123ab\r\nZ");
    // PASV after REST: the whole file is lost.
    c.cmd("REST 4");
    c.put("STOR f", 0, b"!");
    assert_eq!(fs::read(&file).unwrap(), b"!");
    // One recv() is one command: two at once are not understood, and half a line ends it all.
    c.write.write_all(b"NOOP\r\nNOOP\r\n").unwrap();
    assert_eq!(c.reply(), "502 Command not implemented.\r\n");
    c.write.write_all(b"NOO").unwrap();
    assert_eq!(c.reply(), "500 Syntax error, command unrecognized.\r\n");
    assert_eq!(c.reply(), "");
}

#[test]
fn drops_keep_received_bytes() {
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("drops", f);
        let data = bytes(500_000);
        let path = h.root().join("f");
        h.add_fault(Fault::once(Trigger::UploadBytes(123_457), Action::DropData));
        let mut c = Client::new(&h);
        assert_eq!(c.put("STOR f", 0, &data), words(f).1);
        assert_eq!(c.cmd("SIZE f"), "213 123457");

        h.add_fault(Fault::once(
            Trigger::UploadBytes(100_000),
            Action::DropConnection,
        ));
        assert_eq!(c.put("STOR f", 123_457, &data[123_457..]), "");
        assert!(h.wait_idle(SECS));
        assert!(fs::read(&path).unwrap() == data[..223_457]);

        // Only the control connection breaks: all data arrives, but no answer does.
        h.add_fault(Fault::once(Trigger::UploadBytes(10), Action::DropControl));
        let mut c = Client::new(&h);
        assert_eq!(c.put("STOR f", 223_457, &data[223_457..]), "");
        assert!(h.wait_idle(SECS));
        assert!(fs::read(&path).unwrap() == data);
        use UploadEnd::*;
        let ends: Vec<_> = h.counters().uploads.iter().map(|u| u.end).collect();
        assert_eq!(ends, [Broken, Broken, Complete]);
        assert_eq!(h.counters().faults_fired, 3);
    }
}

#[test]
fn overwriting_a_longer_file() {
    // A broken upload over a longer file: ftpsrv cuts it at the end of what came, etaHEN at the start.
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("longer", f);
        let path = h.root().join("f");
        fs::write(&path, vec![7; 50_000]).unwrap();
        h.add_fault(Fault::once(
            Trigger::UploadBytes(1000),
            Action::DropConnection,
        ));
        Client::new(&h).put("STOR f", 0, &[1; 2000]);
        assert!(h.wait_idle(SECS));
        assert_eq!(fs::read(&path).unwrap(), vec![1; 1000]);
        // A killed server: on ftpsrv the old rest is still there, so SIZE is too high.
        fs::write(&path, vec![7; 50_000]).unwrap();
        h.add_fault(Fault::once(
            Trigger::UploadBytes(1000),
            Action::Restart(Duration::ZERO),
        ));
        Client::new(&h).put("STOR f", 0, &[1; 2000]);
        assert!(h.wait_for(SECS, |c| c.restarts == 1) && h.wait_idle(SECS));
        let left = fs::read(&path).unwrap();
        assert_eq!(left[..1000], [1; 1000]);
        assert_eq!(left.len(), if f == FtpSrv023 { 50_000 } else { 1000 });
        assert_eq!(h.counters().uploads[1].end, UploadEnd::Killed);
    }
}

#[test]
fn a_late_old_connection() {
    // The server does not notice that a client went away, and goes on when the client has
    // already finished the file over a new connection.
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("late", f);
        let data = bytes(200_000);
        h.add_fault(Fault::once(
            Trigger::UploadBytes(50_000),
            Action::Stall(None),
        ));
        let mut old = Client::new(&h);
        let mut d = old.pasv();
        old.cmd("STOR f");
        d.write_all(&data[..60_000]).unwrap();
        assert!(h.wait_for(SECS, |c| c.faults_fired == 1));
        d.shutdown(Shutdown::Write).unwrap();
        let mut new = Client::new(&h);
        assert_eq!(new.cmd("SIZE f"), "213 50000");
        assert_eq!(new.put("STOR f", 50_000, &data[50_000..]), words(f).0);
        assert!(fs::read(h.root().join("f")).unwrap() == data);
        h.release_stalls();
        assert_eq!(old.reply().trim_end(), words(f).0);
        let now = fs::read(h.root().join("f")).unwrap();
        // ftpsrv's ftruncate() at the end cuts the finished file. etaHEN has none.
        assert_eq!(now.len(), if f == FtpSrv023 { 60_000 } else { 200_000 });
        assert!(now[..] == data[..now.len()]);
    }
}

#[test]
fn stall_and_mute() {
    let h = server("stall", FtpSrv023);
    let mut c = Client::new(&h);
    h.add_fault(Fault::once(
        Trigger::Command("NOOP".into()),
        Action::Stall(Some(Duration::from_millis(300))),
    ));
    let t = Instant::now();
    assert_eq!(c.cmd("NOOP"), "200 NOOP OK");
    assert!(t.elapsed() >= Duration::from_millis(300));
    // The upload is taken to its end, but the answer never comes.
    h.add_fault(Fault::once(Trigger::UploadBytes(5), Action::Mute));
    let mut d = c.pasv();
    c.cmd("STOR f");
    d.write_all(&[1; 10]).unwrap();
    drop(d);
    assert!(h.wait_for(SECS, |c| {
        c.uploads
            .first()
            .is_some_and(|u| u.end == UploadEnd::Complete)
    }));
    c.read
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert_eq!(c.reply(), "");
    // Stalled for ever: stopping the server still works at once.
    h.add_fault(Fault::always(Trigger::Greeting, Action::Stall(None)));
    let _c = Client::raw(h.port());
    assert!(h.wait_for(SECS, |c| c.faults_fired == 3));
    let t = Instant::now();
    h.stop();
    assert!(t.elapsed() < Duration::from_secs(2));
}

#[test]
fn losses_and_wrong_sizes() {
    let h = server("loss", EtaHen25b);
    let path = h.root().join("f");
    let data = bytes(10_000);
    fs::write(&path, &data).unwrap();
    let mut c = Client::new(&h);
    h.add_fault(Fault::once(Trigger::SizeReported, Action::LoseTail(1000)));
    assert_eq!(c.cmd("SIZE f"), "213 10000");
    assert_eq!(c.cmd("SIZE f"), "213 9000");
    h.add_fault(Fault::once(Trigger::UploadAborted, Action::ZeroTail(100)));
    h.add_fault(Fault::once(Trigger::UploadBytes(500), Action::DropData));
    c.put("STOR f", 9000, &data[9000..]);
    let now = fs::read(&path).unwrap();
    assert!(now.len() == 9500 && now[..9400] == data[..9400] && now[9400..] == [0; 100]);
    let size = || Trigger::Command("SIZE".into());
    h.add_fault(Fault::once(size(), Action::SizeOffset(-500)).after(1));
    h.add_fault(Fault::once(size(), Action::SizeFixed(6_000_000_000)).after(2));
    let seen: Vec<_> = (0..4).map(|_| c.cmd("SIZE f")).collect();
    assert_eq!(seen, ["213 9500", "213 9000", "213 6000000000", "213 9500"]);
}

#[test]
fn full_disk_and_no_permission() {
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("full", f);
        h.configure(|c| c.disk_full_at = Some(20_000));
        let data = bytes(50_000);
        let mut c = Client::new(&h);
        let full = match f {
            FtpSrv023 => "550 No space left on device",
            EtaHen25b => "451 Requested action aborted. Local error in processing.",
        };
        assert_eq!(c.put("STOR f", 0, &data), full);
        assert!(h.counters().uploads[0].end == UploadEnd::DiskError);
        c.cmd("NOOP");
        let now = fs::read(h.root().join("f")).unwrap();
        assert!(now.len() <= 20_000 && now[..] == data[..now.len()]);
        // etaHEN keeps the part of the last buffer that still went in; ftpsrv cuts it off.
        if f == EtaHen25b {
            assert_eq!(now.len(), 20_000);
        }
        h.configure(|c| {
            c.disk_full_at = None;
            c.denied = vec!["/sys".into()];
        });
        assert_eq!(
            c.put("STOR f", now.len() as u64, &data[now.len()..]),
            words(f).0
        );
        assert!(fs::read(h.root().join("f")).unwrap() == data);
        let no = c.cmd("MKD /sys/x");
        assert!(
            no.contains(if f == FtpSrv023 {
                "550 Permission denied"
            } else {
                "550 Requested"
            }),
            "{no}"
        );
        assert_eq!(c.cmd("STOR /sys/x"), no);
    }
}

#[test]
fn logins_and_connection_limits() {
    let h = server("limits", FtpSrv023);
    h.configure(|c| c.login = Login::Refuse);
    let mut c = Client::new(&h);
    assert_eq!(c.cmd("USER a"), "530 Not logged in.");
    assert_eq!(c.cmd("PASV"), "530 Not logged in.");
    h.configure(|c| {
        c.login = Login::Password {
            user: "u".into(),
            pass: "p q".into(),
        }
    });
    assert!(c.cmd("USER u").starts_with("331"));
    assert!(c.cmd("PASS wrong").starts_with("530"));
    assert!(c.cmd("NOOP").starts_with("530"));
    assert!(c.cmd("PASS p q").starts_with("230"));
    assert!(c.cmd("NOOP").starts_with("200"));
    assert!(h.counters().commands.contains(&"PASS ***".to_string()));
    assert!(!h.counters().commands.iter().any(|c| c.contains("p q")));

    h.configure(|c| c.max_connections = Some(1));
    let mut second = Client::raw(h.port());
    assert!(second.reply().starts_with("421 "));
    assert_eq!(second.reply(), "");
    h.configure(|c| c.over_limit = OverLimit::Close);
    assert_eq!(Client::raw(h.port()).reply(), "");
    drop(c);
    assert!(h.wait_idle(SECS));
    let n = h.counters();
    assert_eq!(
        (n.connections, n.refused_connections, n.peak_connections),
        (3, 2, 1)
    );
    let _first = Client::new(&h);
    h.configure(|c| c.over_limit = OverLimit::NoGreeting);
    let mut quiet = Client::raw(h.port());
    quiet
        .read
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    assert_eq!(quiet.read.read(&mut [0]).unwrap_err().kind(), {
        if cfg!(windows) {
            std::io::ErrorKind::TimedOut
        } else {
            std::io::ErrorKind::WouldBlock
        }
    });
}

#[test]
fn rest_switches_pasv_address_and_replies() {
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("switches", f);
        fs::write(h.root().join("f"), b"012345").unwrap();
        let mut c = Client::new(&h);
        h.configure(|c| c.rest = RestMode::Refused);
        assert!(c.cmd("REST 3").starts_with("502 "));
        h.configure(|c| c.rest = RestMode::IgnoredByRetr);
        assert_eq!(c.get("RETR f", 3).0, b"012345");
        h.configure(|c| c.rest = RestMode::IgnoredByStor);
        c.put("STOR f", 3, b"ab");
        assert_eq!(fs::read(h.root().join("f")).unwrap(), b"ab");
        h.configure(|c| c.pasv_address = Some([10, 1, 2, 3]));
        assert!(
            c.cmd("PASV")
                .starts_with("227 Entering Passive Mode (10,1,2,3,")
        );
        h.add_fault("cmd:pasv=reply:425 no".parse().unwrap());
        assert_eq!(c.cmd("PASV"), "425 no");
    }
}

#[test]
fn restart_keeps_files_and_port() {
    let h = server("restart", EtaHen25b);
    let mut c = Client::new(&h);
    c.put("STOR f", 0, b"abc");
    h.restart(Duration::from_millis(100));
    assert_eq!(c.cmd("NOOP"), "");
    let mut c = Client::new(&h);
    assert_eq!(c.cmd("SIZE f"), "213 3");
    assert_eq!(h.counters().restarts, 1);
}

#[test]
fn listings() {
    let h = server("list", FtpSrv023);
    fs::create_dir(h.root().join("d")).unwrap();
    fs::write(h.root().join("d/a file"), b"12345").unwrap();
    let mut c = Client::new(&h);
    // MLSD takes no notice of its argument.
    let (v, _) = c.get("MLSD /d", 0);
    assert!(
        String::from_utf8(v)
            .unwrap()
            .contains("type=dir;size=0;modify=")
    );
    c.cmd("CWD /d");
    let (v, r) = c.get("MLSD", 0);
    let v = String::from_utf8(v).unwrap();
    assert!(
        v.contains("type=file;size=5;modify=20") && v.contains("; a file\r\n"),
        "{v}"
    );
    assert_eq!(r, "226 Transfer complete");
    let v = String::from_utf8(c.get("LIST /d", 0).0).unwrap();
    assert!(
        v.contains("-rwxrwxrwx 1 0 0 5 ") && v.contains(" a file\r\n"),
        "{v}"
    );

    let h = server("list", EtaHen25b);
    fs::create_dir(h.root().join("d")).unwrap();
    fs::write(h.root().join("d/a file"), b"12345").unwrap();
    let mut c = Client::new(&h);
    let v = String::from_utf8(c.get("MLSD /d", 0).0).unwrap();
    assert!(
        v.contains("type=cdir;") && v.contains("type=file;size=5;modify=20"),
        "{v}"
    );
    assert_eq!(c.get("NLST /d", 0).0, b"a file\r\n");
    let v = String::from_utf8(c.get("LIST /d", 0).0).unwrap();
    assert!(v.contains("-rwxrwxrwx 1 0 0 5 "), "{v}");
}

/// A SELF file with one program header: 32 bytes head, one entry, ELF header, program header.
fn self_file(magic: u32, elf_size: u64, whole: usize) -> Vec<u8> {
    let mut b = vec![0; whole];
    b[..4].copy_from_slice(&magic.to_le_bytes());
    b[24] = 1;
    b[64..68].copy_from_slice(b"\x7fELF");
    b[96] = 64; // e_phoff
    b[120] = 1; // e_phnum
    b[128 + 8..128 + 16].copy_from_slice(&(elf_size - 100).to_le_bytes()); // p_offset
    b[128 + 32..128 + 40].copy_from_slice(&100u64.to_le_bytes()); // p_filesz
    b
}

#[test]
fn executables_look_different() {
    let ps5 = self_file(0xEEF51454, 777, 1000);
    // ftpsrv: SIZE and RETR are about the ELF inside until "SELF" switches that off.
    let h = server("self", FtpSrv023);
    let mut c = Client::new(&h);
    assert_eq!(c.put("STOR eboot.bin", 0, &ps5), words(FtpSrv023).0);
    assert!(
        fs::read(h.root().join("eboot.bin")).unwrap() == ps5,
        "stored as sent"
    );
    assert_eq!(c.cmd("SIZE eboot.bin"), "213 777");
    let mut d = c.pasv();
    assert_eq!(
        c.cmd("RETR eboot.bin").lines().next(),
        Some("150-Extracting ELF...")
    );
    let mut v = Vec::new();
    d.read_to_end(&mut v).unwrap();
    assert_eq!((v.len(), &v[..4]), (777, &b"\x7fELF"[..]));
    c.reply();
    // APPE uses the real size (stat, cmd.c:904), not the one from SIZE.
    c.put("APPE eboot.bin", 0, b"end");
    assert_eq!(c.cmd("SELF"), "226 SELF transfer mode disabled");
    assert_eq!(c.cmd("SIZE eboot.bin"), "213 1003");
    assert!(c.get("RETR eboot.bin", 0).0[..1000] == ps5);

    // etaHEN: SIZE is right, but RETR sends something else.
    let h = server("self", EtaHen25b);
    let mut c = Client::new(&h);
    c.put("STOR eboot.bin", 0, &ps5);
    assert_eq!(c.cmd("SIZE eboot.bin"), "213 1000");
    assert!(c.get("RETR eboot.bin", 0).0 != ps5);
    h.configure(|c| c.etahen_old_firmware = true);
    assert_eq!(c.cmd("SIZE eboot.bin"), "213 777");
    c.put("STOR main.jsbundle", 0, b"x");
    assert!(c.cmd("SIZE main.jsbundle").starts_with("451"));
}

#[test]
fn more_than_4_gib() {
    let big = 5 << 30;
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("big", f);
        let path = h.root().join("f");
        fs::write(&path, b"").unwrap();
        make_sparse(&path).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(big)
            .unwrap();
        let mut c = Client::new(&h);
        assert_eq!(c.cmd("SIZE f"), format!("213 {big}"));
        assert_eq!(c.put("STOR f", big, b"tail"), words(f).0);
        assert_eq!(c.cmd("SIZE f"), format!("213 {}", big + 4));
        assert_eq!(c.get("RETR f", big - 1).0, b"\0tail");
        fs::remove_file(&path).unwrap();
    }
}

/// etaHEN keeps the result of lseek() in an `int`: ftp.c:1005 and 1721.
#[test]
fn etahen_offsets_that_look_negative() {
    let at = 3 << 30;
    for f in [FtpSrv023, EtaHen25b] {
        let h = server("negative", f);
        let path = h.root().join("f");
        fs::write(&path, b"").unwrap();
        make_sparse(&path).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_len(at + 10).unwrap();
        drop(file);
        let mut c = Client::new(&h);
        let (got, reply) = c.get("RETR f", at);
        if f == FtpSrv023 {
            assert_eq!(got.len(), 10);
            assert_eq!(c.put("STOR f", at, b"abc"), words(f).0);
        } else {
            assert!(got.is_empty() && reply.starts_with("550"), "{reply}");
            assert!(c.put("STOR f", at, b"abc").starts_with("451"));
            // It was cut all the same.
            assert_eq!(c.cmd("SIZE f"), format!("213 {at}"));
            assert_eq!(c.put("APPE f", 0, b"abc"), words(f).0);
        }
        assert_eq!(c.cmd("SIZE f"), format!("213 {}", at + 3));
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn throttle_and_many_at_once() {
    let h = server("many", FtpSrv023);
    h.configure(|c| c.throttle = Some(400_000));
    let data = bytes(100_000);
    let t = Instant::now();
    std::thread::scope(|s| {
        for i in 0..4 {
            let (h, data) = (&h, &data);
            s.spawn(move || {
                let r = Client::new(h).put(&format!("STOR f{i}"), 0, data);
                assert_eq!(r, words(FtpSrv023).0);
            });
        }
    });
    assert!(
        t.elapsed() >= Duration::from_millis(240),
        "{:?}",
        t.elapsed()
    );
    for i in 0..4 {
        assert!(fs::read(h.root().join(format!("f{i}"))).unwrap() == data);
    }
    assert_eq!(h.counters().bytes_received, 400_000);
}

#[test]
fn idle_control_connections() {
    let h = server("idle", EtaHen25b);
    h.configure(|c| c.control_idle = Some(Duration::from_millis(150)));
    let mut c = Client::new(&h);
    let t = Instant::now();
    assert_eq!(c.reply(), "");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn paths_cannot_leave_the_root() {
    let h = server("inside", FtpSrv023);
    let outside = h.root().parent().unwrap().join("outside-marker");
    let mut c = Client::new(&h);
    c.put("STOR /../outside-marker", 0, b"x");
    assert!(h.root().join("outside-marker").exists() && !outside.exists());
    assert_eq!(c.cmd("STOR C:/x"), "550 Invalid argument");
    assert_eq!(c.cmd("STOR ..\\x"), "550 Invalid argument");
    c.cmd("PORT 127,0,0,1,0,9");
}

#[test]
fn fault_texts() {
    let f = |s: &str| s.parse::<Fault>();
    assert_eq!(
        f("up:7=drop"),
        Ok(Fault::once(Trigger::UploadBytes(7), Action::DropConnection))
    );
    assert_eq!(
        f("*cmd:user=reply:530 a:b=c"),
        Ok(Fault::always(
            Trigger::Command("USER".into()),
            Action::Reply("530 a:b=c".into())
        ))
    );
    assert_eq!(
        f("cmd:SIZE=size-offset:-5").unwrap().action,
        Action::SizeOffset(-5)
    );
    for bad in [
        "",
        "up=drop",
        "up:1=lose:5",
        "size=drop",
        "cmd:STOR=size:1",
        "down:x=drop",
        "up:1=nope",
    ] {
        assert!(f(bad).is_err(), "{bad}");
    }
}
