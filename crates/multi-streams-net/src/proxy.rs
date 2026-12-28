//! Asking a proxy for a way to a server, over a connection to it that is already open.
//!
//! Nothing past the end of the proxy's answer is read: what follows comes from the server, and some
//! speak first.

use std::io;
use std::net::IpAddr;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use multi_streams_types::error::Error;
use multi_streams_types::state::{ProxyConfig, ProxyType, SavedPassword};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::dns::check_name;
use crate::{NetError, Stage, Stream};

const LONGEST_ANSWER: usize = 64 * 1024;

/// A proxy whose settings can work.
pub struct Proxy {
    pub kind: ProxyType,
    /// A name or an address, without brackets.
    pub host: String,
    pub port: u16,
    username: Option<String>,
    password: String,
}

impl Proxy {
    pub fn new(config: &ProxyConfig) -> Result<Self, NetError> {
        let wrong = |why: &str| Err(NetError::ProxySetting(why.to_owned()));
        let host = config.host.trim();
        let host = host.strip_prefix('[').unwrap_or(host);
        let host = host.strip_suffix(']').unwrap_or(host);
        if host.is_empty() {
            return wrong("Proxy is enabled but no proxy host is configured");
        }
        if host.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return wrong("The proxy host has characters that can’t be in one");
        }
        if config.port == 0 {
            return wrong("Invalid proxy port: 0");
        }
        let username = config.username.clone().filter(|name| !name.is_empty());
        if username
            .iter()
            .any(|name| name.contains(['\r', '\n', '\0']))
        {
            return wrong("The proxy username has characters that can’t be in one");
        }
        let password = match &config.password {
            // It has no use for one.
            _ if config.kind == ProxyType::Socks4 => String::new(),
            SavedPassword::None => String::new(),
            SavedPassword::Known(password) => password.reveal().to_owned(),
            SavedPassword::Unreadable => {
                return wrong("The saved proxy password can’t be read. Enter it again.");
            }
        };
        if config.kind == ProxyType::Socks5 && username.is_some() {
            for (what, text) in [
                ("username", username.as_ref()),
                ("password", Some(&password)),
            ] {
                if text.is_some_and(|text| text.len() > 255) {
                    return wrong(&format!("The proxy {what} is too long for SOCKS5"));
                }
            }
        }
        Ok(Self {
            kind: config.kind,
            host: host.to_owned(),
            port: config.port,
            username,
            password,
        })
    }

    /// For messages.
    pub fn name(&self) -> String {
        with_port(&self.host, self.port)
    }

    /// Asks for a tunnel to a server, whose name the proxy looks up. Fails once the proxy has been
    /// silent for `silence`.
    pub async fn open_tunnel(
        &self,
        stream: &mut Box<dyn Stream>,
        host: &str,
        port: u16,
        silence: Duration,
    ) -> Result<(), NetError> {
        check_name(host)?;
        let mut talk = Talk { stream, silence };
        match self.kind {
            ProxyType::Http | ProxyType::Https => self.connect(&mut talk, host, port).await,
            ProxyType::Socks5 => self.socks5(&mut talk, host, port).await,
            ProxyType::Socks4 => self.socks4(&mut talk, host, port).await,
        }
    }

    async fn connect(&self, talk: &mut Talk<'_>, host: &str, port: u16) -> Result<(), NetError> {
        let target = with_port(host, port);
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(username) = &self.username {
            let login = BASE64.encode(format!("{username}:{}", self.password));
            request += &format!("Proxy-Authorization: Basic {login}\r\n");
        }
        request += "User-Agent: MultiStreams/1.0\r\nProxy-Connection: Keep-Alive\r\n\r\n";
        talk.say(request.as_bytes()).await?;

        let mut answer = Vec::with_capacity(256);
        while !answer.ends_with(b"\r\n\r\n") {
            if answer.len() == LONGEST_ANSWER {
                return Err(NetError::ProxyRejected("its answer never ends".to_owned()));
            }
            let [byte] = talk.hear().await?;
            answer.push(byte);
        }
        let text = String::from_utf8_lossy(&answer);
        let line = text.lines().next().unwrap_or_default().trim();
        match http_status(line) {
            Some(200..=299) => Ok(()),
            Some(407) => Err(NetError::ProxyAuthentication { proxy: self.name() }),
            _ => {
                // Whatever it says, it can't mess up a log.
                let shown: String = line.chars().filter(|c| !c.is_control()).take(200).collect();
                Err(NetError::ProxyRejected(shown))
            }
        }
    }

    async fn socks5(&self, talk: &mut Talk<'_>, host: &str, port: u16) -> Result<(), NetError> {
        let mut request = vec![5, 1, 0];
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => {
                request.push(1);
                request.extend(ip.octets());
            }
            Ok(IpAddr::V6(ip)) => {
                request.push(4);
                request.extend(ip.octets());
            }
            Err(_) => {
                request.push(3);
                push_short(&mut request, host)?;
            }
        }
        request.extend(port.to_be_bytes());

        let greeting: &[u8] = match self.username {
            Some(_) => &[5, 2, 0, 2],
            None => &[5, 1, 0],
        };
        talk.say(greeting).await?;
        let refused = || NetError::SocksAuthentication { proxy: self.name() };
        match (talk.hear().await?, &self.username) {
            ([5, 0], _) => {}
            ([5, 2], Some(username)) => {
                let mut login = vec![1];
                push_short(&mut login, username)?;
                push_short(&mut login, &self.password)?;
                talk.say(&login).await?;
                let [_, status] = talk.hear().await?;
                if status != 0 {
                    return Err(refused());
                }
            }
            // It wants a login there is none for, or another kind of one.
            ([5, _], _) => return Err(refused()),
            ([version, _], _) => return Err(not_socks5(version)),
        }

        talk.say(&request).await?;
        let [version, status, _, address] = talk.hear().await?;
        if version != 5 {
            return Err(not_socks5(version));
        }
        if status != 0 {
            let why = match status {
                1 => "General SOCKS server failure",
                2 => "Connection not allowed by ruleset",
                3 => "Network unreachable",
                4 => "Host unreachable",
                5 => "Connection refused",
                6 => "TTL expired",
                7 => "Command not supported",
                8 => "Address type not supported",
                code => return Err(rejected(5, &format!("Error code {code:#04x}"))),
            };
            return Err(rejected(5, why));
        }
        // The address it connected from is of no use, but has to be read.
        let length = match address {
            1 => 4,
            3 => {
                let [length] = talk.hear().await?;
                length
            }
            4 => 16,
            other => return Err(rejected(5, &format!("Unknown address type {other}"))),
        };
        for _ in 0..usize::from(length) + 2 {
            let [_] = talk.hear().await?;
        }
        Ok(())
    }

    async fn socks4(&self, talk: &mut Talk<'_>, host: &str, port: u16) -> Result<(), NetError> {
        let mut request = vec![4, 1];
        request.extend(port.to_be_bytes());
        let (ip, name) = match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => (ip.octets(), None),
            // This address, which is nobody's, says that a name follows.
            _ => ([0, 0, 0, 1], Some(host)),
        };
        request.extend(ip);
        request.extend(self.username.as_deref().unwrap_or_default().bytes());
        request.push(0);
        if let Some(name) = name {
            request.extend(name.bytes());
            request.push(0);
        }
        talk.say(&request).await?;
        let [_, status, ..]: [u8; 8] = talk.hear().await?;
        let why = match status {
            0x5a => return Ok(()),
            0x5b => "Request rejected or failed",
            0x5c => "Request failed: client not running identd",
            0x5d => "Request failed: identd reported different user-id",
            code => return Err(rejected(4, &format!("Error code {code:#04x}"))),
        };
        Err(rejected(4, why))
    }
}

fn rejected(version: u8, why: &str) -> NetError {
    NetError::SocksRejected(format!("{why} (SOCKS{version})"))
}

fn not_socks5(version: u8) -> NetError {
    NetError::SocksRejected(format!("Invalid SOCKS5 version response ({version})"))
}

/// With its length before it, in one byte.
fn push_short(out: &mut Vec<u8>, text: &str) -> Result<(), NetError> {
    let length = u8::try_from(text.len())
        .map_err(|_| rejected(5, "The server’s name is too long for it"))?;
    out.push(length);
    out.extend(text.bytes());
    Ok(())
}

fn with_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn http_status(line: &str) -> Option<u16> {
    let mut words = line.split_whitespace();
    words.next()?.strip_prefix("HTTP/1.")?;
    words.next()?.parse().ok()
}

struct Talk<'a> {
    stream: &'a mut Box<dyn Stream>,
    silence: Duration,
}

impl Talk<'_> {
    async fn say(&mut self, data: &[u8]) -> Result<(), NetError> {
        let write = async {
            self.stream.write_all(data).await?;
            self.stream.flush().await
        };
        within(self.silence, write).await
    }

    async fn hear<const N: usize>(&mut self) -> Result<[u8; N], NetError> {
        let mut data = [0; N];
        within(self.silence, self.stream.read_exact(&mut data)).await?;
        Ok(data)
    }
}

async fn within<T>(
    silence: Duration,
    work: impl Future<Output = io::Result<T>>,
) -> Result<T, NetError> {
    let done = timeout(silence, work)
        .await
        .map_err(|_| NetError::TimedOut(Stage::Proxy))?;
    done.map_err(|error| {
        let kind = Error::from_connection(&error).kind();
        let text = if error.kind() == io::ErrorKind::UnexpectedEof {
            "Proxy connection closed unexpectedly".to_owned()
        } else {
            format!("Proxy connection: {error}")
        };
        NetError::Connect(Error::new(kind, text))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::error::ErrorKind;
    use multi_streams_types::state::Secret;
    use tokio::io::duplex;

    fn config(kind: ProxyType, login: Option<(&str, &str)>) -> ProxyConfig {
        ProxyConfig {
            enabled: true,
            kind,
            host: "proxy.test".into(),
            port: 8080,
            username: login.map(|(name, _)| name.into()),
            password: login.map_or(SavedPassword::None, |(_, password)| {
                SavedPassword::Known(Secret::new(password))
            }),
        }
    }

    /// Plays a proxy that gives these answers. Returns the result, what the proxy was sent, and
    /// what is left for the server's side to say.
    async fn talk(
        config: &ProxyConfig,
        host: &str,
        answers: &[u8],
    ) -> (Result<(), NetError>, Vec<u8>, Vec<u8>) {
        let (near, mut far) = duplex(256 * 1024);
        far.write_all(answers).await.unwrap();
        far.shutdown().await.unwrap();
        let mut near: Box<dyn Stream> = Box::new(near);
        let proxy = Proxy::new(config).unwrap();
        let second = Duration::from_secs(1);
        let result = proxy.open_tunnel(&mut near, host, 443, second).await;
        let (mut sent, mut left) = (Vec::new(), Vec::new());
        near.read_to_end(&mut left).await.unwrap();
        drop(near);
        far.read_to_end(&mut sent).await.unwrap();
        (result, sent, left)
    }

    fn kind(result: Result<(), NetError>) -> ErrorKind {
        Error::from(result.unwrap_err()).kind()
    }

    #[tokio::test]
    async fn an_http_proxy_gets_a_name_a_login_and_keeps_its_hands_off_the_rest() {
        let proxy = config(ProxyType::Http, Some(("user", "pass")));
        let answer = b"HTTP/1.1 200 OK\r\nX: y\r\n\r\n200 news server ready\r\n";
        let (result, sent, left) = talk(&proxy, "files.test", answer).await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            String::from_utf8(sent).unwrap(),
            "CONNECT files.test:443 HTTP/1.1\r\nHost: files.test:443\r\n\
             Proxy-Authorization: Basic dXNlcjpwYXNz\r\n\
             User-Agent: MultiStreams/1.0\r\nProxy-Connection: Keep-Alive\r\n\r\n"
        );
        assert_eq!(left, b"200 news server ready\r\n");

        let nobody = config(ProxyType::Https, None);
        let (result, sent, _) = talk(&nobody, "2001:db8::1", b"HTTP/1.0 200\r\n\r\n").await;
        assert_eq!(result, Ok(()));
        let sent = String::from_utf8(sent).unwrap();
        assert!(sent.starts_with(
            "CONNECT [2001:db8::1]:443 HTTP/1.1\r\nHost: [2001:db8::1]:443\r\nUser-Agent"
        ));
        // A name without a password sends an empty one.
        let mut half = config(ProxyType::Http, Some(("user", "")));
        half.password = SavedPassword::None;
        let (_, sent, _) = talk(&half, "a.test", b"").await;
        assert!(
            String::from_utf8(sent)
                .unwrap()
                .contains("Basic dXNlcjo=\r\n")
        );
    }

    #[tokio::test]
    async fn an_http_proxy_says_no() {
        let proxy = config(ProxyType::Http, None);
        for (answer, expected) in [
            (
                &b"HTTP/1.1 407 No\r\n\r\n"[..],
                ErrorKind::ProxyAuthentication,
            ),
            (b"HTTP/1.1 502 Bad\r\n\r\n", ErrorKind::ProxyConnectRejected),
            (b"HTTP/1.1 301 x\r\n\r\n", ErrorKind::ProxyConnectRejected),
            (b"SSH-2.0-200 200\r\n\r\n", ErrorKind::ProxyConnectRejected),
            (b"\r\n\r\n", ErrorKind::ProxyConnectRejected),
            (b"HTTP/1.1 200 OK\r\n", ErrorKind::ConnectionInterrupted),
            (&[b'a'; LONGEST_ANSWER + 9], ErrorKind::ProxyConnectRejected),
        ] {
            assert_eq!(kind(talk(&proxy, "a.test", answer).await.0), expected);
        }
        let (result, ..) = talk(&proxy, "a.test", b"HTTP/1.1 502 \x1b[2JBad\r\n\r\n").await;
        let text = result.unwrap_err().to_string();
        assert_eq!(text, "Proxy CONNECT failed: HTTP/1.1 502 [2JBad");
    }

    #[tokio::test]
    async fn socks5_logs_in_and_passes_every_form_of_address() {
        let proxy = config(ProxyType::Socks5, Some(("me", "pw")));
        let mut login = b"\x05\x02\x00\x02\x01\x02me\x02pw".to_vec();
        for (host, address, bound) in [
            ("a.test", &b"\x03\x06a.test"[..], &b"\x01abcd"[..]),
            ("192.0.2.1", b"\x01\xc0\x00\x02\x01", b"\x03\x02hi"),
            (
                "2001:db8::1",
                b"\x04\x20\x01\x0d\xb8\0\0\0\0\0\0\0\0\0\0\0\x01",
                b"\x04abcdefghijklmnop",
            ),
        ] {
            let answers = [&b"\x05\x02\x01\x00\x05\x00\x00"[..], bound, b"\0\x50early"].concat();
            let (result, sent, left) = talk(&proxy, host, &answers).await;
            assert_eq!(result, Ok(()), "{host}");
            let expected = [&login[..], b"\x05\x01\x00", address, b"\x01\xbb"].concat();
            assert_eq!(sent, expected, "{host}");
            assert_eq!(left, b"early");
        }
        // It may not ask for the login; then it doesn't get it.
        login.truncate(4);
        let (result, sent, _) = talk(&proxy, "a.test", b"\x05\0\x05\0\0\x01abcd\0\x50").await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            sent,
            [&login[..], b"\x05\x01\x00\x03\x06a.test\x01\xbb"].concat()
        );
    }

    #[tokio::test]
    async fn socks5_says_no() {
        let open = config(ProxyType::Socks5, None);
        let login = config(ProxyType::Socks5, Some(("me", "pw")));
        for (proxy, answer, expected) in [
            (&open, &b"\x04\0"[..], ErrorKind::SocksRejected),
            (&open, b"\x05\xff", ErrorKind::Socks5Authentication),
            (&open, b"\x05\x02", ErrorKind::Socks5Authentication),
            (&login, b"\x05\x02\x01\x01", ErrorKind::Socks5Authentication),
            (&open, b"\x05\0\x05\x05\0\x01", ErrorKind::SocksRejected),
            (&open, b"\x05\0\x04\0\0\x01", ErrorKind::SocksRejected),
            (&open, b"\x05\0\x05\0\0\x09", ErrorKind::SocksRejected),
            (&open, b"\x05\0\x05", ErrorKind::ConnectionInterrupted),
        ] {
            assert_eq!(kind(talk(proxy, "a.test", answer).await.0), expected);
        }
        let (result, ..) = talk(&open, "a.test", b"\x05\0\x05\x05\0\x01").await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Connection refused")
        );
        for host in ["", "a.test\r\nX: y", "a\0b"] {
            let (result, sent, _) = talk(&open, host, b"").await;
            assert_eq!((kind(result), sent.len()), (ErrorKind::HostNotFound, 0));
        }
        let (result, sent, _) = talk(&open, &"a".repeat(256), b"\x05\0").await;
        assert_eq!(kind(result), ErrorKind::SocksRejected);
        assert_eq!(
            sent, b"",
            "nothing may go out before the lengths are known to fit"
        );
    }

    #[tokio::test]
    async fn socks4_sends_an_address_or_a_name() {
        let me = config(ProxyType::Socks4, Some(("me", "unused")));
        let yes = b"\0\x5a\0\0\0\0\0\0early";
        let (result, sent, left) = talk(&me, "192.0.2.1", yes).await;
        assert_eq!(result, Ok(()));
        assert_eq!(sent, b"\x04\x01\x01\xbb\xc0\x00\x02\x01me\0");
        assert_eq!(left, b"early");
        let nobody = config(ProxyType::Socks4, None);
        let (_, sent, _) = talk(&nobody, "a.test", yes).await;
        assert_eq!(sent, b"\x04\x01\x01\xbb\0\0\0\x01\0a.test\0");
        for (code, text) in [
            (0x5b, "rejected"),
            (0x5c, "identd"),
            (0x5d, "user-id"),
            (9, "0x09"),
        ] {
            let (result, ..) = talk(&me, "a.test", &[0, code, 0, 0, 0, 0, 0, 0]).await;
            let error = result.unwrap_err();
            assert!(error.to_string().contains(text), "{error}");
            assert!(matches!(error, NetError::SocksRejected(_)));
        }
    }

    #[test]
    fn settings_that_cannot_work_are_refused() {
        let good = config(ProxyType::Socks5, Some(("me", "pw")));
        let with = |change: &dyn Fn(&mut ProxyConfig)| {
            let mut config = good.clone();
            change(&mut config);
            Proxy::new(&config).map(|proxy| proxy.name())
        };
        assert_eq!(with(&|_| {}).unwrap(), "proxy.test:8080");
        assert_eq!(with(&|c| c.host = " [::1] ".into()).unwrap(), "[::1]:8080");
        let long = "a".repeat(256);
        let changes: [&dyn Fn(&mut ProxyConfig); 9] = [
            &|c| c.host = "  ".into(),
            &|c| c.host = "[]".into(),
            &|c| c.host = "a\r\nb".into(),
            &|c| c.port = 0,
            &|c| c.username = Some("a\r\nX: y".into()),
            &|c| c.username = Some("a\0b".into()),
            &|c| c.username = Some(long.clone()),
            &|c| c.password = SavedPassword::Known(Secret::new(long.clone())),
            &|c| c.password = SavedPassword::Unreadable,
        ];
        for (at, change) in changes.into_iter().enumerate() {
            let result = with(change);
            assert!(matches!(result, Err(NetError::ProxySetting(_))), "{at}");
        }
        // SOCKS4 has no password to miss.
        let socks4 = |c: &mut ProxyConfig| {
            c.kind = ProxyType::Socks4;
            c.password = SavedPassword::Unreadable;
        };
        assert!(with(&socks4).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_proxy_is_given_up_on() {
        for kind in [ProxyType::Http, ProxyType::Socks4, ProxyType::Socks5] {
            let (near, _far) = duplex(1024);
            let mut near: Box<dyn Stream> = Box::new(near);
            let proxy = Proxy::new(&config(kind, None)).unwrap();
            let silence = Duration::from_secs(15);
            let result = proxy.open_tunnel(&mut near, "a.test", 80, silence).await;
            assert_eq!(result, Err(NetError::TimedOut(Stage::Proxy)));
        }
    }
}
