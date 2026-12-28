//! The commands Multi Streams sends. There are no others: neither those that stop a console's server or open
//! up its system folders, nor any made of free text, can be sent by mistake.

use std::fmt;

use multi_streams_types::remote::RemotePath;

#[derive(Clone, Copy)]
pub(crate) enum Command<'a> {
    User(&'a str),
    Pass(&'a str),
    Feat,
    /// `OPTS UTF8 ON`
    Utf8,
    /// `TYPE I`. The bytes as they are; the only one there is.
    Binary,
    /// ftpsrv's switch for unpacking programs of the console. It goes back and forth.
    UnpackSwitch,
    Cwd(&'a RemotePath),
    Epsv,
    Pasv,
    Rest(u64),
    Retr(&'a RemotePath),
    Stor(&'a RemotePath),
    Appe(&'a RemotePath),
    Size(&'a RemotePath),
    Mlst(&'a RemotePath),
    /// Of the current folder: ftpsrv looks at no other.
    Mlsd,
    List,
    Mkd(&'a RemotePath),
    Rnfr(&'a RemotePath),
    Rnto(&'a RemotePath),
    Dele(&'a RemotePath),
    Noop,
    Quit,
}

impl Command<'_> {
    fn verb(&self) -> &'static str {
        match self {
            Self::User(_) => "USER",
            Self::Pass(_) => "PASS",
            Self::Feat => "FEAT",
            Self::Utf8 => "OPTS UTF8 ON",
            Self::Binary => "TYPE I",
            Self::UnpackSwitch => "SELF",
            Self::Cwd(_) => "CWD",
            Self::Epsv => "EPSV",
            Self::Pasv => "PASV",
            Self::Rest(_) => "REST",
            Self::Retr(_) => "RETR",
            Self::Stor(_) => "STOR",
            Self::Appe(_) => "APPE",
            Self::Size(_) => "SIZE",
            Self::Mlst(_) => "MLST",
            Self::Mlsd => "MLSD",
            Self::List => "LIST",
            Self::Mkd(_) => "MKD",
            Self::Rnfr(_) => "RNFR",
            Self::Rnto(_) => "RNTO",
            Self::Dele(_) => "DELE",
            Self::Noop => "NOOP",
            Self::Quit => "QUIT",
        }
    }

    /// As it is sent, in one piece. `None` for one that would be taken for two.
    ///
    /// Telnet, which FTP is built on, has a byte 0xFF sent twice. The servers of a PS5 know nothing
    /// of it, so `telnet` is off for them.
    pub fn line(&self, telnet: bool) -> Option<Vec<u8>> {
        let argument = match self {
            Self::User(text) | Self::Pass(text) => Some(text.as_bytes().to_vec()),
            Self::Rest(offset) => Some(offset.to_string().into_bytes()),
            Self::Cwd(path)
            | Self::Retr(path)
            | Self::Stor(path)
            | Self::Appe(path)
            | Self::Size(path)
            | Self::Mlst(path)
            | Self::Mkd(path)
            | Self::Rnfr(path)
            | Self::Rnto(path)
            | Self::Dele(path) => Some(path.to_bytes()),
            _ => None,
        };
        let mut line = self.verb().as_bytes().to_vec();
        if let Some(argument) = argument {
            if argument
                .iter()
                .any(|byte| matches!(byte, b'\r' | b'\n' | 0))
            {
                return None;
            }
            line.push(b' ');
            for byte in argument {
                line.push(byte);
                if telnet && byte == 0xff {
                    line.push(byte);
                }
            }
        }
        line.extend_from_slice(b"\r\n");
        Some(line)
    }
}

/// Without what it is about: that may be a password.
impl fmt::Debug for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.verb())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::remote::RemoteName;

    #[test]
    fn a_command_is_one_line_whatever_is_in_it() {
        let path = RemotePath::parse("/data/a b.pkg").unwrap();
        let line = |command: Command<'_>| command.line(true).map(|l| String::from_utf8(l).unwrap());
        assert_eq!(
            line(Command::Stor(&path)).unwrap(),
            "STOR /data/a b.pkg\r\n"
        );
        assert_eq!(
            line(Command::Rest(5_000_000_000)).unwrap(),
            "REST 5000000000\r\n"
        );
        assert_eq!(line(Command::Cwd(&RemotePath::ROOT)).unwrap(), "CWD /\r\n");
        assert_eq!(line(Command::Binary).unwrap(), "TYPE I\r\n");
        for bad in ["a\rb", "a\nDELE x", "a\0"] {
            assert_eq!(line(Command::User(bad)), None);
            assert_eq!(line(Command::Pass(bad)), None);
        }
    }

    #[test]
    fn a_byte_of_255_is_doubled_only_where_telnet_is_known() {
        let name = RemoteName::new([b'a', 0xff]).unwrap();
        let path = RemotePath::ROOT.join(name);
        let command = Command::Size(&path);
        assert_eq!(command.line(true).unwrap(), b"SIZE /a\xff\xff\r\n");
        assert_eq!(command.line(false).unwrap(), b"SIZE /a\xff\r\n");
    }

    #[test]
    fn a_log_shows_no_login() {
        let shown = format!("{:?} {:?}", Command::User("me"), Command::Pass("hunter2"));
        assert_eq!(shown, "USER PASS");
    }
}
