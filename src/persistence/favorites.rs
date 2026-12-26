//! Explicit SQL files. Nothing here participates in workspace cleanup or SQL history.
use std::{
    collections::HashSet,
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use super::FileIdentity;

const MAX_BYTES: usize = 1024 * 1024;
const MAX_ENTRIES: usize = 2000;
const MAX_DEPTH: usize = 8;
const MAX_DIRS: usize = 16;
pub const PROJECT_FOLDER: &str = ".lazydb/queries";

#[derive(Clone, Debug)]
pub(crate) struct Library {
    pub personal: PathBuf,
    pub project: PathBuf,
    pub project_dirs: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Location {
    Personal,
    Project,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Stamp {
    identity: FileIdentity,
    modified: SystemTime,
    len: u64,
}

impl Stamp {
    fn of(meta: &Metadata) -> Result<Self> {
        ensure!(meta.is_file(), "Expected a regular SQL file");
        #[cfg(unix)]
        ensure!(
            std::os::unix::fs::MetadataExt::nlink(meta) == 1,
            "Linked SQL files are skipped"
        );
        Ok(Self {
            identity: FileIdentity::of(meta),
            modified: meta.modified()?,
            len: meta.len(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub(crate) location: Location,
    pub(crate) relative: PathBuf,
    stamp: Stamp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub(crate) path: PathBuf,
    location: Location,
    parents: Vec<FileIdentity>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Request {
    List,
    Read(Entry),
    Review(Location, String),
    Save(Plan, String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Response {
    Listed {
        entries: Vec<Entry>,
        warning: Option<String>,
    },
    Read(Entry, String),
    Changed {
        entry: Entry,
        preview: String,
    },
    Reviewed(Plan),
    Saved,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub(crate) id: Uuid,
    pub(crate) request: Request,
}

fn valid_folder(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.components().count() <= MAX_DEPTH
        && path.components().all(|c| {
            matches!(c, Component::Normal(name)
            if name.to_str().is_some_and(|n| !n.starts_with('.')
                && !matches!(n, "node_modules" | "target" | "vendor")
                && !n.contains(['\\', ':']) && !n.contains(char::is_control)))
        })
}

fn normalized_name(input: &str) -> Result<String> {
    ensure!(
        !input.contains(char::is_control),
        "Control characters are not valid in a SQL file name"
    );
    let input = input.trim();
    let stem = if input.to_ascii_lowercase().ends_with(".sql") {
        input[..input.len() - 4].trim_end()
    } else {
        input
    };
    ensure!(
        !stem.is_empty()
            && stem.len() <= 240
            && !stem.starts_with('.')
            && !stem.ends_with('.')
            && !stem.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*']),
        "Use a plain file name up to 240 UTF-8 bytes, without paths or control characters"
    );
    Ok(format!("{stem}.sql"))
}

// Record the existing ancestors at review. A missing suffix can only be created
// after the user confirms, and only if the reviewed ancestors still match.
fn parents(base: &Path, relative: &Path, create: bool) -> Result<Vec<FileIdentity>> {
    let mut path = base.to_owned();
    let mut ids = Vec::new();
    for part in std::iter::once(None).chain(relative.components().map(Some)) {
        if let Some(part) = part {
            ensure!(matches!(part, Component::Normal(_)), "Invalid folder");
            path.push(part);
        }
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !create => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&path)?;
                path.symlink_metadata()?
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(
            meta.is_dir() && !meta.is_symlink(),
            "Linked or invalid SQL directory"
        );
        ids.push(FileIdentity::of(&meta));
    }
    Ok(ids)
}

fn check_name(dir: &Path, name: &str) -> Result<()> {
    let key = name.to_lowercase();
    for (n, item) in dir.read_dir()?.enumerate() {
        ensure!(
            n < MAX_ENTRIES,
            "Too many directory entries to check for duplicate names"
        );
        ensure!(
            item?.file_name().to_string_lossy().to_lowercase() != key,
            "Name already exists. Choose another name or open the existing file using F2 #"
        );
    }
    Ok(())
}

impl Library {
    fn folder(&self, location: Location) -> (&Path, &Path) {
        match location {
            Location::Personal => (&self.personal, Path::new("favorites")),
            Location::Project => (&self.project, Path::new(PROJECT_FOLDER)),
        }
    }

    pub(crate) fn execute(&self, req: Request) -> Result<Response> {
        match req {
            Request::List => Ok(self.list()),
            Request::Read(entry) => self.read(entry),
            Request::Review(location, input) => {
                let name = normalized_name(&input)?;
                let (root, folder) = self.folder(location);
                let parents = parents(root, folder, false)?;
                ensure!(
                    location == Location::Personal || !parents.is_empty(),
                    "Project root is unavailable"
                );
                let dir = root.join(folder);
                if parents.len() == folder.components().count() + 1 {
                    check_name(&dir, &name)?;
                }
                Ok(Response::Reviewed(Plan {
                    location,
                    parents,
                    path: dir.join(name),
                }))
            }
            Request::Save(plan, sql) => self.save(&plan, &sql),
        }
    }

    fn save(&self, plan: &Plan, sql: &str) -> Result<Response> {
        ensure!(
            !sql.trim().is_empty() && !sql.contains('\0') && sql.len() <= MAX_BYTES,
            "Expected nonempty SQL up to 1 MiB without NUL bytes"
        );
        let (base, folder) = self.folder(plan.location);
        let dir = base.join(folder);
        let name = plan
            .path
            .file_name()
            .and_then(|x| x.to_str())
            .context("Invalid name")?;
        ensure!(
            dir.join(normalized_name(name)?) == plan.path
                && parents(base, folder, false)? == plan.parents,
            "Destination changed. Review it again"
        );
        let expected = parents(base, folder, true)?;
        ensure!(
            expected.starts_with(&plan.parents),
            "The destination directory changed"
        );
        // Serialise case-equivalence checks among LazyDB writers on case-sensitive
        // filesystems. Exclusive publication also covers races with other editors.
        #[cfg(unix)]
        let _guard = {
            let file = File::open(&dir)?;
            file.try_lock()
                .context("Another save is in progress. Retry")?;
            file
        };
        check_name(&dir, name)?;
        let mut tmp = tempfile::Builder::new()
            .prefix(".lazydb-")
            .tempfile_in(&dir)?;
        ensure!(
            parents(base, folder, false)? == expected,
            "The destination directory changed"
        );
        tmp.write_all(sql.as_bytes())?;
        tmp.as_file().sync_all()?;
        ensure!(
            parents(base, folder, false)? == expected,
            "The destination directory changed"
        );
        tmp.persist_noclobber(&plan.path).map_err(|e| e.error)?;
        Ok(Response::Saved)
    }

    fn list(&self) -> Response {
        let mut remaining = MAX_ENTRIES;
        let mut entries = Vec::new();
        let mut warning = None;
        let mut seen = HashSet::new();
        let mut folders = vec![
            (Location::Personal, PathBuf::from("favorites")),
            (Location::Project, PathBuf::from(PROJECT_FOLDER)),
        ];
        if self.project_dirs.len() > MAX_DIRS {
            warning = Some("Only the first 16 extra SQL folders are searched".into());
        }
        for dir in self.project_dirs.iter().take(MAX_DIRS) {
            if valid_folder(dir) {
                folders.push((Location::Project, dir.clone()));
            } else {
                warning = Some("Skipped invalid favorites.project_dirs entry".into());
            }
        }
        let mut folders = std::collections::VecDeque::from(folders);
        while let Some((location, relative)) = folders.pop_front() {
            let base = self.folder(location).0;
            let dir = base.join(&relative);
            if !seen.insert(dir.clone()) {
                continue;
            }
            match parents(base, &relative, false) {
                Err(_) => {
                    warning = Some("Skipped linked or inaccessible SQL directory".into());
                    continue;
                }
                Ok(ids) if ids.len() <= relative.components().count() => continue,
                _ => {}
            }
            let Ok(children) = dir.read_dir() else {
                warning = Some("Could not read a SQL directory".into());
                continue;
            };
            for child in children {
                if remaining == 0 {
                    return Response::Listed {
                        entries,
                        warning: Some("SQL search stopped after 2,000 directory entries".into()),
                    };
                }
                remaining -= 1;
                let Ok(child) = child else {
                    warning = Some("Skipped unreadable entries".into());
                    continue;
                };
                let Ok(name) = child.file_name().into_string() else {
                    continue;
                };
                if name.starts_with('.') || name.contains(char::is_control) {
                    continue;
                }
                let Ok(metadata) = child.metadata() else {
                    warning = Some("Skipped unreadable entries".into());
                    continue;
                };
                let path = relative.join(&name);
                if metadata.is_dir() && valid_folder(Path::new(&name)) {
                    if path.components().count() <= MAX_DEPTH {
                        folders.push_back((location, path));
                    } else {
                        warning = Some("SQL search limited to eight directory levels".into());
                    }
                } else if name.to_ascii_lowercase().ends_with(".sql") {
                    if let Ok(stamp) = Stamp::of(&metadata) {
                        entries.push(Entry {
                            location,
                            relative: path,
                            stamp,
                        });
                    } else {
                        warning = Some("Skipped linked or invalid SQL files".into());
                    }
                }
            }
        }
        Response::Listed { entries, warning }
    }

    fn read(&self, mut entry: Entry) -> Result<Response> {
        let base = self.folder(entry.location).0;
        let folder = entry.relative.parent().context("Invalid SQL path")?;
        let path = base.join(&entry.relative);
        let before = parents(base, folder, false)?;
        let current = Stamp::of(&path.symlink_metadata()?)?;
        let changed = current != entry.stamp;
        entry.stamp = current;
        let unchanged = |meta: &Metadata| -> Result<()> {
            ensure!(
                Stamp::of(meta)? == entry.stamp,
                "File changed. Refresh the list and review again"
            );
            Ok(())
        };
        ensure!(
            entry.stamp.len <= MAX_BYTES as u64,
            "SQL file exceeds the 1 MiB limit"
        );
        let file = File::open(&path)?;
        unchanged(&file.metadata()?)?;
        let mut text = String::new();
        (&file)
            .take((MAX_BYTES + 1) as u64)
            .read_to_string(&mut text)
            .context("SQL file must be valid UTF-8")?;
        unchanged(&file.metadata()?)?;
        unchanged(&path.symlink_metadata()?)?;
        ensure!(
            parents(base, folder, false)? == before,
            "SQL directory changed. Refresh the list"
        );
        ensure!(
            text.len() <= MAX_BYTES && !text.trim().is_empty() && !text.contains('\0'),
            "Expected nonempty SQL up to 1 MiB without NUL bytes"
        );
        if changed {
            let preview = text
                .trim_start()
                .chars()
                .take(128)
                .collect::<String>()
                .replace(['\n', '\t'], " ");
            return Ok(Response::Changed { entry, preview });
        }
        Ok(Response::Read(entry, text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(root: &Path) -> Library {
        Library {
            personal: root.join("personal"),
            project: root.join("project"),
            project_dirs: vec![],
        }
    }

    fn plan(lib: &Library, place: Location, name: &str) -> Plan {
        let Response::Reviewed(review) = lib.execute(Request::Review(place, name.into())).unwrap()
        else {
            unreachable!()
        };
        review
    }

    fn list(lib: &Library) -> Vec<Entry> {
        let Response::Listed { entries, .. } = lib.execute(Request::List).unwrap() else {
            unreachable!()
        };
        entries
    }

    #[test]
    fn reviews_create_nothing_and_saving_never_writes_over_existing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = library(tmp.path());
        assert!(
            lib.execute(Request::Review(Location::Project, "Orders".into()))
                .is_err()
        );
        fs::create_dir(&lib.project).unwrap();
        let saved = "select '订单' as note;\n";
        let a = plan(&lib, Location::Project, "Orders.SQL");
        assert!(list(&lib).is_empty());
        assert!(!lib.project.join(".lazydb").exists());
        assert!(!lib.personal.exists());
        lib.save(&a, saved).unwrap();
        assert_eq!(a.path, lib.project.join(".lazydb/queries/Orders.sql"));
        assert!(
            lib.execute(Request::Review(Location::Project, "orders".into()))
                .is_err()
        );
        assert!(lib.save(&a, "select replacement").is_err());
        assert_eq!(fs::read_to_string(&a.path).unwrap(), saved);
        let b = plan(&lib, Location::Personal, "Orders");
        lib.save(&b, "select 2;").unwrap();
        let files = list(&lib);
        assert_eq!(files.len(), 2);
        let entry = files
            .iter()
            .find(|e| e.location == Location::Project)
            .unwrap()
            .clone();
        assert_eq!(
            lib.read(entry.clone()).unwrap(),
            Response::Read(entry, saved.into())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(a.path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn additional_project_folders_require_an_explicit_setting() {
        let config = crate::config::AppConfig::default();
        assert!(config.favorites.project_dirs.is_empty());
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.toml");
        fs::write(
            &path,
            "[favorites]\nproject_dirs = ['queries', 'reports/sql']\n",
        )
        .unwrap();
        let config = crate::config::AppConfig::load(path).unwrap();
        assert_eq!(
            config.favorites.project_dirs,
            [PathBuf::from("queries"), PathBuf::from("reports/sql")]
        );
    }

    #[test]
    fn explicit_directories_are_local_bounded_and_do_not_follow_links_or_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut lib = library(tmp.path());
        fs::create_dir_all(lib.project.join("sql/ops")).unwrap();
        let file = lib.project.join("sql/ops/q.sql");
        fs::write(&file, "select 42").unwrap();
        fs::write(lib.project.join("ignored.sql"), "select ignored").unwrap();
        fs::write(tmp.path().join("outside.sql"), "select outside").unwrap();
        fs::create_dir(lib.project.join("sql/node_modules")).unwrap();
        fs::write(
            lib.project.join("sql/node_modules/hidden.sql"),
            "select hidden",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(tmp.path(), lib.project.join("sql/escape")).unwrap();
            symlink(
                tmp.path().join("outside.sql"),
                lib.project.join("sql/outside.sql"),
            )
            .unwrap();
            symlink(tmp.path(), lib.project.join(".lazydb")).unwrap();
            assert!(
                lib.execute(Request::Review(Location::Project, "unsafe".into()))
                    .is_err()
            );
        }
        assert!(list(&lib).is_empty());
        lib.project_dirs = vec![
            "sql".into(),
            "sql/ops".into(),
            "..".into(),
            tmp.path().to_owned(),
            ".".into(),
        ];
        let mut all = list(&lib);
        assert_eq!(all.len(), 1);
        let entry = all.pop().unwrap();
        assert_eq!(entry.relative, Path::new("sql/ops/q.sql"));
        fs::write(&file, "select updated").unwrap();
        let Response::Changed { entry, preview } = lib.read(entry).unwrap() else {
            panic!("file modification was ignored")
        };
        assert_eq!(preview, "select updated");
        assert!(matches!(lib.read(entry),Ok(Response::Read(_, text)) if text=="select updated"));
        fs::write(&file, [0xff, 0xfe]).unwrap();
        assert!(lib.read(list(&lib).pop().unwrap()).is_err());
        fs::write(&file, "x".repeat(MAX_BYTES + 1)).unwrap();
        assert!(lib.read(list(&lib).pop().unwrap()).is_err());
    }

    #[test]
    fn rejects_invalid_names_changed_parent_and_competing_saves() {
        for name in ["", " .. ", ".sql", "a/b", r"a\b", ".hidden", "a\nb", "$:/x"] {
            assert!(normalized_name(name).is_err(), "{name}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let lib = library(tmp.path());
        let dir = lib.personal.join("favorites");
        fs::create_dir_all(&dir).unwrap();
        let first = plan(&lib, Location::Personal, "daily");
        fs::rename(&dir, lib.personal.join("old")).unwrap();
        fs::create_dir(&dir).unwrap();
        assert!(lib.save(&first, "select 1").is_err());
        assert!(!first.path.exists());
        let second = plan(&lib, Location::Personal, "daily");
        let third = plan(&lib, Location::Personal, "Daily");
        let successes = std::thread::scope(|scope| {
            let writer = scope.spawn(|| lib.save(&second, "select 2"));
            let other = lib.save(&third, "select 3");
            usize::from(writer.join().unwrap().is_ok()) + usize::from(other.is_ok())
        });
        assert_eq!(successes, 1);
        assert_eq!(list(&lib).len(), 1);
    }
}
