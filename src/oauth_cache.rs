use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

/// A local refresh-token store. Keep the lock alive through all session refreshes.
pub struct OAuthCache(Arc<Store>);

struct Store {
    directory: PathBuf,
    lock: File,
}

pub(crate) struct Slot {
    store: Arc<Store>,
    path: PathBuf,
}

impl OAuthCache {
    #[cfg(unix)]
    pub fn open(state_dir: &Path) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;

        let directory = state_dir.join("oauth");
        crate::journal::create_private_dir(&directory).context("create OAuth cache directory")?;
        ensure!(
            state_dir
                .metadata()
                .context("inspect state directory")?
                .permissions()
                .mode()
                & 0o022
                == 0,
            "OAuth cache requires a state directory that is not group- or world-writable"
        );
        let metadata = directory
            .symlink_metadata()
            .context("inspect OAuth cache directory")?;
        ensure!(
            metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
            "OAuth cache must be a private directory (mode 0700, not a symlink)"
        );
        let lock = File::open(&directory).context("open OAuth cache directory")?;
        lock.try_lock()
            .context("lock OAuth cache (already in use?)")?;
        Ok(Self(Arc::new(Store { directory, lock })))
    }

    #[cfg(not(unix))]
    pub fn open(_state_dir: &Path) -> Result<Self> {
        anyhow::bail!("--cache-oauth requires Unix file permissions")
    }

    pub(crate) fn slot(&self, client_id: &str, role: &str, scopes: &[&str]) -> Slot {
        let mut scopes = scopes.to_vec();
        scopes.sort_unstable();
        scopes.dedup();
        let key = serde_json::to_vec(&(client_id, role, scopes)).expect("serialize cache key");
        let path = self
            .0
            .directory
            .join(format!("{:x}.token", Sha256::digest(key)));
        Slot {
            store: self.0.clone(),
            path,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn token_slots_are_private_and_separated_by_client_role_and_scopes() {
        let directory = tempfile::tempdir().unwrap();
        let cache = OAuthCache::open(directory.path()).unwrap();
        let slot = cache.slot("client", "SOURCE", &["read", "playlist"]);
        slot.save("fixture-refresh").unwrap();
        assert_eq!(
            fs::metadata(&slot.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(directory.path().join("oauth"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            cache
                .slot("client", "SOURCE", &["playlist", "read"])
                .load()
                .unwrap()
                .as_deref(),
            Some("fixture-refresh")
        );
        assert!(
            cache
                .slot("client", "DESTINATION", &["read", "playlist"])
                .load()
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .slot("other", "SOURCE", &["read", "playlist"])
                .load()
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .slot("client", "SOURCE", &["read", "playlist", "write"])
                .load()
                .unwrap()
                .is_none()
        );
        drop(cache);
        assert!(OAuthCache::open(directory.path()).is_err());
        drop(slot);
        assert!(OAuthCache::open(directory.path()).is_ok());
    }

    #[test]
    fn refuses_public_files_and_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let cache = OAuthCache::open(directory.path()).unwrap();
        let slot = cache.slot("client", "SOURCE", &["read"]);
        slot.save("fixture-refresh").unwrap();
        fs::set_permissions(&slot.path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(slot.load().is_err());
        fs::remove_file(&slot.path).unwrap();
        symlink("not-a-token", &slot.path).unwrap();
        assert!(slot.load().is_err());
    }
}

impl Slot {
    pub(crate) fn load(&self) -> Result<Option<String>> {
        let metadata = match self.path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("inspect cached Spotify refresh token"),
        };
        ensure!(
            metadata.is_file(),
            "cached Spotify refresh token is not a regular file"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o077 == 0,
                "cached Spotify refresh token must be private (mode 0600)"
            );
        }
        // Avoid including file contents in errors.
        let token = fs::read_to_string(&self.path).context("read cached Spotify refresh token")?;
        ensure!(!token.is_empty(), "cached Spotify refresh token is empty");
        Ok(Some(token))
    }

    pub(crate) fn save(&self, token: &str) -> Result<()> {
        ensure!(!token.is_empty(), "Spotify issued an empty refresh token");
        let mut temp = tempfile::NamedTempFile::new_in(&self.store.directory)
            .context("create temporary OAuth cache file")?;
        temp.write_all(token.as_bytes())
            .context("write cached Spotify refresh token")?;
        temp.as_file()
            .sync_all()
            .context("sync cached Spotify refresh token")?;
        // Do not surface PersistError's temporary file in error chains.
        temp.persist(&self.path)
            .map_err(|error| error.error)
            .context("replace cached Spotify refresh token")?;
        self.store
            .lock
            .sync_all()
            .context("sync OAuth cache directory")?;
        Ok(())
    }

    pub(crate) fn clear(&self) -> Result<()> {
        fs::remove_file(&self.path).context("remove rejected Spotify refresh token")?;
        self.store
            .lock
            .sync_all()
            .context("sync OAuth cache directory")?;
        Ok(())
    }
}
