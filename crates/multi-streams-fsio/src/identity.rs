//! Finding out which file a file is.

use std::io;
use std::path::Path;

use multi_streams_types::identity::FileIdentity;

use crate::disk;

/// The identity of what is at `path` itself: a link is not followed.
pub fn identity_of(path: &Path) -> io::Result<FileIdentity> {
    disk::look(path).map(|info| info.identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use multi_streams_testkit::folder::TestFolder;
    use std::fs;

    #[test]
    fn a_file_keeps_its_identity_through_a_rename_and_a_save() {
        let folder = TestFolder::new();
        let (a, b) = (folder.join("a"), folder.join("b"));
        fs::write(&a, "a").unwrap();
        let identity = identity_of(&a).unwrap();
        fs::rename(&a, &b).unwrap();
        fs::write(&a, "a").unwrap();
        assert_eq!(identity_of(&b).unwrap(), identity);
        assert_ne!(identity_of(&a).unwrap(), identity);

        let (volume, file) = (identity.volume(), identity.file());
        assert_eq!(FileIdentity::from_saved(&volume, &file), Some(identity));
    }
}
