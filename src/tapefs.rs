//! tape-fuse 的逻辑层：把 FUSE 操作翻译成对 ltfsd 的请求。不依赖 fuser，可以脱离内核测试；
//! 挂载与 inode/回复的适配在 `fuse/src/main.rs`。
//!
//! 语义见研究笔记 file-contract.md（票据 05）。要点：
//! - 写入先落到共享本地缓存文件，支持随机写、追加和任意截断；`flush`（close）把整个文件上传到 ltfsd 的暂存区，
//!   原生后端 close 不是归档确认；FDB flush 同步取得原完整回执。`fsync` 返回 0 表示已归档。
//! - 首次读从服务端下载已提交内容；本挂载的句柄共享 inode 的本地文件，写入立即可见。
//!   覆盖/截断影响已有读句柄；删除只移除名字，旧句柄继续引用旧文件。
//! - mkdir/rmdir 经后端提交到 LTFS 索引，空目录跨挂载保存。
//! - 同写入卷 rename 原子提交并保持 inode；跨卷返回 EXDEV。
//!
//! 每个操作只在短时间内持有内部锁，网络请求在锁外做：一个等落带的 `fsync` 不会挡住别的操作。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;

use nix::libc;

use crate::client::{ClientError, DirItem, PathStat};

/// FUSE 回给内核的错误码（libc errno）。
pub type Errno = i32;
pub type Res<T> = std::result::Result<T, Errno>;

pub const ROOT_INO: u64 = 1;

/// 单次目录快照中的子项；缺失类型时逐项查询当前后端。
pub struct DirChild {
    pub name: String,
    pub ino: u64,
    pub is_dir: bool,
    pub is_symlink: bool,
}

/// 根目录下不出现在列举里的目录：墓碑与 lost+found。
const HIDDEN_AT_ROOT: &[&str] = &[".tapers", "_ltfs_lostandfound"];

/// 只读扩展属性。
pub const XATTRS: &[&str] = &[
    "user.tape.state",
    "user.tape.generation",
    "user.tape.version",
    "user.tape.barcode",
    "user.tape.sha256",
];

mod journal_store;
mod replicated_pool;
mod tape_pool;
pub use replicated_pool::{ReplicaUploadReceipt, ReplicatedPoolBackend};
pub use tape_pool::TapePoolBackend;

#[derive(Debug, Clone, Default)]
pub struct DirectoryListing {
    /// 该次列举捕获的目录身份；后端未提供时为 None。
    pub version: Option<crate::client::FileVersion>,
    pub entries: Vec<DirItem>,
}

/// 打开或创建时捕获的目标；FDB 重试不能重新按路径选择 inode。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadTarget {
    Native { create_only: bool },
    Fdb(crate::client::fdb::UploadCondition),
}

impl UploadTarget {
    pub fn native_create_only(self) -> Res<bool> {
        match self {
            Self::Native { create_only } => Ok(create_only),
            Self::Fdb(_) => Err(libc::EINVAL),
        }
    }
}

pub enum UploadOutcome {
    Native { committed: bool },
    Fdb(crate::client::fdb::CommittedUpload),
    Replicated(ReplicaUploadReceipt),
}

/// 同一份本地内容的上传状态；原日志租约随共享缓存存活。
pub struct UploadState {
    target: UploadTarget,
    journal: Option<crate::client::fdb::UploadJournal>,
    location: Option<(u64, u64, uuid::Uuid)>,
    path: Option<String>,
}

impl UploadState {
    pub fn new(target: UploadTarget) -> Self {
        Self {
            target,
            journal: None,
            location: None,
            path: None,
        }
    }

    pub fn target(&self) -> UploadTarget {
        self.target
    }

    fn pending(&self) -> bool {
        self.journal.is_some() || self.location.is_some()
    }
}

mod inodes;
use inodes::{Inodes, within};
mod nodes;
pub use nodes::{NodeOutcome, NodeState};
mod renames;
pub use renames::{RenameOutcome, RenameState};

pub trait Backend: Send + Sync {
    /// FDB 挂载创建时捕获的池根身份；原生后端使用虚拟根。
    fn root_version(&self) -> Option<crate::client::FileVersion> {
        None
    }
    /// 路径状态；`None` 表示没有这个文件（可能是目录）。
    fn stat(&self, path: &str) -> Res<Option<PathStat>>;
    /// 目录的直接子项，包括在途文件；`None` 表示目录不存在。
    fn list_dir(&self, dir: &str) -> Res<Option<DirectoryListing>>;
    /// 把已提交的当前版本整个写进 `out`，返回字节数。
    fn fetch(&self, path: &str, out: &mut File) -> Res<u64>;
    /// 上传到原目标；FDB 成功必须返回完整原操作回执。
    fn upload(
        &self,
        path: &str,
        local: &Path,
        state: &mut UploadState,
        wait: bool,
    ) -> Res<UploadOutcome>;
    /// 原身份条件与持久请求状态；仅 FDB 使用。
    fn mutate_node(&self, _state: &mut NodeState) -> Res<NodeOutcome> {
        Err(libc::EOPNOTSUPP)
    }
    fn mutate_rename(&self, _state: &mut RenameState) -> Res<RenameOutcome> {
        Err(libc::EOPNOTSUPP)
    }
    fn delete(&self, path: &str) -> Res<()>;
    fn sync(&self) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
    fn change_metadata(
        &self,
        _path: &str,
        _change: &crate::ltfs::index::MetadataChange,
    ) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
    fn change_xattr(
        &self,
        _path: &str,
        _name: &str,
        _value: Option<&[u8]>,
        _flags: u32,
    ) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
    fn rename(&self, _from: &str, _to: &str, _no_replace: bool) -> Res<()> {
        Err(libc::EXDEV)
    }
    fn symlink(&self, _target: &str, _path: &str) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
    fn mkdir(&self, _path: &str) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
    fn rmdir(&self, _path: &str) -> Res<()> {
        Err(libc::EOPNOTSUPP)
    }
}

/// 客户端库错误到 errno 的映射（file-contract.md "错误映射"）。
pub fn errno_of(e: &ClientError) -> Errno {
    match e {
        ClientError::NotFound => libc::ENOENT,
        ClientError::Exists(_) => libc::EEXIST,
        // 没有节点在服务：恢复中，不是不存在
        ClientError::NoLeader(_) => libc::EBUSY,
        ClientError::Io(_) => libc::EIO,
        ClientError::Indeterminate(_) => libc::EIO,
        ClientError::Verification(_) => libc::EIO,
        ClientError::Rejected { status, body } => match status {
            409 => match serde_json::from_str::<serde_json::Value>(body)
                .ok()
                .as_ref()
                .and_then(|v| v["error"].as_str())
            {
                Some("no_attribute") => libc::ENODATA,
                Some("cross_device") => libc::EXDEV,
                Some("is_directory") => libc::EISDIR,
                Some("not_directory") => libc::ENOTDIR,
                Some("not_empty") => libc::ENOTEMPTY,
                _ => libc::EBUSY,
            },
            403 => libc::EPERM,
            413 => libc::E2BIG,
            412 => libc::EEXIST,
            400 | 416 => libc::EINVAL,
            503 if body.contains("read_only") => libc::EROFS,
            503 => libc::EBUSY,
            507 if body.contains("too_large") => libc::EFBIG,
            507 => libc::ENOSPC,
            _ => libc::EIO,
        },
    }
}

/// Linux用户属性到LTFS属性名；内部元数据和虚拟属性不允许绕过服务修改。
fn writable_xattr_key(name: &str) -> Res<&str> {
    let key = name.strip_prefix("user.").ok_or(libc::EPERM)?;
    if key.is_empty()
        || key.starts_with("user.")
        || name.len() > 255
        || name
            .chars()
            .any(|c| c.is_control() || c == '\u{fffe}' || c == '\u{ffff}')
    {
        return Err(libc::EINVAL);
    }
    let reserved = key.trim_start_matches("user.");
    if ["tapers.", "tape.", "ltfs."]
        .iter()
        .any(|p| reserved.starts_with(p))
    {
        return Err(libc::EPERM);
    }
    Ok(key)
}

/// 文件或目录的属性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub ino: u64,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime: SystemTime,
    pub atime: SystemTime,
    pub ctime: SystemTime,
    pub crtime: SystemTime,
    pub readonly: bool,
}

impl Default for Attr {
    fn default() -> Self {
        Self {
            ino: 0,
            is_dir: false,
            is_symlink: false,
            size: 0,
            mtime: UNIX_EPOCH,
            atime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            readonly: false,
        }
    }
}

impl Attr {
    fn from_metadata(meta: &serde_json::Value) -> Self {
        let time = |name| {
            meta["node"][name]
                .as_str()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(SystemTime::from)
                .unwrap_or(UNIX_EPOCH)
        };
        Self {
            readonly: meta["node"]["readonly"].as_bool().unwrap_or(false),
            atime: time("access_time"),
            ctime: time("change_time"),
            crtime: time("creation_time"),
            ..Self::default()
        }
    }
}

/// 同一 inode 的所有句柄共享一个本地文件；最后一个引用释放后清理。
struct CachedFile {
    ino: u64,
    cache: PathBuf,
    file: File,
    directory: File,
    unconfirmed: std::sync::atomic::AtomicBool,
    mtime: Mutex<SystemTime>,
    // 已下载或本挂载已上传的内容身份；写入中为 None。
    content: Mutex<Option<(u64, String)>>,
    source: Mutex<Option<crate::client::FileStat>>,
    upload: Mutex<Option<UploadState>>,
}

impl CachedFile {
    fn source_path(&self) -> PathBuf {
        // Linux opens this exact held file, regardless of cache path replacement.
        PathBuf::from(format!("/proc/self/fd/{}", self.file.as_raw_fd()))
    }
    fn target(&self) -> Option<UploadTarget> {
        lock(&self.upload).as_ref().map(UploadState::target)
    }

    fn check_writable(&self) -> Res<()> {
        if lock(&self.upload)
            .as_ref()
            .is_some_and(UploadState::pending)
        {
            Err(libc::EBUSY)
        } else {
            Ok(())
        }
    }
}

impl Drop for CachedFile {
    fn drop(&mut self) {
        if self.unconfirmed.load(std::sync::atomic::Ordering::Acquire) {
            log::warn!(
                "未确认写入的 inode {} 保留在本地缓存 {}",
                self.ino,
                self.cache.display()
            );
            return;
        }
        let Some(name) = self.cache.file_name() else {
            return;
        };
        if let (Ok(own), Ok(current)) = (
            self.file.metadata(),
            nix::sys::stat::fstatat(
                Some(self.directory.as_raw_fd()),
                name,
                nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW,
            ),
        ) && own.dev() == current.st_dev
            && own.ino() == current.st_ino
        {
            let _ = nix::unistd::unlinkat(
                Some(self.directory.as_raw_fd()),
                name,
                nix::unistd::UnlinkatFlags::NoRemoveDir,
            );
        }
    }
}

enum Handle {
    Read {
        data: Arc<CachedFile>,
    },
    Write {
        data: Arc<CachedFile>,
        path: String,
        len: u64,
        dirty: bool,
        uploaded: bool,
        committed: bool,
    },
}

type FileSlot = Arc<Mutex<Weak<CachedFile>>>;

pub struct TapeFs<B: Backend> {
    backend: B,
    namespace: RwLock<()>,
    namespace_uncertain: std::sync::atomic::AtomicBool,
    node_pending: Mutex<Option<nodes::PendingNode>>,
    rename_pending: Mutex<Option<renames::PendingRename>>,
    cache_dir: PathBuf,
    cache_directory: File,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Arc<Mutex<Handle>>>>,
    files: Mutex<HashMap<u64, FileSlot>>,
    /// close 已暂存但尚未确认落带：保留本地文件，避免重开退回旧版本。
    pending: Mutex<HashMap<u64, Arc<CachedFile>>>,
    next_fh: Mutex<u64>,
    /// 以写方式打开着的路径：(句柄, 当前长度)。句柄锁在上传期间会被长时间持有，
    /// `getattr`/`readdir` 只看这张表，不去锁句柄
    writers: Mutex<HashMap<String, (u64, u64)>>,
    /// `fsync` 等落带的上限
    pub commit_timeout: Duration,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_errno(e: std::io::Error) -> Errno {
    e.raw_os_error().unwrap_or(libc::EIO)
}

/// 父目录路径 + 名字。
pub fn join(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{}", name)
    } else {
        format!("{}/{}", parent, name)
    }
}

fn xattr_name(key: &str) -> String {
    if key.starts_with("user.") {
        key.to_string()
    } else {
        format!("user.{key}")
    }
}

fn symlink_target(metadata: &serde_json::Value) -> Res<&str> {
    metadata["symlink"]
        .as_str()
        .filter(|target| !target.is_empty() && !target.contains('\0'))
        .ok_or(libc::EIO)
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

impl<B: Backend> TapeFs<B> {
    /// 在 `cache_dir` 下建立本挂载独占的私有目录，不清空调用方提供的目录。
    pub fn new(backend: B, cache_dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&cache_dir)?;
        let cache_dir = cache_dir.join(format!("tape-fuse-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&cache_dir)?;
        let cache_directory = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&cache_dir)?;
        let mut inodes = Inodes::default();
        if let Some(version) = backend.root_version() {
            inodes.get_or_bind("/", Some(version));
        }
        Ok(Self {
            backend,
            namespace: RwLock::new(()),
            namespace_uncertain: std::sync::atomic::AtomicBool::new(false),
            node_pending: Mutex::new(None),
            rename_pending: Mutex::new(None),
            cache_dir,
            cache_directory,
            inodes: Mutex::new(inodes),
            handles: Mutex::new(HashMap::new()),
            files: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            next_fh: Mutex::new(1),
            writers: Mutex::new(HashMap::new()),
            commit_timeout: Duration::from_secs(300),
        })
    }

    fn check_namespace(&self) -> Res<()> {
        if self
            .namespace_uncertain
            .load(std::sync::atomic::Ordering::Acquire)
        {
            Err(libc::EIO)
        } else {
            Ok(())
        }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn path_of(&self, ino: u64) -> Res<String> {
        lock(&self.inodes).path(ino).ok_or(libc::ENOENT)
    }

    fn ino_of(&self, path: &str) -> u64 {
        lock(&self.inodes).get_or_assign(path)
    }

    fn ino_for_version(&self, path: &str, version: Option<crate::client::FileVersion>) -> u64 {
        lock(&self.inodes).get_or_bind(path, version)
    }

    fn file_slot(&self, ino: u64) -> FileSlot {
        lock(&self.files)
            .entry(ino)
            .or_insert_with(|| Arc::new(Mutex::new(Weak::new())))
            .clone()
    }

    fn cached(&self, ino: u64) -> Option<Arc<CachedFile>> {
        lock(&self.file_slot(ino)).upgrade()
    }

    fn cached_attr(data: &CachedFile) -> Res<Attr> {
        Ok(Attr {
            ino: data.ino,
            is_dir: false,
            is_symlink: false,
            size: data.file.metadata().map_err(io_errno)?.len(),
            mtime: *lock(&data.mtime),
            ..Attr::from_metadata(
                &lock(&data.source)
                    .as_ref()
                    .map(|s| s.metadata.clone())
                    .unwrap_or_default(),
            )
        })
    }

    fn new_cached(&self, ino: u64, mtime: SystemTime) -> Res<Arc<CachedFile>> {
        let cache = self.cache_path("inode");
        let directory = self.cache_directory.try_clone().map_err(io_errno)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&cache)
            .map_err(io_errno)?;
        Ok(Arc::new(CachedFile {
            ino,
            cache,
            file,
            directory,
            unconfirmed: std::sync::atomic::AtomicBool::new(false),
            mtime: Mutex::new(mtime),
            content: Mutex::new(None),
            source: Mutex::new(None),
            upload: Mutex::new(None),
        }))
    }

    fn remember_content(data: &CachedFile) -> Res<()> {
        let len = data.file.metadata().map_err(io_errno)?.len();
        let digest = crate::client::sha256_file(&data.source_path()).map_err(io_errno)?;
        *lock(&data.content) = Some((len, digest));
        Ok(())
    }

    fn upload_cached(&self, path: &str, data: &CachedFile, wait: bool) -> Res<bool> {
        use crate::client::{FileVersion, fdb::UploadCondition};
        let mut upload = lock(&data.upload);
        let state = upload.as_mut().ok_or(libc::EIO)?;
        let target = state.target;
        let length = data.file.metadata().map_err(io_errno)?.len();
        let source = data.source_path();
        let digest = crate::client::sha256_file(&source).map_err(io_errno)?;
        let outcome = self.backend.upload(path, &source, state, wait)?;
        match (target, outcome) {
            (UploadTarget::Native { .. }, UploadOutcome::Native { committed }) => {
                state.target = UploadTarget::Native { create_only: false };
                *lock(&data.content) = Some((length, digest));
                Ok(committed)
            }
            (UploadTarget::Fdb(condition), UploadOutcome::Fdb(receipt)) => {
                let FileVersion::Fdb {
                    namespace,
                    inode,
                    version,
                } = receipt.version()
                else {
                    return Err(libc::EIO);
                };
                let matches = match condition {
                    UploadCondition::Create {
                        namespace: ns,
                        parent,
                    } => {
                        namespace == ns
                            && version == 1
                            && receipt.details()["parent"] == parent.to_string()
                    }
                    UploadCondition::Replace(FileVersion::Fdb {
                        namespace: ns,
                        inode: id,
                        version: previous,
                    }) => {
                        namespace == ns && inode == id && previous.checked_add(1) == Some(version)
                    }
                    _ => false,
                };
                let details = receipt.details();
                if !matches
                    || details["path"] != path
                    || details["size"].as_u64() != Some(length)
                    || details["sha256"] != digest
                    || state
                        .journal
                        .as_ref()
                        .is_some_and(|j| j.operation() != receipt.operation())
                {
                    return Err(libc::EIO);
                }
                lock(&self.inodes).bind_upload(data.ino, namespace, inode)?;
                let attributes = &details["attributes"];
                *lock(&data.source) = Some(crate::client::FileStat {
                    length: details["size"].as_u64().ok_or(libc::EIO)?,
                    generation: details["generation"].as_u64(),
                    round: None,
                    barcode: details["barcode"].as_str().ok_or(libc::EIO)?.into(),
                    sha256: details["sha256"].as_str().ok_or(libc::EIO)?.into(),
                    version: receipt.version(),
                    metadata: serde_json::json!({
                        "kind": attributes["kind"], "symlink": attributes["symlink_target"],
                        "modify_time": attributes["metadata"]["modify_time"],
                        "node": attributes["metadata"], "xattrs": attributes["xattrs"]
                    }),
                });
                *state = UploadState::new(UploadTarget::Fdb(UploadCondition::Replace(
                    receipt.version(),
                )));
                *lock(&data.content) = Some((length, digest));
                Ok(true)
            }
            (UploadTarget::Fdb(_), UploadOutcome::Replicated(receipt)) => {
                let committed = replicated_pool::committed_stat(&receipt);
                let FileVersion::Fdb {
                    namespace, inode, ..
                } = committed.version
                else {
                    return Err(libc::EIO);
                };
                if receipt.input.path != path
                    || committed.length != length
                    || committed.sha256 != digest
                    || state.location.map(|(_, _, id)| id) != Some(receipt.input.operation)
                {
                    return Err(libc::EIO);
                }
                lock(&self.inodes).bind_upload(data.ino, namespace, inode)?;
                let version = committed.version;
                *lock(&data.source) = Some(committed);
                *state = UploadState::new(UploadTarget::Fdb(UploadCondition::Replace(version)));
                *lock(&data.content) = Some((length, digest));
                Ok(true)
            }
            // 原生的暂存/布尔结果不能确认一次 FDB 操作。
            _ => Err(libc::EIO),
        }
    }

    fn handle(&self, fh: u64) -> Res<Arc<Mutex<Handle>>> {
        lock(&self.handles).get(&fh).cloned().ok_or(libc::EBADF)
    }

    /// 本挂载里以写方式打开着的这个路径的长度。
    fn open_write_len(&self, path: &str) -> Option<u64> {
        lock(&self.writers).get(path).map(|w| w.1)
    }

    fn open_write_paths(&self) -> Vec<String> {
        lock(&self.writers).keys().cloned().collect()
    }

    fn new_fh(&self, h: Handle) -> u64 {
        self.new_shared_fh(Arc::new(Mutex::new(h)))
    }

    fn new_shared_fh(&self, h: Arc<Mutex<Handle>>) -> u64 {
        let fh = {
            let mut n = lock(&self.next_fh);
            *n += 1;
            *n
        };
        lock(&self.handles).insert(fh, h);
        fh
    }

    fn cache_path(&self, tag: &str) -> PathBuf {
        let n = {
            let mut n = lock(&self.next_fh);
            *n += 1;
            *n
        };
        self.cache_dir.join(format!("{}-{}", tag, n))
    }

    /// 路径的属性。文件大小取已提交的当前版本（读到的就是它）；只有在途版本时取已接收长度。
    pub fn attr_of(&self, path: &str) -> Res<Attr> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.attr_of_inner(path)
    }

    fn attr_of_inner(&self, path: &str) -> Res<Attr> {
        if path == "/" {
            if let Some(crate::client::FileVersion::Fdb {
                namespace, inode, ..
            }) = self.backend.root_version()
            {
                let current = self
                    .backend
                    .stat("/")?
                    .and_then(|s| s.current)
                    .ok_or(libc::ESTALE)?;
                if !matches!(current.version, crate::client::FileVersion::Fdb { namespace: ns, inode: id, .. } if ns == namespace && id == inode)
                {
                    return Err(libc::ESTALE);
                }
                if current.metadata["kind"] != "directory" {
                    return Err(libc::ENOTDIR);
                }
                return Ok(Attr {
                    ino: ROOT_INO,
                    is_dir: true,
                    ..Attr::from_metadata(&current.metadata)
                });
            }
            return Ok(Attr {
                mtime: UNIX_EPOCH,
                ino: ROOT_INO,
                is_dir: true,
                is_symlink: false,
                size: 0,
                ..Attr::default()
            });
        }
        if let Some(len) = self.open_write_len(path) {
            if let Some(data) = self.cached(self.ino_of(path)) {
                return Self::cached_attr(&data);
            }
            return Ok(Attr {
                mtime: UNIX_EPOCH,
                ino: self.ino_of(path),
                is_dir: false,
                is_symlink: false,
                size: len,
                ..Attr::default()
            });
        }
        if let Some(st) = self.backend.stat(path)? {
            let ino = self.ino_for_version(path, st.current.as_ref().map(|c| c.version));
            if st
                .current
                .as_ref()
                .is_some_and(|c| c.metadata["kind"] == "directory")
            {
                let mtime = st
                    .current
                    .as_ref()
                    .and_then(|c| c.metadata["modify_time"].as_str())
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(SystemTime::from)
                    .unwrap_or(UNIX_EPOCH);
                return Ok(Attr {
                    mtime,
                    ino,
                    is_dir: true,
                    is_symlink: false,
                    size: 0,
                    ..Attr::from_metadata(
                        &st.current
                            .as_ref()
                            .map(|c| c.metadata.clone())
                            .unwrap_or_default(),
                    )
                });
            }
            if let Some(current) = st
                .current
                .as_ref()
                .filter(|c| c.metadata["kind"] == "symlink")
            {
                let target = symlink_target(&current.metadata)?;
                let mtime = current.metadata["modify_time"]
                    .as_str()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(SystemTime::from)
                    .unwrap_or(UNIX_EPOCH);
                return Ok(Attr {
                    ino,
                    is_dir: false,
                    is_symlink: true,
                    size: target.len() as u64,
                    mtime,
                    ..Attr::from_metadata(
                        &st.current
                            .as_ref()
                            .map(|c| c.metadata.clone())
                            .unwrap_or_default(),
                    )
                });
            }
            if let Some(data) = self.cached(ino) {
                return Self::cached_attr(&data);
            }
            let size = st.current.as_ref().map(|c| c.length).unwrap_or(st.length);
            let mtime = st
                .current
                .as_ref()
                .and_then(|c| c.metadata["modify_time"].as_str())
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(SystemTime::from)
                .unwrap_or(UNIX_EPOCH);
            return Ok(Attr {
                mtime,
                ino: self.ino_of(path),
                is_dir: false,
                is_symlink: false,
                size,
                ..Attr::from_metadata(
                    &st.current
                        .as_ref()
                        .map(|c| c.metadata.clone())
                        .unwrap_or_default(),
                )
            });
        }
        if self.backend.list_dir(path)?.is_some() {
            return Ok(Attr {
                mtime: UNIX_EPOCH,
                ino: self.ino_of(path),
                is_dir: true,
                is_symlink: false,
                size: 0,
                ..Attr::default()
            });
        }
        Err(libc::ENOENT)
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Res<Attr> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.lookup_inner(parent, name)
    }

    fn lookup_inner(&self, parent: u64, name: &str) -> Res<Attr> {
        let p = self.path_of(parent)?;
        let fdb_parent = lock(&self.inodes).identity(parent).is_some();
        let check_parent = || -> Res<()> {
            if fdb_parent && !self.getattr_inner(parent)?.is_dir {
                return Err(libc::ENOTDIR);
            }
            Ok(())
        };
        check_parent()?;
        let child = self.attr_of_inner(&join(&p, name));
        // 子项查询期间父目录可能被重建；错误结果也须核对父身份。
        check_parent()?;
        child
    }

    pub fn getattr(&self, ino: u64) -> Res<Attr> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        // VFS needs root attributes to reach the explicit recovery xattr.
        // All other namespace access remains frozen; root identity is still
        // checked by getattr_inner before exposing its directory metadata.
        if ino != ROOT_INO {
            self.check_namespace()?;
        }
        self.getattr_inner(ino)
    }

    fn getattr_inner(&self, ino: u64) -> Res<Attr> {
        if let Some(data) = self.cached(ino) {
            return Self::cached_attr(&data);
        }
        let p = self.path_of(ino)?;
        let a = self.attr_of_inner(&p)?;
        if a.ino != ino {
            return Err(libc::ESTALE);
        }
        Ok(a)
    }

    /// 返回链接本身的目标，由内核负责相对路径、链、悬空链接和环的解析。
    pub fn readlink(&self, ino: u64) -> Res<Vec<u8>> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        let path = self.path_of(ino)?;
        if lock(&self.inodes).lookup_name(&path) != Some(ino) {
            return Err(libc::ESTALE);
        }
        let current = self
            .backend
            .stat(&path)?
            .ok_or(libc::ENOENT)?
            .current
            .ok_or(libc::EBUSY)?;
        if self.ino_for_version(&path, Some(current.version)) != ino {
            return Err(libc::ESTALE);
        }
        if current.metadata["kind"] != "symlink" {
            return Err(libc::EINVAL);
        }
        Ok(symlink_target(&current.metadata)?.as_bytes().to_vec())
    }

    /// 目录的子项：(名字, 是否目录, inode)。
    pub fn readdir(&self, ino: u64) -> Res<Vec<(String, bool, u64)>> {
        Ok(self
            .readdir_typed(ino)?
            .into_iter()
            .map(|e| (e.name, e.is_dir, e.ino))
            .collect())
    }

    pub fn readdir_typed(&self, ino: u64) -> Res<Vec<DirChild>> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.readdir_inner(ino)
    }

    fn readdir_inner(&self, ino: u64) -> Res<Vec<DirChild>> {
        let dir = self.path_of(ino)?;
        let mut out: BTreeMap<String, (bool, Option<bool>, Option<crate::client::FileVersion>)> =
            BTreeMap::new();
        let server = self.backend.list_dir(&dir)?;
        if server.is_none() && dir != "/" {
            return Err(libc::ENOENT);
        }
        let server = server.unwrap_or_default();
        if let Some(crate::client::FileVersion::Fdb {
            namespace, inode, ..
        }) = self.backend.root_version()
            && dir == "/"
            && !matches!(server.version, Some(crate::client::FileVersion::Fdb { namespace: ns, inode: id, .. }) if ns == namespace && id == inode)
        {
            return Err(libc::ESTALE);
        }
        if self.ino_for_version(&dir, server.version) != ino {
            return Err(libc::ESTALE);
        }
        for e in server.entries {
            out.insert(e.name, (e.is_dir, e.is_symlink, e.version));
        }
        for p in self.open_write_paths() {
            if parent_of(&p) == dir {
                out.entry(p.rsplit('/').next().unwrap_or_default().to_string())
                    .or_insert((false, Some(false), None));
            }
        }
        if dir == "/" {
            for h in HIDDEN_AT_ROOT {
                out.remove(*h);
            }
        }
        let mut children = Vec::with_capacity(out.len());
        for (name, (is_dir, known_link, version)) in out {
            let ino = self.ino_for_version(&join(&dir, &name), version);
            let is_symlink = if is_dir {
                false
            } else if let Some(link) = known_link {
                link
            } else {
                match self.getattr_inner(ino) {
                    Ok(a) => a.is_symlink,
                    Err(libc::ENOENT | libc::ESTALE) => continue,
                    Err(e) => return Err(e),
                }
            };
            children.push(DirChild {
                name,
                ino,
                is_dir,
                is_symlink,
            });
        }
        Ok(children)
    }

    /// 新建文件并以写方式打开。`excl` 对应 `O_EXCL`：只创建。
    pub fn create(&self, parent: u64, name: &str, excl: bool) -> Res<(Attr, u64)> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.create_inner(parent, name, excl)
    }

    fn create_inner(&self, parent: u64, name: &str, excl: bool) -> Res<(Attr, u64)> {
        if !self.getattr_inner(parent)?.is_dir {
            return Err(libc::ENOTDIR);
        }
        let path = join(&self.path_of(parent)?, name);
        if self.open_write_len(&path).is_some() {
            return Err(libc::EBUSY);
        }
        if excl && self.backend.stat(&path)?.is_some() {
            return Err(libc::EEXIST);
        }
        let fh = self.open_for_write(&path, excl, true, true)?;
        if let Err(error) = self.getattr_inner(parent) {
            self.release(fh);
            return Err(error);
        }
        Ok((
            Attr {
                mtime: UNIX_EPOCH,
                ino: self.ino_of(&path),
                is_dir: false,
                is_symlink: false,
                size: 0,
                ..Attr::default()
            },
            fh,
        ))
    }

    fn capture_upload_target(
        &self,
        path: &str,
        ino: u64,
        data: &CachedFile,
        create_only: bool,
        allow_create: bool,
    ) -> Res<UploadTarget> {
        use crate::client::{FileVersion, fdb::UploadCondition};
        if let Some(target) = data.target()
            && (data.unconfirmed.load(std::sync::atomic::Ordering::Acquire)
                || matches!(target, UploadTarget::Native { .. }))
        {
            // 未确认的本地内容仍属于原操作，重开不能换成当前路径的目标。
            return Ok(target);
        }
        let current = self.backend.stat(path)?.and_then(|s| s.current);
        if let Some(current) = current {
            if matches!(current.version, FileVersion::Fdb { .. }) {
                if create_only {
                    return Err(libc::EEXIST);
                }
                if self.ino_for_version(path, Some(current.version)) != ino {
                    return Err(libc::ESTALE);
                }
                if lock(&data.source)
                    .as_ref()
                    .is_some_and(|s| s.version != current.version)
                {
                    return Err(libc::ESTALE);
                }
                if current.metadata["kind"] == "directory" {
                    return Err(libc::EISDIR);
                }
                if current.metadata["kind"] == "symlink" {
                    return Err(libc::ELOOP);
                }
                *lock(&data.source) = Some(current.clone());
                return Ok(UploadTarget::Fdb(UploadCondition::Replace(current.version)));
            }
        } else if self.backend.root_version().is_some() {
            if !allow_create {
                return Err(libc::ENOENT);
            }
            let parent_path = parent_of(path);
            let parent_ino = self.ino_of(parent_path);
            let parent = self
                .backend
                .stat(parent_path)?
                .and_then(|s| s.current)
                .ok_or(libc::ESTALE)?;
            let FileVersion::Fdb {
                namespace, inode, ..
            } = parent.version
            else {
                return Err(libc::ESTALE);
            };
            let original = lock(&self.inodes).identity(parent_ino);
            if original != Some((namespace, inode)) {
                return Err(libc::ESTALE);
            }
            if parent.metadata["kind"] != "directory" {
                return Err(libc::ENOTDIR);
            }
            return Ok(UploadTarget::Fdb(UploadCondition::Create {
                namespace,
                parent: inode,
            }));
        }
        if self.backend.root_version().is_some() {
            return Err(libc::ESTALE);
        }
        Ok(UploadTarget::Native { create_only })
    }

    fn open_for_write(
        &self,
        path: &str,
        create_only: bool,
        truncate: bool,
        allow_create: bool,
    ) -> Res<u64> {
        let ino = self.ino_of(path);
        // 非截断写必须先取得完整旧内容。临时读句柄让副本存活到写句柄接管。
        let read = if !truncate && self.cached(ino).is_none() {
            Some(self.open_inner(ino, libc::O_RDONLY)?)
        } else {
            None
        };
        let result = (|| {
            let slot = self.file_slot(ino);
            let mut cached = lock(&slot);
            if lock(&self.inodes).lookup_name(path) != Some(ino) {
                return Err(libc::ESTALE);
            }
            let mut writers = lock(&self.writers);
            if let Some((fh, _)) = writers.get(path) {
                let shared = self.handle(*fh)?;
                let fh = self.new_shared_fh(shared);
                drop(writers);
                drop(cached);
                if truncate && let Err(e) = self.truncate_inner(ino, 0) {
                    self.release(fh);
                    return Err(e);
                }
                return Ok(fh);
            }
            let data = match cached.upgrade() {
                Some(data) => data,
                None => self.new_cached(ino, SystemTime::now())?,
            };
            let target = self.capture_upload_target(path, ino, &data, create_only, allow_create)?;
            {
                let mut upload = lock(&data.upload);
                if let Some(state) = upload.as_mut() {
                    state.target = target;
                } else {
                    *upload = Some(UploadState::new(target));
                }
            }
            if truncate {
                data.check_writable()?;
                data.unconfirmed
                    .store(true, std::sync::atomic::Ordering::Release);
                data.file.set_len(0).map_err(io_errno)?;
                *lock(&data.mtime) = SystemTime::now();
                *lock(&data.content) = None;
            }
            let len = data.file.metadata().map_err(io_errno)?.len();
            *cached = Arc::downgrade(&data);
            let committed = !truncate && !lock(&self.pending).contains_key(&ino);
            let retry_fdb = data.unconfirmed.load(std::sync::atomic::Ordering::Acquire)
                && matches!(target, UploadTarget::Fdb(_));
            let fh = self.new_fh(Handle::Write {
                data,
                path: path.to_string(),
                len,
                dirty: truncate || retry_fdb,
                uploaded: !truncate && !retry_fdb,
                committed,
            });
            writers.insert(path.to_string(), (fh, len));
            Ok(fh)
        })();
        if let Some(fh) = read {
            self.release(fh);
        }
        result
    }

    /// 同一 inode 共享本地内容；外部修改与仍打开的旧缓存冲突时返回 ESTALE。
    pub fn open(&self, ino: u64, flags: i32) -> Res<u64> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.open_inner(ino, flags)
    }

    fn open_inner(&self, ino: u64, flags: i32) -> Res<u64> {
        let path = self.path_of(ino)?;
        if lock(&self.inodes).lookup_name(&path) != Some(ino) {
            return Err(libc::ESTALE);
        }
        let current_attr = self.attr_of_inner(&path)?;
        if current_attr.ino != ino {
            return Err(libc::ESTALE);
        }
        if current_attr.is_symlink {
            return Err(libc::ELOOP);
        }
        match flags & libc::O_ACCMODE {
            libc::O_RDONLY => {
                let slot = self.file_slot(ino);
                let mut cached = lock(&slot);
                if lock(&self.inodes).lookup_name(&path) != Some(ino) {
                    return Err(libc::ESTALE);
                }
                if let Some(data) = cached.upgrade() {
                    if self.open_write_len(&path).is_none()
                        && !(data.unconfirmed.load(std::sync::atomic::Ordering::Acquire)
                            && matches!(data.target(), Some(UploadTarget::Fdb(_))))
                    {
                        let st = match self.backend.stat(&path)? {
                            Some(st) => st,
                            None => {
                                lock(&self.pending).remove(&ino);
                                return Err(libc::ENOENT);
                            }
                        };
                        if st.state == "committed" {
                            lock(&self.pending).remove(&ino);
                        }
                        let content = lock(&data.content);
                        let (len, sha) = content.as_ref().ok_or(libc::EIO)?;
                        // 在途时本挂载仍可读本地内容。已提交的其他内容不能混入同一 inode 的页缓存。
                        if st.state == "committed"
                            && !st.current.as_ref().is_some_and(|c| {
                                let source = lock(&data.source);
                                let fdb_identity =
                                    matches!(c.version, crate::client::FileVersion::Fdb { .. })
                                        || source.as_ref().is_some_and(|s| {
                                            matches!(
                                                s.version,
                                                crate::client::FileVersion::Fdb { .. }
                                            )
                                        });
                                c.length == *len
                                    && (!fdb_identity
                                        || source.as_ref().is_some_and(|s| s.version == c.version))
                                    && if c.sha256.is_empty() {
                                        source.as_ref() == Some(c)
                                    } else {
                                        c.sha256 == *sha
                                    }
                            })
                        {
                            return Err(libc::ESTALE);
                        }
                        if st.state == "committed" {
                            data.unconfirmed
                                .store(false, std::sync::atomic::Ordering::Release);
                        }
                    }
                    return Ok(self.new_fh(Handle::Read { data }));
                }
                let st = self.backend.stat(&path)?.ok_or(libc::ENOENT)?;
                let current = st.current.ok_or(libc::EBUSY)?;
                let mtime = current.metadata["modify_time"]
                    .as_str()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(SystemTime::from)
                    .unwrap_or(UNIX_EPOCH);
                let data = self.new_cached(ino, mtime)?;
                let mut out = data.file.try_clone().map_err(io_errno)?;
                self.backend.fetch(&path, &mut out)?;
                Self::remember_content(&data)?;
                // stat 与 GET 之间可能发生替换，拒绝把另一版本填入本次缓存。
                if !lock(&data.content).as_ref().is_some_and(|(len, sha)| {
                    *len == current.length && (current.sha256.is_empty() || *sha == current.sha256)
                }) {
                    return Err(libc::EAGAIN);
                }
                if (current.sha256.is_empty()
                    || matches!(current.version, crate::client::FileVersion::Fdb { .. }))
                    && self.backend.stat(&path)?.and_then(|s| s.current).as_ref() != Some(&current)
                {
                    return Err(libc::EAGAIN);
                }
                *lock(&data.source) = Some(current);
                *cached = Arc::downgrade(&data);
                Ok(self.new_fh(Handle::Read { data }))
            }
            libc::O_WRONLY | libc::O_RDWR => {
                self.open_for_write(&path, false, flags & libc::O_TRUNC != 0, false)
            }
            _ => Err(libc::EOPNOTSUPP),
        }
    }

    pub fn read(&self, fh: u64, offset: u64, size: u32) -> Res<Vec<u8>> {
        let h = self.handle(fh)?;
        let mut g = lock(&h);
        match &mut *g {
            Handle::Read { data } | Handle::Write { data, .. } => {
                let f = &data.file;
                let mut buf = vec![0u8; size as usize];
                let mut got = 0;
                while got < buf.len() {
                    let n = f
                        .read_at(&mut buf[got..], offset + got as u64)
                        .map_err(io_errno)?;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                buf.truncate(got);
                Ok(buf)
            }
        }
    }

    /// 任意偏移写；追加的偏移由 write-through 模式的内核串行计算。
    pub fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Res<u32> {
        self.check_namespace()?;
        let h = self.handle(fh)?;
        let mut g = lock(&h);
        self.check_namespace()?;
        match &mut *g {
            Handle::Write {
                path,
                data: shared,
                len,
                dirty,
                committed,
                ..
            } => {
                shared.check_writable()?;
                let file = &shared.file;
                let end = offset
                    .checked_add(data.len() as u64)
                    .filter(|n| *n <= i64::MAX as u64)
                    .ok_or(libc::EFBIG)?;
                shared
                    .unconfirmed
                    .store(true, std::sync::atomic::Ordering::Release);
                *lock(&shared.content) = None;
                *dirty = true;
                *committed = false;
                file.write_all_at(data, offset).map_err(io_errno)?;
                *lock(&shared.mtime) = SystemTime::now();
                *len = (*len).max(end);
                if let Some(w) = lock(&self.writers).get_mut(path.as_str()) {
                    w.1 = *len;
                }
                Ok(data.len() as u32)
            }
            Handle::Read { .. } => Err(libc::EBADF),
        }
    }

    /// 截断或扩展共享文件；没有写句柄时临时打开并上传修改。
    pub fn truncate(&self, ino: u64, size: u64) -> Res<Attr> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.truncate_inner(ino, size)
    }

    fn truncate_inner(&self, ino: u64, size: u64) -> Res<Attr> {
        let path = self.path_of(ino)?;
        let writer = lock(&self.writers).get(&path).map(|w| w.0);
        if let Some(fh) = writer {
            let h = self.handle(fh)?;
            if let Handle::Write {
                data,
                len,
                dirty,
                committed,
                ..
            } = &mut *lock(&h)
            {
                if size == *len {
                    return Ok(Attr {
                        mtime: UNIX_EPOCH,
                        ino,
                        is_dir: false,
                        is_symlink: false,
                        size,
                        ..Attr::default()
                    });
                }
                data.check_writable()?;
                if size > i64::MAX as u64 {
                    return Err(libc::EFBIG);
                }
                data.unconfirmed
                    .store(true, std::sync::atomic::Ordering::Release);
                *lock(&data.content) = None;
                *dirty = true;
                *committed = false;
                data.file.set_len(size).map_err(io_errno)?;
                *lock(&data.mtime) = SystemTime::now();
                *len = size;
                if let Some(w) = lock(&self.writers).get_mut(&path) {
                    w.1 = size;
                }
                return Self::cached_attr(data);
            }
        }
        let a = self.attr_of_inner(&path)?;
        if a.is_dir {
            return Err(libc::EISDIR);
        }
        if a.size == size {
            return Ok(a);
        }
        let fh = self.open_for_write(&path, false, false, false)?;
        let result = self
            .truncate_inner(ino, size)
            .and_then(|a| self.flush(fh).map(|_| a));
        self.release(fh);
        result
    }

    /// close：把内容上传到暂存区。不等落带。
    pub fn flush(&self, fh: u64) -> Res<()> {
        self.check_namespace()?;
        let h = self.handle(fh)?;
        let mut g = lock(&h);
        self.check_namespace()?;
        match &mut *g {
            Handle::Write {
                path,
                data,
                dirty,
                uploaded,
                committed,
                ..
            } => {
                if path.is_empty() {
                    return data.file.sync_data().map_err(io_errno);
                }
                if !*dirty && *uploaded {
                    return Ok(());
                }
                data.file.sync_data().map_err(io_errno)?;
                lock(&self.pending).insert(data.ino, data.clone());
                let c = self.upload_cached(path, data, false)?;
                *dirty = false;
                *uploaded = true;
                *committed = c;
                if c {
                    data.unconfirmed
                        .store(false, std::sync::atomic::Ordering::Release);
                    lock(&self.pending).remove(&data.ino);
                } else {
                    lock(&self.pending).insert(data.ino, data.clone());
                }
                Ok(())
            }
            Handle::Read { .. } => Ok(()),
        }
    }

    /// fsync：上传（如需要）并等到落带。返回 `Ok` 即截至此刻的内容已归档。
    pub fn fsync(&self, fh: u64) -> Res<()> {
        let h = self.handle(fh)?;
        let mut g = lock(&h);
        self.sync_handle(&mut g)
    }

    fn sync_handle(&self, h: &mut Handle) -> Res<()> {
        self.check_namespace()?;
        let Handle::Write {
            path,
            data,
            dirty,
            uploaded,
            committed,
            ..
        } = h
        else {
            return Ok(());
        };
        if path.is_empty() {
            return data.file.sync_data().map_err(io_errno);
        }
        if *committed && !*dirty {
            return Ok(());
        }
        data.file.sync_data().map_err(io_errno)?;
        if *dirty || !*uploaded {
            lock(&self.pending).insert(data.ino, data.clone());
            let c = self.upload_cached(path, data, true)?;
            *dirty = false;
            *uploaded = true;
            *committed = c;
            if c {
                data.unconfirmed
                    .store(false, std::sync::atomic::Ordering::Release);
                lock(&self.pending).remove(&data.ino);
            } else {
                lock(&self.pending).insert(data.ino, data.clone());
            }
            return if c { Ok(()) } else { Err(libc::EIO) };
        }
        // 已经暂存过、内容没变：等那次上传落带，按哈希确认是这份内容
        if matches!(data.target(), Some(UploadTarget::Fdb(_))) {
            return Err(libc::EIO);
        }
        let digest = crate::client::sha256_file(&data.source_path()).map_err(io_errno)?;
        let deadline = Instant::now() + self.commit_timeout;
        loop {
            match self.backend.stat(path)? {
                Some(st) if st.state == "committed" => {
                    if st.current.is_some_and(|c| c.sha256 == digest) {
                        *committed = true;
                        data.unconfirmed
                            .store(false, std::sync::atomic::Ordering::Release);
                        lock(&self.pending).remove(&data.ino);
                        return Ok(());
                    }
                    // 落带的不是这份内容（暂存在换届时作废，或被别人替换）：结果对这次写入不成立
                    return Err(libc::EIO);
                }
                // 暂存已作废，路径上什么都没有
                None => return Err(libc::EIO),
                Some(_) => {}
            }
            if Instant::now() >= deadline {
                return Err(libc::EIO);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    pub fn release(&self, fh: u64) {
        let Ok(h) = self.handle(fh) else {
            return;
        };
        let ino = match &*lock(&h) {
            Handle::Read { data } | Handle::Write { data, .. } => data.ino,
        };
        // 与 open 的句柄复用串行，不能先删除 writers 指向的句柄再更新该表。
        let slot = self.file_slot(ino);
        let _cached = lock(&slot);
        if lock(&self.handles).remove(&fh).is_none() {
            return;
        }
        if let Handle::Write { path, data, .. } = &*lock(&h) {
            if data.unconfirmed.load(std::sync::atomic::Ordering::Acquire)
                && matches!(data.target(), Some(UploadTarget::Fdb(_)))
            {
                lock(&self.pending).insert(data.ino, data.clone());
            }
            let mut w = lock(&self.writers);
            if w.get(path).is_some_and(|e| e.0 == fh) {
                let next = lock(&self.handles)
                    .iter()
                    .find_map(|(id, other)| Arc::ptr_eq(&h, other).then_some(*id));
                if let Some(next) = next {
                    w.get_mut(path).unwrap().0 = next;
                } else {
                    w.remove(path);
                }
            }
        }
    }

    pub fn unlink(&self, parent: u64, name: &str) -> Res<()> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.unlink_inner(parent, name)
    }

    fn unlink_inner(&self, parent: u64, name: &str) -> Res<()> {
        if !self.getattr_inner(parent)?.is_dir {
            return Err(libc::ENOTDIR);
        }
        let path = join(&self.path_of(parent)?, name);
        let attr = self.attr_of_inner(&path)?;
        if attr.is_dir {
            return Err(libc::EISDIR);
        }
        let slot = self.file_slot(attr.ino);
        let _cached = lock(&slot);
        if lock(&self.inodes).lookup_name(&path) != Some(attr.ino) {
            return Err(libc::ESTALE);
        }
        if self.open_write_len(&path).is_some() {
            return Err(libc::EBUSY);
        }
        if self.backend.root_version().is_some() {
            drop(_cached);
            let version = self.node_version_for_inode(attr.ino)?;
            return self
                .mutate_managed_node(
                    &path,
                    Some((attr.ino, version)),
                    serde_json::json!({"kind":"unlink"}),
                )
                .map(|_| ());
        }
        let old_stat = self.backend.stat(&path)?.and_then(|s| s.current);
        self.backend.delete(&path)?;
        if let Some(data) = _cached.upgrade() {
            *lock(&data.source) = old_stat;
        }
        // 旧 inode 和引用仍有效；后续同名 create 必须得到新的 inode。
        lock(&self.inodes).remove_name(&path);
        lock(&self.pending).remove(&attr.ino);
        Ok(())
    }

    pub fn symlink(&self, parent: u64, name: &str, target: &str) -> Res<Attr> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        if !self.getattr_inner(parent)?.is_dir {
            return Err(libc::ENOTDIR);
        }
        let path = join(&self.path_of(parent)?, name);
        match self.attr_of_inner(&path) {
            Ok(_) => return Err(libc::EEXIST),
            Err(e) if e != libc::ENOENT => return Err(e),
            Err(_) => {}
        }
        if self.backend.root_version().is_some() {
            return self
                .mutate_managed_node(
                    &path,
                    None,
                    serde_json::json!({"kind":"create-symlink","target":target}),
                )?
                .ok_or(libc::EIO);
        }
        self.backend.symlink(target, &path)?;
        self.attr_of_inner(&path)
    }

    pub fn mkdir(&self, parent: u64, name: &str) -> Res<Attr> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.mkdir_inner(parent, name)
    }

    fn mkdir_inner(&self, parent: u64, name: &str) -> Res<Attr> {
        if !self.getattr_inner(parent)?.is_dir {
            return Err(libc::ENOTDIR);
        }
        let path = join(&self.path_of(parent)?, name);
        match self.attr_of_inner(&path) {
            Ok(_) => return Err(libc::EEXIST),
            Err(e) if e != libc::ENOENT => return Err(e),
            Err(_) => {}
        }
        if self.backend.root_version().is_some() {
            return self
                .mutate_managed_node(&path, None, serde_json::json!({"kind":"create-directory"}))?
                .ok_or(libc::EIO);
        }
        self.backend.mkdir(&path)?;
        self.attr_of_inner(&path)
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> Res<()> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.rmdir_inner(parent, name)
    }

    fn rmdir_inner(&self, parent: u64, name: &str) -> Res<()> {
        if !self.getattr_inner(parent)?.is_dir {
            return Err(libc::ENOTDIR);
        }
        let path = join(&self.path_of(parent)?, name);
        let a = self.attr_of_inner(&path)?;
        if !a.is_dir {
            return Err(libc::ENOTDIR);
        }
        if !self.readdir_inner(a.ino)?.is_empty() {
            return Err(libc::ENOTEMPTY);
        }
        if self.backend.root_version().is_some() {
            let version = self.node_version_for_inode(a.ino)?;
            return self
                .mutate_managed_node(
                    &path,
                    Some((a.ino, version)),
                    serde_json::json!({"kind":"remove-directory"}),
                )
                .map(|_| ());
        }
        self.backend.rmdir(&path)?;
        lock(&self.inodes).remove_name(&path);
        Ok(())
    }

    /// 后端提交成功后原子更新本挂载路径映射；已打开的源 inode 保持不变。
    pub fn rename(
        &self,
        parent: u64,
        name: &str,
        new_parent: u64,
        new_name: &str,
        no_replace: bool,
    ) -> Res<()> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        if matches!(
            self.backend.root_version(),
            Some(crate::client::FileVersion::Fdb { .. })
        ) {
            return self.rename_managed_path_locked(parent, name, new_parent, new_name, no_replace);
        }

        let from = join(&self.path_of(parent)?, name);
        let to = join(&self.path_of(new_parent)?, new_name);
        let source = self.attr_of_inner(&from)?;
        if from == to {
            return if no_replace {
                Err(libc::EEXIST)
            } else {
                Ok(())
            };
        }
        if within(&to, &from) || within(&from, &to) {
            return Err(libc::EINVAL);
        }
        // open/create 等路径操作被 namespace 锁挡住；冻结句柄防止写入和 fsync 越过改名。
        let affected: BTreeSet<u64> = {
            let inodes = lock(&self.inodes);
            inodes.named_in(&from).chain(inodes.named_in(&to)).collect()
        };
        let mut handles: Vec<_> = lock(&self.handles).values().cloned().collect();
        handles.retain(|h| match &*lock(h) {
            Handle::Read { data } | Handle::Write { data, .. } => affected.contains(&data.ino),
        });
        handles.sort_by_key(Arc::as_ptr);
        handles.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut guards: Vec<_> = handles.iter().map(|h| lock(h)).collect();
        for h in &mut guards {
            if let Handle::Write { path, .. } = &**h
                && within(path, &from)
            {
                self.sync_handle(h)?;
            }
        }
        // close 之后的暂存上传可能没有句柄；未确认时不能让改名越过它。
        let pending: Vec<_> = lock(&self.pending)
            .iter()
            .filter(|(i, _)| affected.contains(i))
            .map(|(i, d)| (*i, d.clone()))
            .collect();
        for (ino, data) in pending {
            let p = self.path_of(ino)?;
            let st = self.backend.stat(&p)?.ok_or(libc::EBUSY)?;
            if st.state != "committed"
                || !st.current.as_ref().is_some_and(|c| {
                    lock(&data.content)
                        .as_ref()
                        .is_some_and(|(n, h)| c.length == *n && c.sha256 == *h)
                })
            {
                return Err(libc::EBUSY);
            }
            lock(&self.pending).remove(&ino);
        }
        if let Err(e) = self.backend.rename(&from, &to, no_replace) {
            if e == libc::EIO {
                self.namespace_uncertain
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            return Err(e);
        }
        for h in &guards {
            let data = match &**h {
                Handle::Read { data } | Handle::Write { data, .. } => data,
            };
            let p = self.path_of(data.ino)?;
            if within(&p, &from) {
                let new = format!("{}{}", to, &p[from.len()..]);
                *lock(&data.source) = self
                    .backend
                    .stat(&new)
                    .ok()
                    .flatten()
                    .and_then(|s| s.current);
            }
        }
        // 被替换目标的写句柄变成无名字对象，后续 flush 不能重建旧目标。
        for h in &mut guards {
            if let Handle::Write { path, data, .. } = &mut **h {
                if within(path, &from) {
                    *path = format!("{}{}", to, &path[from.len()..]);
                    if let Some(UploadState {
                        target: UploadTarget::Native { create_only },
                        ..
                    }) = &mut *lock(&data.upload)
                    {
                        *create_only = false;
                    }
                } else if within(path, &to) {
                    path.clear();
                }
            }
        }
        let mut writers = lock(&self.writers);
        let moved: Vec<_> = writers
            .iter()
            .filter(|(p, _)| within(p, &from))
            .map(|(p, v)| (format!("{}{}", to, &p[from.len()..]), *v))
            .collect();
        writers.retain(|p, _| !within(p, &from) && !within(p, &to));
        writers.extend(moved);
        drop(writers);
        let mut inodes = lock(&self.inodes);
        inodes.rename(&from, &to, None)?;
        debug_assert_eq!(inodes.lookup_name(&to), Some(source.ino));
        Ok(())
    }

    fn stat_for_inode(&self, ino: u64) -> Res<Option<PathStat>> {
        let path = self.path_of(ino)?;
        if let Some(source) = self.cached(ino).and_then(|data| lock(&data.source).clone())
            && matches!(source.version, crate::client::FileVersion::Fdb { .. })
        {
            return Ok(Some(PathStat {
                state: "committed".into(),
                length: source.length,
                current: Some(source),
            }));
        }
        if lock(&self.inodes).lookup_name(&path) == Some(ino) {
            let stat = self.backend.stat(&path)?;
            if self.ino_for_version(
                &path,
                stat.as_ref()
                    .and_then(|s| s.current.as_ref())
                    .map(|c| c.version),
            ) != ino
            {
                return Err(libc::ESTALE);
            }
            return Ok(stat);
        }
        Ok(self
            .cached(ino)
            .and_then(|data| lock(&data.source).clone())
            .map(|c| PathStat {
                state: "committed".into(),
                length: c.length,
                current: Some(c),
            }))
    }

    pub fn change_xattr(&self, ino: u64, name: &str, value: Option<&[u8]>, flags: u32) -> Res<()> {
        if name == "user.ltfs.sync" {
            if value.is_none() {
                return Err(libc::EPERM);
            }
            if flags > 2 {
                return Err(libc::EINVAL);
            }
            if ino != ROOT_INO {
                return Err(libc::EACCES);
            }
            let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
            self.resume_node()?;
            self.resume_rename()?;
            self.check_namespace()?;
            return self.sync_root();
        }
        let key = writable_xattr_key(name)?;
        if flags > 2 || (value.is_none() && flags != 0) {
            return Err(libc::EINVAL);
        }
        if value.is_some_and(|v| v.len() > 65536) {
            return Err(libc::E2BIG);
        }
        if ino == ROOT_INO {
            return Err(libc::EOPNOTSUPP);
        }
        let change = match value {
            Some(value) => {
                use base64::Engine;
                serde_json::json!({"kind":"set-xattr","attribute":{"key":key,"value":base64::engine::general_purpose::STANDARD.encode(value),"base64":true},"mode":match flags {1=>"create",2=>"replace",_=>"upsert"}})
            }
            None => serde_json::json!({"kind":"remove-xattr","key":key}),
        };
        self.change_node(ino, change, |path| {
            self.backend.change_xattr(path, name, value, flags)
        })
    }

    pub fn change_metadata(
        &self,
        ino: u64,
        change: &crate::ltfs::index::MetadataChange,
    ) -> Res<()> {
        change.validate().map_err(|_| libc::EINVAL)?;
        if change.is_empty() {
            return Ok(());
        }
        self.change_node(ino, serde_json::json!({"kind":"change-metadata","readonly":change.readonly,"access_time":change.access_time,"modify_time":change.modify_time}), |path| self.backend.change_metadata(path, change))
    }

    fn change_node(
        &self,
        ino: u64,
        change: serde_json::Value,
        operation: impl FnOnce(&str) -> Res<()>,
    ) -> Res<()> {
        let _ns = self.namespace.write().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        if ino == ROOT_INO {
            return Err(libc::EOPNOTSUPP);
        }
        let path = self.path_of(ino)?;
        if lock(&self.inodes).lookup_name(&path) != Some(ino) {
            return Err(libc::ENOENT);
        }
        // 先取得缓存引用，再冻结句柄；release 的锁序是 file slot -> handle。
        let cached = self.cached(ino);
        let mut handles: Vec<_> = lock(&self.handles).values().cloned().collect();
        handles.retain(|h| match &*lock(h) {
            Handle::Read { data } | Handle::Write { data, .. } => data.ino == ino,
        });
        handles.sort_by_key(Arc::as_ptr);
        handles.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut guards: Vec<_> = handles.iter().map(|h| lock(h)).collect();
        for h in &mut guards {
            if matches!(&**h, Handle::Write { .. }) {
                self.sync_handle(h)?;
            }
        }
        let pending = lock(&self.pending).get(&ino).cloned();
        if self.backend.root_version().is_some() {
            if let Some(data) = pending {
                data.file.sync_data().map_err(io_errno)?;
                if !self.upload_cached(&path, &data, true)? {
                    return Err(libc::EIO);
                }
                data.unconfirmed
                    .store(false, std::sync::atomic::Ordering::Release);
                lock(&self.pending).remove(&ino);
            }
            let snapshot = self.node_snapshot(ino, cached.as_ref())?;
            if matches!(change["kind"].as_str(), Some("set-xattr" | "remove-xattr")) {
                let key = if change["kind"] == "set-xattr" {
                    &change["attribute"]["key"]
                } else {
                    &change["key"]
                };
                let exists = snapshot.metadata["xattrs"]
                    .as_array()
                    .ok_or(libc::EIO)?
                    .iter()
                    .any(|x| &x["key"] == key);
                if change["mode"] == "create" && exists {
                    return Err(libc::EEXIST);
                }
                if !exists && (change["kind"] == "remove-xattr" || change["mode"] == "replace") {
                    return Err(libc::ENODATA);
                }
            }
            return self
                .mutate_managed_node_with_cache(
                    &path,
                    Some((ino, snapshot.version)),
                    change,
                    cached,
                )
                .map(|_| ());
        }
        if let Some(data) = pending {
            let st = self.backend.stat(&path)?.ok_or(libc::EBUSY)?;
            if st.state != "committed"
                || !st.current.as_ref().is_some_and(|c| {
                    lock(&data.content)
                        .as_ref()
                        .is_some_and(|(n, h)| c.length == *n && c.sha256 == *h)
                })
            {
                return Err(libc::EBUSY);
            }
        }
        if let Err(e) = operation(&path) {
            if e == libc::EIO {
                self.namespace_uncertain
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            return Err(e);
        }
        if let Some(data) = cached {
            *lock(&data.source) = self
                .backend
                .stat(&path)
                .ok()
                .flatten()
                .and_then(|s| s.current);
            if let Some(time) = lock(&data.source)
                .as_ref()
                .and_then(|s| s.metadata["modify_time"].as_str())
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            {
                *lock(&data.mtime) = SystemTime::from(time);
            }
        }
        Ok(())
    }

    // 调用方持有 namespace 写锁；按稳定顺序冻结本挂载已有writer。
    fn sync_root(&self) -> Res<()> {
        let mut handles: Vec<_> = lock(&self.handles).values().cloned().collect();
        handles.sort_by_key(Arc::as_ptr);
        handles.dedup_by(|a, b| Arc::ptr_eq(a, b));
        let mut guards: Vec<_> = handles.iter().map(|h| lock(h)).collect();
        for h in &mut guards {
            self.sync_handle(h)?;
        }
        self.backend.sync()?;
        // 已close的暂存文件也必须确认，不能把换届丢失的暂存误报为同步成功。
        let pending: Vec<_> = lock(&self.pending).values().cloned().collect();
        for data in pending {
            if matches!(data.target(), Some(UploadTarget::Fdb(_))) {
                let original_path = lock(&data.upload).as_ref().and_then(|s| s.path.clone());
                let path = original_path
                    .map(Ok)
                    .unwrap_or_else(|| self.path_of(data.ino))?;
                data.file.sync_data().map_err(io_errno)?;
                if !self.upload_cached(&path, &data, true)? {
                    return Err(libc::EIO);
                }
                data.unconfirmed
                    .store(false, std::sync::atomic::Ordering::Release);
                lock(&self.pending).remove(&data.ino);
                continue;
            }
            let path = self.path_of(data.ino)?;
            let st = self.backend.stat(&path)?.ok_or(libc::EIO)?;
            if st.state != "committed"
                || !st.current.is_some_and(|c| {
                    lock(&data.content)
                        .as_ref()
                        .is_some_and(|(n, hash)| c.length == *n && c.sha256 == *hash)
                })
            {
                return Err(libc::EIO);
            }
            data.unconfirmed
                .store(false, std::sync::atomic::Ordering::Release);
            lock(&self.pending).remove(&data.ino);
        }
        Ok(())
    }

    pub fn getxattr(&self, ino: u64, name: &str) -> Res<Vec<u8>> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.getxattr_inner(ino, name)
    }

    fn getxattr_inner(&self, ino: u64, name: &str) -> Res<Vec<u8>> {
        if name == "user.tape.state"
            && let Some(data) = self.cached(ino)
            && lock(&data.content).is_none()
        {
            return Ok(b"local".to_vec());
        }
        let st = self.stat_for_inode(ino)?.ok_or(libc::ENODATA)?;
        let cur = st.current.as_ref();
        let v = match name {
            "user.tape.state" => st.state.clone(),
            "user.tape.version" => cur.map(|c| c.version.to_string()).ok_or(libc::ENODATA)?,
            "user.tape.generation" => cur
                .and_then(|c| c.generation)
                .map(|g| g.to_string())
                .ok_or(libc::ENODATA)?,
            "user.tape.barcode" => cur
                .filter(|c| !c.barcode.is_empty())
                .map(|c| c.barcode.clone())
                .ok_or(libc::ENODATA)?,
            "user.tape.sha256" => cur
                .filter(|c| !c.sha256.is_empty())
                .map(|c| c.sha256.clone())
                .ok_or(libc::ENODATA)?,
            _ => {
                let attrs = cur
                    .and_then(|c| c.metadata["xattrs"].as_array())
                    .ok_or(libc::ENODATA)?;
                let x = attrs
                    .iter()
                    .find(|x| x["key"].as_str().is_some_and(|k| xattr_name(k) == name))
                    .ok_or(libc::ENODATA)?;
                let value = x["value"].as_str().ok_or(libc::EIO)?;
                return if x["base64"].as_bool().unwrap_or(false) {
                    let encoded: Vec<u8> =
                        value.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
                    base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|_| libc::EIO)
                } else {
                    Ok(value.as_bytes().to_vec())
                };
            }
        };
        Ok(v.into_bytes())
    }

    pub fn listxattr(&self, ino: u64) -> Res<Vec<u8>> {
        let _ns = self.namespace.read().unwrap_or_else(|e| e.into_inner());
        self.check_namespace()?;
        self.listxattr_inner(ino)
    }

    fn listxattr_inner(&self, ino: u64) -> Res<Vec<u8>> {
        self.getattr_inner(ino)?;
        let mut out = Vec::new();
        let current = self.stat_for_inode(ino)?.and_then(|s| s.current);
        let mut names: BTreeSet<String> = XATTRS
            .iter()
            .filter(|name| match **name {
                "user.tape.state" => true,
                "user.tape.version" => current.is_some(),
                "user.tape.generation" => current.as_ref().is_some_and(|c| c.generation.is_some()),
                "user.tape.barcode" => current.as_ref().is_some_and(|c| !c.barcode.is_empty()),
                "user.tape.sha256" => current.as_ref().is_some_and(|c| !c.sha256.is_empty()),
                _ => false,
            })
            .map(|s| s.to_string())
            .collect();
        if let Some(cur) = current
            && let Some(attrs) = cur.metadata["xattrs"].as_array()
        {
            for x in attrs {
                if let Some(key) = x["key"]
                    .as_str()
                    .filter(|k| !k.is_empty() && !k.contains('\0'))
                {
                    let name = xattr_name(key);
                    if !XATTRS.contains(&name.as_str()) {
                        names.insert(name);
                    }
                }
            }
        }
        for n in names {
            out.extend_from_slice(n.as_bytes());
            out.push(0);
        }
        Ok(out)
    }
}

impl<B: Backend> Drop for TapeFs<B> {
    fn drop(&mut self) {
        // 原节点日志保留在独立持久目录；先释放其缓存引用，再清理私有缓存空目录。
        lock(&self.node_pending).take();
        lock(&self.rename_pending).take();
        // 先释放引用，让逐文件清理保留未确认数据。只移除自己仍为空的目录。
        self.handles
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.pending
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let (Ok(own), Ok(current)) = (
            self.cache_directory.metadata(),
            std::fs::symlink_metadata(&self.cache_dir),
        ) && own.dev() == current.dev()
            && own.ino() == current.ino()
        {
            let _ = std::fs::remove_dir(&self.cache_dir);
        }
    }
}

// ---------------- 内存后端（测试用） ----------------

/// 按 file-contract.md 的语义模拟 ltfsd：暂存与已提交分开，`commit_all` 模拟一次合批落带。
#[derive(Default)]
pub struct MemBackend {
    pub state: Mutex<MemState>,
}

#[derive(Default)]
pub struct MemState {
    pub xattrs: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    pub committed: BTreeMap<String, Vec<u8>>,
    pub directories: BTreeSet<String>,
    pub staged: BTreeMap<String, Vec<u8>>,
    pub generation: u64,
    /// 为真时 `upload(wait = true)` 不落带（模拟换届作废）
    pub drop_waits: bool,
}

fn sha_hex(d: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(d)
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

impl MemBackend {
    pub fn commit_all(&self) {
        let mut s = lock(&self.state);
        s.generation += 1;
        let staged = std::mem::take(&mut s.staged);
        s.committed.extend(staged);
    }
}

impl Backend for MemBackend {
    fn sync(&self) -> Res<()> {
        self.commit_all();
        Ok(())
    }

    fn change_xattr(&self, path: &str, name: &str, value: Option<&[u8]>, flags: u32) -> Res<()> {
        let mut s = lock(&self.state);
        if !s.committed.contains_key(path) && !s.directories.contains(path) {
            return Err(libc::ENOENT);
        }
        let attrs = s.xattrs.entry(path.into()).or_default();
        if flags == 1 && attrs.contains_key(name) {
            return Err(libc::EEXIST);
        }
        if (flags == 2 || value.is_none()) && !attrs.contains_key(name) {
            return Err(libc::ENODATA);
        }
        if let Some(v) = value {
            attrs.insert(name.into(), v.to_vec());
        } else {
            attrs.remove(name);
        }
        s.generation += 1;
        Ok(())
    }

    fn rename(&self, from: &str, to: &str, no_replace: bool) -> Res<()> {
        let mut s = lock(&self.state);
        let dir = s.directories.contains(from);
        if !dir && !s.committed.contains_key(from) {
            return Err(libc::ENOENT);
        }
        let exists = s.directories.contains(to) || s.committed.contains_key(to);
        if no_replace && exists {
            return Err(libc::EEXIST);
        }
        if exists && dir != s.directories.contains(to) {
            return Err(if dir { libc::ENOTDIR } else { libc::EISDIR });
        }
        if s.committed
            .keys()
            .chain(s.directories.iter())
            .any(|p| p.starts_with(&format!("{to}/")))
        {
            return Err(libc::ENOTEMPTY);
        }
        let moved: Vec<_> = s
            .committed
            .iter()
            .filter(|(p, _)| *p == from || p.starts_with(&format!("{from}/")))
            .map(|(p, d)| (p.clone(), format!("{}{}", to, &p[from.len()..]), d.clone()))
            .collect();
        s.committed.remove(to);
        for (old, new, data) in moved {
            s.committed.remove(&old);
            s.committed.insert(new, data);
        }
        let moved: Vec<_> = s
            .directories
            .iter()
            .filter(|p| *p == from || p.starts_with(&format!("{from}/")))
            .cloned()
            .collect();
        s.directories.remove(to);
        for p in moved {
            s.directories.remove(&p);
            s.directories.insert(format!("{}{}", to, &p[from.len()..]));
        }
        let attrs: Vec<_> = s
            .xattrs
            .iter()
            .filter(|(p, _)| *p == from || p.starts_with(&format!("{from}/")))
            .map(|(p, v)| (p.clone(), v.clone()))
            .collect();
        s.xattrs.remove(to);
        for (p, v) in attrs {
            s.xattrs.remove(&p);
            s.xattrs.insert(format!("{}{}", to, &p[from.len()..]), v);
        }
        s.generation += 1;
        Ok(())
    }
    fn mkdir(&self, path: &str) -> Res<()> {
        let mut s = lock(&self.state);
        if s.committed.contains_key(path) || !s.directories.insert(path.into()) {
            return Err(libc::EEXIST);
        }
        Ok(())
    }
    fn rmdir(&self, path: &str) -> Res<()> {
        let mut s = lock(&self.state);
        let prefix = format!("{}/", path);
        if s.committed
            .keys()
            .chain(s.staged.keys())
            .chain(s.directories.iter())
            .any(|p| p.starts_with(&prefix))
        {
            return Err(libc::ENOTEMPTY);
        }
        if !s.directories.remove(path) {
            return Err(libc::ENOENT);
        }
        s.xattrs.remove(path);
        Ok(())
    }
    fn stat(&self, path: &str) -> Res<Option<PathStat>> {
        let s = lock(&self.state);
        let current = s.committed.get(path).map(Vec::as_slice).or_else(|| s.directories.contains(path).then_some(&[])).map(|d| crate::client::FileStat {
            length: d.len() as u64,
            generation: Some(s.generation),
            round: Some(1),
            barcode: "MEM001L8".into(),
            sha256: sha_hex(d),
            version: crate::client::FileVersion::Raft {round:1,sequence:s.generation},
            metadata: serde_json::json!({
                "kind": if s.directories.contains(path) { "directory" } else { "file" },
                "xattrs": s.xattrs.get(path).into_iter().flat_map(|a| a.iter()).map(|(k,v)|
                    serde_json::json!({"key": k.strip_prefix("user.").unwrap_or(k), "value": base64::engine::general_purpose::STANDARD.encode(v), "base64": true})
                ).collect::<Vec<_>>()
            }),
        });
        Ok(match (s.staged.get(path), current) {
            (Some(d), cur) => Some(PathStat {
                state: "staged".into(),
                length: d.len() as u64,
                current: cur,
            }),
            (None, Some(c)) => Some(PathStat {
                state: "committed".into(),
                length: c.length,
                current: Some(c),
            }),
            (None, None) => None,
        })
    }

    fn list_dir(&self, dir: &str) -> Res<Option<DirectoryListing>> {
        let s = lock(&self.state);
        let prefix = if dir == "/" {
            "/".to_string()
        } else {
            format!("{}/", dir)
        };
        let mut out: BTreeMap<String, DirItem> = BTreeMap::new();
        for (p, staged) in s
            .committed
            .keys()
            .map(|p| (p, false))
            .chain(s.staged.keys().map(|p| (p, true)))
        {
            let Some(rest) = p.strip_prefix(&prefix) else {
                continue;
            };
            let (name, is_dir) = match rest.split_once('/') {
                Some((d, _)) => (d.to_string(), true),
                None => (rest.to_string(), false),
            };
            out.entry(name.clone()).or_insert(DirItem {
                version: None,
                name,
                is_dir,
                is_symlink: Some(false),
                state: if is_dir {
                    String::new()
                } else if staged {
                    "staged".into()
                } else {
                    "committed".into()
                },
                committed_length: None,
                staged_length: None,
            });
        }
        for p in &s.directories {
            let Some(rest) = p.strip_prefix(&prefix) else {
                continue;
            };
            let name = rest.split('/').next().unwrap_or_default();
            if !name.is_empty() {
                out.insert(
                    name.into(),
                    DirItem {
                        version: None,
                        name: name.into(),
                        is_dir: true,
                        is_symlink: Some(false),
                        state: String::new(),
                        committed_length: None,
                        staged_length: None,
                    },
                );
            }
        }
        if out.is_empty() && dir != "/" && !s.directories.contains(dir) {
            return Ok(None);
        }
        Ok(Some(DirectoryListing {
            version: None,
            entries: out.into_values().collect(),
        }))
    }

    fn fetch(&self, path: &str, out: &mut File) -> Res<u64> {
        let d = lock(&self.state)
            .committed
            .get(path)
            .cloned()
            .ok_or(libc::ENOENT)?;
        std::io::Write::write_all(out, &d).map_err(io_errno)?;
        Ok(d.len() as u64)
    }

    fn upload(
        &self,
        path: &str,
        local: &Path,
        state: &mut UploadState,
        wait: bool,
    ) -> Res<UploadOutcome> {
        let create_only = state.target().native_create_only()?;
        let data = std::fs::read(local).map_err(io_errno)?;
        let mut s = lock(&self.state);
        if s.staged.contains_key(path) {
            return Err(libc::EBUSY);
        }
        if create_only && s.committed.contains_key(path) {
            return Err(libc::EEXIST);
        }
        if wait {
            if s.drop_waits {
                return Err(libc::EIO);
            }
            s.generation += 1;
            s.committed.insert(path.to_string(), data);
            Ok(UploadOutcome::Native { committed: true })
        } else {
            s.staged.insert(path.to_string(), data);
            Ok(UploadOutcome::Native { committed: false })
        }
    }

    fn delete(&self, path: &str) -> Res<()> {
        let mut s = lock(&self.state);
        if s.staged.contains_key(path) {
            return Err(libc::EBUSY);
        }
        s.committed.remove(path).ok_or(libc::ENOENT)?;
        s.xattrs.remove(path);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
