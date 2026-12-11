//! Exclusively leased local journal directory shared by both mount types.
use crate::client::ClientError;
use nix::fcntl::{Flock, FlockArg};
use nix::libc;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

pub(in crate::tapefs) struct JournalStore {
    directory: Flock<File>,
}

impl JournalStore {
    pub(in crate::tapefs) fn open(path: &Path) -> crate::client::Result<Self> {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {
                File::open(
                    path.parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new(".")),
                )?
                .sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(ClientError::Verification(
                "FDB 上传日志根目录必须仅允许当前用户访问（0700）".into(),
            ));
        }
        let directory = Flock::lock(directory, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, error)| std::io::Error::from(error))?;
        directory.sync_all()?;
        Ok(Self { directory })
    }

    pub(in crate::tapefs) fn directory(&self) -> &File {
        &self.directory
    }

    pub(in crate::tapefs) fn identity(&self) -> std::io::Result<(u64, u64)> {
        let metadata = self.directory.metadata()?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(in crate::tapefs) fn entries(&self) -> std::io::Result<std::fs::ReadDir> {
        std::fs::read_dir(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }
}
