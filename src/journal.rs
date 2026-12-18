use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::{
    collections::BTreeMap,
    fs::{DirBuilder, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum CopyState {
    Creating {
        marker: String,
    },
    Staging {
        id: String,
    },
    Acknowledged {
        id: String,
        source_digest: String,
        count: usize,
        revision: String,
    },
    Verified {
        id: String,
        source_items: Vec<String>,
        observed_items: Vec<Option<String>>,
    },
    Complete {
        id: String,
    },
}

#[derive(Deserialize, Serialize)]
struct State {
    version: u32,
    source: String,
    destination: String,
    playlists: BTreeMap<String, CopyState>,
}

pub struct Journal {
    _lock: File,
    directory: PathBuf,
    state: State,
}

pub(crate) fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(directory)
}

impl Journal {
    pub fn open_existing(directory: &Path, source: &str, destination: &str) -> Result<Self> {
        Self::open_inner(directory, source, destination, true)
    }

    pub fn open(directory: &Path, source: &str, destination: &str) -> Result<Self> {
        Self::open_inner(directory, source, destination, false)
    }

    fn open_inner(
        directory: &Path,
        source: &str,
        destination: &str,
        require_existing: bool,
    ) -> Result<Self> {
        crate::migrate::check_accounts(source, destination)?;
        create_private_dir(directory).context("create migration state directory")?;
        let mut lock_options = OpenOptions::new();
        lock_options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        lock_options.mode(0o600);
        let lock = lock_options
            .open(directory.join("lock"))
            .context("open migration lock")?;
        lock.try_lock()
            .context("lock migration state (already in use?)")?;
        let path = directory.join("state.json");
        let state = match File::open(path) {
            Ok(file) => serde_json::from_reader(file).context("read migration state")?,
            Err(error) if error.kind() == ErrorKind::NotFound && require_existing => {
                anyhow::bail!("existing migration state is required")
            }
            Err(error) if error.kind() == ErrorKind::NotFound => State {
                version: 1,
                source: source.into(),
                destination: destination.into(),
                playlists: BTreeMap::new(),
            },
            Err(error) => return Err(error).context("open migration state"),
        };
        ensure!(state.version == 1, "unsupported migration state version");
        ensure!(
            state.source == source && state.destination == destination,
            "migration state belongs to a different source/destination pair"
        );
        let journal = Self {
            _lock: lock,
            directory: directory.into(),
            state,
        };
        journal.persist()?;
        Ok(journal)
    }

    pub(crate) fn get(&self, id: &str) -> Option<CopyState> {
        self.state.playlists.get(id).cloned()
    }

    pub(crate) fn record(&mut self, id: &str, phase: CopyState) -> Result<()> {
        self.state.playlists.insert(id.into(), phase);
        self.persist()
    }

    pub(crate) fn forget_creating(&mut self, id: &str) -> Result<()> {
        ensure!(
            matches!(
                self.state.playlists.get(id),
                Some(CopyState::Creating { .. })
            ),
            "no pending creation for source playlist {id}"
        );
        self.state.playlists.remove(id);
        self.persist()
    }

    fn persist(&self) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer_pretty(&mut file, &self.state)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join("state.json"))
            .context("replace migration state")?;
        #[cfg(unix)]
        File::open(&self.directory)?.sync_all()?;
        Ok(())
    }
}
