//! Persist only opaque identities and counts. A surviving Committing record
//! is never replayed and cannot prove either rollback or commit.
use super::{Plan, Target};
use crate::data_ops::{
    DataJobStore,
    store::{private_directory, read_metadata, sync_directory},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub(super) enum Status {
    Pending,
    Committing,
    Committed,
    RolledBack,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    id: Uuid,
    target: [u8; 32],
    rows: usize,
    status: Status,
    updated: chrono::DateTime<chrono::Utc>,
}
pub(super) struct Journal {
    entry: Entry,
    dir: PathBuf,
}
fn identity(target: &Target) -> anyhow::Result<[u8; 32]> {
    // URL-based connections receive a new profile UUID on every launch.
    // Use the same database identity as the write lock, plus the native table.
    let resource = target.resource().map_err(anyhow::Error::msg)?;
    let table = &target.table.native_path[1..];
    Ok(Sha256::digest(serde_json::to_vec(&(resource, table))?).into())
}
impl Journal {
    pub fn start(store: &DataJobStore, plan: &Plan) -> anyhow::Result<Self> {
        let dir = store.directory().join("csv");
        private_directory(&dir)?;
        let mut j = Self {
            dir,
            entry: Entry {
                id: plan.id,
                target: identity(&plan.target)?,
                rows: plan.rows,
                status: Status::Pending,
                updated: chrono::Utc::now(),
            },
        };
        j.save(Status::Pending)?;
        Ok(j)
    }
    pub fn save(&mut self, status: Status) -> anyhow::Result<()> {
        self.entry.status = status;
        self.entry.updated = chrono::Utc::now();
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(&serde_json::to_vec(&self.entry)?)?;
        file.as_file().sync_all()?;
        let name = self.dir.join(format!("{}.json", self.entry.id));
        if status == Status::Pending {
            file.persist_noclobber(name)?;
        } else {
            file.persist(name)?;
        }
        sync_directory(&self.dir)
    }
}
pub(super) fn unresolved(
    store: &DataJobStore,
    target: &Target,
) -> anyhow::Result<(usize, Vec<Uuid>)> {
    let dir = store.directory().join("csv");
    if !dir.try_exists()? {
        return Ok((0, vec![]));
    }
    let previous: [u8; 32] = Sha256::digest(serde_json::to_vec(&target.table)?).into();
    let current = identity(target)?;
    let mut rows = 0usize;
    let mut tasks = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let entry: Entry = serde_json::from_slice(&read_metadata(&path, 4096, "CSV task")?)?;
        if entry.status == Status::Committing
            && (entry.target == current || entry.target == previous)
        {
            rows = rows.saturating_add(entry.rows);
            tasks.push(entry.id);
        }
    }
    tasks.sort_unstable();
    Ok((rows, tasks))
}
