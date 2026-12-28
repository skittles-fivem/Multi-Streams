//! The saved servers, and what is asked of one outside an upload (08, 13.3).
//!
//! Their passwords are held here in memory, and on the disk only sealed. They never get into the
//! log, an error or what the window is sent.

use std::future::Future;
use std::rc::Rc;

use multi_streams_ftp::ServerCall;
use multi_streams_types::engine::Change;
use multi_streams_types::error::Error;
use multi_streams_types::ids::{NetworkId, ServerId};
use multi_streams_types::protocol::Protocol;
use multi_streams_types::remote::{
    Greeting, Listing, Protection, RemotePath, ResumeSupport, SavedServer, ServerDraft,
    ServerLogin, ServerPlace, ServerTest, ServerView,
};
use multi_streams_types::settings::PasswordChange;
use multi_streams_types::state::Secret;

use crate::core::{Core, refused};
use crate::start::random_bytes;

/// For the window: in the order of their names, and without passwords.
pub(crate) fn server_views(servers: &[SavedServer]) -> Vec<ServerView> {
    let mut views: Vec<_> = servers.iter().map(SavedServer::view).collect();
    views.sort_by_key(|view| (view.name.to_lowercase(), view.id));
    views
}

fn breaks_a_command(text: &str) -> bool {
    text.contains(['\r', '\n', '\0'])
}

/// Refuses what would end one command and begin another.
pub(crate) fn check_login(user: &str, password: Option<&Secret>) -> Result<(), Error> {
    if breaks_a_command(user) || password.is_some_and(|p| breaks_a_command(p.reveal())) {
        return Err(refused(
            "The user name and password can’t have line breaks in them.",
        ));
    }
    Ok(())
}

/// Brings what was typed in order, or says what is wrong with it.
fn check_draft(draft: &mut ServerDraft) -> Result<(), Error> {
    let address = &mut draft.address;
    if address.protocol != Protocol::Ftp || address.protection != Protection::None {
        return Err(refused(
            "This version of Multi Streams can only use plain FTP.",
        ));
    }
    let host = address.host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let is_odd = |c: char| c.is_control() || c.is_whitespace() || "/\\@[]?#".contains(c);
    if host.is_empty() || host.contains(is_odd) {
        return Err(refused(
            "Type the server’s name or address, such as 192.168.1.20.",
        ));
    }
    address.host = host.to_owned();
    if address.port == 0 {
        return Err(refused("Type the server’s port, a number from 1 to 65535."));
    }
    let password = match &draft.password {
        Some(PasswordChange::Set(password)) => Some(password),
        _ => None,
    };
    check_login(&address.user, password)?;
    draft.name = draft.name.trim().to_owned();
    if draft.name.is_empty() {
        draft.name = address.host.clone();
    }
    Ok(())
}

/// Whether the same program answers as before, whatever its process.
fn is_same_program(one: Option<&Greeting>, other: &Greeting) -> bool {
    one.is_some_and(|one| (&one.software, &one.version) == (&other.software, &other.version))
}

impl Core {
    pub fn server(&self, id: ServerId) -> Result<SavedServer, Error> {
        let state = self.state();
        let server = state.servers.iter().find(|server| server.id == id);
        server.cloned().ok_or_else(|| {
            refused("That server isn’t in the list any more. Add it again, or pick another.")
        })
    }

    fn show_servers(&self) {
        let views = server_views(&self.state().servers);
        self.hub.change(Change::Servers(views));
    }

    fn put_server(&self, server: SavedServer) {
        {
            let servers = &mut self.state().servers;
            match servers.iter_mut().find(|own| own.id == server.id) {
                Some(own) => *own = server,
                None => servers.push(server),
            }
        }
        self.show_servers();
    }

    pub async fn save_server(
        self: &Rc<Self>,
        id: Option<ServerId>,
        mut draft: ServerDraft,
    ) -> Result<ServerId, Error> {
        check_draft(&mut draft)?;
        // Two changes at once must come out here as they did on the disk.
        let _turn = self.settings_turn.lock().await;
        let id = match id {
            Some(id) => self.server(id)?.id,
            None => ServerId::from_random_bytes(random_bytes()?),
        };
        let store = self.store.clone();
        let saved = self.disk(move || store.servers.save(id, &draft)).await?;
        self.put_server(saved);
        // One that waits for it may get through now.
        self.look_again(None);
        Ok(id)
    }

    /// Its uploads stay, with the address they have.
    pub async fn remove_server(self: &Rc<Self>, id: ServerId) -> Result<(), Error> {
        let _turn = self.settings_turn.lock().await;
        let store = self.store.clone();
        self.disk(move || store.servers.remove(id)).await?;
        let uploads: Vec<_> = {
            let mut state = self.state();
            state.servers.retain(|server| server.id != id);
            let mut uploads = Vec::new();
            for runtime in state.downloads.values_mut() {
                let download = runtime.download.id();
                if let Some(details) = runtime.upload_details_mut()
                    && details.server.take_if(|own| *own == id).is_some()
                {
                    uploads.push(download);
                }
            }
            uploads
        };
        self.show_servers();
        for upload in uploads {
            self.push(upload);
            self.save_now(upload).await;
        }
        Ok(())
    }

    /// Saves the login that the user typed for an upload with its server, if that still is the same
    /// one.
    pub async fn remember_login(
        self: &Rc<Self>,
        id: ServerId,
        login: ServerLogin,
    ) -> Result<(), Error> {
        let server = self.server(id)?;
        let mut address = server.login.address.clone();
        address.user.clone_from(&login.address.user);
        if !address.is_same_login(&login.address) {
            return Ok(());
        }
        let password = match login.password {
            Some(password) => PasswordChange::Set(password),
            None => PasswordChange::Clear,
        };
        let draft = ServerDraft {
            name: server.name,
            address,
            password: Some(password),
            start_folder: server.start_folder,
            files_at_once: server.files_at_once,
        };
        self.save_server(Some(id), draft).await.map(drop)
    }

    /// Keeps what a connection found out: who answered, and whether an upload may go on there.
    /// [`ResumeSupport::Unknown`] says nothing about that, and then what is known stays, unless
    /// another program answers now.
    pub async fn learn(
        self: &Rc<Self>,
        id: ServerId,
        greeting: Option<Greeting>,
        resume: ResumeSupport,
    ) {
        let _turn = self.settings_turn.lock().await;
        let Ok(mut server) = self.server(id) else {
            return;
        };
        let greeting = greeting.or_else(|| server.greeting.clone());
        let greeting = greeting.unwrap_or_default();
        let is_same = is_same_program(server.greeting.as_ref(), &greeting);
        let resume = match resume {
            ResumeSupport::Unknown if is_same => server.resume,
            resume => resume,
        };
        if server.greeting.as_ref() == Some(&greeting) && server.resume == resume {
            return;
        }
        let store = self.store.clone();
        let known = greeting.clone();
        let learnt = self.disk(move || store.servers.learn(id, &known, resume));
        if let Err(error) = learnt.await {
            // It is found out anew the next time.
            self.log(format!("What server {id} said could not be kept: {error}"));
        }
        (server.greeting, server.resume) = (Some(greeting), resume);
        self.put_server(server);
    }

    // --- asking one -----------------------------------------------------------------------------

    /// Has the workers do it: sockets and names belong to them.
    pub async fn on_workers<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T, Error>> + Send + 'static,
    ) -> Result<T, Error> {
        match self.workers.spawn(work).await {
            Ok(done) => done,
            Err(_) => Err(Error::other("Asking the server broke off")),
        }
    }

    /// Over the network the user picked, or whichever visible one gets there.
    async fn server_call(
        &self,
        login: ServerLogin,
        network: Option<NetworkId>,
    ) -> Result<ServerCall, Error> {
        self.refresh_networks().await;
        let present = self.monitor.current().unwrap_or_default();
        let networks = present.iter().map(|network| network.id.clone());
        let networks: Vec<_> = networks
            .filter(|id| network.as_ref().is_none_or(|picked| picked == id))
            .collect();
        if networks.is_empty() {
            return Err(refused("That network isn’t there now. Pick another."));
        }
        let networks: Vec<_> = networks
            .into_iter()
            .filter(|id| !self.is_used_up(id))
            .collect();
        if networks.is_empty() {
            return Err(refused(
                "The network has reached its data limit. Pick another, or raise the limit.",
            ));
        }
        Ok(ServerCall { login, networks })
    }

    async fn call_to(&self, place: &ServerPlace) -> Result<ServerCall, Error> {
        let login = self.server(place.server)?.login;
        self.server_call(login, place.network.clone()).await
    }

    pub async fn list_remote(&self, place: ServerPlace) -> Result<Listing, Error> {
        let call = self.call_to(&place).await?;
        self.on_workers(self.ftp.list(call, place.folder)).await
    }

    pub async fn make_remote_folder(&self, place: ServerPlace) -> Result<(), Error> {
        if place.folder == RemotePath::ROOT {
            return Err(refused("Type a name for the new folder."));
        }
        let call = self.call_to(&place).await?;
        self.on_workers(self.ftp.make_folder(call, place.folder))
            .await
    }

    pub async fn test_server(
        self: &Rc<Self>,
        id: ServerId,
        write: Option<RemotePath>,
    ) -> Result<ServerTest, Error> {
        let call = self.server_call(self.server(id)?.login, None).await?;
        let address = call.login.address.clone();
        let test = self.on_workers(self.ftp.test(call, write)).await?;
        let is_current = self
            .server(id)
            .is_ok_and(|now| now.login.address == address);
        if is_current {
            self.learn(id, Some(test.greeting.clone()), test.resume)
                .await;
        }
        Ok(test)
    }

    /// Nothing is saved of one that wasn't reached: it is most likely a wrong address.
    pub async fn connect_server(
        self: &Rc<Self>,
        id: Option<ServerId>,
        mut draft: ServerDraft,
    ) -> Result<(ServerId, ServerTest), Error> {
        check_draft(&mut draft)?;
        let saved = id.map(|id| self.server(id)).transpose()?;
        let password = match &draft.password {
            Some(PasswordChange::Set(password)) => Some(password.clone()),
            Some(PasswordChange::Clear) => None,
            None => saved
                .filter(|saved| saved.login.address.is_same_login(&draft.address))
                .and_then(|saved| saved.login.password),
        };
        let login = ServerLogin {
            address: draft.address.clone(),
            password,
        };
        let call = self.server_call(login, None).await?;
        let test = self.on_workers(self.ftp.test(call, None)).await?;
        let id = self.save_server(id, draft).await?;
        self.learn(id, Some(test.greeting.clone()), test.resume)
            .await;
        Ok((id, test))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_types::remote::{FilesAtOnce, ServerAddress};

    fn draft(host: &str) -> ServerDraft {
        ServerDraft {
            name: " ".into(),
            address: ServerAddress::ftp(host, 2121),
            password: None,
            start_folder: RemotePath::ROOT,
            files_at_once: FilesAtOnce::Auto,
        }
    }

    #[test]
    fn a_server_that_could_break_a_command_is_refused() {
        let mut fine = draft(" [::1] ");
        check_draft(&mut fine).unwrap();
        assert_eq!((&*fine.address.host, &*fine.name), ("::1", "::1"));
        for host in ["", " ", "a b", "a\r\nDELE x", "ftp://a", "me@a"] {
            assert!(check_draft(&mut draft(host)).is_err(), "{host:?}");
        }
        let with = |change: fn(&mut ServerDraft)| {
            let mut draft = draft("a");
            change(&mut draft);
            check_draft(&mut draft)
        };
        assert!(with(|d| d.address.port = 0).is_err());
        assert!(with(|d| d.address.user = "me\r\nDELE x".into()).is_err());
        assert!(with(|d| d.address.protection = Protection::Tls).is_err());
        assert!(with(|d| d.address.protocol = Protocol::Sftp).is_err());
        let broken = with(|d| d.password = Some(PasswordChange::Set(Secret::new("a\nSECRET"))));
        assert!(!broken.unwrap_err().to_string().contains("SECRET"));
    }
}
