//! FDB 读写使用的本地暂存区、执行许可及初始化目录证据。
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::permission::Permission;

/// 合批策略：四个触发条件任一满足就提交一批。推导见研究笔记 pooling-slice-plan.md。
/// 字节数和文件数是触发阈值，不是硬上限：到达阈值就提交，取队列时把已到齐的全部带走。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchPolicy {
    /// 队列里累计的字节数
    pub max_bytes: u64,
    /// 队列里累计的文件数
    pub max_files: usize,
    /// 这么久没有新的上传完成就提交（负载轻时延迟低）
    pub idle: Duration,
    /// 队列里最早的文件最多等这么久（带 wait 的上传的延迟上界）
    pub max_wait: Duration,
}

impl Default for BatchPolicy {
    fn default() -> Self {
        Self {
            max_bytes: 8 << 30,
            max_files: 20_000,
            idle: Duration::from_secs(2),
            max_wait: Duration::from_secs(60),
        }
    }
}

/// 本地暂存区与执行许可，或仅供初始化和历史核验的目录来源。
pub struct FileService {
    spool_dir: Option<PathBuf>,
    permission: Mutex<Option<Arc<Permission>>>,
    policy: BatchPolicy,
    directory_path: Option<PathBuf>,
    audit_source: Option<super::control_only::BoundDirectoryAudit>,
}

impl FileService {
    pub(crate) fn spool_dir(&self) -> &std::path::Path {
        self.spool_dir.as_deref().expect("业务暂存区未配置")
    }

    #[cfg(feature = "fdb")]
    pub(crate) fn extent_cache_dir(&self) -> PathBuf {
        let mut name = self
            .spool_dir()
            .file_name()
            .unwrap_or_default()
            .to_os_string();
        name.push(".fdb-extents");
        self.spool_dir().with_file_name(name)
    }

    /// 下载暂存文件创建后立即 unlink，最后一个句柄关闭时由内核回收。
    pub fn read_spool(&self) -> std::io::Result<std::fs::File> {
        if !self.has_spool() {
            return Err(std::io::Error::other("control-only 禁止下载暂存"));
        }
        use std::os::unix::fs::OpenOptionsExt;
        let path = self
            .spool_dir()
            .join(format!("read-{}", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        std::fs::remove_file(path)?;
        Ok(file)
    }

    pub fn new(spool_dir: PathBuf) -> std::io::Result<Arc<Self>> {
        Self::with_options(spool_dir, BatchPolicy::default(), None)
    }

    /// 准备本节点暂存区。持久 FDB 请求与原正文日志由各自的存储负责。
    pub fn with_options(
        spool_dir: PathBuf,
        policy: BatchPolicy,
        directory_path: Option<PathBuf>,
    ) -> std::io::Result<Arc<Self>> {
        let _ = std::fs::remove_dir_all(&spool_dir);
        std::fs::create_dir_all(&spool_dir)?;
        #[cfg(feature = "fdb")]
        super::drive_upload_spool::reset_intake(&spool_dir)?;
        Ok(Arc::new(Self {
            spool_dir: Some(spool_dir),
            permission: Mutex::new(None),
            policy,
            directory_path,
            audit_source: None,
        }))
    }

    pub fn control_only(audit: Option<super::control_only::BoundDirectoryAudit>) -> Arc<Self> {
        Self::without_storage(audit, None)
    }

    pub fn catalog_bootstrap(directory_path: PathBuf) -> Arc<Self> {
        Self::without_storage(None, Some(directory_path))
    }

    fn without_storage(
        audit_source: Option<super::control_only::BoundDirectoryAudit>,
        directory_path: Option<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            spool_dir: None,
            permission: Mutex::new(None),
            policy: BatchPolicy::default(),
            directory_path,
            audit_source,
        })
    }

    pub(super) fn has_spool(&self) -> bool {
        self.spool_dir.is_some()
    }

    pub fn bound_directory_description(&self) -> Option<serde_json::Value> {
        self.audit_source
            .as_ref()
            .map(|source| source.description())
    }

    pub(crate) fn verify_bound_directory_status(
        &self,
        status: &super::node::RaftNodeStatus,
    ) -> crate::error::Result<()> {
        if !self.has_spool() && self.directory_path.is_none() {
            self.audit_source
                .as_ref()
                .ok_or_else(|| crate::error::TapeError::Ltfs("没有原目录审计源".into()))?
                .verify_control_status(status)?;
        }
        Ok(())
    }

    pub fn set_permission(&self, permission: Arc<super::permission::Permission>) {
        if !self.has_spool() {
            return;
        }
        *self.permission.lock().unwrap_or_else(|e| e.into_inner()) = Some(permission);
    }

    /// HTTP VIP 只跟随新 HA 协议的有效 owner；不要求池里已有可写磁带。
    pub(super) fn serving_deadline(&self, round: u64) -> Option<Instant> {
        if !self.has_spool() {
            return None;
        }
        self.permission
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|p| p.deadline(round, super::permission::Phase::Serving))
    }

    #[cfg(feature = "fdb")]
    pub(super) fn device_busy(&self, round: u64) -> bool {
        self.permission
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|permission| permission.device_busy(round))
    }

    pub fn policy(&self) -> BatchPolicy {
        self.policy
    }

    /// 直接打开当前目录文件做只读切换审计，避免命中快照替换前的缓存连接。
    pub fn catalog_cutover_audit(&self) -> crate::error::Result<super::directory::CutoverAudit> {
        if let Some(audit) = self.audit_source.as_ref() {
            return audit.audit();
        }
        let path = self
            .directory_path
            .as_ref()
            .ok_or_else(|| crate::error::TapeError::Ltfs("本节点没有目录库".into()))?;
        super::directory::Directory::open_reader(path)?.cutover_audit()
    }
}

#[cfg(test)]
mod control_only_spool_regression {
    use super::*;

    #[test]
    fn control_only_preserves_existing_spool() {
        let root =
            std::env::temp_dir().join(format!("control-only-spool-{}", uuid::Uuid::new_v4()));
        let spool = root.join("spool");
        std::fs::create_dir_all(&spool).unwrap();
        let sentinel = spool.join("original-upload");
        std::fs::write(&sentinel, b"original pending body").unwrap();
        let files = FileService::control_only(None);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"original pending body");
        assert!(files.read_spool().is_err());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"original pending body");
        drop(files);
        std::fs::remove_dir_all(root).unwrap();
    }
}
