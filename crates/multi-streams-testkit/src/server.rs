//! A well-behaved web server on 127.0.0.1, for whole programs to download from. It holds no file:
//! every byte is worked out from its place, so a file can be as large as a test likes.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::Random;

const PIECE: usize = 16 * 1024;

/// Fills `piece` with what the file `seed` has from byte `at` on.
pub fn fill(seed: u64, at: u64, piece: &mut [u8]) {
    let mut done = 0;
    while done < piece.len() {
        let place = at + done as u64;
        let word = Random(seed ^ (place / 8).wrapping_mul(0xd6e8_feb8_6659_fd93)).next_u64();
        let word = &word.to_le_bytes()[(place % 8) as usize..];
        let count = word.len().min(piece.len() - done);
        piece[done..done + count].copy_from_slice(&word[..count]);
        done += count;
    }
}

/// The first byte of the file at `path` that isn't as served, or where it ends if that is wrong.
pub fn first_difference(path: &Path, seed: u64, size: u64) -> io::Result<Option<u64>> {
    let mut file = File::open(path)?;
    let (mut held, mut right) = (vec![0; 1 << 20], vec![0; 1 << 20]);
    let mut at = 0;
    loop {
        let count = file.read(&mut held)?;
        if count == 0 {
            return Ok((at != size).then_some(at));
        }
        fill(seed, at, &mut right[..count]);
        let differs = (held[..count].iter().zip(&right[..count])).position(|(a, b)| a != b);
        if let Some(differs) = differs {
            return Ok(Some(at + differs as u64));
        }
        at += count as u64;
        if at > size {
            return Ok(Some(size));
        }
    }
}

#[derive(Default)]
struct State {
    /// How many answers are under way, by path.
    busy: BTreeMap<String, usize>,
    sent: BTreeMap<String, u64>,
}

struct Shared {
    size: u64,
    /// Bytes a second for each connection. 0: as fast as it goes.
    rate: AtomicU64,
    /// The only pass that is good now.
    pass: AtomicU64,
    refused: AtomicU64,
    state: Mutex<State>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Serves `/<seed>/<any name>`, every file of the same size. It ends with the process.
///
/// `/go/<seed>/<any name>` redirects there with a pass, which stops being good at
/// [`Self::expire_passes`]: a link as file hosts sign them.
#[derive(Clone)]
pub struct Server {
    shared: Arc<Shared>,
    address: SocketAddr,
}

impl Server {
    /// `port` 0 takes any that is free.
    pub fn start(port: u16, size: u64) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        let address = listener.local_addr()?;
        let shared = Arc::new(Shared {
            size,
            rate: AtomicU64::new(0),
            pass: AtomicU64::new(1),
            refused: AtomicU64::new(0),
            state: Mutex::default(),
        });
        let server = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = server.clone();
                // One that breaks off is the client's doing.
                thread::spawn(move || drop(serve(&shared, stream)));
            }
        });
        Ok(Self { shared, address })
    }

    pub fn url(&self, seed: u64, name: &str) -> String {
        format!("http://{}/{seed}/{name}", self.address)
    }

    /// A link that leads to a signed one.
    pub fn signing_url(&self, seed: u64, name: &str) -> String {
        format!("http://{}/go/{seed}/{name}", self.address)
    }

    /// From now on, requests with a pass from before are refused. Answers under way go on.
    pub fn expire_passes(&self) {
        self.shared.pass.fetch_add(1, Ordering::SeqCst);
    }

    /// How many requests were refused for their pass.
    pub fn refused(&self) -> u64 {
        self.shared.refused.load(Ordering::SeqCst)
    }

    pub fn set_rate(&self, bytes_a_second: u64) {
        self.shared.rate.store(bytes_a_second, Ordering::SeqCst);
    }

    /// How many connections are being sent the file of this link right now.
    pub fn busy(&self, url: &str) -> usize {
        let state = self.shared.state();
        state.busy.get(path_of(url)).copied().unwrap_or(0)
    }

    /// Bytes of it sent so far, those sent twice included.
    pub fn sent(&self, url: &str) -> u64 {
        let state = self.shared.state();
        state.sent.get(path_of(url)).copied().unwrap_or(0)
    }
}

fn path_of(url: &str) -> &str {
    let host = url.strip_prefix("http://").unwrap_or(url);
    host.find('/').map_or("/", |at| &host[at..])
}

fn serve(shared: &Shared, stream: TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;
    loop {
        let mut first = String::new();
        if reader.read_line(&mut first)? == 0 {
            return Ok(());
        }
        let mut words = first.split(' ');
        let is_head = words.next() == Some("HEAD");
        let path = words.next().unwrap_or("/").to_owned();
        let mut range = None;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line)?;
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("range")
            {
                range = value.trim().strip_prefix("bytes=").and_then(|range| {
                    let (from, to) = range.split_once('-')?;
                    Some((from.parse::<u64>().ok()?, to.parse::<u64>().ok()))
                });
            }
        }
        let pass = shared.pass.load(Ordering::SeqCst);
        if let Some(rest) = path.strip_prefix("/go/") {
            let answer = format!(
                "HTTP/1.1 302 Found\r\nLocation: /{rest}?pass={pass}\r\nContent-Length: 0\r\n\r\n"
            );
            stream.write_all(answer.as_bytes())?;
            continue;
        }
        let (path, asked) = match path.split_once("?pass=") {
            Some((path, asked)) => (path.to_owned(), Some(asked.parse())),
            None => (path, None),
        };
        if asked.is_some_and(|asked| asked != Ok(pass)) {
            shared.refused.fetch_add(1, Ordering::SeqCst);
            stream.write_all(b"HTTP/1.1 403 No\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        }
        let size = shared.size;
        let seed: Option<u64> = path.split('/').nth(1).and_then(|seed| seed.parse().ok());
        let Some(seed) = seed else {
            stream.write_all(b"HTTP/1.1 404 No\r\nContent-Length: 0\r\n\r\n")?;
            continue;
        };
        let (from, end, status) = match range {
            Some((from, _)) if from >= size => {
                let answer = format!(
                    "HTTP/1.1 416 No\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n"
                );
                stream.write_all(answer.as_bytes())?;
                continue;
            }
            Some((from, last)) => {
                let end = last.map_or(size, |last| (last + 1).min(size));
                let last = end - 1;
                let status =
                    format!("206 Partial Content\r\nContent-Range: bytes {from}-{last}/{size}");
                (from, end, status)
            }
            None => (0, size, "200 OK".to_owned()),
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nETag: \
             \"file-{seed}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
            end - from
        );
        stream.write_all(head.as_bytes())?;
        if is_head {
            continue;
        }
        *shared.state().busy.entry(path.clone()).or_default() += 1;
        let sent = send(shared, &mut stream, &path, seed, from, end);
        if let Some(busy) = shared.state().busy.get_mut(&path) {
            *busy -= 1;
        }
        sent?;
    }
}

fn send(
    shared: &Shared,
    stream: &mut TcpStream,
    path: &str,
    seed: u64,
    from: u64,
    end: u64,
) -> io::Result<()> {
    let mut piece = [0; PIECE];
    let mut at = from;
    let mut next = Instant::now();
    while at < end {
        let count = (end - at).min(PIECE as u64);
        let piece = &mut piece[..count as usize];
        fill(seed, at, piece);
        stream.write_all(piece)?;
        at += count;
        *shared.state().sent.entry(path.to_owned()).or_default() += count;
        let rate = shared.rate.load(Ordering::SeqCst);
        if rate > 0 {
            // Late is late: nothing is made up for.
            next = next.max(Instant::now()) + Duration::from_secs_f64(count as f64 / rate as f64);
            while let Some(left) = next.checked_duration_since(Instant::now()) {
                // In short sleeps, so that a new rate counts soon.
                if shared.rate.load(Ordering::SeqCst) != rate {
                    break;
                }
                thread::sleep(left.min(Duration::from_millis(50)));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folder::TestFolder;

    fn get(server: &Server, url: &str, range: &str) -> (String, Vec<u8>) {
        let mut stream = TcpStream::connect(server.address).unwrap();
        let path = path_of(url);
        let ask = format!("GET {path} HTTP/1.1\r\nHost: x\r\n{range}\r\n");
        stream.write_all(ask.as_bytes()).unwrap();
        // Then it knows that nothing more comes, and closes.
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut all = Vec::new();
        stream.read_to_end(&mut all).unwrap();
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8(all[..end].to_vec()).unwrap();
        (head, all[end..].to_vec())
    }

    #[test]
    fn parts_of_a_file_fit_together() {
        let size = 100_003;
        let server = Server::start(0, size).unwrap();
        let url = server.url(5, "a.bin");
        let (head, whole) = get(&server, &url, "");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(whole.len() as u64, size);
        let (head, part) = get(&server, &url, "Range: bytes=33333-66667\r\n");
        assert!(
            head.contains("Content-Range: bytes 33333-66667/100003"),
            "{head}"
        );
        assert_eq!(part, whole[33_333..=66_667]);
        assert_ne!(get(&server, &server.url(6, "a.bin"), "").1, whole);
        assert!(get(&server, "http://x/none", "").0.contains("404"));
        assert_eq!(server.sent(&url), size + part.len() as u64);
        assert_eq!(server.busy(&url), 0);
        let (head, _) = get(&server, &server.signing_url(5, "a.bin"), "");
        assert!(head.contains("Location: /5/a.bin?pass=1\r\n"), "{head}");
        let signed = format!("{url}?pass=1");
        assert_eq!(get(&server, &signed, "").1, whole);
        server.expire_passes();
        assert!(get(&server, &signed, "").0.contains("403"));
        assert_eq!(server.refused(), 1);

        let folder = TestFolder::new();
        let file = folder.join("a.bin");
        let differs = |bytes: &[u8]| {
            std::fs::write(&file, bytes).unwrap();
            first_difference(&file, 5, size).unwrap()
        };
        assert_eq!(differs(&whole), None);
        assert_eq!(differs(&whole[..500]), Some(500));
        assert_eq!(differs(&[&whole[..], b"x"].concat()), Some(size));
        let mut wrong = whole;
        wrong[70_001] ^= 1;
        assert_eq!(differs(&wrong), Some(70_001));
    }
}
