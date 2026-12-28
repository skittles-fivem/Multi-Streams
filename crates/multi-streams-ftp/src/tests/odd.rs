//! A small server that is neither of a PS5's, with files in memory, and as odd as a test wants it.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Extended {
    #[default]
    Unknown,
    Works,
    /// It names a port that nobody listens on.
    LeadsNowhere,
}

/// What `REST` before `STOR` or `RETR` does.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Rest {
    #[default]
    Works,
    /// It says 350 and writes at the end, or reads from the start.
    Forgotten,
}

pub struct State {
    pub greeting: String,
    /// `None` lets everyone in without a password.
    pub password: Option<String>,
    pub features: Vec<&'static str>,
    /// What to answer to a verb in place of doing it, once each.
    pub say: BTreeMap<&'static str, VecDeque<String>>,
    pub extended: Extended,
    pub rest: Rest,
    /// `PASV` without brackets, and with the address of someone else.
    pub odd_passive: bool,
    /// Data isn't answered with a last word.
    pub mute: bool,
    /// Only half of a listing goes out, and the last word says so.
    pub cuts_listings: bool,
    pub files: BTreeMap<String, Vec<u8>>,
    pub folders: Vec<String>,
    pub commands: Vec<String>,
}

impl State {
    pub fn answer(&mut self, verb: &'static str, answers: &[&str]) {
        let answers = answers.iter().map(|answer| (*answer).to_owned()).collect();
        self.say.insert(verb, answers);
    }
}

#[derive(Clone)]
pub struct Odd {
    state: Arc<Mutex<State>>,
    pub port: u16,
}

impl Odd {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let odd = Self {
            port: listener.local_addr().unwrap().port(),
            state: Arc::new(Mutex::new(State {
                greeting: "220 Odd server ready".into(),
                password: None,
                features: vec!["UTF8", "MLST type*;size*;", "REST STREAM"],
                say: BTreeMap::new(),
                extended: Extended::Works,
                rest: Rest::Works,
                odd_passive: false,
                mute: false,
                cuts_listings: false,
                files: BTreeMap::new(),
                folders: vec!["/".into(), "/data".into()],
                commands: Vec::new(),
            })),
        };
        let own = odd.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let own = own.clone();
                // It ends when the client has gone.
                tokio::spawn(async move { own.serve(stream).await });
            }
        });
        odd
    }

    /// How often a command came.
    pub fn count(&self, verb: &str) -> usize {
        let state = self.state();
        let lines = state.commands.iter();
        lines
            .filter(|line| line.split(' ').next() == Some(verb))
            .count()
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn facts(&self, path: &str) -> Option<String> {
        let state = self.state();
        match state.files.get(path) {
            Some(data) => Some(format!("type=file;size={};", data.len())),
            None => state
                .folders
                .iter()
                .any(|folder| folder == path)
                .then(|| "type=dir;".into()),
        }
    }

    fn listing(&self, folder: &str, for_people: bool) -> String {
        let inside = |path: &str| {
            let (above, name) = path.rsplit_once('/')?;
            let above = if above.is_empty() { "/" } else { above };
            (above == folder && !name.is_empty()).then(|| name.to_owned())
        };
        let state = self.state();
        let files = state
            .files
            .iter()
            .map(|(path, data)| (path, Some(data.len())));
        let folders = state.folders.iter().map(|path| (path, None));
        let line = |(path, size): (&String, Option<usize>)| {
            let name = inside(path)?;
            Some(match (for_people, size) {
                (true, Some(size)) => format!("-rw-r--r-- 1 me us {size} Jan  2 03:04 {name}\r\n"),
                (true, None) => format!("drwxr-xr-x 1 me us 0 Jan  2 03:04 {name}\r\n"),
                (false, Some(size)) => format!("type=file;size={size}; {name}\r\n"),
                (false, None) => format!("type=dir; {name}\r\n"),
            })
        };
        files.chain(folders).filter_map(line).collect()
    }

    async fn serve(self, stream: TcpStream) -> Option<()> {
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        let greeting = self.state().greeting.clone();
        write
            .write_all(format!("{greeting}\r\n").as_bytes())
            .await
            .ok()?;
        let (mut folder, mut offset, mut from) = ("/".to_owned(), 0, String::new());
        let mut passive: Option<TcpListener> = None;
        loop {
            let mut line = Vec::new();
            if read.read_until(b'\n', &mut line).await.ok()? == 0 {
                return None;
            }
            let line = String::from_utf8_lossy(&line)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            let (verb, path) = line.split_once(' ').unwrap_or((&line, ""));
            self.state().commands.push(line.clone());
            let said = self.state().say.get_mut(verb).and_then(VecDeque::pop_front);
            let full = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            let answer = match verb {
                _ if said.is_some() => said.unwrap(),
                "USER" => match self.state().password {
                    Some(_) => "331 And the password?".into(),
                    None => "230 Come in".into(),
                },
                "PASS" => match self.state().password.as_deref() == Some(path) {
                    true => "230 Come in".into(),
                    false => format!("530 {path} is wrong"),
                },
                "FEAT" => {
                    let features = self.state().features.join("\r\n ");
                    format!("211-Features\r\n {features}\r\n211 End")
                }
                "OPTS" | "TYPE" | "NOOP" => "200 OK".into(),
                "CWD" => match self.facts(path) {
                    Some(facts) if facts.starts_with("type=dir") => {
                        folder = path.to_owned();
                        "250 OK".into()
                    }
                    _ => "550 Failed to change directory.".into(),
                },
                "MLST"
                    if self
                        .state()
                        .features
                        .iter()
                        .any(|name| name.starts_with("MLST")) =>
                {
                    match self.facts(path) {
                        Some(facts) => format!("250-Here\r\n {facts} {path}\r\n250 End"),
                        None => "550 No".into(),
                    }
                }
                "SIZE" => match self.state().files.get(path) {
                    Some(data) => format!("213 {}", data.len()),
                    None => "550 Could not get file size.".into(),
                },
                "MKD" => {
                    let there = self.facts(path).is_some();
                    if !there {
                        self.state().folders.push(path.to_owned());
                    }
                    if there {
                        "550 No".into()
                    } else {
                        "257 Made".into()
                    }
                }
                "DELE" => match self.state().files.remove(path) {
                    Some(_) => "250 Gone".into(),
                    None => "550 No".into(),
                },
                "RNFR" => {
                    from = path.to_owned();
                    "350 And to?".into()
                }
                "RNTO" => {
                    let data = self.state().files.remove(&from);
                    data.map(|data| self.state().files.insert(path.to_owned(), data));
                    "250 OK".into()
                }
                "EPSV" | "PASV" => {
                    let listener = TcpListener::bind("127.0.0.1:0").await.ok()?;
                    let port = listener.local_addr().ok()?.port();
                    let extended = self.state().extended;
                    let odd = self.state().odd_passive;
                    passive = Some(listener);
                    match (verb, extended) {
                        ("EPSV", Extended::Unknown) => "500 What?".into(),
                        ("EPSV", Extended::Works) => format!("229 Extended (|||{port}|)"),
                        ("EPSV", Extended::LeadsNowhere) => {
                            passive = None;
                            format!("229 Extended (|||{port}|)")
                        }
                        _ => {
                            let (high, low) = (port >> 8, port & 255);
                            match odd {
                                true => format!("227 Passive 192,0,2,1,{high},{low}"),
                                false => format!("227 Passive (127,0,0,1,{high},{low})."),
                            }
                        }
                    }
                }
                "REST" => {
                    offset = path.parse().unwrap();
                    "350 OK".into()
                }
                "RETR" | "MLSD" | "LIST" => {
                    let mut data = match verb {
                        "RETR" => self.state().files.get(path)?.clone(),
                        _ => self.listing(&folder, verb == "LIST").into_bytes(),
                    };
                    if verb == "RETR" && self.state().rest == Rest::Works {
                        data.drain(..std::mem::take(&mut offset));
                    }
                    let is_cut = verb != "RETR" && self.state().cuts_listings;
                    if is_cut {
                        let end = data.windows(2).position(|two| two == b"\r\n");
                        data.truncate(end? + 2);
                    }
                    let (mut out, _) = passive.take()?.accept().await.ok()?;
                    write.write_all(b"150 Here it comes\r\n").await.ok()?;
                    match out.write_all(&data).await.and(out.shutdown().await) {
                        Ok(()) if !is_cut => "226 Done".into(),
                        _ => "426 Cut".into(),
                    }
                }
                "STOR" | "APPE" => {
                    let start = std::mem::take(&mut offset);
                    let old = self.state().files.remove(path).unwrap_or_default();
                    let at = match (verb, self.state().rest) {
                        ("APPE", _) => old.len(),
                        (_, Rest::Works) => start,
                        (_, Rest::Forgotten) => {
                            if start > 0 {
                                old.len()
                            } else {
                                0
                            }
                        }
                    };
                    let mut data = old[..at].to_vec();
                    let (mut from, _) = passive.take()?.accept().await.ok()?;
                    write.write_all(b"150 Go on\r\n").await.ok()?;
                    let whole = from.read_to_end(&mut data).await;
                    self.state().files.insert(path.to_owned(), data);
                    if self.state().mute {
                        std::future::pending::<()>().await;
                    }
                    match whole {
                        Ok(_) => "226 Done".into(),
                        Err(_) => "426 Cut".into(),
                    }
                }
                "QUIT" => "221 Bye".into(),
                _ => full(b"500 What?"),
            };
            write
                .write_all(format!("{answer}\r\n").as_bytes())
                .await
                .ok()?;
        }
    }
}
