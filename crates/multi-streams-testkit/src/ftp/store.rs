//! Files: FTP paths to local paths, error texts, sizes, dates.

use std::fs::{File, Metadata};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// An error with the text that `strerror` gives on the console's system (FreeBSD).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Errno(pub &'static str);

pub const EACCES: Errno = Errno("Permission denied");
pub const EBADF: Errno = Errno("Bad file descriptor");
pub const ECONNRESET: Errno = Errno("Connection reset by peer");
pub const EINVAL: Errno = Errno("Invalid argument");
pub const EIO: Errno = Errno("Input/output error");
pub const EISDIR: Errno = Errno("Is a directory");
pub const ENAMETOOLONG: Errno = Errno("File name too long");
pub const ENOENT: Errno = Errno("No such file or directory");
pub const ENOEXEC: Errno = Errno("Exec format error");
pub const ENOSPC: Errno = Errno("No space left on device");
pub const ENOTDIR: Errno = Errno("Not a directory");
pub const ENOTEMPTY: Errno = Errno("Directory not empty");

impl From<io::Error> for Errno {
    fn from(e: io::Error) -> Errno {
        match e.kind() {
            ErrorKind::NotFound => ENOENT,
            ErrorKind::PermissionDenied => EACCES,
            ErrorKind::AlreadyExists => Errno("File exists"),
            ErrorKind::StorageFull => ENOSPC,
            ErrorKind::DirectoryNotEmpty => ENOTEMPTY,
            ErrorKind::NotADirectory => ENOTDIR,
            ErrorKind::IsADirectory => EISDIR,
            ErrorKind::InvalidInput | ErrorKind::InvalidFilename => EINVAL,
            ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => ECONNRESET,
            ErrorKind::BrokenPipe => Errno("Broken pipe"),
            _ => EIO,
        }
    }
}

/// The local path of an absolute FTP path. It can never leave `root`.
pub fn local(root: &Path, ftp: &str) -> Result<PathBuf, Errno> {
    if ftp.len() >= 1024 {
        return Err(ENAMETOOLONG);
    }
    let mut parts: Vec<&str> = Vec::new();
    for p in ftp.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            // Letters that Windows gives a meaning of its own.
            _ if p.contains(|c: char| c < ' ' || "\\:*?\"<>|".contains(c)) => return Err(EINVAL),
            _ if p.len() > 255 => return Err(ENAMETOOLONG),
            _ => parts.push(p),
        }
    }
    let mut out = root.to_path_buf();
    out.extend(parts);
    Ok(out)
}

/// True if `ftp` is `base` or lies below it.
pub fn is_below(ftp: &str, base: &str) -> bool {
    let norm = |s: &str| {
        let mut v: Vec<String> = Vec::new();
        for p in s.split('/').filter(|p| !p.is_empty() && *p != ".") {
            if p == ".." {
                v.pop();
            } else {
                v.push(p.to_string())
            }
        }
        v
    };
    norm(ftp).starts_with(&norm(base))
}

/// Mark a file as sparse, so that big holes cost no disk space. Needs no special rights.
pub fn make_sparse(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        // fsutil does not take the \\?\ form.
        let p = path.to_string_lossy();
        let p = p.strip_prefix(r"\\?\").unwrap_or(&p);
        let out = std::process::Command::new("fsutil")
            .args(["sparse", "setflag", p])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stdout).into_owned(),
            ));
        }
    }
    Ok(())
}

/// Write at `at`, where the file already is. Zeros past the end of a sparse file only make it
/// longer, so that they cost no disk space.
pub fn write_at_end(file: &mut File, at: u64, bytes: &[u8], sparse: bool) -> io::Result<()> {
    if sparse && file.metadata()?.len() <= at && bytes.iter().all(|byte| *byte == 0) {
        let end = at + bytes.len() as u64;
        file.set_len(end)?;
        return file.seek(SeekFrom::Start(end)).map(drop);
    }
    file.write_all(bytes)
}

/// Cut `n` bytes off the end, or turn them into zeros.
pub fn damage_tail(path: &Path, n: u64, zero: bool) -> io::Result<()> {
    let mut f = File::options().write(true).open(path)?;
    let len = f.metadata()?.len();
    let from = len.saturating_sub(n);
    if !zero {
        return f.set_len(from);
    }
    f.seek(SeekFrom::Start(from))?;
    io::copy(&mut io::repeat(0).take(len - from), &mut f)?;
    f.flush()
}

const SELF_PS4: u32 = 0x1D3D154F;
const SELF_PS5: u32 = 0xEEF51454;

/// The first four bytes are those of a SELF file (etaHEN `ftp.c:529`; note that etaHEN writes the
/// PS4 number the other way round, `ftp.c:510`, and so does not see PS4 files).
pub fn etahen_is_self(path: &Path) -> bool {
    let mut b = [0; 4];
    let ok = File::open(path)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    ok && [SELF_PS5, 0x4F153D1D].contains(&u32::from_le_bytes(b))
}

/// ftpsrv `self.c:373`.
pub fn ftpsrv_self_is_valid(path: &Path) -> bool {
    let mut b = [0; 32];
    let ok = File::open(path)
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    ok && [SELF_PS4, SELF_PS5].contains(&u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// ftpsrv `self.c:146`: the size of the ELF file inside a SELF file, 0 if there is none.
pub fn ftpsrv_elf_size(path: &Path) -> u64 {
    elf_parts(path).map(|(size, _)| size).unwrap_or(0)
}

/// Where in the ELF file, and what is there.
type Part = (u64, Vec<u8>);

/// The size of the ELF inside, and its header and program headers.
fn elf_parts(path: &Path) -> Result<(u64, Vec<Part>), Errno> {
    let short = |_| EIO;
    let mut f = File::open(path)?;
    let mut head = [0; 32];
    f.read_exact(&mut head).map_err(short)?;
    if ![SELF_PS4, SELF_PS5].contains(&u32::from_le_bytes([head[0], head[1], head[2], head[3]])) {
        return Err(ENOEXEC);
    }
    let entries = u16::from_le_bytes([head[24], head[25]]) as u64;
    let elf = 32 + entries * 32;
    f.seek(SeekFrom::Start(elf))?;
    let mut eh = vec![0; 64];
    f.read_exact(&mut eh).map_err(short)?;
    if &eh[..4] != b"\x7fELF" {
        return Err(ENOEXEC);
    }
    let u64at = |b: &[u8], i: usize| u64::from_le_bytes(b[i..i + 8].try_into().unwrap());
    let phoff = u64at(&eh, 32);
    let phnum = u16::from_le_bytes([eh[56], eh[57]]);
    f.seek(SeekFrom::Start(elf.wrapping_add(phoff)))?;
    let mut size = 0;
    let mut ph = vec![0; 56 * phnum as usize];
    f.read_exact(&mut ph).map_err(short)?;
    for p in ph.as_chunks::<56>().0 {
        size = size.max(u64at(p, 8).wrapping_add(u64at(p, 32)));
    }
    Ok((size, vec![(0, eh), (64, ph)]))
}

/// A stand-in for what ftpsrv sends for a SELF file: right size and headers, zeros for the rest.
/// (The console decrypts the real content.)
pub fn ftpsrv_extract_elf(path: &Path) -> Result<Vec<u8>, Errno> {
    let (size, parts) = elf_parts(path)?;
    if size > 64 << 20 {
        return Err(EIO);
    }
    let mut out = vec![0; size as usize];
    for (at, bytes) in parts {
        let at = at as usize;
        out.resize(out.len().max(at + bytes.len()), 0);
        out[at..at + bytes.len()].copy_from_slice(&bytes);
    }
    Ok(out)
}

pub struct Date {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub min: u32,
    pub sec: u32,
}

/// UTC, as `gmtime_r`.
pub fn date(t: SystemTime) -> Date {
    let s = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rest) = (s.div_euclid(86400), s.rem_euclid(86400) as u32);
    // Days since 1 March of the year 0, in 400-year blocks.
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    Date {
        year: yoe + era * 400 + (month <= 2) as i64,
        month,
        day: (doy - (153 * mp + 2) / 5 + 1) as u32,
        hour: rest / 3600,
        min: rest / 60 % 60,
        sec: rest % 60,
    }
}

impl Date {
    pub fn digits(&self) -> String {
        let Date {
            year,
            month,
            day,
            hour,
            min,
            sec,
        } = self;
        format!("{year}{month:02}{day:02}{hour:02}{min:02}{sec:02}")
    }
    pub fn month_name(&self) -> &'static str {
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][self.month as usize - 1]
    }
}

pub fn modified(m: &Metadata) -> Date {
    date(m.modified().unwrap_or(UNIX_EPOCH))
}

/// The names in a folder, with "." and ".." first, as `readdir` gives them.
pub fn names(dir: &Path) -> Result<Vec<String>, Errno> {
    if !dir.metadata()?.is_dir() {
        return Err(ENOTDIR);
    }
    let mut v = vec![".".to_string(), "..".to_string()];
    for e in std::fs::read_dir(dir)? {
        v.push(e?.file_name().to_string_lossy().into_owned());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn paths_stay_inside() {
        let r = Path::new("root");
        assert_eq!(
            local(r, "/a//b/./c").unwrap(),
            r.join("a").join("b").join("c")
        );
        assert_eq!(local(r, "/../../a/../b").unwrap(), r.join("b"));
        for bad in ["/C:/x", "/a\\..\\b", "/x:y", "/a\nb"] {
            assert_eq!(local(r, bad), Err(EINVAL), "{bad}");
        }
        assert!(is_below("/sys/a", "/sys/"));
        assert!(is_below("/x/../sys", "/sys"));
        assert!(!is_below("/system", "/sys"));
    }

    #[test]
    fn dates() {
        let d = |s| date(UNIX_EPOCH + Duration::from_secs(s)).digits();
        assert_eq!(d(0), "19700101000000");
        assert_eq!(d(951782400), "20000229000000");
        assert_eq!(d(1709251199), "20240229235959");
        assert_eq!(d(4102444800), "21000101000000");
    }
}
