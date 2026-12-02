use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PersistedMongoConsole {
    pub id: Uuid,
    pub profile_id: Uuid,
    pub database: String,
    pub command_file: PathBuf,
    pub open: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PersistedMongoWorkspace {
    pub consoles: Vec<PersistedMongoConsole>,
    #[serde(skip)]
    pub commands: Vec<(Uuid, String)>,
}

impl PersistedMongoWorkspace {
    pub(crate) fn validate(&self) -> Result<HashSet<Uuid>, MongoWorkspaceError> {
        let mut expected = HashSet::new();
        for console in &self.consoles {
            validate_path(console)?;
            if !expected.insert(console.id) {
                return Err(MongoWorkspaceError::InvalidCommands);
            }
        }
        let ids = self
            .commands
            .iter()
            .map(|(id, _)| *id)
            .collect::<HashSet<_>>();
        if ids.len() != self.commands.len() || ids != expected {
            return Err(MongoWorkspaceError::InvalidCommands);
        }
        Ok(expected)
    }
}

#[derive(Debug, Error)]
pub enum MongoWorkspaceError {
    #[error("Mongo workspace I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("Mongo workspace manifest is invalid: {0}")]
    Decode(#[from] toml::de::Error),
    #[error("Mongo workspace serialization failed: {0}")]
    Encode(#[from] toml::ser::Error),
    #[error("invalid Mongo command file for console {0}")]
    InvalidPath(Uuid),
    #[error("Mongo workspace must contain one command for each unique console")]
    InvalidCommands,
}

#[derive(Clone, Debug)]
pub struct MongoWorkspaceStore {
    directory: PathBuf,
}

impl MongoWorkspaceStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    pub(crate) fn lock(&self) -> Result<super::workspace::WorkspaceLock, MongoWorkspaceError> {
        Ok(super::workspace::wait_for_file_lock(
            &self.directory.join("workspace.lock"),
        )?)
    }

    pub fn save(&self, snapshot: &PersistedMongoWorkspace) -> Result<(), MongoWorkspaceError> {
        let _lock = self.lock()?;
        self.save_changes(snapshot, None)
    }

    pub(crate) fn save_changes(
        &self,
        snapshot: &PersistedMongoWorkspace,
        previous: Option<&PersistedMongoWorkspace>,
    ) -> Result<(), MongoWorkspaceError> {
        // The session has already read these bytes under the workspace lock.
        let previous_commands = previous.map(|workspace| {
            workspace
                .commands
                .iter()
                .map(|(id, text)| (*id, text))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let commands = snapshot
            .commands
            .iter()
            .map(|(id, text)| (*id, text))
            .collect::<std::collections::HashMap<_, _>>();
        let expected = snapshot.validate()?;
        fs::create_dir_all(&self.directory)?;
        for console in &snapshot.consoles {
            let command = commands[&console.id];
            let path = self.directory.join(&console.command_file);
            let unchanged = match &previous_commands {
                Some(previous) => previous.get(&console.id).copied() == Some(command),
                None => fs::read_to_string(&path).ok().as_ref() == Some(command),
            };
            if unchanged {
                continue;
            }
            let temporary = path.with_extension("json.tmp");
            let mut file = File::create(&temporary)?;
            file.write_all(command.as_bytes())?;
            file.sync_all()?;
            fs::rename(temporary, path)?;
        }
        #[derive(Serialize)]
        struct Manifest<'a> {
            consoles: &'a [PersistedMongoConsole],
        }
        if previous.is_none_or(|workspace| workspace.consoles != snapshot.consoles) {
            let manifest = self.directory.join("workspace.toml");
            let temporary = self.directory.join("workspace.toml.tmp");
            let mut file = File::create(&temporary)?;
            file.write_all(
                toml::to_string_pretty(&Manifest {
                    consoles: &snapshot.consoles,
                })?
                .as_bytes(),
            )?;
            file.sync_all()?;
            fs::rename(temporary, manifest)?;
        }
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some((id, stem)) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".mongodb.json"))
                .and_then(|stem| Uuid::parse_str(stem).ok().map(|id| (id, stem)))
                && id.to_string() == stem
                && !expected.contains(&id)
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    pub fn load(&self) -> Result<Option<PersistedMongoWorkspace>, MongoWorkspaceError> {
        #[derive(Deserialize)]
        struct Manifest {
            consoles: Vec<PersistedMongoConsole>,
        }
        let path = self.directory.join("workspace.toml");
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let manifest: Manifest = toml::from_str(&text)?;
        let mut snapshot = PersistedMongoWorkspace {
            consoles: manifest.consoles,
            commands: Vec::new(),
        };
        for console in &snapshot.consoles {
            validate_path(console)?;
            snapshot.commands.push((
                console.id,
                fs::read_to_string(self.directory.join(&console.command_file))?,
            ));
        }
        snapshot.validate()?;
        Ok(Some(snapshot))
    }

    pub fn mark_closed(&self, id: Uuid) -> Result<(), MongoWorkspaceError> {
        let _lock = self.lock()?;
        let Some(mut snapshot) = self.load()? else {
            return Ok(());
        };
        if let Some(console) = snapshot
            .consoles
            .iter_mut()
            .find(|console| console.id == id)
        {
            if !console.open {
                return Ok(());
            }
            console.open = false;
            self.save_changes(&snapshot, None)?;
        }
        Ok(())
    }

    pub fn delete_console(&self, id: Uuid) -> Result<(), MongoWorkspaceError> {
        let _lock = self.lock()?;
        let Some(mut snapshot) = self.load()? else {
            return Ok(());
        };
        if let Some(index) = snapshot
            .consoles
            .iter()
            .position(|console| console.id == id)
        {
            snapshot.consoles.remove(index);
            snapshot
                .commands
                .retain(|(command_id, _)| *command_id != id);
            self.save_changes(&snapshot, None)?;
        } else {
            // A previous attempt may have published the manifest before unlink failed.
            match fs::remove_file(self.directory.join(format!("{id}.mongodb.json"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

fn validate_path(console: &PersistedMongoConsole) -> Result<(), MongoWorkspaceError> {
    if console.command_file.as_path() != Path::new(&format!("{}.mongodb.json", console.id)) {
        return Err(MongoWorkspaceError::InvalidPath(console.id));
    }
    Ok(())
}
