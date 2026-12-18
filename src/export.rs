use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};

use crate::{journal::create_private_dir, spotify::Account};

use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
pub struct SourceExport {
    pub(crate) version: u32,
    pub(crate) exported_at: String,
    pub(crate) source: Account,
    #[serde(flatten)]
    pub(crate) library: BTreeMap<String, Vec<Value>>,
    pub(crate) followed_artists: Vec<Value>,
    pub(crate) playlists: Vec<ExportPlaylist>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct ExportPlaylist {
    pub(crate) playlist: Value,
    pub(crate) items: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) items_http_status: Option<u16>,
}

pub fn check_new_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => bail!("source export already exists: {}", path.display()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("check export path {}", path.display())),
    }
}

impl SourceExport {
    pub fn read(path: &Path) -> Result<Self> {
        let export: Self = read_json(path)?;
        ensure!(export.version == 1, "unsupported source snapshot version");
        Ok(export)
    }

    pub fn check_source(&self, source: &Account) -> Result<()> {
        ensure!(
            self.source.account_id == source.account_id,
            "source snapshot belongs to a different Spotify account"
        );
        Ok(())
    }

    pub fn write_new(&self, path: &Path) -> Result<()> {
        write_new_json(path, self, true)
            .with_context(|| format!("publish source export to {}", path.display()))
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("read JSON from {}", path.display()))
}

fn write_new_json(path: &Path, value: &impl Serialize, pretty: bool) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create export in {}", parent.display()))?;
    let mut buffer = BufWriter::new(&mut temporary);
    if pretty {
        serde_json::to_writer_pretty(&mut buffer, value)
    } else {
        serde_json::to_writer(&mut buffer, value)
    }
    .context("write JSON")?;
    buffer.flush().context("flush JSON file")?;
    drop(buffer);
    temporary.as_file().sync_all().context("sync JSON file")?;
    temporary
        .persist_noclobber(path)
        .with_context(|| format!("publish {}", path.display()))?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[derive(Deserialize, PartialEq, Serialize)]
struct CheckpointIdentity {
    version: u32,
    account_id: String,
}

pub(crate) struct ExportCheckpoint {
    directory: PathBuf,
    _lock: File,
}

impl ExportCheckpoint {
    pub(crate) fn open(output: &Path, account: &Account) -> Result<Self> {
        let mut directory = output.as_os_str().to_owned();
        directory.push(".partial");
        let directory = PathBuf::from(directory);
        create_private_dir(&directory).context("create export checkpoint directory")?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("lock"))
            .context("open export checkpoint lock")?;
        lock.try_lock()
            .context("export checkpoint is already in use")?;
        // Recheck under the lock in case an earlier process just published it.
        check_new_path(output)?;
        let path = directory.join("source.json");
        let identity = CheckpointIdentity {
            version: 1,
            account_id: account.account_id.clone(),
        };
        if let Some(previous) = read_if_present::<CheckpointIdentity>(&path)? {
            ensure!(
                previous == identity,
                "export checkpoint belongs to a different Spotify account or format"
            );
        } else {
            write_new_json(&path, &identity, false)?;
        }
        Ok(Self {
            directory,
            _lock: lock,
        })
    }

    pub(crate) fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        read_if_present(&self.path(key))
    }

    pub(crate) fn record(&self, key: &str, value: &impl Serialize) -> Result<()> {
        write_new_json(&self.path(key), value, false).context("save export checkpoint")
    }

    fn path(&self, key: &str) -> PathBuf {
        self.directory
            .join(format!("{:x}.json", Sha256::digest(key.as_bytes())))
    }
}

fn read_if_present<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match File::open(path) {
        Ok(file) => serde_json::from_reader(BufReader::new(file))
            .map(Some)
            .with_context(|| format!("read export checkpoint {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("open export checkpoint {}", path.display()))
        }
    }
}
