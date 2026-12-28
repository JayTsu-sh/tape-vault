//! Recovery compatibility for sealed uploads left by earlier versions.
//! New PUTs never create an on-disk body or queue entry.
use crate::managed_catalog::{
    ActiveFileRequest, ActiveLibraryRoute, ManagedCatalog, PublishOutcome,
};
#[cfg(test)]
use std::fs::OpenOptions;
use std::fs::{self, File};
#[cfg(test)]
use std::io::Write;
use std::io::{self, Read};
#[cfg(test)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::{fs::DirBuilder, os::unix::fs::DirBuilderExt};
use uuid::Uuid;

fn upload_directory(scratch: &Path) -> PathBuf {
    let mut name = scratch.file_name().unwrap_or_default().to_os_string();
    name.push(".fdb-uploads");
    scratch.with_file_name(name)
}

fn intake_directory(scratch: &Path) -> PathBuf {
    upload_directory(scratch).join(".s3-intake")
}

/// Only the old pre-validation intake directory is disposable on restart.
pub(super) fn reset_intake(scratch: &Path) -> io::Result<()> {
    match fs::remove_dir_all(intake_directory(scratch)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub(super) struct DeferredUpload {
    pub request: ActiveFileRequest,
    pub volume: Uuid,
    pub body: PathBuf,
}

#[cfg(test)]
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

/// The sealed request must still be locally available. The drive actor
/// checks FDB again on dequeue before admitting this original operation.
#[cfg(test)]
pub(super) async fn defer_unadmitted(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    scratch: &Path,
    request: &ActiveFileRequest,
    volume: Uuid,
) -> io::Result<bool> {
    if !matches!(catalog.active_file_attempt(request, route).await, Ok(None)) {
        return Ok(false);
    }
    if !upload_directory(scratch)
        .join(request.operation_id.to_string())
        .is_dir()
    {
        return Ok(false);
    }
    if reopen(scratch, request)?.metadata()?.len() != request.expected_size {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "原上传暂存长度不匹配",
        ));
    }
    defer(scratch, request, volume)?;
    Ok(true)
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

#[cfg(test)]
struct DriveSpool {
    path: PathBuf,
    retained: bool,
}

#[cfg(test)]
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
}
#[cfg(test)]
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

#[cfg(test)]
impl DriveSpool {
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

#[cfg(test)]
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

#[cfg(all(test, feature = "fdb"))]
pub(crate) async fn check_interrupted_spool(
    catalog: &ManagedCatalog,
    route: ActiveLibraryRoute,
    root: &Path,
    intent: &crate::managed_catalog::ActiveFileIntent,
    body: &[u8],
    admitted: bool,
) {
    let request = intent.request();
    let scratch = root.join(if admitted { "admitted" } else { "queued" });
    let mut spool = DriveSpool::create(&scratch, request.operation_id).unwrap();
    let mut file = File::create(spool.body()).unwrap();
    file.write_all(body).unwrap();
    spool.seal(&file, &request).unwrap();
    assert_eq!(
        defer_unadmitted(catalog, route, &scratch, &request, intent.volume_id)
            .await
            .unwrap(),
        !admitted
    );
    let queued = SpoolSweep::default().scan(catalog, route, &scratch).await;
    if admitted {
        assert!(queued.is_none());
    } else {
        let queued = queued.unwrap();
        assert_eq!(queued.request, request);
        assert_eq!(queued.volume, intent.volume_id);
        assert_eq!(fs::read(queued.body).unwrap(), body);
    }
    spool.settled();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::file_service::FileService;
    use crate::managed_catalog::ContentDigest;
    use nix::fcntl::{FallocateFlags, fallocate};
    use std::io::{Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    #[test]
    fn ordinary_upload_restart_reclaims_partial_body_and_preserves_recovery() {
        const CHILD_SCRATCH: &str = "TAPE_RS_TEST_ORDINARY_UPLOAD_KILL_SCRATCH";
        const RESERVED: u64 = 1 << 20;
        let partial = Uuid::from_u128(1);
        let complete = Uuid::from_u128(2);
        let sealed = Uuid::from_u128(3);
        let legacy = Uuid::from_u128(4);
        let original = ActiveFileRequest {
            namespace: Uuid::from_u128(5),
            parent: Uuid::from_u128(6),
            parent_path: b"/".to_vec(),
            name: b"object".to_vec(),
            file_id: Uuid::from_u128(7),
            expected_version: None,
            operation_id: sealed,
            request_epoch: 1,
            library_serial: "SIM".into(),
            pool_id: Some(Uuid::from_u128(8)),
            barcode: Some("TEST01L8".into()),
            expected_size: 3,
            expected_digest: ContentDigest::Sha256([1; 32]),
        };
        if let Some(scratch) = std::env::var_os(CHILD_SCRATCH) {
            let scratch = PathBuf::from(scratch);
            // Recreate a receiver from the version that used named intake files.
            let intake = intake_directory(&scratch).join(partial.to_string());
            fs::create_dir_all(&intake).unwrap();
            let mut body = File::create(intake.join("body")).unwrap();
            fallocate(
                body.as_raw_fd(),
                FallocateFlags::FALLOC_FL_KEEP_SIZE,
                0,
                RESERVED as i64,
            )
            .unwrap();
            body.write_all(b"partial").unwrap();
            assert_eq!(body.metadata().unwrap().len(), 7);
            assert!(body.metadata().unwrap().blocks() * 512 >= RESERVED);

            let write_complete = |operation| {
                let spool = DriveSpool::create(&scratch, operation).unwrap();
                let mut body = File::create(spool.body()).unwrap();
                body.write_all(b"abc").unwrap();
                body.sync_all().unwrap();
                (spool, body)
            };
            let (_complete, _complete_body) = write_complete(complete);
            let (mut sealed_spool, sealed_body) = write_complete(sealed);
            sealed_spool.seal(&sealed_body, &original).unwrap();

            // Kill while all guards still exist, just as with an interrupted
            // PUT and other concurrent uploads at their recovery boundaries.
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGKILL).unwrap();
            unreachable!();
        }

        struct TestDirectory(PathBuf);
        impl Drop for TestDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = TestDirectory(std::env::temp_dir().join(format!("s3-spool-{}", Uuid::new_v4())));
        let scratch = dir.0.join("scratch");
        FileService::new(scratch.clone()).unwrap();
        let root = upload_directory(&scratch);
        let legacy = root.join(legacy.to_string());
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("body"), b"legacy").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .arg("daemon::drive_upload_spool::tests::ordinary_upload_restart_reclaims_partial_body_and_preserves_recovery")
            .arg("--exact")
            .env(CHILD_SCRATCH, &scratch)
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL));

        let abandoned = intake_directory(&scratch).join(partial.to_string());
        assert_eq!(fs::read(abandoned.join("body")).unwrap(), b"partial");
        assert!(!root.join(partial.to_string()).exists());
        FileService::new(scratch.clone()).unwrap();
        assert!(!abandoned.exists());
        assert_eq!(fs::read(legacy.join("body")).unwrap(), b"legacy");
        let pending = root.join(complete.to_string());
        assert_eq!(fs::read(pending.join("body")).unwrap(), b"abc");
        assert!(!pending.join("request.json").exists());

        let mut recovered = reopen(&scratch, &original).unwrap();
        recovered.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        recovered.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"abc");
    }
}
