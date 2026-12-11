//! Raft、设备执行器与文件服务的节点运行上下文。
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::executor::ExecRequest;
#[cfg(feature = "fdb")]
use super::executor::ReadError;
use super::file_service::FileService;
use super::net::NodeInput;
use super::node::{RaftNodeStatus, SharedStatus};

pub struct RuntimeContext {
    pub files: Arc<FileService>,
    pub status: SharedStatus,
    pub exec: Mutex<Sender<ExecRequest>>,
    /// 通往 Raft 循环，用来提交管理命令
    pub node: Mutex<Sender<NodeInput>>,
    /// 节点编号 → 客户端接口地址，用来给出控制 Leader / 数据 owner 提示
    pub client_addrs: HashMap<u64, String>,
    pub wait_timeout: Duration,
}

/// VIP 与 HTTP 就绪检查共用资格判定，不以控制 Leader 或可写磁带作为条件。
pub(super) fn ready_owner(
    s: &RaftNodeStatus,
    files: &FileService,
) -> Option<(u64, std::time::Instant)> {
    let owner = s.executor.as_ref()?;
    if s.shutting_down
        || s.catalog_quiesce_index.is_some()
        || !s.executor_ready
        || owner.node != s.id
        || !owner.fenced
    {
        return None;
    }
    files
        .serving_deadline(owner.round)
        .map(|deadline| (owner.round, deadline))
}

#[cfg(feature = "fdb")]
impl RuntimeContext {
    pub(super) fn execute<T>(
        &self,
        make_request: impl FnOnce(std::sync::mpsc::Sender<Result<T, ReadError>>) -> ExecRequest,
    ) -> Result<T, ReadError> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.exec
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .send(make_request(tx))
            .map_err(|_| ReadError::Busy("owner 执行线程已停止".into()))?;
        rx.recv()
            .map_err(|_| ReadError::Busy("owner 回执已断开".into()))?
    }
}
