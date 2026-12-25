//! The token that lets the desktop portal restore an earlier permission.
//!
//! The portal hands out a token when the user keeps "Remember This Selection" ticked
//! and accepts it once in place of the dialog. Anyone who can read the token
//! could ask for the same keyboard access without a dialog, so the file is
//! readable by its owner only.
use std::{
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub struct TokenStore {
    path: Option<PathBuf>,
}

impl TokenStore {
    pub fn for_user() -> Self {
        Self {
            path: dirs::home_dir().map(|home| home.join(".local/share/koe/portal-restore-token")),
        }
    }

    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// The remembered token, or `None` when there is nothing usable.
    ///
    /// The portal rejects the whole request when the token is not a UUID, and
    /// Koe treats such a rejection as final. A damaged file must therefore
    /// count as "nothing remembered", which only brings the dialog back.
    pub fn load(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.path.as_ref()?).ok()?;
        match uuid::Uuid::parse_str(text.trim()) {
            Ok(token) => Some(token.hyphenated().to_string()),
            Err(_) => {
                tracing::warn!("Ignoring a damaged remembered Wayland permission");
                None
            }
        }
    }

    /// Replace the remembered token. The new file is written next to the old
    /// one and renamed, so a crash cannot leave half a token behind.
    pub fn save(&self, token: &str) -> io::Result<()> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home directory"))?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let draft = path.with_extension("tmp");
        // `mode` applies only to files this call creates.
        remove_if_present(&draft)?;
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&draft)?
            .write_all(token.as_bytes())?;
        std::fs::rename(&draft, path)
    }

    pub fn forget(&self) -> io::Result<()> {
        match &self.path {
            Some(path) => remove_if_present(path),
            None => Ok(()),
        }
    }

    /// Update the store after the portal answered: keep the token of a grant
    /// Koe can use, and drop everything else. Restoring an unusable grant would
    /// fail the same way on every start without ever showing the dialog.
    pub fn update(&self, usable: bool, token: Option<&str>) {
        let result = match token {
            Some(token) if usable => self.save(token),
            _ => self.forget(),
        };
        if let Err(error) = result {
            tracing::warn!("Could not update the remembered Wayland permission: {error}");
        }
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const FIRST: &str = "6f1c2a52-6c0e-4b4e-9d2a-0a4f5f0d7f11";
    const SECOND: &str = "b0a7f3de-1b57-4a53-8f5b-3f0f2b9c6e22";

    struct Home(PathBuf);

    impl Home {
        fn new() -> (Self, TokenStore) {
            let dir = std::env::temp_dir().join(format!("koe-token-test-{}", uuid::Uuid::new_v4()));
            let store = TokenStore::at(dir.join("koe/portal-restore-token"));
            (Home(dir), store)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn each_grant_replaces_the_previous_token() {
        let (_home, store) = Home::new();
        assert_eq!(store.load(), None);
        store.update(true, Some(FIRST));
        assert_eq!(store.load().as_deref(), Some(FIRST));
        store.update(true, Some(SECOND));
        assert_eq!(store.load().as_deref(), Some(SECOND));
    }

    #[test]
    fn only_the_owner_can_read_the_token() {
        let (_home, store) = Home::new();
        let path = store.path.clone().unwrap();
        // Leftovers with loose permissions must not carry over to the token.
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for leftover in [path.clone(), path.with_extension("tmp")] {
            std::fs::write(&leftover, "old").unwrap();
            std::fs::set_permissions(&leftover, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        store.save(FIRST).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!path.with_extension("tmp").exists());
    }

    #[test]
    fn unticked_or_unusable_grants_are_not_remembered() {
        for (usable, token) in [(true, None), (false, Some(SECOND)), (false, None)] {
            let (_home, store) = Home::new();
            store.save(FIRST).unwrap();
            store.update(usable, token);
            assert_eq!(store.load(), None, "usable={usable} token={token:?}");
        }
    }

    #[test]
    fn a_damaged_token_is_never_sent_to_the_portal() {
        let (_home, store) = Home::new();
        for damaged in ["", "not-a-token", &FIRST[..20]] {
            store.save(damaged).unwrap();
            assert_eq!(store.load(), None, "{damaged:?}");
        }
    }

    #[test]
    fn forgetting_twice_is_fine() {
        let (_home, store) = Home::new();
        store.save(FIRST).unwrap();
        store.forget().unwrap();
        store.forget().unwrap();
        assert_eq!(store.load(), None);
    }
}
