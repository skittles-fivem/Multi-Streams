//! What is kept of an upload, as JSON (08, 15.2). Read strictly, unlike the rest of a record: an
//! offset, a name or a mark that is off by anything could make a file with a gap look whole, or
//! have the wrong file written to. So whatever makes no sense makes the whole record damaged.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use multi_streams_types::error::Error;
use multi_streams_types::identity::FileIdentity;
use multi_streams_types::protocol::Protocol;
use multi_streams_types::remote::{
    FilesAtOnce, Greeting, Protection, RemoteName, RemotePath, ServerAddress, ServerSoftware,
};
use multi_streams_types::upload::{
    Checked, DataPorts, FileState, FileUpload, FolderProgress, IfExists, LeftOut, PlannedFile,
    Question, QuestionId, QuestionKind, ResumePoint, SourceFile, UploadDetails, UploadPlan,
    UploadResult, UploadStep, WaitReason, Waiting,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

use crate::json::{Fields, Object, count, names, path_text, put};
use crate::record::{read_error, write_error};

names!(protocol_name, protocol_from, Protocol,
    Protocol::Http => "http",
    Protocol::Https => "https",
    Protocol::Ftp => "ftp",
    Protocol::Ftps => "ftps",
    Protocol::Sftp => "sftp",
);
names!(protection_name, protection_from, Protection,
    Protection::None => "none",
    Protection::Tls => "tls",
);
names!(exists_name, exists_from, IfExists,
    IfExists::Ask => "ask",
    IfExists::KeepBoth => "keepBoth",
    IfExists::Replace => "replace",
    IfExists::Skip => "skip",
);
names!(step_name, step_from, UploadStep,
    UploadStep::Sending => "sending",
    UploadStep::Checking => "checking",
    UploadStep::Renaming => "renaming",
    UploadStep::Done => "done",
);
names!(checked_name, checked_from, Checked,
    Checked::SizeOnly => "size",
    Checked::ResumePoints => "resumePoints",
    Checked::WholeFile => "wholeFile",
);

// --- names and addresses ------------------------------------------------------------------------

/// As text where it is Unicode, and otherwise as its bytes too: a server takes any.
fn write_bytes(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => json!({
            "text": String::from_utf8_lossy(bytes),
            "bytes": STANDARD.encode(bytes),
        }),
    }
}

fn read_bytes(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::String(text) => Some(text.clone().into_bytes()),
        Value::Object(both) => STANDARD.decode(both.text("bytes")?).ok(),
        _ => None,
    }
}

fn write_name(name: &RemoteName) -> Value {
    write_bytes(name.as_bytes())
}

fn read_name(value: &Value) -> Option<RemoteName> {
    RemoteName::new(read_bytes(value)?)
}

pub(crate) fn write_path(path: &RemotePath) -> Value {
    write_bytes(&path.to_bytes())
}

pub(crate) fn read_path(value: &Value) -> Option<RemotePath> {
    let bytes = read_bytes(value)?;
    let path = RemotePath::parse(&bytes).ok()?;
    // Only as it was written: what was left out of it may have meant something else.
    (path.to_bytes() == bytes).then_some(path)
}

pub(crate) fn write_address(address: &ServerAddress) -> Object {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "protocol", Some(protocol_name(address.protocol)));
    put(out, "protection", Some(protection_name(address.protection)));
    put(out, "host", Some(address.host.as_str()));
    put(out, "port", Some(address.port));
    put(out, "username", Some(address.user.as_str()));
    object
}

/// `None` rather than a guess: a password goes where this says.
pub(crate) fn read_address(object: &Object) -> Option<ServerAddress> {
    Some(ServerAddress {
        protocol: protocol_from(object.text("protocol")?)?,
        protection: protection_from(object.text("protection")?)?,
        host: object.owned("host").filter(|host| !host.is_empty())?,
        port: port(object, "port")?,
        user: object.owned("username")?,
    })
}

fn port(object: &Object, key: &str) -> Option<u16> {
    let port = u16::try_from(object.count(key)?).ok()?;
    (port > 0).then_some(port)
}

pub(crate) fn write_greeting(greeting: &Greeting) -> Object {
    let software = match greeting.software {
        ServerSoftware::Ftpsrv => "ftpsrv",
        ServerSoftware::EtaHen => "etaHEN",
        ServerSoftware::EtaHenOldFtpsrv => "etaHENOldFtpsrv",
        ServerSoftware::Unknown => "unknown",
    };
    let mut object = Object::new();
    put(&mut object, "software", Some(software));
    put(&mut object, "version", greeting.version.as_deref());
    put(&mut object, "pid", greeting.pid);
    object
}

pub(crate) fn read_greeting(object: &Object) -> Greeting {
    Greeting {
        software: match object.text("software") {
            Some("ftpsrv") => ServerSoftware::Ftpsrv,
            Some("etaHEN") => ServerSoftware::EtaHen,
            Some("etaHENOldFtpsrv") => ServerSoftware::EtaHenOldFtpsrv,
            _ => ServerSoftware::Unknown,
        },
        version: object.owned("version"),
        pid: object.small_count("pid"),
    }
}

pub(crate) fn write_at_once(files: FilesAtOnce) -> Value {
    match files {
        FilesAtOnce::Auto => "auto".into(),
        FilesAtOnce::Fixed(files) => files.get().into(),
    }
}

/// One that can't be picked is as good as none: Auto.
pub(crate) fn read_at_once(value: Option<&Value>) -> FilesAtOnce {
    let files = value.and_then(count).and_then(|n| u8::try_from(n).ok());
    files.and_then(FilesAtOnce::fixed).unwrap_or_default()
}

// --- the source ---------------------------------------------------------------------------------

fn write_identity(identity: &FileIdentity) -> String {
    format!("{}:{}", identity.volume(), identity.file())
}

fn read_identity(text: &str) -> Option<FileIdentity> {
    let (volume, file) = text.split_once(':')?;
    FileIdentity::from_saved(volume, file)
}

/// `[path, identity, size, modified, changed]`, short as there can be thousands. The times as text,
/// because a JSON number may lose digits on the way.
fn write_source(source: &SourceFile) -> Result<Vec<Value>, Error> {
    Ok(vec![
        path_text(&source.path)?.into(),
        write_identity(&source.identity).into(),
        source.size.into(),
        source.modified.to_string().into(),
        source.changed.map(|changed| changed.to_string()).into(),
    ])
}

fn read_source(value: &[Value]) -> Option<SourceFile> {
    let [path, identity, size, modified, changed] = value else {
        return None;
    };
    let path = Path::new(path.as_str()?);
    Some(SourceFile {
        path: path.is_absolute().then(|| path.to_owned())?,
        identity: read_identity(identity.as_str()?)?,
        size: count(size)?,
        modified: modified.as_str()?.parse().ok()?,
        changed: match changed {
            Value::Null => None,
            changed => Some(changed.as_str()?.parse().ok()?),
        },
    })
}

// --- one file -----------------------------------------------------------------------------------

fn write_result(result: &UploadResult) -> Value {
    json!({
        "checked": checked_name(result.checked),
        "interrupted": result.interrupted,
        "restartSeen": result.restart_seen,
        "suspect": result.suspect,
        "oldWriter": result.old_writer,
    })
}

fn read_result(value: &Value) -> Option<UploadResult> {
    let result = value.as_object()?;
    Some(UploadResult {
        checked: checked_from(result.text("checked")?)?,
        interrupted: result.flag("interrupted")?,
        restart_seen: result.flag("restartSeen")?,
        suspect: result.flag("suspect")?,
        old_writer: result.flag("oldWriter")?,
    })
}

fn write_file(file: &FileUpload) -> Result<Value, Error> {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "index", Some(file.index));
    put(out, "source", Some(write_source(&file.source)?));
    put(out, "folder", Some(write_path(&file.folder)));
    put(out, "finalName", Some(write_name(&file.final_name)));
    put(
        out,
        "partialName",
        file.partial_name.as_ref().map(write_name),
    );
    put(out, "inPlace", Some(file.in_place));
    put(out, "ifExists", Some(exists_name(file.if_exists)));
    put(out, "step", Some(step_name(file.step)));
    put(out, "sentMark", Some(file.sent_mark));
    put(out, "confirmed", Some(file.confirmed));
    put(out, "comparedTo", Some(file.compared_to));
    put(out, "rewriting", Some(file.rewriting));
    put(out, "suspectFrom", file.suspect_from);
    put(out, "restartSeen", Some(file.restart_seen));
    let points = file.resume_points.iter().map(|point| {
        json!({
            "from": point.from,
            "oldWriterUpTo": point.old_writer_up_to,
            "checked": point.checked,
        })
    });
    put(out, "resumePoints", Some(points.collect::<Value>()));
    let old = file.old_writer;
    let old = old.map(|old| json!({ "localPort": old.local, "remotePort": old.remote }));
    put(out, "oldWriter", old);
    put(out, "result", file.result.as_ref().map(write_result));
    Ok(object.into())
}

/// A field that may be left out, but not be nonsense: that is the outer `None`.
fn optional<T>(
    object: &Object,
    key: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<T>> {
    match object.get(key) {
        None => Some(None),
        Some(value) => read(value).map(Some),
    }
}

fn read_file(value: &Value) -> Option<FileUpload> {
    let file = value.as_object()?;
    let points = file.list("resumePoints")?.iter().map(|point| {
        let point = point.as_object()?;
        Some(ResumePoint {
            from: point.count("from")?,
            old_writer_up_to: point.count("oldWriterUpTo")?,
            checked: point.flag("checked")?,
        })
    });
    let file = FileUpload {
        index: file.small_count("index")?,
        source: read_source(file.list("source")?)?,
        folder: read_path(file.get("folder")?)?,
        final_name: read_name(file.get("finalName")?)?,
        partial_name: optional(file, "partialName", read_name)?,
        in_place: file.flag("inPlace")?,
        if_exists: exists_from(file.text("ifExists")?)?,
        step: step_from(file.text("step")?)?,
        sent_mark: file.count("sentMark")?,
        confirmed: file.count("confirmed")?,
        compared_to: file.count("comparedTo")?,
        rewriting: file.flag("rewriting")?,
        suspect_from: optional(file, "suspectFrom", count)?,
        restart_seen: file.flag("restartSeen")?,
        resume_points: points.collect::<Option<_>>()?,
        old_writer: optional(file, "oldWriter", |old| {
            let old = old.as_object()?;
            Some(DataPorts {
                local: u16::try_from(old.count("localPort")?).ok()?,
                remote: u16::try_from(old.count("remotePort")?).ok()?,
            })
        })?,
        result: optional(file, "result", read_result)?,
    };
    adds_up(&file).then_some(file)
}

/// Whether its offsets and names can be: what the upload loop never breaks, and relies on.
fn adds_up(file: &FileUpload) -> bool {
    let size = file.source.size;
    let is_done = file.step == UploadStep::Done;
    file.compared_to <= file.confirmed
        && file.confirmed <= file.sent_mark
        && file.sent_mark <= size
        && file.suspect_from.is_none_or(|from| from <= size)
        && (file.resume_points.iter()).all(|p| p.from <= size && p.old_writer_up_to <= size)
        // Only a name of our own is ever written to, unless the user agreed to a repair.
        && file.partial_name.as_ref().is_none_or(RemoteName::is_partial)
        && (file.partial_path().is_some() || file.sent_mark == 0)
        && is_done == file.result.is_some()
        && (file.step < UploadStep::Renaming || file.confirmed == size)
}

// --- all of it ----------------------------------------------------------------------------------

pub(crate) fn write(upload: &UploadDetails) -> Result<Object, Error> {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "server", upload.server.map(|id| id.to_string()));
    put(out, "address", Some(write_address(&upload.address)));
    put(out, "folder", Some(write_path(&upload.folder)));
    put(out, "name", Some(write_name(&upload.name)));
    put(out, "ifExists", Some(exists_name(upload.if_exists)));
    put(out, "checkWhole", Some(upload.check_whole));
    put(
        out,
        "greeting",
        upload.greeting.as_ref().map(write_greeting),
    );
    if let Some(folder) = &upload.progress {
        // Its counts are made again from its list of files.
        let progress = json!({
            "source": path_text(&folder.source)?,
            "filesAtOnce": write_at_once(folder.files_at_once),
            "total": folder.total,
            "done": folder.done,
            "skipped": folder.skipped,
            "failed": folder.failed,
            "doneBytes": folder.done_bytes,
            "unsettled": folder.unsettled,
            "isOurs": folder.is_ours,
        });
        put(out, "progress", Some(progress));
    }
    let files = upload.files.iter().map(write_file);
    put(out, "files", Some(files.collect::<Result<Vec<_>, _>>()?));
    put(
        out,
        "question",
        upload.question.as_ref().map(write_question),
    );
    if let Some(waiting) = &upload.waiting {
        let mut object = Object::new();
        let (reason, path) = match &waiting.reason {
            WaitReason::Server(error) => {
                put(&mut object, "error", Some(write_error(error)));
                ("server", None)
            }
            WaitReason::SourceMissing(path) => ("sourceMissing", Some(path)),
            WaitReason::SourceInUse(path) => ("sourceInUse", Some(path)),
        };
        put(&mut object, "reason", Some(reason));
        let path = path.map(|path| path_text(path)).transpose()?;
        put(&mut object, "path", path);
        put(&mut object, "since", Some(waiting.since));
        put(out, "waiting", Some(object));
    }
    Ok(object)
}

/// `None` for one that isn't whole, or doesn't add up.
pub(crate) fn read(upload: &Object) -> Option<UploadDetails> {
    let progress = optional(upload, "progress", |folder| {
        let folder = folder.as_object()?;
        Some(FolderProgress {
            source: folder.full_path("source")?,
            files_at_once: read_at_once(folder.get("filesAtOnce")),
            total: folder.small_count("total")?,
            done: folder.small_count("done")?,
            skipped: folder.small_count("skipped")?,
            failed: folder.small_count("failed")?,
            done_bytes: folder.count("doneBytes")?,
            unsettled: folder.small_count("unsettled")?,
            // Older records don't say.
            is_ours: folder.flag("isOurs").unwrap_or(false),
        })
    })?;
    let files = upload.list("files")?.iter().map(read_file);
    let details = UploadDetails {
        server: optional(upload, "server", |id| id.as_str()?.parse().ok())?,
        address: read_address(upload.object("address")?)?,
        folder: read_path(upload.get("folder")?)?,
        name: read_name(upload.get("name")?)?,
        if_exists: exists_from(upload.text("ifExists")?)?,
        check_whole: upload.flag("checkWhole")?,
        greeting: upload.object("greeting").map(read_greeting),
        progress,
        files: files.collect::<Option<_>>()?,
        question: optional(upload, "question", read_question)?,
        waiting: optional(upload, "waiting", |waiting| {
            let waiting = waiting.as_object()?;
            Some(Waiting {
                reason: match waiting.text("reason")? {
                    "server" => WaitReason::Server(read_error(waiting.get("error"))?),
                    "sourceMissing" => WaitReason::SourceMissing(waiting.full_path("path")?),
                    "sourceInUse" => WaitReason::SourceInUse(waiting.full_path("path")?),
                    _ => return None,
                },
                since: waiting.millis("since")?,
            })
        })?,
    };
    let mut indexes = BTreeSet::new();
    let mut partials = BTreeSet::new();
    let alone = details.files.iter().all(|file| {
        let partial = file.partial_path();
        indexes.insert(file.index) && partial.is_none_or(|partial| partials.insert(partial))
    });
    let is_one = matches!(&details.files[..], [file] if file.index == 0);
    (alone && (details.is_folder() || is_one)).then_some(details)
}

// --- questions ----------------------------------------------------------------------------------

fn write_question(question: &Question) -> Value {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "id", Some(question.id.0));
    put(out, "file", question.file);
    let kind = match &question.kind {
        QuestionKind::LogIn { refused } => {
            put(out, "refused", Some(*refused));
            "logIn"
        }
        QuestionKind::NameTaken {
            name,
            is_folder,
            size,
            modified,
        } => {
            put(out, "name", Some(write_name(name)));
            put(out, "isFolder", Some(*is_folder));
            put(out, "size", *size);
            put(out, "modified", *modified);
            "nameTaken"
        }
        QuestionKind::FolderTaken { name } => {
            put(out, "name", Some(write_name(name)));
            "folderTaken"
        }
        QuestionKind::SourceChanged => "sourceChanged",
        QuestionKind::PartMissing => "partMissing",
        QuestionKind::PartChanged => "partChanged",
        QuestionKind::CannotResume => "cannotResume",
        QuestionKind::CannotReadBack => "cannotReadBack",
        QuestionKind::KeepsChanging => "keepsChanging",
        QuestionKind::RenameRefused { partial, error } => {
            put(out, "name", Some(write_name(partial)));
            put(out, "error", Some(write_error(error)));
            "renameRefused"
        }
        QuestionKind::DamagedLater => "damagedLater",
    };
    put(out, "kind", Some(kind));
    object.into()
}

fn read_question(value: &Value) -> Option<Question> {
    let question = value.as_object()?;
    let name = || read_name(question.get("name")?);
    Some(Question {
        id: QuestionId(question.count("id")?),
        file: optional(question, "file", |file| count(file)?.try_into().ok())?,
        kind: match question.text("kind")? {
            "logIn" => QuestionKind::LogIn {
                refused: question.flag("refused")?,
            },
            "nameTaken" => QuestionKind::NameTaken {
                name: name()?,
                is_folder: question.flag("isFolder")?,
                size: question.count("size"),
                modified: question.millis("modified"),
            },
            "folderTaken" => QuestionKind::FolderTaken { name: name()? },
            "sourceChanged" => QuestionKind::SourceChanged,
            "partMissing" => QuestionKind::PartMissing,
            "partChanged" => QuestionKind::PartChanged,
            "cannotResume" => QuestionKind::CannotResume,
            "cannotReadBack" => QuestionKind::CannotReadBack,
            "keepsChanging" => QuestionKind::KeepsChanging,
            "renameRefused" => QuestionKind::RenameRefused {
                partial: name()?,
                error: read_error(question.get("error"))?,
            },
            "damagedLater" => QuestionKind::DamagedLater,
            _ => return None,
        },
    })
}

// --- the list of a folder's files ---------------------------------------------------------------

/// Everything but where each file stands, which is in a file of its own: this one is written once.
pub(crate) fn write_plan(plan: &UploadPlan) -> Result<Object, Error> {
    // Each folder once, as thousands of files can be in one.
    let places: BTreeSet<&RemotePath> = plan.files.iter().map(|file| &file.folder).collect();
    let places: Vec<&RemotePath> = places.into_iter().collect();
    let files = plan.files.iter().map(|file| {
        let mut values = write_source(&file.source)?;
        let place = places.binary_search(&&file.folder).unwrap_or(usize::MAX);
        values.extend([place.into(), write_name(&file.name)]);
        Ok(Value::from(values))
    });
    let files = files.collect::<Result<Vec<_>, Error>>()?;
    let left_out = plan
        .left_out
        .iter()
        // Its name may be why it was left out.
        .map(|left| json!({ "path": left.path.to_string_lossy(), "why": left.why }));
    let mut object = Object::new();
    let paths =
        |paths: &mut dyn Iterator<Item = &RemotePath>| -> Value { paths.map(write_path).collect() };
    put(
        &mut object,
        "folders",
        Some(paths(&mut plan.folders.iter())),
    );
    put(
        &mut object,
        "places",
        Some(paths(&mut places.iter().copied())),
    );
    put(&mut object, "files", Some(files));
    put(&mut object, "leftOut", Some(left_out.collect::<Value>()));
    Ok(object)
}

pub(crate) fn read_plan(plan: &Object) -> Option<UploadPlan> {
    let paths = |key| -> Option<Vec<RemotePath>> {
        let paths = plan.list(key)?.iter();
        paths.map(read_path).collect()
    };
    let places = paths("places")?;
    let files = plan.list("files")?.iter().map(|file| {
        let (source, [place, name]) = file.as_array()?.split_last_chunk::<2>()?;
        Some(PlannedFile {
            source: read_source(source)?,
            folder: places.get(usize::try_from(count(place)?).ok()?)?.clone(),
            name: read_name(name)?,
            state: FileState::Unfinished,
        })
    });
    let left_out = plan.list("leftOut")?.iter().map(|left| {
        let left = left.as_object()?;
        Some(LeftOut {
            path: left.text("path")?.into(),
            why: left.owned("why")?,
        })
    });
    Some(UploadPlan {
        folders: paths("folders")?,
        files: files.collect::<Option<_>>()?,
        left_out: left_out.collect::<Option<_>>()?,
    })
}

/// One line for where a file stands now.
pub(crate) fn write_state(index: u32, state: &FileState) -> Value {
    let mut object = Object::new();
    let out = &mut object;
    put(out, "file", Some(index));
    let state = match state {
        FileState::Unfinished => "unfinished",
        FileState::Done { name, result } => {
            put(out, "name", Some(write_name(name)));
            put(out, "result", Some(write_result(result)));
            "done"
        }
        FileState::Skipped => "skipped",
        FileState::Failed(error) => {
            put(out, "error", Some(write_error(error)));
            "failed"
        }
    };
    put(out, "state", Some(state));
    object.into()
}

pub(crate) fn read_state(line: &[u8]) -> Option<(u32, FileState)> {
    let line: Value = serde_json::from_slice(line).ok()?;
    let line = line.as_object()?;
    let state = match line.text("state")? {
        "unfinished" => FileState::Unfinished,
        "done" => FileState::Done {
            name: read_name(line.get("name")?)?,
            result: read_result(line.get("result")?)?,
        },
        "skipped" => FileState::Skipped,
        "failed" => FileState::Failed(read_error(line.get("error"))?),
        _ => return None,
    };
    Some((line.small_count("file")?, state))
}
