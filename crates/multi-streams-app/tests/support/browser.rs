//! Asks the app what the browser's extension asks, in the way Chrome sends it.

use std::io::{self, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use multi_streams_bridge::EXTENSION_ID;

#[derive(Clone, Copy)]
pub struct Browser {
    pub port: u16,
}

impl Browser {
    /// At a port that is free now, for an app that is still to start.
    pub fn at_a_free_port() -> Self {
        let free = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        Self { port }
    }

    fn ask(self, head: &str, body: &str) -> io::Result<(u16, String)> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port))?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        let host = format!("Host: 127.0.0.1:{}", self.port);
        stream.write_all(format!("{head}\r\n{host}\r\n\r\n{body}").as_bytes())?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        let status = answer.split(' ').nth(1).and_then(|word| word.parse().ok());
        let (_, body) = answer.split_once("\r\n\r\n").unwrap_or_default();
        Ok((status.ok_or(io::ErrorKind::UnexpectedEof)?, body.to_owned()))
    }

    fn post(self, path: &str, body: &str) -> io::Result<(u16, String)> {
        let head = format!(
            "POST {path} HTTP/1.1\r\nOrigin: chrome-extension://{EXTENSION_ID}\r\nContent-Type: \
             application/json\r\nContent-Length: {}\r\nSec-Fetch-Site: none",
            body.len()
        );
        self.ask(&head, body)
    }

    pub fn finds_the_app(self) -> bool {
        let head = "GET /ping HTTP/1.1\r\nSec-Fetch-Site: none\r\nSec-Fetch-Mode: cors";
        let answer = self.ask(head, "");
        answer.is_ok_and(|(status, body)| status == 200 && body.contains("multi-streams"))
    }

    /// Offers a link that needs no quotes, and gives the token if the app wants it.
    pub fn add(self, url: &str) -> io::Result<String> {
        let (status, answer) = self.post("/add", &format!(r#"{{"url":"{url}"}}"#))?;
        let token = answer.split('"').nth(3).unwrap_or_default();
        if status != 200 || token.is_empty() {
            return Err(io::Error::other(format!("{status}: {answer}")));
        }
        Ok(token.to_owned())
    }

    /// Whether the app has the download now. If not, or if nobody answers, the browser keeps it.
    pub fn confirm(self, token: &str) -> bool {
        let answer = self.post("/confirm", &format!(r#"{{"token":"{token}"}}"#));
        answer.is_ok_and(|(status, _)| status == 200)
    }
}
