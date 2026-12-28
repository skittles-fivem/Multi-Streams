//! The words for uploads and servers, and the small decisions behind them. No drawing.

use std::net::IpAddr;

use multi_streams_types::error::{Error, ErrorKind};
use multi_streams_types::format::format_bytes;
use multi_streams_types::ids::NetworkId;
use multi_streams_types::remote::{
    FilesAtOnce, Greeting, ResumeSupport, ServerAddress, ServerSoftware, ServerView,
};
use multi_streams_types::state::NetworkInterface;
use multi_streams_types::upload::{
    Choice, FolderProgress, IfExists, Question, QuestionKind, UploadDetails, UploadStep,
};

use crate::item::plain;

/// The two servers a PS5 can run, and the port each listens on.
pub const FTPSRV_PORT: u16 = 2121;
pub const ETAHEN_PORT: u16 = 1337;

pub const PORT_HINT: &str = "On a PS5, ftpsrv uses port 2121 and etaHEN uses port 1337. The PS5 \
                             shows its address under Settings, Network, Connection Status.";

pub const NO_RESUME: &str = "This server can’t resume uploads. If the connection is lost, the file \
                             starts again.";

pub const NOT_PRIVATE: &str = "FTP is not encrypted: anyone on the way can read what is sent, the \
                               password too.";

pub const OPEN_SERVER: &str = "This server asks for no password. Anyone on its network can read \
                               and change the files on it.";

/// Before it is known whether a server asks for one.
pub const LOGIN_HINT: &str = "Leave the user and the password empty if the server asks for none, as \
                              those of a PS5.";

pub const REPLACES: &str = "The file that is there goes only once the new one is there in full.";

/// What was typed as an address: a host, and a port if there was one.
///
/// Takes `192.168.0.5`, `192.168.0.5:2121` and `ftp://192.168.0.5:2121/`.
pub fn parse_host(typed: &str) -> Result<(String, Option<u16>), &'static str> {
    const SHAPE: &str = "Type an address such as 192.168.0.20 or ps5.local.";
    let typed = typed.trim();
    let rest = match typed.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("ftp") => rest,
        Some((scheme, _))
            if ["ftps", "sftp"]
                .iter()
                .any(|s| scheme.eq_ignore_ascii_case(s)) =>
        {
            return Err("Only plain FTP works in this version.");
        }
        Some(_) => return Err(SHAPE),
        None => typed,
    };
    let rest = rest.split('/').next().unwrap_or_default();
    if rest.contains('@') {
        return Err("Type the user and the password in their own fields.");
    }
    if rest.is_empty() {
        return Err("Type the address of the server.");
    }
    if let Ok(IpAddr::V6(_)) = rest.parse() {
        return Ok((rest.to_owned(), None));
    }
    let (host, port) = match rest.strip_prefix('[').and_then(|rest| rest.split_once(']')) {
        Some((host, after)) => {
            if host.parse::<std::net::Ipv6Addr>().is_err() {
                return Err(SHAPE);
            }
            match after.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None if after.is_empty() => (host, None),
                None => return Err(SHAPE),
            }
        }
        None => match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        },
    };
    let port = port.map(parse_port).transpose()?;
    let is_v6 = host.contains(':');
    let is_named = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_');
    if host.is_empty() || !is_v6 && !host.chars().all(is_named) {
        return Err(SHAPE);
    }
    Ok((host.to_owned(), port))
}

pub fn parse_port(typed: &str) -> Result<u16, &'static str> {
    let port = typed.trim().parse().ok().filter(|port| *port > 0);
    port.ok_or("The port is a number from 1 to 65535.")
}

/// "192.168.1.20:2121", as it is shown next to a server's name.
pub fn address_text(server: &ServerView) -> String {
    let host = plain(&server.address.host);
    if host.contains(':') {
        format!("[{host}]:{}", server.address.port)
    } else {
        format!("{host}:{}", server.address.port)
    }
}

/// Why a server wasn't reached, and what most likely helps. The usual words are about links and the
/// web, and waiting never helps against a wrong port.
pub fn unreached_text(error: &Error, address: &ServerAddress) -> String {
    let (host, port) = (plain(&address.host), address.port);
    let ports = format!("(ftpsrv {FTPSRV_PORT}, etaHEN {ETAHEN_PORT})");
    match error.kind() {
        ErrorKind::ConnectionRefused => format!(
            "Nothing answers on port {port} of {host}. Is the FTP server running, and is the port \
             right? {ports}"
        ),
        ErrorKind::HostNotFound => format!(
            "There is no {host} on your network. Check the address. A PS5 shows its own under \
             Settings, Network, Connection Status."
        ),
        ErrorKind::ConnectionTimedOut | ErrorKind::NoRoute => format!(
            "{host} doesn’t answer on port {port}. Is it on, is the address right, and is its FTP \
             server running? {ports}"
        ),
        _ => plain(error.user_text()),
    }
}

/// What a server says it is.
pub fn software_text(greeting: &Greeting) -> String {
    let name = match greeting.software {
        ServerSoftware::Ftpsrv => "ftpsrv",
        ServerSoftware::EtaHen => "etaHEN",
        ServerSoftware::EtaHenOldFtpsrv => "etaHEN with an old ftpsrv",
        ServerSoftware::Unknown => return "an FTP server".into(),
    };
    match &greeting.version {
        Some(version) => format!("{name} {}", plain(version)),
        None => name.into(),
    }
}

pub fn resume_text(resume: ResumeSupport) -> &'static str {
    match resume {
        ResumeSupport::Proven => "Interrupted uploads go on where they stopped.",
        ResumeSupport::Refused => NO_RESUME,
        ResumeSupport::Unknown => {
            "Whether it can go on with an interrupted upload shows with the first one."
        }
    }
}

/// The networks to start on for this address: for one at home those that are in the same subnet,
/// as nothing else gets there. Empty if none stands out.
pub fn near(host: &str, networks: &[NetworkInterface]) -> Vec<NetworkId> {
    let Ok(IpAddr::V4(host)) = host.parse() else {
        return Vec::new();
    };
    if !(host.is_private() || host.is_link_local() || host.is_loopback()) {
        return Vec::new();
    }
    let same = |network: &&NetworkInterface| {
        network.addresses.iter().any(|address| {
            let (IpAddr::V4(own), Some(bits)) = (address.ip, address.prefix_len) else {
                return false;
            };
            let mask = u32::MAX.checked_shl(32 - u32::from(bits.min(32)));
            let mask = mask.unwrap_or(0);
            bits > 0 && u32::from(own) & mask == u32::from(host) & mask
        })
    };
    let near = networks.iter().filter(same);
    near.map(|network| network.id.clone()).collect()
}

pub const IF_EXISTS: [(IfExists, &str, &str); 4] = [
    (IfExists::Ask, "Ask", "You are asked when a name is taken."),
    (
        IfExists::KeepBoth,
        "Keep both",
        "The new one gets a number after its name.",
    ),
    (IfExists::Replace, "Replace", REPLACES),
    (
        IfExists::Skip,
        "Skip",
        "A file whose name is taken isn’t sent.",
    ),
];

/// The picks for how many files of a folder are sent at the same time.
pub fn files_choices() -> Vec<FilesAtOnce> {
    let fixed = FilesAtOnce::PICKS
        .into_iter()
        .filter_map(FilesAtOnce::fixed);
    std::iter::once(FilesAtOnce::Auto).chain(fixed).collect()
}

pub fn files_word(files: FilesAtOnce) -> String {
    match files {
        FilesAtOnce::Auto => format!("Auto ({})", FilesAtOnce::AUTO),
        FilesAtOnce::Fixed(count) => count.to_string(),
    }
}

/// "1,204".
pub fn count_text(count: u32) -> String {
    let digits = count.to_string();
    let mut text = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

pub fn files_text(count: u32) -> String {
    match count {
        1 => "1 file".into(),
        count => format!("{} files", count_text(count)),
    }
}

/// "1,204 files uploaded. 3 couldn’t be uploaded."
pub fn folder_result(progress: &FolderProgress) -> String {
    let mut text = format!("{} uploaded.", files_text(progress.done));
    if progress.skipped > 0 {
        text += &format!(" {} skipped.", count_text(progress.skipped));
    }
    if progress.failed > 0 {
        text += &format!(" {} couldn’t be uploaded.", count_text(progress.failed));
    }
    text
}

/// What a finished upload can be relied on for.
pub fn result_text(details: &UploadDetails) -> String {
    let host = plain(&details.address.host);
    if let Some(progress) = &details.progress {
        let mut text = folder_result(progress);
        if progress.unsettled > 0 {
            text += &format!(
                " For {} it isn’t certain that all of it arrived. Choose Check again.",
                files_text(progress.unsettled)
            );
        }
        return text;
    }
    match details.files.first().and_then(|file| file.result) {
        Some(result) => {
            let note = result.note(&host);
            [Some(result.text(&host)), note]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        }
        None => "Uploaded, but nothing says that it was checked. Choose Check again.".into(),
    }
}

/// Whether nothing speaks against every file being there in full.
pub fn is_settled(details: &UploadDetails) -> bool {
    match &details.progress {
        Some(progress) => progress.unsettled == 0,
        None => {
            let result = details.files.first().and_then(|file| file.result);
            result.is_some_and(|result| result.is_settled())
        }
    }
}

/// What a file is at, once it isn't simply being sent.
pub fn step_text(step: UploadStep) -> Option<&'static str> {
    match step {
        UploadStep::Checking => Some("Checking what arrived"),
        UploadStep::Renaming => Some("Giving the file its name"),
        UploadStep::Sending | UploadStep::Done => None,
    }
}

// --- questions ----------------------------------------------------------------------------------

/// The file it is about, and how much of it the server has.
pub fn subject(upload: &UploadDetails, question: &Question) -> (String, u64) {
    let file = question
        .file
        .and_then(|index| upload.files.iter().find(|file| file.index == index));
    match file {
        Some(file) => (plain(&file.final_name.text()), file.confirmed),
        None => (plain(&upload.name.text()), upload.confirmed()),
    }
}

/// What an upload waits to be told, in a line.
pub fn question_title(kind: &QuestionKind) -> &'static str {
    match kind {
        QuestionKind::LogIn { refused: false } => "The server wants a user and a password",
        QuestionKind::LogIn { refused: true } => "The server didn’t take the login",
        QuestionKind::NameTaken { .. } => "The name is taken",
        QuestionKind::FolderTaken { .. } => "The folder is there already",
        QuestionKind::SourceChanged => "The file on this PC has changed",
        QuestionKind::PartMissing => "The unfinished file is gone",
        QuestionKind::PartChanged => "The unfinished file isn’t what was sent",
        QuestionKind::CannotResume => "The server can’t go on where it stopped",
        QuestionKind::CannotReadBack => "What is there can’t be compared",
        QuestionKind::KeepsChanging => "The file on the server keeps changing",
        QuestionKind::RenameRefused { .. } => "The file couldn’t get its name",
        QuestionKind::DamagedLater => "The uploaded file has changed since",
    }
}

/// The whole of it. `file` is the file it is about, `sent` what the server has of it.
pub fn question_text(kind: &QuestionKind, host: &str, file: &str, sent: u64) -> String {
    let there = format_bytes(sent as f64);
    match kind {
        QuestionKind::LogIn { refused: false } => {
            format!("{host} wants a user and a password. Only this upload waits for it.")
        }
        QuestionKind::LogIn { refused: true } => {
            format!("{host} didn’t take that user and password. Type them again.")
        }
        QuestionKind::NameTaken {
            name, is_folder, ..
        } => {
            let what = if *is_folder { "a folder" } else { "a file" };
            let name = plain(&name.text());
            format!("There is already {what} called {name} on {host}.")
        }
        QuestionKind::FolderTaken { name } => format!(
            "There is already a folder called {} on {host}.",
            plain(&name.text())
        ),
        QuestionKind::SourceChanged => format!(
            "{file} isn’t the file this upload began with: it was changed or replaced on this PC. \
             {there} of the earlier one are on {host}."
        ),
        QuestionKind::PartMissing => format!(
            "{host} doesn’t have the unfinished {file} any more. A drive may have been unplugged, \
             or somebody deleted it. {there} had arrived."
        ),
        QuestionKind::PartChanged => format!(
            "The unfinished {file} on {host} isn’t what Multi Streams sent, so nothing can be added to it."
        ),
        QuestionKind::CannotResume => {
            format!("{host} won’t let {file} go on where it stopped. It has {there} of it.")
        }
        QuestionKind::CannotReadBack => format!(
            "{host} lets nobody read {file} back, so only its size shows what arrived: {there}. \
             A gap before that wouldn’t be noticed."
        ),
        QuestionKind::KeepsChanging => format!(
            "{file} was repaired several times and still differs from the one on this PC. \
             Restarting the FTP server on {host} can end an old connection that changes it."
        ),
        QuestionKind::RenameRefused { partial, error } => format!(
            "{file} is on {host} in full, but still called {}. {}",
            plain(&partial.text()),
            plain(error.user_text())
        ),
        QuestionKind::DamagedLater => format!(
            "{file} on {host} isn’t whole any more: an old connection cut it after it was finished."
        ),
    }
}

/// An answer's name, and what it does.
pub fn choice_words(choice: Choice, kind: &QuestionKind, sent: u64) -> (&'static str, String) {
    let there = format_bytes(sent as f64);
    match choice {
        Choice::LogIn => ("Log in", String::new()),
        Choice::KeepBoth => (
            "Keep both",
            "The new one gets a number after its name. The one there stays.".into(),
        ),
        Choice::Replace => ("Replace", REPLACES.into()),
        Choice::Skip => (
            "Skip",
            "This file isn’t sent. What is on the server stays as it is.".into(),
        ),
        Choice::NewName => ("Another name", "The one there stays.".into()),
        Choice::Merge => (
            "Use this folder",
            "The files go into the folder that is there. What is in it stays, but for what you \
             choose below."
                .into(),
        ),
        Choice::GoOn => match kind {
            QuestionKind::SourceChanged => (
                "Look again",
                "Put the earlier file back first. Then the upload goes on where it stopped.".into(),
            ),
            QuestionKind::PartMissing => (
                "Look again",
                "Multi Streams looks for the unfinished file once more. Plug the drive in first."
                    .into(),
            ),
            QuestionKind::RenameRefused { .. } => {
                ("Try again", "The server is asked once more.".into())
            }
            QuestionKind::DamagedLater => ("Repair", "What is missing is sent again.".into()),
            QuestionKind::KeepsChanging => {
                ("Try again", "It is compared and repaired once more.".into())
            }
            QuestionKind::CannotResume => (
                "Try again",
                "The server is asked once more to go on.".into(),
            ),
            _ => (
                "Go on by size",
                "The upload goes on after what is there, without comparing it.".into(),
            ),
        },
        Choice::StartAgain => (
            "Start again",
            format!(
                "Everything is sent from the beginning. {there} are already on the server and are \
                 sent once more."
            ),
        ),
        Choice::LeaveAsIs => (
            "Leave it",
            "It stays on the server under the name and as it is now.".into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::error::Error;
    use multi_streams_types::remote::RemoteName;
    use multi_streams_types::state::{NetworkAddress, NetworkKind};
    use multi_streams_types::upload::{Checked, Question, QuestionId, UploadResult};

    #[test]
    fn an_address_is_read_in_every_usual_form() {
        for (typed, host, port) in [
            (" 192.168.0.5 ", "192.168.0.5", None),
            ("192.168.0.5:2121", "192.168.0.5", Some(2121)),
            ("ftp://192.168.0.5:1337/data", "192.168.0.5", Some(1337)),
            ("FTP://ps5.local/", "ps5.local", None),
            ("fe80::1", "fe80::1", None),
            ("[fe80::1]:21", "fe80::1", Some(21)),
        ] {
            assert_eq!(parse_host(typed), Ok((host.to_owned(), port)), "{typed}");
        }
        for wrong in [
            "",
            "ftp://",
            "https://a.test",
            "sftp://a.test",
            "me:secret@192.168.0.5",
            "192.168.0.5:99999",
            "192.168.0.5:0",
            "192.168.0.5:x",
            "a b",
            "[x]:21",
            "a\r\nDELE b",
        ] {
            let error = parse_host(wrong);
            assert!(error.is_err(), "{wrong:?}: {error:?}");
            assert!(!error.unwrap_err().contains("secret"));
        }
    }

    #[test]
    fn a_server_at_home_gets_the_network_it_is_on() {
        let network = |id: &str, ip: &str| NetworkInterface {
            id: id.into(),
            device: id.into(),
            display_name: id.into(),
            addresses: vec![NetworkAddress {
                ip: ip.parse().unwrap(),
                prefix_len: Some(24),
            }],
            kind: NetworkKind::Ethernet,
            mac: None,
        };
        let all = [network("lan", "10.0.7.9"), network("phone", "10.0.8.9")];
        assert_eq!(near("10.0.7.20", &all), ["lan".into()]);
        assert_eq!(near("10.0.9.20", &all), []);
        // Out on the internet every one of them may get there.
        assert_eq!(near("93.184.216.34", &all), []);
        assert_eq!(near("ps5.local", &all), []);
    }

    #[test]
    fn counts_and_folders_read_well() {
        assert_eq!(count_text(7), "7");
        assert_eq!(count_text(1_204), "1,204");
        assert_eq!(count_text(1_234_567), "1,234,567");
        let mut progress = FolderProgress {
            done: 1_204,
            failed: 3,
            ..FolderProgress::default()
        };
        assert_eq!(
            folder_result(&progress),
            "1,204 files uploaded. 3 couldn’t be uploaded."
        );
        progress.failed = 0;
        progress.done = 1;
        assert_eq!(folder_result(&progress), "1 file uploaded.");
    }

    #[test]
    fn only_a_checked_file_counts_as_settled() {
        let held = multi_streams_types::fakes::upload(1, 0);
        let multi_streams_types::state::Transfer::Upload(mut held) = held.transfer else {
            panic!("made as an upload")
        };
        assert!(!is_settled(&held.details), "nobody checked it");
        let mut result = UploadResult {
            checked: Checked::ResumePoints,
            interrupted: false,
            restart_seen: false,
            suspect: false,
            old_writer: false,
        };
        held.details.files[0].result = Some(result);
        assert!(is_settled(&held.details));
        result.suspect = true;
        held.details.files[0].result = Some(result);
        assert!(!is_settled(&held.details));
        assert!(result_text(&held.details).contains("rule out a gap"));
        held.details.progress = Some(FolderProgress {
            done: 5,
            unsettled: 2,
            ..FolderProgress::default()
        });
        assert!(!is_settled(&held.details));
        assert!(result_text(&held.details).contains("For 2 files it isn’t certain"));
    }

    #[test]
    fn every_question_has_words_for_each_answer() {
        let name = RemoteName::new("a.pkg").unwrap();
        for kind in [
            QuestionKind::LogIn { refused: true },
            QuestionKind::NameTaken {
                name: name.clone(),
                is_folder: false,
                size: None,
                modified: None,
            },
            QuestionKind::FolderTaken { name: name.clone() },
            QuestionKind::SourceChanged,
            QuestionKind::PartMissing,
            QuestionKind::PartChanged,
            QuestionKind::CannotResume,
            QuestionKind::CannotReadBack,
            QuestionKind::KeepsChanging,
            QuestionKind::RenameRefused {
                partial: name,
                error: Error::other("no"),
            },
            QuestionKind::DamagedLater,
        ] {
            assert!(!question_title(&kind).is_empty());
            assert!(question_text(&kind, "PS5", "a.pkg", 5 << 30).contains("PS5"));
            let question = Question {
                id: QuestionId(1),
                file: None,
                kind,
            };
            let words: Vec<_> = question
                .choices()
                .iter()
                .map(|choice| choice_words(*choice, &question.kind, 5 << 30))
                .collect();
            for (at, (word, _)) in words.iter().enumerate() {
                let twice = words[..at].iter().any(|(other, _)| other == word);
                assert!(!twice, "{word} twice for {:?}", question.kind);
            }
            for (choice, (_, text)) in question.choices().iter().zip(&words) {
                if *choice == Choice::StartAgain {
                    assert!(text.contains("5.0 GB are already"), "{text}");
                }
            }
        }
    }
}
