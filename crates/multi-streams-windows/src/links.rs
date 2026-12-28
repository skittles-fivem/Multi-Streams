//! "Open links with this app": the entries in the registry, and the Start menu shortcut.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use multi_streams_types::error::Error;

use crate::sys::{com, registry};
use crate::{AppIdentity, com_error, on_own_thread};

/// The kinds of link the app is offered for. Only `multistreams://`, by which the browser extension starts
/// it, until it can do something with magnet links.
const SCHEMES: &[&str] = &["multistreams"];

/// The user's own part of the registry, where apps are found.
const SOFTWARE: &str = "Software";

/// Off until the user switches it on, and never by the app itself (99, C10). For the current user
/// only. It never becomes the default for anything: Windows merely offers it. So the original app
/// keeps its links, unless the user chooses this one.
///
/// Every call blocks on the registry and the disk.
pub struct LinkHandling {
    pub identity: AppIdentity,
    /// The program to open links with.
    pub program: PathBuf,
}

impl LinkHandling {
    /// Whether the entries are there and lead to this program.
    pub fn is_on(&self) -> Result<bool, Error> {
        self.entries(SOFTWARE)?.are_there().map_err(disk)
    }

    /// Writes the entries, also over those of a copy that has been moved.
    pub fn switch_on(&self) -> Result<(), Error> {
        let entries = self.entries(SOFTWARE)?;
        if let Err(error) = entries.write() {
            // Half of them would be offered, and lead nowhere.
            let _ = entries.remove();
            return Err(disk(error));
        }
        com::links_changed();
        Ok(())
    }

    /// Takes away every entry [`Self::switch_on`] makes, and nothing else.
    pub fn switch_off(&self) -> Result<(), Error> {
        self.entries(SOFTWARE)?.remove().map_err(disk)?;
        com::links_changed();
        Ok(())
    }

    /// Makes the Start menu shortcut, which notifications need.
    pub fn add_shortcut(&self) -> Result<(), Error> {
        self.add_shortcut_in(&start_menu()?)
    }

    pub fn remove_shortcut(&self) -> Result<(), Error> {
        self.remove_shortcut_in(&start_menu()?)
    }

    fn add_shortcut_in(&self, folder: &Path) -> Result<(), Error> {
        let at = self.shortcut_in(folder)?;
        if self.whose(&at)? == Whose::Theirs {
            return Err(Error::other(format!(
                "The Start menu already has another app’s shortcut named “{}”.",
                self.identity.name
            )));
        }
        fs::create_dir_all(folder).map_err(disk)?;
        on_own_thread(|| {
            com::write_shortcut(&at, &self.program, &self.identity.id).map_err(|e| com_error(&e))
        })
    }

    fn remove_shortcut_in(&self, folder: &Path) -> Result<(), Error> {
        let at = self.shortcut_in(folder)?;
        if self.whose(&at)? == Whose::Ours {
            fs::remove_file(&at).map_err(disk)?;
        }
        Ok(())
    }

    fn shortcut_in(&self, folder: &Path) -> Result<PathBuf, Error> {
        self.identity.check()?;
        Ok(folder.join(format!("{}.lnk", self.identity.name)))
    }

    fn whose(&self, shortcut: &Path) -> Result<Whose, Error> {
        if !shortcut.try_exists().map_err(disk)? {
            return Ok(Whose::Nobodys);
        }
        let id = on_own_thread(|| com::shortcut_app_id(shortcut).map_err(|e| com_error(&e)))?;
        Ok(if id == self.identity.id {
            Whose::Ours
        } else {
            Whose::Theirs
        })
    }

    fn entries<'a>(&'a self, software: &'a str) -> Result<Entries<'a>, Error> {
        self.identity.check()?;
        Ok(Entries {
            software,
            identity: &self.identity,
            program: program_text(&self.program)?,
        })
    }
}

#[derive(PartialEq, Eq)]
enum Whose {
    Nobodys,
    Ours,
    Theirs,
}

fn disk(error: io::Error) -> Error {
    Error::from_disk(&error)
}

fn start_menu() -> Result<PathBuf, Error> {
    com::start_menu().map_err(|e| com_error(&e))
}

/// A program as the registry can hold it. It goes between quotes there, which no path can hold.
pub fn program_text(program: &Path) -> Result<&str, Error> {
    program
        .to_str()
        .filter(|text| program.is_absolute() && !text.contains('"'))
        .ok_or_else(|| Error::other("The app’s own path can’t be written down"))
}

struct Entries<'a> {
    /// The key everything is below. Tests bring one of their own.
    software: &'a str,
    identity: &'a AppIdentity,
    program: &'a str,
}

impl Entries<'_> {
    /// One key for all that is said of the app. Its name is ours alone, so it can go as a whole.
    fn class(&self) -> String {
        format!(r"{}\Classes\{}.Link", self.software, self.identity.id)
    }

    /// The one value outside: where Windows looks for apps to offer.
    fn registered(&self) -> String {
        format!(r"{}\RegisteredApplications", self.software)
    }

    fn capabilities(&self) -> String {
        format!(r"{}\Capabilities", self.class())
    }

    fn command(&self) -> String {
        format!("\"{}\" \"%1\"", self.program)
    }

    fn are_there(&self) -> io::Result<bool> {
        let command = registry::text(&format!(r"{}\shell\open\command", self.class()), "")?;
        let registered = registry::text(&self.registered(), &self.identity.id)?;
        Ok(command == Some(self.command()) && registered == Some(self.capabilities()))
    }

    fn write(&self) -> io::Result<()> {
        // What an earlier version wrote, and this one doesn't, goes.
        self.remove()?;
        let (id, name) = (&self.identity.id, &self.identity.name);
        let class = self.class();
        let icon = format!("\"{}\",0", self.program);
        registry::set_text(&class, "", &format!("{name} link"))?;
        registry::set_text(&class, "URL Protocol", "")?;
        registry::set_text(&format!(r"{class}\DefaultIcon"), "", &icon)?;
        registry::set_text(&format!(r"{class}\Application"), "ApplicationName", name)?;
        registry::set_text(&format!(r"{class}\Application"), "AppUserModelID", id)?;
        let command = format!(r"{class}\shell\open\command");
        registry::set_text(&command, "", &self.command())?;

        let capabilities = self.capabilities();
        registry::set_text(&capabilities, "ApplicationName", name)?;
        registry::set_text(&capabilities, "ApplicationDescription", "Download manager")?;
        for scheme in SCHEMES {
            let associations = format!(r"{capabilities}\UrlAssociations");
            registry::set_text(&associations, scheme, &format!("{id}.Link"))?;
        }
        // Last, as this is what makes Windows look at the rest.
        registry::set_text(&self.registered(), id, &capabilities)
    }

    fn remove(&self) -> io::Result<()> {
        registry::remove_value(&self.registered(), &self.identity.id)?;
        registry::remove_key(&self.class())
    }
}

#[cfg(test)]
mod tests {
    use multi_streams_testkit::folder::TestFolder;

    use super::*;
    use crate::tests::{TestKey, identity};

    fn links(program: &str) -> LinkHandling {
        LinkHandling {
            identity: identity(),
            program: program.into(),
        }
    }

    #[test]
    fn the_entries_are_written_and_all_taken_away_again() {
        let key = TestKey::new();
        let links = links(r"C:\Some where\multi-streams.exe");
        let id = &links.identity.id;
        let entries = links.entries(key.name()).unwrap();
        assert!(!entries.are_there().unwrap());
        // Neighbours, one of them with nearly our name.
        let registered = format!(r"{}\RegisteredApplications", key.name());
        let theirs = format!(r"{}\Classes\{id}.Link2", key.name());
        registry::set_text(&registered, "Theirs", "x").unwrap();
        registry::set_text(&theirs, "", "x").unwrap();

        entries.write().unwrap();
        assert!(entries.are_there().unwrap());
        let class = format!(r"{}\Classes\{id}.Link", key.name());
        let command = registry::text(&format!(r"{class}\shell\open\command"), "").unwrap();
        assert_eq!(
            command.as_deref(),
            Some(r#""C:\Some where\multi-streams.exe" "%1""#)
        );
        assert_eq!(
            registry::text(&class, "URL Protocol").unwrap().as_deref(),
            Some("")
        );
        // It leads from where Windows looks to the class.
        let at = registry::text(&registered, id).unwrap().unwrap();
        let offered = registry::text(&format!(r"{at}\UrlAssociations"), "multistreams").unwrap();
        assert_eq!(offered, Some(format!("{id}.Link")));
        // The original's own entry is never written.
        for scheme in ["multistreams", "magnet", "http", "https"] {
            let taken = format!(r"{}\Classes\{scheme}", key.name());
            assert_eq!(registry::text(&taken, "").unwrap(), None, "{scheme}");
            assert_eq!(registry::text(&taken, "URL Protocol").unwrap(), None);
        }

        // A copy that has been moved: not on, until switched on from there.
        let moved = LinkHandling {
            identity: links.identity.clone(),
            program: r"D:\multi-streams.exe".into(),
        };
        let moved = moved.entries(key.name()).unwrap();
        assert!(!moved.are_there().unwrap());
        moved.write().unwrap();
        assert!(moved.are_there().unwrap());
        assert!(!entries.are_there().unwrap());

        moved.remove().unwrap();
        assert!(!moved.are_there().unwrap());
        assert_eq!(registry::text(&registered, id).unwrap(), None);
        assert_eq!(registry::text(&class, "").unwrap(), None);
        assert_eq!(
            registry::text(&registered, "Theirs").unwrap().as_deref(),
            Some("x")
        );
        assert_eq!(registry::text(&theirs, "").unwrap().as_deref(), Some("x"));
        // Again: nothing left to do.
        moved.remove().unwrap();
    }

    #[test]
    fn a_program_that_could_break_the_command_is_refused() {
        for bad in ["multi-streams.exe", "C:\\a\" --x \"b.exe"] {
            assert!(links(bad).entries("x").is_err(), "{bad}");
        }
    }

    #[test]
    fn the_shortcut_carries_the_apps_id_and_only_ours_is_removed() {
        let folder = TestFolder::new();
        // Also when the folder isn't there yet.
        let menu = folder.join("Programs");
        let program = std::env::current_exe().unwrap();
        let ours = links(program.to_str().unwrap());
        let shortcut = menu.join(format!("{}.lnk", ours.identity.name));
        ours.remove_shortcut_in(&menu).unwrap();
        ours.add_shortcut_in(&menu).unwrap();
        ours.add_shortcut_in(&menu).unwrap();
        let id = on_own_thread(|| com::shortcut_app_id(&shortcut).map_err(|e| com_error(&e)));
        assert_eq!(id.unwrap(), ours.identity.id);

        let theirs = LinkHandling {
            identity: AppIdentity {
                id: identity().id,
                name: ours.identity.name.clone(),
            },
            program: program.clone(),
        };
        assert!(theirs.add_shortcut_in(&menu).is_err());
        theirs.remove_shortcut_in(&menu).unwrap();
        assert!(shortcut.exists());

        ours.remove_shortcut_in(&menu).unwrap();
        assert!(!shortcut.exists());

        // Where they go outside of tests: only looked at.
        let real = start_menu().unwrap();
        assert!(real.is_dir() && real.ends_with("Programs"), "{real:?}");
    }
}
