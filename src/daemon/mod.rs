//! ltfsd 运行时。Raft 控制 Leader 负责提交决定，驱动器和机械手各自取得执行权。
//!
//! 每台设备执行器按轮次完成隔离和恢复，再开放相应操作。慢速设备命令在 Raft 循环
//! 外运行。设备执行以多数派许可、持久预留和 FDB 执行身份为约束。

#[cfg(feature = "fdb")]
mod application;
#[cfg(feature = "fdb")]
pub mod changer;
pub mod control_only;
mod coordinator;
#[cfg(feature = "fdb")]
mod device_handoff;
pub mod directory;
pub mod discovery;
#[cfg(feature = "fdb")]
pub mod drive;
#[cfg(feature = "fdb")]
mod drive_upload_spool;
#[cfg(all(test, feature = "fdb"))]
pub(crate) use drive_upload_spool::check_interrupted_spool;
pub mod executor;
pub mod file_service;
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
pub mod raft_store;
#[cfg(feature = "fdb")]
pub mod reclaim_format;
#[cfg(feature = "fdb")]
pub mod reclaim_media;
#[cfg(feature = "fdb")]
pub mod rename_media;
pub mod runtime;
pub mod state;
pub mod vip;

mod scheduling;

#[cfg(all(test, feature = "hardware-fault-tests"))]
pub(crate) mod write_perf_fixture;
