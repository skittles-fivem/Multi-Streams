//! etaHEN 2.5B (commit 5061a85). Line numbers are those of `Source Code/util/source/ftp.c`.

use crate::ftp::conn::{Conn, End, Gone, Res};
use crate::ftp::store::{self, Date, ENOTEMPTY, Errno};
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

// 56-108
const RC_150: &str = "150 File status okay; about to open data connection.\r\n";
const RC_200: &str = "200 Command okay.\r\n";
const RC_202: &str = "202 Command not implemented, superfluous at this site.\r\n";
const RC_221: &str = "221 Service closing control connection.\r\n";
const RC_226: &str = "226 Closing data connection. Requested file action successful.\r\n";
const RC_230: &str = "230 User logged in, proceed.\r\n";
const RC_250: &str = "250 Requested file action okay, completed.\r\n";
const RC_350: &str = "350 Requested file action pending further information.\r\n";
const RC_425: &str = "425 Can't open data connection.\r\n";
const RC_426: &str = "426 Connection closed; transfer aborted.\r\n";
const RC_451: &str = "451 Requested action aborted. Local error in processing.\r\n";
const RC_500: &str = "500 Syntax error, command unrecognized.\r\n";
const RC_501: &str = "501 Syntax error in arguments.\r\n";
const RC_502: &str = "502 Command not implemented.\r\n";
const RC_504: &str = "504 Command not implemented for that parameter.\r\n";
const RC_550: &str = "550 Requested action not taken. File unavailable.\r\n";
const RC_553: &str = "553 Requested file action aborted. File name not allowed.\r\n";

/// 44
const BUFFER: usize = 8192;
/// 42: PATH_MAX + 255, less one for the zero at the end
const LINE: usize = 1024 + 255 - 1;

struct Client {
    cwd: String,
    rename: String,
    restore: i64,
    /// type, size, unique, modify, unix.owner, unix.group, unix.mode (2420)
    facts: [bool; 7],
}
const FACTS: [&str; 7] = [
    "type",
    "size",
    "unique",
    "modify",
    "unix.owner",
    "unix.group",
    "unix.mode",
];

#[derive(PartialEq)]
enum Args {
    None,
    Required,
    Optional,
}

/// 2098
fn args_of(name: &str) -> Option<Args> {
    Some(match name {
        "CDUP" | "FEAT" | "NOOP" | "PASV" | "PWD" | "QUIT" | "SYST" | "KILL" | "SHUTDOWN" => {
            Args::None
        }
        "LIST" | "MLSD" | "MLST" | "NLST" => Args::Optional,
        "APPE" | "CWD" | "DELE" | "MDTM" | "MKD" | "MODE" | "OPTS" | "PASS" | "PORT" | "REST"
        | "RETR" | "RMD" | "RNFR" | "RNTO" | "SIZE" | "STOR" | "STRU" | "TYPE" | "USER"
        | "SITE" => Args::Required,
        _ => return None,
    })
}

/// 2246
pub fn run(c: &mut Conn, greet: bool) -> Res {
    let mut cl = Client {
        cwd: "/".into(),
        rename: String::new(),
        restore: 0,
        facts: [true, true, false, true, true, true, true],
    };
    let mut login = (String::new(), false);
    if greet {
        c.say("220 FTP server 1.0A for PS5 by LM.\r\n")?;
    }
    while !c.is_cut() {
        let mut buf = [0; LINE];
        // Whatever one recv() gives is taken as one command (2259).
        let n = c.read_ctrl(&mut buf, c.idle_limit())?;
        // C strings end at the first zero.
        let text = &buf[..buf[..n].iter().position(|b| *b == 0).unwrap_or(n)];
        let Some(end) = text.iter().rposition(|b| *b == b'\n') else {
            c.say(RC_500)?;
            return Err(Gone);
        };
        let text = text[..end].strip_suffix(b"\r").unwrap_or(&text[..end]);
        let text = String::from_utf8_lossy(text).into_owned();
        let (name, arg) = text.split_once(' ').unwrap_or((&text, ""));
        let name = name.to_ascii_uppercase(); // strcasecmp, 2153
        if !c.before(&name, arg, RC_502)? || !c.login(&mut login, &name, arg)? {
            continue;
        }
        let ok = match args_of(&name) {
            None => {
                c.say(RC_502)?;
                continue; // 2176: does not touch the restore point
            }
            Some(Args::None) => arg.is_empty(),
            Some(Args::Required) => !arg.is_empty(),
            Some(Args::Optional) => true,
        };
        if !ok {
            c.say(RC_501)?;
            continue; // 2156, 2162: nor does this
        }
        execute(c, &mut cl, &name, arg)?;
        // 2168: any command but REST forgets the restore point. So PASV has to come BEFORE REST.
        if name != "REST" {
            cl.restore = 0;
        }
    }
    Ok(())
}

impl Client {
    /// 826
    fn path(&self, arg: &str) -> Result<String, Errno> {
        let p = if arg.is_empty() {
            self.cwd.clone()
        } else if arg.starts_with('/') {
            arg.into()
        } else {
            format!(
                "{}{}{arg}",
                self.cwd,
                if self.cwd.len() == 1 { "" } else { "/" }
            )
        };
        if p.len() + 1 > 1024 {
            Err(store::ENAMETOOLONG)
        } else {
            Ok(p)
        }
    }
}

/// 950: false if it cannot be done.
fn dir_up(cl: &mut Client) -> bool {
    match cl.cwd.rfind('/') {
        None => return false,
        Some(0) => cl.cwd = "/".into(),
        Some(n) => cl.cwd.truncate(n),
    }
    true
}

/// 535: these files are run through the console's decryption, which refuses anything else.
fn is_bundle(path: &str) -> bool {
    path.contains(".ps.bundle") || path.contains(".jsbundle")
}

fn execute(c: &mut Conn, cl: &mut Client, name: &str, arg: &str) -> Res {
    let answer =
        |c: &mut Conn, r: Result<(), Errno>, ok: &str| c.say(if r.is_ok() { ok } else { RC_550 });
    let find = |c: &Conn, cl: &Client| {
        let ftp = cl.path(arg)?;
        let p = c.local(&ftp)?;
        Ok::<_, Errno>((fs::metadata(&p)?, p, ftp))
    };
    match name {
        // 1070: always at the real end of the file; REST has no effect on it.
        "APPE" => {
            cl.restore = -1;
            receive(c, cl, arg)
        }
        "STOR" => {
            cl.restore = c.offset(cl.restore, true);
            receive(c, cl, arg)
        }
        "CDUP" => {
            let ok = dir_up(cl);
            c.say(if ok { RC_200 } else { RC_550 })
        }
        "CWD" if arg == ".." => {
            let ok = dir_up(cl);
            c.say(if ok { RC_250 } else { RC_550 })
        }
        // 1111: only looks whether it exists; a file will do.
        "CWD" => {
            let arg = if arg == "." { "" } else { arg };
            let r = cl
                .path(arg)
                .and_then(|f| fs::metadata(c.local(&f)?).map(|_| f).map_err(Into::into));
            match r {
                Ok(f) => {
                    cl.cwd = f;
                    c.say(RC_250)
                }
                Err(_) => c.say(RC_550),
            }
        }
        "DELE" => {
            let r = cl
                .path(arg)
                .and_then(|f| Ok(fs::remove_file(c.local_for_change(&f)?)?));
            answer(c, r, RC_250)
        }
        // 1142
        "FEAT" => {
            let facts: String = FACTS
                .iter()
                .zip(cl.facts)
                .map(|(n, on)| format!("{n}{};", if on { "*" } else { "" }))
                .collect();
            for line in [
                "211-Extensions:",
                " MDTM",
                &format!(" MLST {facts}"),
                " REST STREAM",
                " SITE CHMOD",
                " SITE UMASK",
                " SIZE",
                "211 END",
            ] {
                c.say(&format!("{line}\r\n"))?;
            }
            Ok(())
        }
        // 1292
        "LIST" => match find(c, cl) {
            Ok((m, p, ftp)) => list(c, &p, &m, &ftp),
            Err(_) if arg == "-a" => {
                match c.local(&cl.cwd).and_then(|p| Ok((fs::metadata(&p)?, p))) {
                    Ok((m, p)) => list(c, &p, &m, &cl.cwd),
                    Err(_) => Ok(()), // 1248: no answer at all
                }
            }
            Err(_) => c.say(RC_550),
        },
        "MDTM" => match find(c, cl) {
            Ok((m, ..)) => c.say(&format!("213 {}\r\n", store::modified(&m).digits())),
            Err(_) => c.say(RC_550),
        },
        // 1361, 1461
        "MLSD" | "NLST" => {
            let Ok((m, p, _)) = find(c, cl) else {
                return c.say(RC_550);
            };
            if !m.is_dir() {
                return c.say("501 Argument is not a directory.\r\n");
            }
            let Ok(mut names) = store::names(&p) else {
                return c.say(RC_451);
            };
            c.say(RC_150)?;
            if open(c)?.is_err() {
                return c.say(RC_425);
            }
            if name == "NLST" {
                names.drain(..2);
                names.sort_by_key(|n| n.to_lowercase());
                for n in names {
                    let _ = c.send_data(format!("{n}\r\n").as_bytes());
                }
            } else {
                for n in names {
                    let Ok(m) = fs::metadata(p.join(&n)) else {
                        continue;
                    };
                    let line = format!("{} {n}\r\n", facts(cl, &m, &n));
                    let _ = c.send_data(line.as_bytes());
                }
            }
            // 1403: the reply comes before the data connection is closed.
            let r = c.say(RC_226);
            close(c);
            r
        }
        "MLST" => match find(c, cl) {
            Ok((m, ..)) => {
                let shown = if arg.is_empty() {
                    cl.cwd.clone()
                } else {
                    arg.into()
                };
                c.say(&format!("250-Listing {shown}\r\n"))?;
                c.say(&format!(" {} {shown}\r\n", facts(cl, &m, &shown)))?;
                c.say(RC_250)
            }
            Err(_) => c.say(RC_550),
        },
        // 1338
        "MKD" => {
            let Ok(ftp) = cl.path(arg) else {
                return c.say(RC_553);
            };
            match c
                .local_for_change(&ftp)
                .and_then(|p| Ok(fs::create_dir(p)?))
            {
                Ok(()) => c.say(&format!(
                    "257 \"{}\" created.\r\n",
                    ftp.replace('"', "\"\"")
                )),
                Err(_) => c.say(RC_550),
            }
        }
        "MODE" => c.say(if arg.starts_with(['S', 's']) {
            RC_200
        } else {
            RC_504
        }),
        "STRU" => c.say(if arg.starts_with(['F', 'f']) {
            RC_200
        } else {
            RC_504
        }),
        "NOOP" => c.say(RC_200),
        // 1546
        "OPTS" => {
            let Some(rest) = arg.strip_prefix("MLST") else {
                return c.say(RC_504);
            };
            let rest = rest.split_once(' ').map_or("", |x| x.1).to_lowercase();
            let mut reply = String::new();
            for (n, on) in FACTS.iter().zip(&mut cl.facts) {
                *on = rest.contains(&format!("{n};"));
                if *on {
                    reply += &format!("{n};");
                }
            }
            c.say(&format!("200 MLST OPTS {reply}\r\n"))
        }
        "PASS" | "KILL" => c.say(RC_202),
        // 1610
        "PASV" => {
            close(c);
            match c.listen_passive() {
                Ok(a) => c.say(&format!("227 Entering Passive Mode ({a}).\r\n")),
                Err(_) => c.say(RC_451),
            }
        }
        "PORT" => match Conn::parse_port(arg) {
            Some(to) => {
                c.passive = None;
                c.active = Some(to);
                c.say(RC_200)
            }
            None => c.say(RC_501),
        },
        "PWD" => {
            let text = format!(
                "257 \"{}\" is the current directory.\r\n",
                cl.cwd.replace('"', "\"\"")
            );
            c.say(&text)
        }
        "QUIT" => {
            c.say(RC_221)?;
            Err(Gone)
        }
        // 1717
        "REST" => {
            let digits = arg.trim_start().trim_start_matches(['-', '+']);
            if !digits.starts_with(|d: char| d.is_ascii_digit()) {
                return c.say(RC_501);
            }
            cl.restore = crate::ftp::ftpsrv::atol(arg);
            c.say(&format!("350 Resuming at {}.\r\n", cl.restore))
        }
        "RETR" => retr(c, cl, arg),
        "RMD" => {
            let r = cl
                .path(arg)
                .and_then(|f| Ok(fs::remove_dir(c.local_for_change(&f)?)?));
            match r {
                Err(ENOTEMPTY) => c.say("550 Directory not empty.\r\n"),
                r => answer(c, r, RC_250),
            }
        }
        "RNFR" => match find(c, cl) {
            Ok((.., ftp)) => {
                cl.rename = ftp;
                c.say(RC_350)
            }
            Err(_) => c.say(RC_550),
        },
        "RNTO" => {
            let Ok(to) = cl.path(arg) else {
                return c.say(RC_553);
            };
            let r = if cl.rename.is_empty() {
                Err(store::ENOENT)
            } else {
                (|| {
                    Ok(fs::rename(
                        c.local_for_change(&cl.rename)?,
                        c.local_for_change(&to)?,
                    )?)
                })()
            };
            answer(c, r, RC_250)
        }
        // 1884
        "SIZE" => {
            let Ok((m, p, ftp)) = find(c, cl) else {
                return c.say(RC_550);
            };
            if c.srv.cfg(|c| c.etahen_old_firmware) && store::etahen_is_self(&p) {
                // The size after decryption. A stand-in: the size of the ELF inside.
                return match store::ftpsrv_elf_size(&p) {
                    0 => c.say(RC_451),
                    n => c.say_size(&p, n),
                };
            }
            if is_bundle(&ftp) {
                return c.say(RC_451);
            }
            c.say_size(&p, m.len())
        }
        "SYST" => c.say("215 UNIX Type: L8\r\n"),
        // 1953
        "TYPE" => {
            let ok = ["a", "i", "a n", "l 8"]
                .iter()
                .any(|t| arg.eq_ignore_ascii_case(t));
            c.say(if ok { RC_200 } else { RC_504 })
        }
        "USER" => c.say(RC_230),
        // 2059
        "SITE" => {
            let (sub, rest) = arg.split_once(' ').unwrap_or((arg, ""));
            let octal = |s: &str| s.len() <= 4 && s.bytes().all(|b| (b'0'..b'8').contains(&b));
            match sub.to_ascii_uppercase().as_str() {
                "CHMOD" => match rest.split_once(' ') {
                    Some((mode, file)) if octal(mode) => {
                        let r = cl
                            .path(file)
                            .and_then(|f| Ok(fs::metadata(c.local_for_change(&f)?)?));
                        c.say(if r.is_ok() { RC_250 } else { RC_451 })
                    }
                    _ => c.say(RC_501),
                },
                "UMASK" if !rest.is_empty() && octal(rest) => c.say(RC_200),
                "UMASK" => c.say(RC_501),
                _ => c.say(RC_504),
            }
        }
        // 2082: only sets a flag that nothing waits for.
        "SHUTDOWN" => c.say("200 Shutting down...\r\n"),
        _ => c.say(RC_502),
    }
}

/// 750
fn open(c: &mut Conn) -> Result<Result<(), Errno>, Gone> {
    c.open_data()
}

/// 769: closes the listening socket too, so each transfer needs a PASV of its own.
fn close(c: &mut Conn) {
    c.close_data();
    c.passive = None;
    c.active = None;
}

/// Whether a file position is still not negative after being stored in a C `int`.
fn fits_int(position: u64) -> bool {
    position as u32 as i32 >= 0
}

/// 994
fn receive(c: &mut Conn, cl: &Client, arg: &str) -> Res {
    let Ok(ftp) = cl.path(arg) else {
        return c.say(RC_553);
    };
    // An existing file is emptied here, before the data connection is even open (1000).
    let opened = c
        .local_for_change(&ftp)
        .and_then(|p| Ok((c.open_for_write(&p, cl.restore == 0, cl.restore == -1)?, p)));
    let Ok((mut file, path)) = opened else {
        return c.say(RC_550);
    };
    if cl.restore > 0 {
        let at = cl.restore as u64;
        // 1011: a point behind the end is refused; else the file is cut there at once. Then the
        // new position goes through an `int`: with bit 31 set it looks like an error.
        let ok = file.metadata().is_ok_and(|m| at <= m.len())
            && file.set_len(at).is_ok()
            && file.seek(SeekFrom::End(0)).is_ok_and(fits_int);
        if !ok {
            drop(file);
            return c.say(RC_451);
        }
    }
    let _ = c.say(RC_150);
    if open(c)?.is_err() {
        drop(file);
        return c.say(RC_425);
    }
    let (_, end) = c.receive(&ftp, &mut file, BUFFER, cl.restore == -1)?;
    drop(file); // no ftruncate() at the end, unlike ftpsrv
    if !matches!(end, End::Eof) {
        c.upload_aborted(&path);
    }
    close(c);
    c.say(match end {
        End::Eof => RC_226,
        // 1042: a full disk gives the general 451. The 452 at 1059 is only for errors of recv().
        End::Disk(_) => RC_451,
        End::Net(_) => RC_426,
    })
}

/// 1788, 1731
fn retr(c: &mut Conn, cl: &Client, arg: &str) -> Res {
    let restore = c.offset(cl.restore, false);
    let Ok(ftp) = cl.path(arg) else {
        return c.say(RC_550);
    };
    let Ok(path) = c.local(&ftp) else {
        return c.say(RC_550);
    };
    let is_self = store::etahen_is_self(&path);
    if is_bundle(&ftp) || is_self && ftp.contains("safemode.elf") {
        return c.say(RC_451);
    }
    let opened = File::open(&path).and_then(|mut f| {
        if restore > 0 {
            // 1732: `int ret` again.
            if !fits_int(f.seek(SeekFrom::Start(restore as u64))?) {
                return Err(std::io::Error::other("looks negative"));
            }
        }
        Ok(f)
    });
    let Ok(mut file) = opened else {
        return c.say(RC_550);
    };
    let _ = c.say(RC_150);
    if open(c)?.is_err() {
        return c.say(RC_425);
    }
    let (_, end) = if is_self {
        // The console sends the decrypted file. A stand-in that differs from what is stored.
        c.transmit(&mut Changed(&mut file, restore == 0), u64::MAX)?
    } else {
        c.transmit(&mut file, u64::MAX)?
    };
    close(c);
    c.say(match end {
        End::Eof => RC_226,
        End::Net(_) => RC_426,
        End::Disk(_) => RC_451,
    })
}

struct Changed<'a>(&'a mut File, bool);
impl Read for Changed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        buf[..n].iter_mut().for_each(|b| *b = !*b);
        // What it decrypts to is an ELF file. (For multi-streams-ftp, which knows it by that.)
        if self.1 {
            self.1 = false;
            let head = n.min(4);
            buf[..head].copy_from_slice(&b"\x7fELF"[..head]);
        }
        Ok(n)
    }
}

/// 876
fn facts(cl: &Client, m: &Metadata, name: &str) -> String {
    let kind = match (m.is_dir(), name) {
        (true, ".") => "cdir",
        (true, "..") => "pdir",
        (true, _) => "dir",
        _ => "file",
    };
    let size = if m.is_dir() { 0 } else { m.len() };
    let values = [
        kind.into(),
        size.to_string(),
        "1-1".into(),
        store::modified(m).digits(),
        "0".into(),
        "0".into(),
        "0777".into(),
    ];
    let on = FACTS.iter().zip(values).zip(cl.facts).filter(|x| x.1);
    on.map(|((n, v), _)| format!("{n}={v};")).collect()
}

/// 1240
fn list(c: &mut Conn, path: &Path, m: &Metadata, ftp: &str) -> Res {
    let names = if m.is_dir() {
        store::names(path)
    } else {
        Ok(vec![])
    };
    let Ok(names) = names else {
        return c.say(RC_550);
    };
    let _ = c.say(RC_150);
    if open(c)?.is_err() {
        return c.say(RC_425);
    }
    let year = store::date(std::time::SystemTime::now()).year;
    let mut out = Vec::new();
    let mut item = |m: &Metadata, name: &str| {
        let t: Date = store::modified(m);
        // 1174: for an older file it prints this year, not that of the file.
        let when = if t.year == year {
            format!("{:02}:{:02}", t.hour, t.min)
        } else {
            year.to_string()
        };
        let (kind, size) = if m.is_dir() { ('d', 0) } else { ('-', m.len()) };
        let _ = write!(
            out,
            "{kind}rwxrwxrwx 1 0 0 {size} {} {:2} {when} {name}\r\n",
            t.month_name(),
            t.day
        );
    };
    if m.is_dir() {
        for n in names {
            if let Ok(m) = fs::metadata(path.join(&n)) {
                item(&m, &n);
            }
        }
    } else {
        item(m, ftp);
    }
    let _ = c.send_data(&out);
    let r = c.say(RC_226);
    close(c);
    r
}
