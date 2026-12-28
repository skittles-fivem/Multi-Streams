//! ftpsrv v0.23 (commit 3d0cc86). Line numbers are those of `cmd.c` unless another file is named.

use crate::ftp::conn::{Conn, End, Gone, Res, seek};
use crate::ftp::store::{self, EIO, Errno};
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

const UNKNOWN: &str = "502 Command not recognized\r\n";
/// `io.h:25`
const BUFFER: usize = 0x100000;

struct Env {
    cwd: String,
    kind: u8,
    self2elf: bool,
    offset: i64,
    rename: String,
}

/// `srv.c:181`, `srv.c:204`
pub fn run(c: &mut Conn, greet: bool) -> Res {
    let mut env = Env {
        cwd: "/".into(),
        kind: b'I',
        self2elf: true, // srv.c:218
        offset: 0,
        rename: String::new(),
    };
    let mut login = (String::new(), false);
    if greet {
        c.say(&format!(
            "220-Welcome to ftpsrv.elf running on pid {}\r\n\
             220-Version: v0.23 (built Jan  1 2026 00:00:00)\r\n\
             220 Service is ready\r\n",
            std::process::id()
        ))?;
    }
    while !c.is_cut() {
        let line = read_line(c)?;
        // srv.c:243
        let cmd = match line.get(..5) {
            Some(p) if p.eq_ignore_ascii_case("SITE ") => &line[5..],
            _ => &line[..],
        };
        let (name, arg) = cmd.split_once(' ').unwrap_or((cmd, ""));
        let name = name.to_ascii_uppercase(); // strcasecmp, srv.c:167
        if c.before(&name, arg, UNKNOWN)? && c.login(&mut login, &name, arg)? {
            execute(c, &mut env, &name, arg)?;
        }
    }
    Ok(())
}

/// `srv.c:103`: one byte at a time; a CR ends the text, an LF ends the line.
fn read_line(c: &Conn) -> Result<String, Gone> {
    let mut buf: Vec<u8> = Vec::new();
    let mut position = 0;
    let mut b = [0];
    loop {
        c.read_ctrl(&mut b, c.idle_limit())?;
        if b[0] == b'\n' {
            let end = buf.iter().position(|x| *x == 0).unwrap_or(buf.len());
            return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
        }
        let byte = if b[0] == b'\r' { 0 } else { b[0] };
        if position < buf.len() {
            buf[position] = byte;
        } else {
            buf.push(byte);
        }
        position = if b[0] == b'\r' { 0 } else { position + 1 };
    }
}

/// 181
fn perror(c: &mut Conn, e: Errno) -> Res {
    c.say(&format!("550 {}\r\n", e.0))
}

/// 196
fn abspath(env: &Env, path: &str) -> String {
    if path.starts_with('/') {
        path.into()
    } else {
        format!("{}/{path}", env.cwd)
    }
}

/// As C's `atol`.
pub fn atol(s: &str) -> i64 {
    let s = s.trim_start();
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let n = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i64, |n, d| {
            n.saturating_mul(10).saturating_add((d - b'0') as i64)
        });
    if neg { -n } else { n }
}

fn execute(c: &mut Conn, env: &mut Env, name: &str, arg: &str) -> Res {
    let usage = |c: &mut Conn, what: &str| c.say(&format!("501 Usage: {what}\r\n"));
    match name {
        "APPE" if arg.is_empty() => usage(c, "APPE <FILENAME>"),
        // 894
        "APPE" => {
            if env.offset == 0 {
                match c
                    .local(&abspath(env, arg))
                    .and_then(|p| Ok(fs::metadata(p)?))
                {
                    Ok(m) => env.offset = m.len() as i64,
                    Err(store::ENOENT) => {}
                    Err(e) => return perror(c, e),
                }
            }
            stor(c, env, arg)
        }
        "STOR" => stor(c, env, arg),
        // 275
        "CDUP" | "XCUP" => {
            match env.cwd.rfind('/') {
                Some(0) | None => env.cwd = "/".into(),
                Some(n) => env.cwd.truncate(n),
            }
            c.say("250 OK\r\n")
        }
        "CWD" if arg.is_empty() => usage(c, "CWD <PATH>"),
        "CWD" => {
            let path = abspath(env, arg);
            match c.local(&path).and_then(|p| Ok(fs::metadata(p)?)) {
                Ok(m) if m.is_dir() => {
                    env.cwd = path;
                    c.say("250 OK\r\n")
                }
                Ok(_) => c.say("550 No such directory\r\n"),
                Err(e) => perror(c, e),
            }
        }
        // 352: remove() also deletes an empty folder.
        "DELE" if arg.is_empty() => usage(c, "DELE <FILENAME>"),
        "DELE" => {
            let r = c.local_for_change(&abspath(env, arg)).and_then(|p| {
                if p.is_dir() {
                    fs::remove_dir(p)?;
                } else {
                    fs::remove_file(p)?;
                }
                Ok(())
            });
            done(c, r, "226 File deleted\r\n")
        }
        "FEAT" => c.say("211-Features:\r\n MLSD\r\n KILL\r\n MTRW\r\n SELF\r\n211 End\r\n"),
        "LIST" => list(c, env, Some(arg)),
        // 476: the argument is not looked at; it is always the current folder.
        "MLSD" => list(c, env, None),
        "MKD" | "XMKD" if arg.is_empty() => usage(c, "MKD <DIRNAME>"),
        "MKD" | "XMKD" => {
            let r = c
                .local_for_change(&abspath(env, arg))
                .and_then(|p| Ok(fs::create_dir(p)?));
            done(c, r, "226 Directory created\r\n")
        }
        "RMD" | "XRMD" if arg.is_empty() => usage(c, "RMD <DIRNAME>"),
        "RMD" | "XRMD" => {
            let r = c
                .local_for_change(&abspath(env, arg))
                .and_then(|p| Ok(fs::remove_dir(p)?));
            done(c, r, "226 Directory deleted\r\n")
        }
        "NOOP" => c.say("200 NOOP OK\r\n"),
        // 212
        "PASV" => {
            c.active = None;
            c.passive = None;
            match c.listen_passive() {
                Ok(a) => c.say(&format!("227 Entering Passive Mode ({a}).\r\n")),
                Err(e) => perror(c, e),
            }
        }
        // 541
        "PORT" => {
            let Some(to) = Conn::parse_port(arg) else {
                return usage(c, "PORT <addr>");
            };
            if c.peer() != Some(to.ip()) {
                return c.say("500 Illegal PORT command\r\n");
            }
            c.close_data();
            c.passive = None;
            c.active = Some(to);
            c.say("200 PORT command successful.\r\n")
        }
        "PWD" | "XPWD" => {
            let text = format!("257 \"{}\"\r\n", env.cwd);
            c.say(&text)
        }
        "QUIT" => {
            c.say("221 Goodbye\r\n")?;
            Err(Gone)
        }
        // 603: kept until the next STOR, APPE or RETR, whatever comes in between.
        "REST" if arg.is_empty() => usage(c, "REST <OFFSET>"),
        "REST" => {
            env.offset = atol(arg);
            c.say("350 REST OK\r\n")
        }
        "RETR" => retr(c, env, arg),
        "RNFR" if arg.is_empty() => usage(c, "RNFR <PATH>"),
        "RNFR" => {
            env.rename = abspath(env, arg);
            let r = c.local(&env.rename).and_then(|p| Ok(fs::metadata(p)?));
            done(c, r.map(|_| ()), "350 Awaiting new name\r\n")
        }
        "RNTO" if arg.is_empty() => usage(c, "RNTO <PATH>"),
        "RNTO" => {
            let r = (|| {
                // An empty name: stat("") gives "No such file or directory".
                if env.rename.is_empty() {
                    return Err(store::ENOENT);
                }
                let from = c.local_for_change(&env.rename)?;
                fs::metadata(&from)?;
                Ok(fs::rename(from, c.local_for_change(&abspath(env, arg))?)?)
            })();
            done(c, r, "226 Path renamed\r\n")
        }
        // 788
        "SIZE" if arg.is_empty() => usage(c, "SIZE <FILENAME>"),
        "SIZE" => {
            let found = c
                .local(&abspath(env, arg))
                .and_then(|p| Ok((fs::metadata(&p)?, p)));
            let Ok((m, path)) = found else {
                return c.say("550 No such file or directory\r\n");
            };
            let elf = if env.self2elf {
                store::ftpsrv_elf_size(&path)
            } else {
                0
            };
            c.say_size(&path, if elf != 0 { elf } else { m.len() })
        }
        "SYST" => c.say("215 UNIX Type: L8\r\n"),
        // 930: the type is stored even if it is refused.
        "TYPE" => {
            env.kind = arg.bytes().next().unwrap_or(0);
            match env.kind {
                b'A' | b'I' => c.say(&format!("200 Type set to {}\r\n", env.kind as char)),
                _ => c.say("501 Invalid argument to TYPE\r\n"),
            }
        }
        "USER" => c.say("230 User logged in\r\n"),
        // 956: the process ends.
        "KILL" => {
            c.srv.request_stop();
            Err(Gone)
        }
        "MTRW" => c.say("226 /system and /system_ex remounted\r\n"),
        "SELF" => {
            env.self2elf = !env.self2elf;
            let s = if env.self2elf { "enabled" } else { "disabled" };
            c.say(&format!("226 SELF transfer mode {s}\r\n"))
        }
        // 301 (the mode itself means nothing on this PC)
        "CHMOD" => {
            let Some((_, path)) = arg.split_once(' ') else {
                return usage(c, "CHMOD <MODE> <PATH>");
            };
            let r = c
                .local_for_change(&abspath(env, path))
                .and_then(|p| Ok(fs::metadata(p)?));
            done(c, r.map(|_| ()), "200 OK\r\n")
        }
        "XRCP" | "XRSQ" | "XSEM" | "XSEN" => c.say("502 Command not implemented\r\n"),
        // Also EPSV, PASS, MDTM, MLST, OPTS, ABOR, ALLO, HASH, STAT ...
        _ => c.say(UNKNOWN),
    }
}

fn done(c: &mut Conn, r: Result<(), Errno>, ok: &str) -> Res {
    match r {
        Ok(()) => c.say(ok),
        Err(e) => perror(c, e),
    }
}

/// 816
fn stor(c: &mut Conn, env: &mut Env, arg: &str) -> Res {
    let offset = c.offset(std::mem::take(&mut env.offset), true);
    if arg.is_empty() {
        return c.say("501 Usage: STOR <FILENAME>\r\n");
    }
    if env.kind == b'A' {
        return c.say("504 STOR in ASCII mode is not supported\r\n");
    }
    let ftp = abspath(env, arg);
    // O_CREAT without O_TRUNC: what is in the file stays until the transfer ends.
    let opened = c
        .local_for_change(&ftp)
        .and_then(|p| Ok((c.open_for_write(&p, false, false)?, p)));
    let (mut file, path) = match opened {
        Ok(x) => x,
        Err(e) => return perror(c, e),
    };
    if let Err(e) = seek(&mut file, offset) {
        return perror(c, e);
    }
    c.say("150 Opening data transfer\r\n")?;
    if let Err(e) = c.open_data()? {
        return perror(c, e);
    }
    let (got, end) = c.receive(&ftp, &mut file, BUFFER, false)?;
    let to = offset as u64 + got;
    match end {
        End::Eof => {
            // 874: whatever was behind the last byte received goes.
            let cut = file.set_len(to).map_err(Errno::from);
            drop(file);
            if let Err(e) = cut {
                let r = perror(c, e);
                c.close_data();
                return r;
            }
            c.close_data();
            c.say("226 Data transfer complete\r\n")
        }
        // 856, 866: the bytes received stay, but whatever was behind them goes here too.
        End::Net(e) | End::Disk(e) => {
            let r = perror(c, e);
            c.close_data();
            let _ = file.set_len(to);
            drop(file);
            c.upload_aborted(&path);
            r
        }
    }
}

/// 691
fn retr(c: &mut Conn, env: &mut Env, arg: &str) -> Res {
    let offset = c.offset(std::mem::take(&mut env.offset), false);
    if arg.is_empty() {
        return c.say("501 Usage: RETR <PATH>\r\n");
    }
    let path = match c
        .local(&abspath(env, arg))
        .and_then(|p| Ok((fs::metadata(&p)?, p)))
    {
        Ok((_, p)) => p,
        Err(e) => return perror(c, e),
    };
    if env.self2elf && path.is_file() && store::ftpsrv_self_is_valid(&path) {
        // 655
        c.say("150-Extracting ELF...\r\n")?;
        return match store::ftpsrv_extract_elf(&path) {
            Ok(elf) => {
                c.say("150-Warning: ELF digest mismatch\r\n")?;
                let len = elf.len() as u64;
                retr_fd(c, &mut Cursor::new(elf), len, offset)
            }
            Err(e) => perror(c, e),
        };
    }
    if path.is_dir() {
        // open() works on a folder; reading it does not.
        c.say("150 Starting data transfer\r\n")?;
        if let Err(e) = c.open_data()? {
            return perror(c, e);
        }
        let r = perror(c, store::EISDIR);
        c.close_data();
        return r;
    }
    match File::open(&path).and_then(|f| Ok((f.metadata()?.len(), f))) {
        Ok((len, mut f)) => retr_fd(c, &mut f, len, offset),
        Err(e) => perror(c, e.into()),
    }
}

/// 618
fn retr_fd<T: Read + Seek>(c: &mut Conn, from: &mut T, len: u64, offset: i64) -> Res {
    let Ok(at) = u64::try_from(offset) else {
        return perror(c, store::EINVAL);
    };
    if let Err(e) = from.seek(SeekFrom::Start(at)) {
        return perror(c, e.into());
    }
    c.say("150 Starting data transfer\r\n")?;
    if let Err(e) = c.open_data()? {
        return perror(c, e);
    }
    // Behind the end, `st_size - off` wraps round to a huge number, and reading fails (io.c:39).
    let want = len.wrapping_sub(at);
    let (sent, end) = c.transmit(from, want)?;
    let error = match end {
        End::Eof if sent == want => None,
        End::Eof => Some(EIO),
        End::Net(e) | End::Disk(e) => Some(e),
    };
    if let Some(e) = error {
        let r = perror(c, e);
        c.close_data();
        return r;
    }
    c.close_data();
    c.say("226 Transfer completed\r\n")
}

/// 387 (LIST, with its argument) and 476 (MLSD)
fn list(c: &mut Conn, env: &Env, arg: Option<&str>) -> Res {
    let shown = match arg {
        Some(a) if !a.is_empty() && !a.starts_with('-') => a,
        _ => &env.cwd,
    };
    // A relative name is opened from the process's own folder, but its entries are looked up from
    // the client's folder (418): below "/" such a listing comes out empty or fails.
    let names = match c.local(&format!("/{shown}")).and_then(|p| store::names(&p)) {
        Ok(n) => n,
        Err(e) => return perror(c, e),
    };
    if let Err(e) = c.open_data()? {
        return perror(c, e);
    }
    let _ = c.say("150 Opening data transfer\r\n");
    let base = if shown.starts_with('/') {
        shown.into()
    } else {
        format!("/{}/{shown}", env.cwd)
    };
    for name in names {
        let Ok((m, p)) = c
            .local(&format!("{base}/{name}"))
            .and_then(|p| Ok((fs::metadata(&p)?, p)))
        else {
            continue;
        };
        let size = shown_size(env, &p, &m);
        let t = store::modified(&m);
        let line = if arg.is_some() {
            let mode = if m.is_dir() {
                "drwxrwxrwx"
            } else {
                "-rwxrwxrwx"
            };
            let (mon, day, h, min) = (t.month_name(), t.day, t.hour, t.min);
            format!("{mode} 1 0 0 {size} {mon} {day:02} {h:02}:{min:02} {name}\r\n")
        } else {
            let kind = if m.is_dir() { "dir" } else { "file" };
            format!("type={kind};size={size};modify={}; {name}\r\n", t.digits())
        };
        let _ = c.send_data(line.as_bytes());
    }
    c.close_data();
    c.say("226 Transfer complete\r\n")
}

/// 426
fn shown_size(env: &Env, path: &Path, m: &fs::Metadata) -> u64 {
    if m.is_dir() {
        0
    } else if env.self2elf && store::ftpsrv_self_is_valid(path) {
        store::ftpsrv_elf_size(path)
    } else {
        m.len()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn atol_like_c() {
        for (s, n) in [
            ("12", 12),
            (" 7x", 7),
            ("-3", -3),
            ("x", 0),
            ("5000000000", 5_000_000_000),
        ] {
            assert_eq!(super::atol(s), n);
        }
    }
}
