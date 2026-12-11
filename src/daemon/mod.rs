//! ltfsd：三个持久 Raft 投票副本，控制 Leader 与设备 owner 分离。
//! 无 FC 的节点也可担任控制 Leader；完整设备组通过发现后才成为执行候选。
//!
//! 线程划分：一个 Raft 循环线程（`node`），一个设备执行线程（`executor`），网络收发线程（`net`）。
//! 设备操作可能耗时数分钟，绝不在 Raft 循环里做。
//!
//! 新协议：提交 `AssignExecutor`（日志索引为轮次）→ ReadIndex 核验隔离许可 →
//! 隔离全部设备并回读 → 提交实例/轮次/序号绑定的 `Fenced` → ReadIndex 执行许可 →
//! 恢复卷 → 提交 `ExecutorReady` → ReadIndex 服务许可。每条 CDB 均有本地时效门控。
//! 许可超时不能代替设备隔离，不会取消已经进入内核的命令，也不授权重放硬件操作。
//!
//! FDB owner 受多数派许可、设备 PR 和 FDB owner epoch 约束。

#[cfg(feature = "fdb")]
pub mod catalog_http;
pub mod control_only;
mod coordinator;
pub mod directory;
#[cfg(feature = "fdb")]
mod drive_handoff;
#[cfg(feature = "fdb")]
pub mod drive_read;
#[cfg(feature = "fdb")]
pub mod drive_recall;
#[cfg(feature = "fdb")]
mod drive_upload_spool;
pub mod executor;
pub mod files;
pub mod gateway;
pub mod http;
pub mod management;
#[cfg(feature = "fdb")]
pub mod media_read;
#[cfg(feature = "fdb")]
pub mod media_write;
pub mod multilib;
pub mod net;
pub mod node;
#[cfg(feature = "fdb")]
pub mod node_media;
pub mod permission;
#[cfg(feature = "fdb")]
pub mod reclaim_format;
#[cfg(feature = "fdb")]
pub mod reclaim_media;
#[cfg(feature = "fdb")]
pub mod rename_media;
pub mod s3;
pub mod state;
pub mod store;
pub mod vip;

mod scheduling;
