use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use tape_rs::client::fdb::FdbClient;
use tape_rs::library_release::{PreparedLibraryRelease, ReleasePreview};
use uuid::Uuid;

#[derive(clap::Args)]
pub(super) struct Args {
    /// 机械手序列号。重试时可只指定 --request。
    serial: Option<String>,
    /// 跳过交互确认，仍显示影响并执行服务端准入检查
    #[arg(long)]
    force: bool,
    /// 保存或重用原交还请求文件
    #[arg(long)]
    request: Option<PathBuf>,
    #[arg(long, hide = true, requires = "operation")]
    namespace: Option<Uuid>,
    #[arg(long, hide = true, requires = "namespace")]
    operation: Option<Uuid>,
}

pub(super) fn run(
    client: &FdbClient,
    args: Args,
    library: Option<&str>,
    endpoints: &[String],
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    if args.serial.is_some() && library.is_some() {
        return Err("位置参数和 --library 只能指定其一".into());
    }
    let serial = args.serial.as_deref().or(library);
    let saved = args
        .request
        .as_ref()
        .map(|path| path.try_exists())
        .transpose()?
        .unwrap_or(false);
    let prepared = if saved {
        let request = PreparedLibraryRelease::load(args.request.as_ref().expect("已检查路径"))?;
        if serial.is_some_and(|serial| serial != request.preview.serial)
            || args
                .namespace
                .is_some_and(|ns| ns != request.preview.basis.namespace)
            || args.operation.is_some_and(|op| op != request.operation)
        {
            return Err("交还参数和原请求文件不符".into());
        }
        request
    } else {
        let serial = serial.ok_or("交还带库须指定机械手序列号")?;
        let preview = client.preview_library_release(serial)?;
        if args
            .namespace
            .is_some_and(|ns| ns != preview.basis.namespace)
        {
            return Err("预览目录与指定的 namespace 不符".into());
        }
        PreparedLibraryRelease {
            operation: args.operation.unwrap_or_else(Uuid::new_v4),
            preview,
        }
    };

    show_preview(&prepared.preview, endpoints);
    if !args.force {
        if !io::stdin().is_terminal() {
            return Err("非交互交还须显式指定 --force".into());
        }
        eprint!(
            "请输入机械手序列号确认临时交还 {}：",
            prepared.preview.serial
        );
        io::stderr().flush()?;
        let mut response = String::new();
        io::stdin().read_line(&mut response)?;
        if response.trim_end_matches(['\r', '\n']) != prepared.preview.serial {
            return Err("交还确认未通过，本次未提交".into());
        }
    }
    let path = args
        .request
        .unwrap_or_else(|| PathBuf::from(format!("release-{}.json", prepared.operation)));
    if !saved {
        prepared.save_new(&path)?;
    }
    eprintln!(
        "交还请求已保存至 {}，结果未定时用 --request 重试",
        path.display()
    );
    Ok(client.submit_library_release(&prepared)?)
}

fn show_preview(preview: &ReleasePreview, endpoints: &[String]) {
    eprintln!(
        "经 {} 临时交还带库 {}（集群 {}，目录 {}）。交还后本库暂停服务，保留 FDB 目录。",
        endpoints.join(", "),
        preview.serial,
        preview.basis.cluster,
        preview.basis.namespace
    );
    for pool in &preview.replicated_pools {
        eprintln!(
            "多副本池 {}（{}）：本库成员 {} 暂不可用，其他成员库为 {}。",
            pool.name,
            pool.id,
            pool.local_members.join("、"),
            pool.other_libraries.join("、")
        );
    }
    if !preview.replicated_pools.is_empty() {
        eprintln!("读取依赖其他已验证且可用的副本。要求全副本确认的新写入可能无法提交。");
    }
}
