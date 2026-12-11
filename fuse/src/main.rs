//! tape-fuse：独立的 ltfsd FUSE 客户端，前台运行。

use std::path::PathBuf;
use std::sync::Mutex;

use clap::Parser;
use fuser::{Config, MountOption};
use tape_rs::tapefs::TapeFs;

#[derive(Parser)]
#[command(
    name = "tape-fuse",
    about = "挂载 ltfsd 文件服务；fsync 确认落带",
    group(clap::ArgGroup::new("mount_mode")
        .args(["library_changer", "fdb_namespace", "replicated_pool"])
        .required(true))
)]
struct Args {
    /// 节点的客户端接口地址，可重复指定
    #[arg(
        short = 'e',
        long = "endpoint",
        required_unless_present = "library_changer",
        conflicts_with = "library_changer"
    )]
    endpoints: Vec<String>,
    /// 挂载 FDB namespace 时使用的真实带库序列号
    #[arg(long = "library", conflicts_with = "library_changer")]
    library_serial: Option<String>,
    /// 挂载 FDB namespace 时使用的池 UUID
    #[arg(long, conflicts_with = "library_changer")]
    pool: Option<String>,
    /// 固定 FDB 命名空间；须指定 --library 和 UUID 格式的 --pool，默认只读
    #[arg(long, requires_all = ["library_serial", "pool"], conflicts_with = "library_changer", group = "fdb_mount")]
    fdb_namespace: Option<uuid::Uuid>,
    /// 多副本池的父池 UUID，默认只读
    #[arg(long, conflicts_with_all = ["library_serial", "pool", "fdb_namespace", "logical_library", "library_changer"], group = "fdb_mount")]
    replicated_pool: Option<uuid::Uuid>,
    /// FDB 磁带池归属的逻辑带库 UUID
    #[arg(long, requires = "fdb_namespace", conflicts_with = "library_changer")]
    logical_library: Option<uuid::Uuid>,
    /// FDB 持久化请求日志目录（0700）；指定后恢复原操作并启用文件及节点修改
    #[arg(long, requires = "fdb_mount", conflicts_with = "library_changer")]
    fdb_journal_dir: Option<PathBuf>,
    #[command(flatten)]
    library: tape_rs::library_cli::LibraryArgs,
    /// 已存在的挂载目录
    mountpoint: PathBuf,
    /// 本地缓存目录，每次挂载创建独占子目录
    #[arg(long)]
    cache_dir: PathBuf,
}

mod adapter;
use adapter::Adapter;

fn main() {
    env_logger::init();
    let args = Args::parse();
    let result = (|| {
        let mut config = Config::default();
        config.mount_options = vec![
            MountOption::FSName("tape-fuse".into()),
            MountOption::DefaultPermissions,
            MountOption::NoSuid,
            MountOption::NoDev,
        ];
        config.n_threads = Some(4);
        if args.library.library_changer.is_some() {
            let library = args.library.open().map_err(std::io::Error::other)?;
            let shared = std::sync::Arc::new(Mutex::new(library));
            let fs = TapeFs::new(
                tape_rs::library::LibraryBackend(shared.clone()),
                args.cache_dir,
            )?;
            let mounted = fuser::mount(Adapter::new(fs), args.mountpoint, &config);
            let closed = shared
                .lock()
                .map_err(|_| std::io::Error::other("逻辑库锁失效"))?
                .close()
                .map_err(std::io::Error::other);
            mounted?;
            closed
        } else if let Some(pool) = args.replicated_pool {
            if args.fdb_journal_dir.is_none() {
                config.mount_options.push(MountOption::RO);
            }
            let client = tape_rs::client::fdb::FdbClient::new(args.endpoints)
                .map_err(std::io::Error::other)?;
            let backend = tape_rs::tapefs::ReplicatedPoolBackend::new(
                client,
                pool,
                args.fdb_journal_dir.as_deref(),
            )
            .map_err(std::io::Error::other)?;
            let fs = TapeFs::new(backend, args.cache_dir)?;
            fuser::mount(Adapter::new(fs), args.mountpoint, &config)
        } else {
            let namespace = args.fdb_namespace.expect("已校验挂载模式");
            let serial = args
                .library_serial
                .ok_or_else(|| std::io::Error::other("FDB 挂载必须指定 --library"))?;
            let pool = args
                .pool
                .ok_or_else(|| std::io::Error::other("FDB 挂载必须指定 --pool"))?
                .parse::<uuid::Uuid>()
                .map_err(|_| std::io::Error::other("FDB 挂载的 pool 必须为 UUID"))?;
            let client = tape_rs::client::fdb::FdbClient::new(args.endpoints)
                .map_err(std::io::Error::other)?;
            let client = match args.logical_library {
                Some(logical) => client
                    .with_logical_library(logical)
                    .map_err(std::io::Error::other)?,
                None => client,
            };
            let backend = if let Some(directory) = args.fdb_journal_dir {
                tape_rs::tapefs::TapePoolBackend::new_writable(
                    client, serial, namespace, pool, &directory,
                )
            } else {
                config.mount_options.push(MountOption::RO);
                tape_rs::tapefs::TapePoolBackend::new(client, serial, namespace, pool)
            }
            .map_err(std::io::Error::other)?;
            let fs = TapeFs::new(backend, args.cache_dir)?;
            fuser::mount(Adapter::new(fs), args.mountpoint, &config)
        }
    })();
    if let Err(e) = result {
        eprintln!("挂载失败: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests;
