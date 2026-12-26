//! File operations shared by the two workspace stores.
use std::{
    fs,
    io::{self, Write},
    path::Path,
};

// Manifest paths are validated separately. Never follow a substituted workspace
// directory, lock, draft or backup, even if its name is a valid UUID.
pub(crate) fn check_path(path: &Path, directory: bool) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if (directory && meta.is_dir()) || (!directory && meta.is_file()) => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Untrusted workspace path {}", path.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn sync_dir(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], new: bool) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    check_path(parent, true)?;
    check_path(path, false)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    #[cfg(test)]
    simulate_interruption(path, false)?;
    if new {
        file.persist_noclobber(path).map_err(|error| error.error)?;
    } else {
        file.persist(path).map_err(|error| error.error)?;
    }
    #[cfg(test)]
    simulate_interruption(path, true)?;
    sync_dir(parent)
}

#[cfg(test)]
thread_local! {
    pub(super) static INTERRUPT: std::cell::RefCell<Option<(std::path::PathBuf, bool)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn simulate_interruption(path: &Path, published: bool) -> io::Result<()> {
    INTERRUPT.with_borrow_mut(|fail| {
        if fail
            .as_ref()
            .is_some_and(|(target, after)| target == path && *after == published)
        {
            *fail = None;
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        Ok(())
    })
}
