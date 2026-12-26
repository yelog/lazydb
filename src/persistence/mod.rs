pub mod credentials;
pub mod favorites;
pub mod local_credentials;
pub mod mongodb_workspace;
pub mod paths;
pub mod profile_transaction;
pub mod profiles;
pub mod secrets;
pub mod settings;
pub mod sql_history;
pub mod update_check;
pub mod workspace;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

impl FileIdentity {
    pub(crate) fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
            #[cfg(not(unix))]
            created: meta.created().ok(),
        }
    }
}
