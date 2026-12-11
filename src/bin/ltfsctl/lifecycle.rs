//! Durable operational device requests.
use clap::Args;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tape_rs::client::{
    Client, ClientError,
    fdb::{FdbClient, PreparedManagementRequest},
};
use tape_rs::management_task_id::ManagementTaskId;
use uuid::Uuid;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct Targets {
    /// 逻辑带库 UUID
    #[arg(long)]
    logical_library: Option<Uuid>,
    /// 目标条码；恢复时省略并指定原请求文件
    barcodes: Vec<String>,
    /// 单盘原请求文件，或多盘新请求目录
    #[arg(long)]
    request: Option<PathBuf>,
}
#[derive(Args)]
pub struct Assign {
    #[command(flatten)]
    targets: Targets,
    /// 确认允许初始化/格式化指定介质
    #[arg(long)]
    yes: bool,
    /// 允许格式化已有文件的介质；必须同时 --yes
    #[arg(short = 'f', long)]
    force_format: bool,
}
#[derive(Args)]
pub struct Reclaim {
    #[command(flatten)]
    targets: Targets,
    /// 确认迁移校验完成后重新初始化源带
    #[arg(long)]
    yes: bool,
    /// 完成后将源带归槽并解除池归属
    #[arg(short = 'u', long)]
    unassign: bool,
    /// 仅执行完整输入能装入单组的普通managed文件回收；不支持时保留原请求
    #[arg(long)]
    group_only: bool,
}
#[derive(Args)]
pub struct Move {
    #[command(flatten)]
    targets: Targets,
    /// 目的位置；已分池卷出库前须 offline
    #[arg(short='L',long,value_parser=["homeslot","ieslot"])]
    location: Option<String>,
    /// 持久受理后立即返回任务号
    #[arg(long = "async")]
    asynchronous: bool,
}
#[derive(Args)]
pub struct Offline {
    #[command(flatten)]
    targets: Targets,
    /// 离线说明，1–63 个英文字母、数字、空格、下划线或连字符；默认当天日期
    #[arg(short = 'o', long = "offline-msg")]
    message: Option<String>,
}
#[derive(Args)]
pub struct Set {
    #[command(flatten)]
    targets: Targets,
    /// JSON 属性：blacklisted、online=false、offline_message
    #[arg(long)]
    patch: Option<String>,
}
#[derive(Args)]
pub struct Rescan {
    /// 原请求文件；多库新扫描时为各库请求的目录
    #[arg(long)]
    request: Option<PathBuf>,
}
enum Action {
    Assign {
        yes: bool,
        force: bool,
    },
    Reclaim {
        yes: bool,
        unassign: bool,
        group_only: bool,
    },
    Move {
        location: Option<String>,
        asynchronous: bool,
    },
    Unassign,
    Validate,
    Online,
    Policy {
        patch: Option<Value>,
    },
}
impl Action {
    fn kind(&self) -> &'static str {
        match self {
            Self::Assign { .. } => "media-assign",
            Self::Reclaim { .. } => "media-reclaim",
            Self::Move { .. } => "media-move",
            Self::Unassign => "media-unassign",
            Self::Validate => "media-validate",
            Self::Online => "media-online",
            Self::Policy { .. } => "tape",
        }
    }
    fn changes_on_resume(&self) -> bool {
        matches!(
            self,
            Self::Assign { yes: true, .. }
                | Self::Assign { force: true, .. }
                | Self::Reclaim { yes: true, .. }
                | Self::Reclaim { unassign: true, .. }
                | Self::Reclaim {
                    group_only: true,
                    ..
                }
                | Self::Move {
                    location: Some(_),
                    ..
                }
                | Self::Policy { patch: Some(_) }
        )
    }

    fn waits_for_completion(&self) -> bool {
        matches!(
            self,
            Self::Move {
                asynchronous: false,
                ..
            }
        )
    }
}
fn submitted(client: &FdbClient, path: &std::path::Path) -> Result<Value> {
    let task = client.submit_management_saved(path)?;
    Ok(
        json!({"task_id":tape_rs::management_task_id::ManagementTaskId::from_receipt(&task)?.to_string(),"request_file":path,"task":task}),
    )
}
fn paths(request: Option<PathBuf>, count: usize) -> Result<(PathBuf, bool)> {
    let supplied = request.is_some();
    let path = super::pool::request_path(request)?;
    if count == 1 {
        return Ok((path, false));
    }
    use std::os::unix::fs::DirBuilderExt;
    let path = if supplied {
        path
    } else {
        path.with_extension("")
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)?;
    Ok((path, true))
}
fn wait_for_moves(client: &FdbClient, results: &mut [Value], budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let mut pending = false;
        for result in results.iter_mut().filter(|result| {
            result["wait_error"].is_null()
                && matches!(
                    result["task"]["status"].as_str(),
                    Some("queued" | "running")
                )
        }) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                result["wait_error"] = json!("wait_timeout");
                continue;
            }
            let id = ManagementTaskId::from_receipt(&result["task"])?;
            let rpc_timeout = remaining.min(Duration::from_secs(3));
            match client
                .clone()
                .with_timeouts(rpc_timeout, rpc_timeout)
                .management_task_by_id(&id)
            {
                Ok(Some(task)) if task["fingerprint"] == result["task"]["fingerprint"] => {
                    pending |= matches!(task["status"].as_str(), Some("queued" | "running"));
                    result["task"] = task;
                }
                Ok(Some(_)) => result["wait_error"] = json!("任务回执与原请求指纹不符"),
                Err(ClientError::NoLeader(_)) => pending = true,
                Ok(None) => result["wait_error"] = json!("未找到已受理任务的回执"),
                Err(error) => result["wait_error"] = json!(error.to_string()),
            }
        }
        if !pending {
            return Ok(());
        }
        std::thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn submit_all(client: &FdbClient, requests: Vec<PathBuf>, wait: bool) -> Result<()> {
    let mut results = Vec::with_capacity(requests.len());
    for path in requests {
        match submitted(client, &path) {
            Ok(result) => results.push(result),
            Err(error) => {
                results.push(json!({"request_file":path,"error":error.to_string()}));
            }
        }
    }
    if wait {
        wait_for_moves(client, &mut results, Duration::from_secs(900))?;
    }
    let failed = results.iter().any(|result| {
        !result["error"].is_null()
            || !result["wait_error"].is_null()
            || matches!(
                result["task"]["status"].as_str(),
                Some("failed" | "cancelled")
            )
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({"requests":results}))?
    );
    if failed {
        let detail = if wait {
            "部分任务失败、等待超时或结果待核对；保留原请求并使用 task show 查询"
        } else {
            "部分任务失败或受理结果未定；保留原请求并查询 task show，不生成新请求代替"
        };
        return Err(detail.into());
    }
    Ok(())
}
fn run(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    targets: Targets,
    action: Action,
) -> Result<()> {
    let logical = targets.logical_library;
    if logical.is_some_and(|id| id.is_nil()) {
        return Err("逻辑带库 UUID 不能为零".into());
    }
    if targets.barcodes.is_empty() {
        if action.changes_on_resume() {
            return Err("恢复任务不得覆盖原操作参数".into());
        }
        let path = targets
            .request
            .ok_or("须指定条码；恢复时使用 --request 原文件")?;
        let original = PreparedManagementRequest::load(&path)?;
        let v = original.value();
        if v["change"]["kind"] != action.kind()
            || library.is_some_and(|s| v["library"] != s)
            || pool.is_some_and(|p| v["change"]["pool"] != p)
            || logical.is_some_and(|id| v["change"]["logical_library"] != json!(id))
        {
            return Err("原任务类型、带库或池与选择不符".into());
        }
        return submit_all(client, vec![path], action.waits_for_completion());
    }
    if targets
        .barcodes
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != targets.barcodes.len()
    {
        return Err("同一批任务不得重复条码".into());
    }
    match &action {
        Action::Reclaim { yes: false, .. } => {
            return Err("reclaim 将在迁移与完整校验后重新初始化源带，必须显式 --yes".into());
        }
        Action::Assign { yes: false, .. } => {
            return Err(
                "assign 可能初始化并格式化介质，必须显式 --yes；保留已有文件请使用 tape import"
                    .into(),
            );
        }
        Action::Move { location: None, .. } => {
            return Err("tape move 必须指定 -L homeslot|ieslot".into());
        }
        _ => {}
    }
    let library = super::pool::library_from_client(control, library)?;
    let (namespace, pool) = if let Some(selector) = pool {
        let (ns, p) = if let Some(logical) = logical {
            let context = client.management_context(&library)?;
            let ns = context["namespace"].as_str().ok_or("namespace 缺失")?;
            let pool = client.pool_in_scope(&library, ns, Some(logical), selector)?;
            (ns.parse()?, pool["pool"].clone())
        } else {
            super::pool::selected(client, &library, selector)?
        };
        (
            ns,
            Some(p["id"].as_str().ok_or("池 UUID 缺失")?.parse::<Uuid>()?),
        )
    } else {
        if !matches!(action, Action::Move { .. }) {
            return Err("该操作必须指定 --pool 池名称或 UUID".into());
        }
        let context = client.management_context(&library)?;
        (
            context["namespace"]
                .as_str()
                .ok_or("namespace 缺失")?
                .parse::<Uuid>()?,
            None,
        )
    };
    let (path, directory) = paths(targets.request, targets.barcodes.len())?;
    let mut saved = Vec::new();
    for barcode in targets.barcodes {
        let current = client.tape_inventory_entry(&library, None, &barcode)?;
        let tape = &current["tape"];
        if tape["cleaning"] == true {
            return Err("清洗带不是数据介质，不能执行该命令".into());
        }
        let assignment = &tape["assignment"];
        let mut change = match &action {
            Action::Assign { force, .. } => {
                if !assignment.is_null() {
                    return Err("磁带已有池归属，不能 assign".into());
                }
                json!({"kind":action.kind(),"pool":pool.unwrap().to_string(),"barcode":barcode,"volume":Uuid::new_v4().to_string(),"confirm_format":true,"force_format":force})
            }
            Action::Move { location, .. } => {
                if assignment.is_null() {
                    if pool.is_some() {
                        return Err("未分池介质移动时不得指定 --pool".into());
                    }
                    json!({"kind":action.kind(),"pool":null,"barcode":barcode,"volume":null,"revision":null,"destination":location.as_deref().unwrap()})
                } else {
                    if pool.is_some_and(|id| assignment["pool"] != id.to_string()) {
                        return Err("指定的 --pool 与磁带当前归属不符".into());
                    }
                    if assignment["volume"].is_null() {
                        return Err("已分池磁带尚未绑定卷身份，不能准备搬带请求".into());
                    }
                    json!({"kind":action.kind(),"pool":assignment["pool"],"barcode":barcode,"volume":assignment["volume"],"revision":assignment["revision"],"destination":location.as_deref().unwrap()})
                }
            }
            Action::Reclaim { .. }
            | Action::Unassign
            | Action::Validate
            | Action::Online
            | Action::Policy { .. } => {
                if assignment.is_null()
                    || assignment["pool"] != pool.unwrap().to_string()
                    || assignment["volume"].is_null()
                {
                    return Err("磁带尚未绑定已核验卷或不属于所选池".into());
                }
                let mut value = json!({"kind":action.kind(),"pool":assignment["pool"],"barcode":barcode,"volume":assignment["volume"],"revision":assignment["revision"]});
                if let Action::Policy { patch } = &action {
                    value["patch"] = patch.clone().ok_or("tape set 必须指定 --patch")?;
                }
                if let Action::Reclaim {
                    unassign,
                    group_only,
                    ..
                } = &action
                {
                    value["confirm_format"] = json!(true);
                    value["unassign"] = json!(unassign);
                    if *group_only {
                        value["mode"] = json!("group-only");
                    }
                }
                value
            }
        };
        if let Some(logical) = logical {
            change["logical_library"] = json!(logical);
        }
        let original = client.prepare_control(&library, namespace, change)?;
        let file = if directory {
            path.join(format!(
                "{}.json",
                original.value()["operation"].as_str().unwrap()
            ))
        } else {
            path.clone()
        };
        original.save_new(&file)?;
        eprintln!("磁带 {barcode} 的原请求已保存至 {}", file.display());
        saved.push(file);
    }
    submit_all(client, saved, action.waits_for_completion())
}
pub fn reclaim(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Reclaim,
) -> Result<()> {
    run(
        client,
        control,
        library,
        pool,
        command.targets,
        Action::Reclaim {
            yes: command.yes,
            unassign: command.unassign,
            group_only: command.group_only,
        },
    )
}
pub fn online(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    targets: Targets,
) -> Result<()> {
    run(client, control, library, pool, targets, Action::Online)
}
pub fn offline(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Offline,
) -> Result<()> {
    let patch = if command.targets.barcodes.is_empty() {
        command
            .message
            .map(|message| json!({"online":false,"offline_message":message}))
    } else {
        Some(
            json!({"online":false,"offline_message":command.message.unwrap_or_else(|| chrono::Utc::now().format("%Y%m%d").to_string())}),
        )
    };
    run(
        client,
        control,
        library,
        pool,
        command.targets,
        Action::Policy { patch },
    )
}
pub fn set(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Set,
) -> Result<()> {
    let patch = command
        .patch
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    run(
        client,
        control,
        library,
        pool,
        command.targets,
        Action::Policy { patch },
    )
}
pub fn assign(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Assign,
) -> Result<()> {
    run(
        client,
        control,
        library,
        pool,
        command.targets,
        Action::Assign {
            yes: command.yes,
            force: command.force_format,
        },
    )
}
pub fn move_tape(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Move,
) -> Result<()> {
    run(
        client,
        control,
        library,
        pool,
        command.targets,
        Action::Move {
            location: command.location,
            asynchronous: command.asynchronous,
        },
    )
}

pub(super) fn validate_move_library_option(
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<()> {
    // Clap propagates global values between command levels and can replace
    // a root-level occurrence with a subcommand occurrence.
    let repeated = args
        .into_iter()
        .take_while(|arg| arg.as_ref() != "--")
        .filter(|arg| {
            let bytes = arg.as_ref().as_encoded_bytes();
            bytes == b"--library" || bytes.starts_with(b"--library=") || bytes.starts_with(b"-l")
        })
        .nth(1)
        .is_some();
    if repeated {
        return Err("tape move 只接受一次 -l / --library".into());
    }
    Ok(())
}
pub fn unassign(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Targets,
) -> Result<()> {
    run(client, control, library, pool, command, Action::Unassign)
}
pub fn validate(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    pool: Option<&str>,
    command: Targets,
) -> Result<()> {
    run(client, control, library, pool, command, Action::Validate)
}
pub fn rescan(
    client: &FdbClient,
    control: &mut Client,
    library: Option<&str>,
    command: Rescan,
) -> Result<()> {
    if let Some(path) = command.request.as_ref().filter(|path| path.is_file()) {
        let original = PreparedManagementRequest::load(path)?;
        if original.value()["change"]["kind"] != "library-rescan"
            || library.is_some_and(|s| original.value()["library"] != s)
        {
            return Err("原扫描请求与所选库或操作不符".into());
        }
        return submit_all(client, vec![path.clone()], false);
    }
    let libraries = if let Some(library) = library {
        vec![library.to_owned()]
    } else {
        let value = control.libraries()?;
        value["items"]
            .as_array()
            .ok_or("带库列表无效")?
            .iter()
            .map(|row| {
                row["library_serial"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or("库序列号缺失".into())
            })
            .collect::<Result<Vec<_>>>()?
    };
    if libraries.is_empty() {
        return Err("没有配置可扫描的带库".into());
    }
    let (path, directory) = paths(command.request, libraries.len())?;
    let mut saved = Vec::new();
    for library in libraries {
        let context = client.management_context(&library)?;
        let namespace = context["namespace"]
            .as_str()
            .ok_or("namespace 缺失")?
            .parse::<Uuid>()?;
        let original =
            client.prepare_control(&library, namespace, json!({"kind":"library-rescan"}))?;
        let file = if directory {
            path.join(format!(
                "{}.json",
                original.value()["operation"].as_str().unwrap()
            ))
        } else {
            path.clone()
        };
        original.save_new(&file)?;
        eprintln!("带库 {library} 的扫描原请求已保存至 {}", file.display());
        saved.push(file);
    }
    submit_all(client, saved, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_wait_timeout_keeps_original_receipts() {
        let client = FdbClient::new(["127.0.0.1:1"]).unwrap();
        let mut results = [
            json!({"task_id":"original-running", "request_file":"running.json", "task":{"status":"running"}}),
            json!({"task_id":"original-success", "request_file":"success.json", "task":{"status":"succeeded"}}),
        ];
        let original = results.clone();
        wait_for_moves(&client, &mut results, Duration::ZERO).unwrap();
        assert_eq!(results[0]["task"], original[0]["task"]);
        assert_eq!(results[0]["task_id"], original[0]["task_id"]);
        assert_eq!(results[0]["request_file"], original[0]["request_file"]);
        assert_eq!(results[0]["wait_error"], "wait_timeout");
        assert_eq!(results[1], original[1]);
    }

    #[test]
    fn move_rejects_repeated_library_options_across_command_levels() {
        for option in ["-lUUID", "--library=UUID", "--library"] {
            assert!(validate_move_library_option(["-lSERIAL", "tape", "move", option]).is_err());
        }
        assert!(
            validate_move_library_option(["-lSERIAL", "tape", "move", "--", "-lBARCODE"]).is_ok()
        );
    }
}
