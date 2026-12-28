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
fn run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    use tape_rs::managed_catalog::{DriveWriteQualification, ManagedCatalog};
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&args.cluster_file))?;
    futures_executor::block_on(async {
        match args.command {
            Command::Record { evidence } => {
                let record: DriveWriteQualification =
                    serde_json::from_reader(std::fs::File::open(evidence)?)?;
                catalog.record_drive_write_qualification(&record).await?;
                println!("已记录物理写入资格");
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
