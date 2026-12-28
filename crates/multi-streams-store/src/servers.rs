//! `servers.json`: the servers the user has saved, each with its password sealed.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use multi_streams_types::error::Error;
use multi_streams_types::ids::ServerId;
use multi_streams_types::remote::{
    Greeting, RemotePath, ResumeSupport, SavedServer, ServerDraft, ServerLogin,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::Secret;
use serde_json::{Value, json};

use crate::Loaded;
use crate::disk::Disk;
use crate::json::{Fields, Object, names, put};
use crate::json_file::{JsonFile, Limits, Next, Shape};
use crate::secret::SecretStore;
use crate::upload_record::{
    read_address, read_at_once, read_greeting, read_path, write_address, write_at_once,
    write_greeting, write_path,
};

names!(resume_name, resume_from, ResumeSupport,
    ResumeSupport::Unknown => "unknown",
    ResumeSupport::Proven => "proven",
    ResumeSupport::Refused => "refused",
);

pub struct ServerStore {
    file: JsonFile,
    secrets: Arc<dyn SecretStore>,
    /// The passwords that couldn't be sealed: kept until the app quits rather than written in the
    /// clear. Held for the whole of a change, so that they and the file change together.
    in_memory: Mutex<BTreeMap<ServerId, Secret>>,
}

impl ServerStore {
    pub(crate) fn new(folder: &Path, secrets: Arc<dyn SecretStore>, disk: Arc<dyn Disk>) -> Self {
        Self {
            file: JsonFile::new(
                folder.join("servers.json"),
                Shape::Object,
                Limits::SETTINGS,
                disk,
            ),
            secrets,
            in_memory: Mutex::default(),
        }
    }

    fn memory(&self) -> MutexGuard<'_, BTreeMap<ServerId, Secret>> {
        self.in_memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every server that can be read, with its password opened: for connecting, not for the window.
    pub fn load(&self) -> Loaded<Vec<SavedServer>> {
        let memory = self.memory();
        let (value, notice) = self.file.load();
        let mut servers: Vec<SavedServer> = Vec::new();
        for entry in list(value.as_ref()) {
            if let Some(server) = self.read(entry, &memory)
                && !servers.iter().any(|other| other.id == server.id)
            {
                servers.push(server);
            }
        }
        Loaded {
            value: servers,
            notice,
        }
    }

    /// Adds a server or changes it, and returns it as it is now. Its password stays only if the
    /// draft doesn't name another and it still is the same login.
    pub fn save(&self, id: ServerId, draft: &ServerDraft) -> Result<SavedServer, Error> {
        let mut saved = None;
        self.change(|servers, memory| {
            let at = servers.iter().position(|entry| id_of(entry) == Some(id));
            let mut entry = match at {
                Some(at) => servers[at].as_object().cloned().unwrap_or_default(),
                None => Object::new(),
            };
            let was = read_address(&entry);
            let is_same = (was.as_ref()).is_some_and(|was| was.is_same_login(&draft.address));
            if was.as_ref() != Some(&draft.address) {
                // What was found out is of another server.
                entry.remove("greeting");
                entry.remove("resume");
            }
            put(&mut entry, "id", Some(id.to_string()));
            put(&mut entry, "name", Some(draft.name.as_str()));
            entry.extend(write_address(&draft.address));
            put(
                &mut entry,
                "startFolder",
                Some(write_path(&draft.start_folder)),
            );
            put(
                &mut entry,
                "filesAtOnce",
                Some(write_at_once(draft.files_at_once)),
            );
            match &draft.password {
                None if is_same => {}
                Some(PasswordChange::Set(password)) if !password.reveal().is_empty() => {
                    entry.remove("password");
                    memory.remove(&id);
                    match self.secrets.seal(password) {
                        Ok(sealed) => put(&mut entry, "password", Some(sealed)),
                        Err(_) => drop(memory.insert(id, password.clone())),
                    }
                }
                _ => {
                    entry.remove("password");
                    memory.remove(&id);
                }
            }
            let entry = Value::Object(entry);
            saved = self.read(&entry, memory);
            if saved.is_none() {
                return Err(Error::other("This server can’t be saved"));
            }
            match at {
                Some(at) => servers[at] = entry,
                None => servers.push(entry),
            }
            Ok(())
        })?;
        saved.ok_or_else(|| Error::other("This server can’t be saved"))
    }

    /// Keeps what a connection found out about a server. Nothing happens if it is gone.
    pub fn learn(
        &self,
        id: ServerId,
        greeting: &Greeting,
        resume: ResumeSupport,
    ) -> Result<(), Error> {
        self.change(|servers, _| {
            let entry = servers.iter_mut().find(|entry| id_of(entry) == Some(id));
            if let Some(Value::Object(entry)) = entry {
                put(entry, "greeting", Some(write_greeting(greeting)));
                put(entry, "resume", Some(resume_name(resume)));
            }
            Ok(())
        })
    }

    /// Forgets a server and its password.
    pub fn remove(&self, id: ServerId) -> Result<(), Error> {
        self.change(|servers, memory| {
            servers.retain(|entry| id_of(entry) != Some(id));
            memory.remove(&id);
            Ok(())
        })
    }

    /// Entries are changed as they are in the file, so that one keeps what only a newer version
    /// knows, and one that can't be read stays. All or nothing of the change is taken up.
    fn change(
        &self,
        change: impl FnOnce(&mut Vec<Value>, &mut BTreeMap<ServerId, Secret>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut memory = self.memory();
        let mut next_memory = memory.clone();
        self.file.update(|current| {
            let mut servers = list(current.as_ref()).to_vec();
            change(&mut servers, &mut next_memory)?;
            let mut value = match current {
                Some(Value::Object(object)) => object,
                _ => Object::new(),
            };
            if value.get("servers").and_then(Value::as_array) == Some(&servers) {
                return Ok(None);
            }
            value.entry("version").or_insert(json!(1));
            put(&mut value, "servers", Some(servers));
            Ok(Some(Next::from(Value::Object(value))))
        })?;
        *memory = next_memory;
        Ok(())
    }

    fn read(&self, entry: &Value, memory: &BTreeMap<ServerId, Secret>) -> Option<SavedServer> {
        let id = id_of(entry)?;
        let entry = entry.as_object()?;
        let address = read_address(entry)?;
        let sealed = entry.text("password");
        let password = match memory.get(&id) {
            Some(password) => Some(password.clone()),
            None => sealed.and_then(|sealed| self.secrets.unseal(sealed).ok()),
        };
        let start_folder = entry.get("startFolder").and_then(read_path);
        Some(SavedServer {
            id,
            name: entry.owned("name").unwrap_or_else(|| address.host.clone()),
            login: ServerLogin { address, password },
            start_folder: start_folder.unwrap_or(RemotePath::ROOT),
            files_at_once: read_at_once(entry.get("filesAtOnce")),
            greeting: entry.object("greeting").map(read_greeting),
            resume: (entry.text("resume").and_then(resume_from)).unwrap_or_default(),
        })
    }
}

fn list(value: Option<&Value>) -> &[Value] {
    let servers = value.and_then(|value| value.as_object()?.list("servers"));
    servers.unwrap_or_default()
}

fn id_of(entry: &Value) -> Option<ServerId> {
    entry.as_object()?.text("id")?.parse().ok()
}
