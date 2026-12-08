//! Keep the original staged bytes on the accepting node until the FDB
//! operation settles. A restart may remove ordinary FileService scratch.
use crate::managed_catalog::{
    ActiveFileRequest, ActiveLibraryRoute, ManagedCatalog, PublishOutcome,
};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

fn upload_directory(scratch: &Path) -> PathBuf {
    let mut name = scratch.file_name().unwrap_or_default().to_os_string();
    name.push(".fdb-uploads");
    scratch.with_file_name(name)
}

pub(super) struct DeferredUpload {
    pub request: ActiveFileRequest,
    pub volume: Uuid,
    pub body: PathBuf,
}

pub(super) fn defer(scratch: &Path, request: &ActiveFileRequest, volume: Uuid) -> io::Result<()> {
    let path = upload_directory(scratch).join(request.operation_id.to_string());
    // Only the drive actor can mark a queued write that never entered a batch.
    let tmp = path.join("queued.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(volume.as_bytes())?;
    file.sync_all()?;
    fs::rename(tmp, path.join("queued"))?;
    File::open(path)?.sync_all()
}

#[derive(Default)]
pub(super) struct SpoolSweep(Option<fs::ReadDir>);

impl SpoolSweep {
    pub(super) async fn scan(
        &mut self,
        catalog: &ManagedCatalog,
        route: ActiveLibraryRoute,
        scratch: &Path,
    ) -> Option<DeferredUpload> {
        if self.0.is_none() {
            self.0 = fs::read_dir(upload_directory(scratch)).ok();
        }
        let entries = self.0.as_mut()?;
        for _ in 0..32 {
            let Some(entry) = entries.next() else {
                self.0 = None;
                break;
            };
            let Ok(entry) = entry else { continue };
            let path = entry.path();
            let Some(dir) = path
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            let Ok(manifest) = File::open(path.join("request.json")) else {
                continue;
            };
            let mut bytes = Vec::new();
            if manifest.take(32 << 10).read_to_end(&mut bytes).is_err() {
                continue;
            }
            let Ok(request) = serde_json::from_slice::<ActiveFileRequest>(&bytes) else {
                continue;
            };
            if request.operation_id != dir {
                continue;
            }
            match catalog.active_upload_result(&request, route).await {
                Ok(Some(PublishOutcome::AlreadyApplied(_) | PublishOutcome::RequestCancelled)) => {
                    if let Err(error) = fs::remove_dir_all(&path)
                        && error.kind() != io::ErrorKind::NotFound
                    {
                        log::warn!("清理已结清写入暂存 {}：{error}", path.display());
                    }
                }
                Ok(None) => {
                    let mut bytes = Vec::new();
                    if let Ok(marker) = File::open(path.join("queued"))
                        && marker.take(17).read_to_end(&mut bytes).is_ok()
                        && let Ok(volume) = Uuid::from_slice(&bytes)
                    {
                        return Some(DeferredUpload {
                            request,
                            volume,
                            body: path.join("body"),
                        });
                    }
                }
                Ok(Some(_)) => {}
                Err(_) => return None,
            }
        }
        None
    }
}

pub(super) struct DriveSpool {
    path: PathBuf,
    retained: bool,
}

impl DriveSpool {
    pub(super) fn create(scratch: &Path, operation: Uuid) -> io::Result<Self> {
        let root = upload_directory(scratch);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        let path = root.join(operation.to_string());
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self {
            path,
            retained: false,
        })
    }

    pub(super) fn stage_member(scratch: &Path) -> io::Result<Self> {
        // Incomplete body intake lives in FileService scratch, which is
        // discarded on restart. The resume directory appears only after fsync.
        let path = scratch.join(format!("archive-member-{}", Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self {
            path,
            retained: false,
        })
    }

    pub(super) fn seal_member(
        mut self,
        scratch: &Path,
        file: File,
        request: &ActiveFileRequest,
    ) -> io::Result<(File, Option<Self>)> {
        self.seal(&file, request)?;
        self.retained = false;
        let root = upload_directory(scratch);
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&root)?;
        let final_path = root.join(request.operation_id.to_string());
        match fs::rename(&self.path, &final_path) {
            Ok(()) => {
                self.path = final_path;
                self.retained = true;
                File::open(&root)?.sync_all()?;
                File::open(root.parent().expect("spool root parent"))?.sync_all()?;
                Ok((file, Some(self)))
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                ) =>
            {
                Ok((Self::reopen(scratch, request)?, None))
            }
            Err(error) => Err(error),
        }
    }

    /// A retry can read an already sealed spool without taking ownership of
    /// its cleanup. The receiver still verifies the declared body.
    fn reopen(scratch: &Path, request: &ActiveFileRequest) -> io::Result<File> {
        let path = upload_directory(scratch).join(request.operation_id.to_string());
        let manifest = File::open(path.join("request.json"))?;
        let mut bytes = Vec::new();
        manifest.take(32 << 10).read_to_end(&mut bytes)?;
        let saved: ActiveFileRequest = serde_json::from_slice(&bytes)?;
        if saved != *request {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "原上传暂存身份不匹配",
            ));
        }
        File::open(path.join("body"))
    }

    pub(super) fn body(&self) -> PathBuf {
        self.path.join("body")
    }

    pub(super) fn seal(&mut self, body: &File, request: &ActiveFileRequest) -> io::Result<()> {
        body.sync_all()?;
        let mut intent = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(self.path.join("request.json"))?;
        intent.write_all(&serde_json::to_vec(request)?)?;
        intent.sync_all()?;
        File::open(&self.path)?.sync_all()?;
        let root = self.path.parent().expect("spool root");
        File::open(root)?.sync_all()?;
        File::open(root.parent().expect("spool root parent"))?.sync_all()?;
        self.retained = true;
        Ok(())
    }

    pub(super) fn settled(&mut self) {
        self.retained = false;
    }
}

impl Drop for DriveSpool {
    fn drop(&mut self) {
        if !self.retained
            && let Err(error) = fs::remove_dir_all(&self.path)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!("清理已结清写入暂存 {}：{error}", self.path.display());
        }
    }
}
