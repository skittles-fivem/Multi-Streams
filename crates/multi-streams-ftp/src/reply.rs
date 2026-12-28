//! Taking a server's answers apart.

/// The longest line an answer may have.
pub(crate) const LONGEST_LINE: usize = 8 << 10;
/// The most one answer may have in all.
pub(crate) const LONGEST_REPLY: usize = 64 << 10;

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reply {
    /// From 100 to 599.
    pub code: u16,
    /// Its lines without the codes, with a line feed between them.
    pub text: String,
}

impl Reply {
    /// "Wait for another answer."
    pub fn is_first(&self) -> bool {
        self.code < 200
    }

    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.code)
    }

    /// "Go on with the next command."
    pub fn wants_more(&self) -> bool {
        (300..400).contains(&self.code)
    }
}

/// What came isn't an answer, or it has no end. Nothing after it can be trusted either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Nonsense;

/// Cuts what comes in into answers, wherever it was split on the way.
#[derive(Debug, Default)]
pub(crate) struct Replies {
    /// What came and is not yet part of an answer. Never much longer than a line.
    pub buffer: Vec<u8>,
    begun: Option<Begun>,
}

/// An answer of several lines.
#[derive(Debug)]
struct Begun {
    code: u16,
    text: Vec<u8>,
    length: usize,
}

impl Replies {
    /// The next whole answer. `None` until more has come.
    pub fn next(&mut self) -> Result<Option<Reply>, Nonsense> {
        loop {
            let end = self.buffer.iter().position(|byte| *byte == b'\n');
            if end.unwrap_or(self.buffer.len()) > LONGEST_LINE {
                return Err(Nonsense);
            }
            let Some(end) = end else {
                return Ok(None);
            };
            let mut line: Vec<u8> = self.buffer.drain(..=end).collect();
            while matches!(line.last(), Some(b'\r' | b'\n')) {
                line.pop();
            }
            let begun = match self.begun.take() {
                Some(mut begun) => {
                    begun.length += line.len() + 1;
                    if begun.length > LONGEST_REPLY {
                        return Err(Nonsense);
                    }
                    begun.text.push(b'\n');
                    match split(&line).filter(|(code, _, _)| *code == begun.code) {
                        Some((code, true, rest)) => {
                            begun.text.extend_from_slice(rest);
                            return Ok(Some(reply(code, &begun.text)));
                        }
                        Some((_, false, rest)) => begun.text.extend_from_slice(rest),
                        None => begun.text.extend_from_slice(&line),
                    }
                    begun
                }
                None => match split(&line).ok_or(Nonsense)? {
                    (code, true, rest) => return Ok(Some(reply(code, rest))),
                    (code, false, rest) => Begun {
                        code,
                        text: rest.to_vec(),
                        length: line.len(),
                    },
                },
            };
            self.begun = Some(begun);
        }
    }

    /// Whether anything came that no answer was made of yet.
    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty() && self.begun.is_none()
    }
}

fn reply(code: u16, text: &[u8]) -> Reply {
    Reply {
        code,
        text: String::from_utf8_lossy(text).into_owned(),
    }
}

/// The code, whether this line ends the answer, and what else it says. `None` if it has no code.
fn split(line: &[u8]) -> Option<(u16, bool, &[u8])> {
    let (code, rest) = line.split_at_checked(3)?;
    if !matches!(code[0], b'1'..=b'5') || !code.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let code = code
        .iter()
        .fold(0, |sum, digit| sum * 10 + u16::from(digit - b'0'));
    match rest.split_first() {
        None => Some((code, true, rest)),
        Some((b' ', rest)) => Some((code, true, rest)),
        Some((b'-', rest)) => Some((code, false, rest)),
        Some(_) => None,
    }
}

/// The port in the answer to `PASV`. Only the port: the address in it is not looked at, as it is
/// often wrong and could point anywhere.
pub(crate) fn passive_port(text: &str) -> Option<u16> {
    // Some leave out the brackets, so look for six numbers.
    let runs = text.split(|c: char| !(c.is_ascii_digit() || c == ','));
    runs.filter_map(|run| {
        let numbers: Vec<u8> = run
            .split(',')
            .map(|number| number.parse().ok())
            .collect::<Option<_>>()?;
        let [_, _, _, _, high, low] = numbers[..] else {
            return None;
        };
        Some(u16::from_be_bytes([high, low]))
    })
    .find(|port| *port != 0)
}

/// The port in the answer to `EPSV`: `(|||6446|)`.
pub(crate) fn extended_port(text: &str) -> Option<u16> {
    let (_, inside) = text.rsplit_once('(')?;
    let (inside, _) = inside.split_once(')')?;
    let mark = inside
        .chars()
        .next()
        .filter(|mark| !mark.is_alphanumeric())?;
    let parts: Vec<&str> = inside.split(mark).collect();
    let ["", _, _, port, ""] = parts[..] else {
        return None;
    };
    port.parse().ok().filter(|port| *port != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::Random;

    /// Everything in `bytes`, given in pieces of the lengths that `piece` says.
    fn read(bytes: &[u8], mut piece: impl FnMut() -> usize) -> (Vec<Reply>, bool) {
        let (mut replies, mut found) = (Replies::default(), Vec::new());
        let mut rest = bytes;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(piece().clamp(1, rest.len()));
            replies.buffer.extend_from_slice(now);
            rest = later;
            loop {
                match replies.next() {
                    Ok(Some(reply)) => found.push(reply),
                    Ok(None) => break,
                    Err(Nonsense) => return (found, false),
                }
            }
            assert!(replies.buffer.len() <= LONGEST_LINE + now.len());
        }
        (found, true)
    }

    fn texts(bytes: &str) -> Vec<(u16, String)> {
        let (replies, is_fine) = read(bytes.as_bytes(), || usize::MAX);
        assert!(is_fine, "{bytes:?}");
        replies.into_iter().map(|r| (r.code, r.text)).collect()
    }

    #[test]
    fn answers_of_one_line_and_of_many() {
        assert_eq!(texts("200 OK\r\n"), [(200, "OK".into())]);
        assert_eq!(
            texts("200\r\n226 a\n"),
            [(200, "".into()), (226, "a".into())]
        );
        // As ftpsrv greets, with a code on each line, and as RFC 959 has it, without.
        assert_eq!(
            texts("220-a\r\n220-b\r\n220 c\r\n"),
            [(220, "a\nb\nc".into())]
        );
        assert_eq!(
            texts("211-Features:\r\n MLSD\r\n 211 no end\r\n226 nor this\r\n211 End\r\n"),
            [(
                211,
                "Features:\n MLSD\n 211 no end\n226 nor this\nEnd".into()
            )]
        );
        assert!(texts("220-never\r\nending\r\n").is_empty());
    }

    #[test]
    fn what_is_no_answer_is_refused() {
        for bad in [
            "HTTP/1.1 400 Bad Request\r\n",
            "\r\n",
            "20 x\r\n",
            "600 x\r\n",
            "099 x\r\n",
            "220x\r\n",
            "2２0 x\r\n",
        ] {
            assert!(!read(bad.as_bytes(), || 3).1, "{bad:?}");
        }
        // Without an end: a line, and an answer.
        assert!(!read(&b"2".repeat(LONGEST_LINE + 1), || 1000).1);
        let line = format!("220-{}\r\n", "x".repeat(1000));
        assert!(!read(line.repeat(100).as_bytes(), || 4096).1);
        assert!(read(line.repeat(50).as_bytes(), || 4096).1);
    }

    #[test]
    fn random_answers_come_out_the_same_however_they_are_split() {
        let mut random = Random(7);
        for round in 0..20_000 {
            let length = random.below(60);
            let mut bytes = Vec::new();
            while (bytes.len() as u64) < length {
                match random.below(4) {
                    0 => bytes.extend_from_slice(b"220-"),
                    1 => bytes.extend_from_slice(b"220 "),
                    2 => bytes.extend_from_slice(b"\r\n"),
                    _ => bytes.push(random.one_of(b"\r\n 2-0\xff(,a")),
                }
            }
            let whole = read(&bytes, || usize::MAX);
            let split = read(&bytes, || random.within(1, 5) as usize);
            assert_eq!(whole, split, "round {round}: {bytes:?}");
            for reply in &whole.0 {
                assert!((100..600).contains(&reply.code));
                let _ = (passive_port(&reply.text), extended_port(&reply.text));
            }
        }
    }

    #[test]
    fn ports_of_passive_connections() {
        let passive = [
            ("Entering Passive Mode (192,168,0,9,200,13).", Some(51213)),
            ("Entering Passive Mode 1,2,3,4,0,21", Some(21)),
            ("=1,2,3,4,1,0", Some(256)),
            ("Entering Passive Mode (1,2,3,4,0,0)", None),
            ("Entering Passive Mode (1,2,3,4,300,1)", None),
            ("Entering Passive Mode (1,2,3,4,5)", None),
            ("Entering Passive Mode (1,2,3,4,5,6,7)", None),
            ("nonsense", None),
            ("", None),
        ];
        for (text, port) in passive {
            assert_eq!(passive_port(text), port, "{text}");
        }
        let extended = [
            ("Entering Extended Passive Mode (|||6446|)", Some(6446)),
            ("ok (!!!80!)", Some(80)),
            ("(|||0|)", None),
            ("(|||70000|)", None),
            ("(|||80)", None),
            ("(||||)", None),
            ("(11118011)", None),
            ("()", None),
            ("Entering Extended Passive Mode", None),
        ];
        for (text, port) in extended {
            assert_eq!(extended_port(text), port, "{text}");
        }
    }

    #[test]
    fn random_text_gives_no_port_that_is_not_in_it() {
        let mut random = Random(11);
        for _ in 0..50_000 {
            let text: Vec<u8> = (0..random.below(24))
                .map(|_| random.one_of(b"0123456789,,,,()|||| "))
                .collect();
            let text = String::from_utf8(text).unwrap();
            let numbers = text.split(|c: char| !c.is_ascii_digit());
            let numbers: Vec<u16> = numbers.filter_map(|number| number.parse().ok()).collect();
            if let Some(port) = passive_port(&text) {
                let [high, low] = port.to_be_bytes().map(u16::from);
                assert!(numbers.contains(&high) && numbers.contains(&low), "{text}");
            }
            if let Some(port) = extended_port(&text) {
                assert!(numbers.contains(&port), "{text}: {port}");
            }
        }
    }
}
