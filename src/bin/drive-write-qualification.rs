//! Restricted offline evidence ingestion using existing trusted FDB access.
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "管理经真实磁带验收批准的写入资格（须持有 FDB 管理权限）")]
struct Args {
    #[arg(long)]
    cluster_file: String,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 导入已独立审查的实带及 LTFS 互读验收报告摘要 JSON。
    Record {
        #[arg(long)]
        evidence: std::path::PathBuf,
    },
    /// 核对完整原分页资格，仅追加已审查的共享写入和独立互读证据。
    ExtendShared {
        #[arg(long)]
        evidence: std::path::PathBuf,
    },
    Show {
        library: String,
        drive: String,
        volume: uuid::Uuid,
    },
    Revoke {
        library: String,
        drive: String,
        volume: uuid::Uuid,
    },
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    run(Args::parse())
}

#[cfg(feature = "fdb")]
fn read_evidence(
    path: &std::path::Path,
) -> Result<tape_rs::managed_catalog::DriveWriteQualification, Box<dyn std::error::Error>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    const MAX_BYTES: u64 = 64 * 1024;
    let input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("打开验收证据文件失败 {}（{e}）", path.display()))?;
    if !input
        .metadata()
        .map_err(|e| format!("检查验收证据文件失败（{e}）"))?
        .is_file()
    {
        return Err("验收证据必须是普通文件".into());
    }
    let mut bytes = Vec::new();
    input
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取验收证据文件失败（{e}）"))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("验收证据文件过大，最多 64 KiB".into());
    }
    Ok(serde_json::from_slice(&bytes).map_err(|e| format!("解析验收证据 JSON 失败（{e}）"))?)
}

#[cfg(feature = "fdb")]
fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    use tape_rs::managed_catalog::ManagedCatalog;
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&args.cluster_file))?;
    futures_executor::block_on(async {
        match args.command {
            Command::Record { evidence } => {
                let record = read_evidence(&evidence)?;
                catalog.record_drive_write_qualification(&record).await?;
                println!("已记录物理写入资格");
            }
            Command::ExtendShared { evidence } => {
                let record = read_evidence(&evidence)?;
                catalog.extend_shared_write_qualification(&record).await?;
                println!("已确认分页及共享写入资格");
            }
            Command::Show {
                library,
                drive,
                volume,
            } => {
                let record = catalog
                    .drive_write_qualification(&library, &drive, volume)
                    .await?;
                println!("{}", serde_json::to_string_pretty(&record)?);
            }
            Command::Revoke {
                library,
                drive,
                volume,
            } => {
                catalog
                    .revoke_drive_write_qualification(&library, &drive, volume)
                    .await?;
                println!("已撤销后续写入资格");
            }
        }
        Ok(())
    })
}

#[cfg(not(feature = "fdb"))]
fn run(_: Args) -> Result<(), Box<dyn std::error::Error>> {
    Err("写入资格管理需要 fdb feature".into())
}
