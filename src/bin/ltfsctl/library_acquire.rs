use std::path::PathBuf;
use tape_rs::client::fdb::FdbClient;
use tape_rs::library_acquire::{AcquireTarget, PreparedLibraryAcquire};
use uuid::Uuid;

#[derive(clap::Args)]
pub(super) struct Args {
    /// 机械手序列号。重试时可只指定 --request。
    serial: Option<String>,
    /// 首次纳管的带库名称
    #[arg(long)]
    name: Option<String>,
    /// 首次纳管遇阻后自动续跑
    #[arg(long)]
    auto_resume: bool,
    /// 保存或重用原取得请求文件
    #[arg(long)]
    request: Option<PathBuf>,
    #[arg(long, hide = true, requires_all = ["operation", "release"])]
    namespace: Option<Uuid>,
    #[arg(long, hide = true, requires_all = ["namespace", "release"])]
    operation: Option<Uuid>,
    #[arg(long, hide = true, requires_all = ["namespace", "operation"])]
    release: Option<Uuid>,
}

pub(super) fn run(
    client: &FdbClient,
    args: Args,
    library: Option<&str>,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    if let (Some(namespace), Some(operation), Some(release)) =
        (args.namespace, args.operation, args.release)
    {
        if args.serial.is_some()
            || args.name.is_some()
            || args.auto_resume
            || args.request.is_some()
        {
            return Err("旧版交还参数与统一取得参数不可混用".into());
        }
        let library = library.ok_or("旧版带库加载须指定 --library")?;
        return Ok(client.acquire_library(library, namespace, operation, release)?);
    }
    if library.is_some() {
        return Err("统一取得请使用位置参数指定机械手序列号".into());
    }
    let (path, prepared) = match args.request {
        Some(path) if path.try_exists()? => {
            let saved = PreparedLibraryAcquire::load(&path)?;
            if args.serial.is_some_and(|serial| serial != saved.serial)
                || args.name.is_some_and(|name| Some(name) != saved.name)
                || args.auto_resume && saved.auto_resume != Some(true)
            {
                return Err("取得参数与原请求文件不符".into());
            }
            (path, saved)
        }
        path => {
            let serial = args.serial.ok_or("首次取得请求须指定机械手序列号")?;
            let prepared = client.prepare_library_acquire(
                &serial,
                args.name,
                args.auto_resume.then_some(true),
            )?;
            if let AcquireTarget::Online { namespace, .. } = prepared.target {
                return Ok(serde_json::json!({
                    "status":"already_online", "library_serial":serial, "namespace":namespace
                }));
            }
            let path = path
                .unwrap_or_else(|| PathBuf::from(format!("acquire-{}.json", prepared.operation)));
            prepared.save_new(&path)?;
            (path, prepared)
        }
    };
    eprintln!(
        "取得请求已保存至 {}，结果未定时用 --request 重试",
        path.display()
    );
    Ok(client.submit_library_acquire(&prepared, &path)?)
}
