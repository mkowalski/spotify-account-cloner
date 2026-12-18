use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::journal::create_private_dir;

/// A private, append-only JSON Lines file for one invocation. The default
/// instance leaves auditing disabled for callers of the migration library.
#[derive(Default)]
pub struct Audit {
    file: Option<File>,
}

impl Audit {
    pub fn start(state_directory: &Path) -> Result<(Self, PathBuf)> {
        let directory = state_directory.join("audit");
        create_private_dir(&directory).context("create audit directory")?;
        let temporary = tempfile::Builder::new()
            .prefix("run-")
            .suffix(".jsonl")
            .tempfile_in(&directory)
            .context("create audit file")?;
        let (file, path) = temporary.keep().context("retain audit file")?;
        let mut audit = Self { file: Some(file) };
        audit.record("run_started", json!({"version": 1}))?;
        #[cfg(unix)]
        File::open(&directory)?
            .sync_all()
            .context("sync audit directory")?;
        Ok((audit, path))
    }

    pub fn record(&mut self, event: &str, details: Value) -> Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        write_event(file, event, details)
    }
}

pub(crate) fn write_event(file: &mut File, event: &str, details: Value) -> Result<()> {
    let at = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339();
    let mut line = serde_json::to_vec(&json!({ "at": at, "event": event, "details": details }))?;
    line.push(b'\n');
    file.write_all(&line).context("write audit event")?;
    file.sync_data().context("sync audit event")?;
    Ok(())
}
