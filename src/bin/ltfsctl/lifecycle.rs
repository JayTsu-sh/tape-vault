//! Durable operational device requests.
use clap::Args;
use serde_json::{Value, json};
use std::ffi::OsStr;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tape_rs::client::{
    Client, ClientError,
    fdb::{
        FdbClient, MoveBatchRequest, PreparedIntake, PreparedManagementRequest, PreparedMoveBatch,
    },
};
use tape_rs::management_task_id::ManagementTaskId;
use uuid::Uuid;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub struct Targets {
    /// 普通管理接口的逻辑带库 UUID。共享 MOVE 仅使用 -l 指定范围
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
    /// 收回仍在共享 I/E 中的原交接代次
    #[arg(long, requires = "location", conflicts_with = "pool")]
    handoff_generation: Option<Uuid>,
}
#[derive(Args)]
pub struct Pickup {
    /// 共享出库原项目 UUID；使用原请求文件恢复时可省略
    export: Option<Uuid>,
    /// 保存或重用门周期原请求的文件
    #[arg(long)]
    request: PathBuf,
}

#[derive(Args)]
pub struct Deposit {
    /// 保存或重用门周期原请求的文件
    #[arg(long)]
    request: PathBuf,
}

#[derive(Args)]
pub struct Intake {
    /// 入库条码；恢复时可从原请求文件读取
    barcode: Option<String>,
    /// 已划分逻辑库时指定物理库序列号，-l 指定目标逻辑库 UUID
    #[arg(long)]
    physical_library: Option<String>,
    /// 本次放入代次，正常放入时取自待认领回执的 door_id
    #[arg(long)]
    deposit_generation: Option<Uuid>,
    /// 使用原请求文件取消尚在等槽的认领
    #[arg(long)]
    cancel: bool,
    /// 保存或读取原入库请求，默认使用 intake-<UUID>.json
    #[arg(long)]
    request: Option<PathBuf>,
}

#[derive(Args)]
pub struct InspectRemove {
    /// 共享槽原核对 ID
    case: Option<Uuid>,
    /// 保存或读取原门周期请求
    #[arg(long)]
    request: PathBuf,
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
    if command.handoff_generation.is_some() {
        return Err("共享 I/E 收回须指定 --management-domain 和认证网关".into());
    }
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

impl Move {
    pub(super) fn check_return_pool(&self, pool: Option<&str>) -> Result<()> {
        if self.handoff_generation.is_some() && pool.is_some() {
            return Err("--handoff-generation 与 --pool 不能同时使用；校验池请使用批次归槽".into());
        }
        Ok(())
    }
}

pub fn move_batch(
    client: &FdbClient,
    domain: Uuid,
    library: Option<&str>,
    pool: Option<&str>,
    command: Move,
) -> Result<()> {
    command.check_return_pool(pool)?;
    if command.targets.logical_library.is_some() {
        return Err("共享 MOVE 只使用 -l 指定物理库序列号或逻辑库 UUID".into());
    }
    let default_path = command
        .handoff_generation
        .map(|id| PathBuf::from(format!("move-return-{id}.json")));
    let return_path = command
        .targets
        .request
        .as_deref()
        .or(default_path.as_deref());
    if let Some(saved) =
        return_path.and_then(|path| read_shared_ie_checkpoint::<ReturnCheckpoint>(path).ok())
    {
        if pool.is_some()
            || saved.domain != domain
            || saved.request.is_nil()
            || saved.generation.is_nil()
            || command
                .handoff_generation
                .is_some_and(|id| id != saved.generation)
            || command.location.as_deref().is_some_and(|v| v != "homeslot")
            || library.is_some_and(|v| v != saved.serial)
            || (!command.targets.barcodes.is_empty()
                && command.targets.barcodes.as_slice() != std::slice::from_ref(&saved.barcode))
        {
            return Err("请沿用共享收回的原请求参数".into());
        }
        return return_shared_move(client, saved, command.asynchronous);
    }
    if let Some(generation) = command.handoff_generation {
        if command.location.as_deref() != Some("homeslot") || command.targets.barcodes.len() != 1 {
            return Err("共享 I/E 收回须指定一盘磁带和 -L homeslot".into());
        }
        let path = return_path.expect("handoff has a default checkpoint");
        let original = ReturnCheckpoint {
            domain,
            generation,
            serial: library.ok_or("收回须用 -l 指定物理带库")?.to_owned(),
            logical: None,
            request: Uuid::new_v4(),
            barcode: command.targets.barcodes[0].clone(),
        };
        write_shared_ie_checkpoint(path, &original)?;
        return return_shared_move(client, original, command.asynchronous);
    }
    let Move {
        targets,
        location,
        asynchronous,
        ..
    } = command;
    let scope = library.map(str::to_owned);
    let pool = pool.map(str::parse).transpose()?;
    let request_id = Uuid::new_v4();
    let path = targets
        .request
        .unwrap_or_else(|| PathBuf::from(format!("move-{request_id}.json")));
    let validate = |original: &MoveBatchRequest| -> Result<()> {
        if original.management_domain != domain
            || !targets.barcodes.is_empty()
            || location.as_ref().is_some_and(|v| v != &original.location)
            || scope
                .as_ref()
                .is_some_and(|v| Some(v) != original.library.as_ref())
            || pool.is_some_and(|v| Some(v) != original.pool)
        {
            return Err("请沿用 MOVE 原请求文件的管理域和参数".into());
        }
        Ok(())
    };
    let draft = if path.try_exists()? {
        if let Ok(saved) = read_shared_ie_checkpoint::<MoveBatchRequest>(&path) {
            validate(&saved)?;
            Some(saved)
        } else {
            None
        }
    } else {
        let input = MoveBatchRequest {
            management_domain: domain,
            request_id,
            barcodes: targets.barcodes.clone(),
            location: location.clone().ok_or("首次 MOVE 须用 -L 指定目标")?,
            library: scope.clone(),
            pool,
        };
        if input.barcodes.is_empty() {
            return Err("首次 MOVE 须指定条码".into());
        }
        write_shared_ie_checkpoint(&path, &input)?;
        Some(input)
    };
    let prepared = if let Some(input) = draft {
        let prepared = client.prepare_move_batch(input.clone())?;
        replace_draft(&path, &input, |temp| Ok(prepared.save_new(temp)?))?;
        prepared
    } else {
        let saved = PreparedMoveBatch::load(&path)?;
        validate(saved.request())?;
        saved
    };
    let batch = prepared.batch_id();
    let mut receipt = client.submit_move_batch(&prepared)?;
    if asynchronous {
        crate::print_json(receipt);
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(900);
    while receipt["status"] == "in_progress" {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            receipt["wait_error"] = json!("wait_timeout");
            crate::print_json(receipt);
            return Err(format!("MOVE 批次 {batch} 等待超时，请查询原批次").into());
        }
        std::thread::sleep(Duration::from_secs(1).min(remaining));
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(3));
        if timeout.is_zero() {
            continue;
        }
        let polling = client.clone().with_timeouts(Duration::ZERO, timeout);
        match polling.get_move_batch(domain, batch) {
            Ok(current) => {
                prepared.verify_receipt(&current)?;
                receipt = current;
            }
            Err(ClientError::NoLeader(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let succeeded = receipt["status"] == "succeeded";
    crate::print_json(receipt);
    if succeeded {
        return Ok(());
    }
    Err(format!("MOVE 批次 {batch} 有未成功的项目").into())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct DoorCheckpoint {
    version: u8,
    domain: Uuid,
    serial: String,
    request: Uuid,
    export: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    case: Option<Uuid>,
}

pub fn pickup(
    client: &FdbClient,
    domain: Uuid,
    serial: Option<&str>,
    command: Pickup,
) -> Result<()> {
    submit_door(
        client,
        domain,
        serial,
        Some(DoorPurpose::Pickup(command.export)),
        command.request,
    )
}

pub fn deposit(
    client: &FdbClient,
    domain: Uuid,
    serial: Option<&str>,
    command: Deposit,
) -> Result<()> {
    submit_door(client, domain, serial, None, command.request)
}

enum DoorPurpose {
    Pickup(Option<Uuid>),
    InspectRemove(Option<Uuid>),
}

pub fn inspect_remove(
    client: &FdbClient,
    domain: Uuid,
    serial: Option<&str>,
    command: InspectRemove,
) -> Result<()> {
    submit_door(
        client,
        domain,
        serial,
        Some(DoorPurpose::InspectRemove(command.case)),
        command.request,
    )
}

fn submit_door(
    client: &FdbClient,
    domain: Uuid,
    serial: Option<&str>,
    purpose: Option<DoorPurpose>,
    path: PathBuf,
) -> Result<()> {
    let pickup = matches!(purpose.as_ref(), Some(DoorPurpose::Pickup(_)));
    let inspecting = matches!(purpose.as_ref(), Some(DoorPurpose::InspectRemove(_)));
    let (export, case) = match purpose {
        Some(DoorPurpose::Pickup(export)) => (export, None),
        Some(DoorPurpose::InspectRemove(case)) => (None, case),
        None => (None, None),
    };
    let original = if path.is_file() {
        let saved: DoorCheckpoint = read_shared_ie_checkpoint(&path)?;
        if saved.version != 1
            || saved.domain != domain
            || serial.is_some_and(|serial| saved.serial != serial)
            || pickup != saved.export.is_some()
            || inspecting != saved.case.is_some()
            || case.is_some_and(|case| saved.case != Some(case))
            || export.is_some_and(|export| saved.export != Some(export))
        {
            return Err("请沿用共享 I/E 门周期的原请求参数".into());
        }
        saved
    } else {
        if pickup && export.is_none() {
            return Err("取带须指定出库原项目 UUID".into());
        }
        if inspecting && case.is_none() {
            return Err("核对取空须指定原核对 ID".into());
        }
        let original = DoorCheckpoint {
            version: 1,
            domain,
            serial: serial.ok_or("须用 -l 选择物理带库")?.to_owned(),
            request: Uuid::new_v4(),
            export,
            case,
        };
        write_shared_ie_checkpoint(&path, &original)?;
        original
    };
    let receipt = match (original.export, original.case) {
        (Some(export), _) => {
            client.request_pickup(domain, &original.serial, original.request, export, export)?
        }
        (_, Some(case)) => {
            client.request_inspection_removal(domain, &original.serial, case, original.request)?
        }
        _ => client.request_deposit(domain, &original.serial, original.request)?,
    };
    crate::print_json(receipt);
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct IntakeCheckpoint {
    deposit_generation: Uuid,
    domain: Uuid,
    serial: String,
    logical: Option<Uuid>,
    request: Uuid,
    barcode: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct PendingIntake {
    domain: Uuid,
    request: Uuid,
    barcode: String,
    library: String,
    physical_library: Option<String>,
    deposit_generation: Option<Uuid>,
}

// Only replace the draft that initiated this prepare. A failed write leaves it intact.
fn replace_draft(
    path: &std::path::Path,
    draft: &impl serde::Serialize,
    save: impl FnOnce(&std::path::Path) -> Result<()>,
) -> Result<()> {
    let temp = path.with_file_name(format!(".ie-{}.tmp", Uuid::new_v4()));
    save(&temp)?;
    let result = (|| {
        let saved: Value = read_shared_ie_checkpoint(path)?;
        if saved != serde_json::to_value(draft)? {
            return Err("准备期间原请求文件已变化".into());
        }
        std::fs::rename(&temp, path)?;
        sync_parent(path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum IntakeFile {
    Draft(PendingIntake),
    Prepared(PreparedIntake),
    Legacy(IntakeCheckpoint),
    Return(ReturnCheckpoint),
}

pub fn intake(
    client: &FdbClient,
    domain: Uuid,
    logical: Option<&str>,
    command: Intake,
) -> Result<()> {
    let request = Uuid::new_v4();
    let default_path = PathBuf::from(format!("intake-{request}.json"));
    let path = command.request.as_ref().unwrap_or(&default_path);
    let file = if path.try_exists()? {
        read_shared_ie_checkpoint(path)?
    } else {
        if command.cancel {
            return Err("取消入库须提供原请求文件".into());
        }
        let draft = PendingIntake {
            domain,
            request,
            barcode: command.barcode.clone().ok_or("入库须指定条码")?,
            library: logical
                .ok_or("入库须用 -l 指定逻辑带库 UUID 或未划分物理库序列号")?
                .to_owned(),
            physical_library: command.physical_library.clone(),
            deposit_generation: command.deposit_generation,
        };
        write_shared_ie_checkpoint(path, &draft)?;
        IntakeFile::Draft(draft)
    };
    let prepared = match file {
        IntakeFile::Draft(draft) => {
            if command.cancel
                || domain != draft.domain
                || logical.is_some_and(|v| v != draft.library)
                || command
                    .barcode
                    .as_ref()
                    .is_some_and(|v| v != &draft.barcode)
                || command
                    .physical_library
                    .as_ref()
                    .is_some_and(|v| Some(v) != draft.physical_library.as_ref())
                || command
                    .deposit_generation
                    .is_some_and(|v| Some(v) != draft.deposit_generation)
            {
                return Err("请沿用原入库准备请求的带库、条码和管理域".into());
            }
            let prepared =
                client.prepare_intake(domain, &draft.library, &draft.barcode, draft.request)?;
            if draft
                .physical_library
                .as_ref()
                .is_some_and(|v| v != &prepared.physical_library)
                || draft
                    .deposit_generation
                    .is_some_and(|v| v != prepared.deposit_generation)
            {
                return Err("物理库或放入代次与入库准备回执不符".into());
            }
            replace_draft(path, &draft, |temp| write_checkpoint_file(temp, &prepared))?;
            prepared
        }
        IntakeFile::Prepared(prepared) => prepared,
        IntakeFile::Return(saved) => {
            saved.validate_cancel(&command, domain, logical)?;
            let receipt = client.cancel_ie_intake(domain, &saved.serial, saved.request)?;
            FdbClient::verify_initial_return_receipt(
                &receipt,
                &saved.serial,
                &saved.barcode,
                saved.logical,
                saved.request,
                saved.generation,
            )?;
            print_cancelled(receipt)?;
            return Ok(());
        }
        IntakeFile::Legacy(old) => {
            validate_intake(&command, domain, logical, &old)?;
            if command.cancel {
                return old.cancel(client, None);
            }
            let receipt = client.request_intake(
                domain,
                &old.serial,
                &old.barcode,
                old.logical,
                old.request,
                old.deposit_generation,
            )?;
            crate::print_json(receipt);
            return Ok(());
        }
    };
    let saved = IntakeCheckpoint {
        domain: prepared.management_domain,
        serial: prepared.physical_library.clone(),
        request: prepared.request_id,
        logical: prepared.logical_library,
        barcode: prepared.barcode.clone(),
        deposit_generation: prepared.deposit_generation,
    };
    validate_intake(&command, domain, logical, &saved)?;
    if command.cancel {
        return saved.cancel(client, Some(prepared.source));
    }
    crate::print_json(client.submit_intake(&prepared)?);
    Ok(())
}

impl IntakeCheckpoint {
    fn cancel(&self, client: &FdbClient, source: Option<u16>) -> Result<()> {
        let receipt = client.cancel_ie_intake(self.domain, &self.serial, self.request)?;
        FdbClient::verify_return_receipt(
            &receipt,
            &self.serial,
            &self.barcode,
            self.logical,
            self.request,
            self.deposit_generation,
        )?;
        if source.is_some_and(|slot| receipt["source"] != slot) {
            return Err("入库取消回执与原放入位置不符，请保留请求文件".into());
        }
        print_cancelled(receipt)
    }
}

fn print_cancelled(receipt: Value) -> Result<()> {
    match receipt["execution"]["phase"].as_str() {
        Some("cancelled") if receipt.get("target") == Some(&Value::Null) => {
            crate::print_json(receipt);
            Ok(())
        }
        Some("expired" | "claim_ended") => {
            crate::print_json(receipt);
            Err("原等槽认领已到期或终止，未执行取消".into())
        }
        _ => Err("无法核验取消回执，请保留请求文件并查询原操作".into()),
    }
}

fn validate_intake(
    command: &Intake,
    domain: Uuid,
    logical: Option<&str>,
    saved: &IntakeCheckpoint,
) -> Result<()> {
    if domain != saved.domain
        || command
            .deposit_generation
            .is_some_and(|id| id != saved.deposit_generation)
        || logical.is_some_and(|target| {
            saved
                .logical
                .map_or_else(|| target != saved.serial, |id| id.to_string() != target)
        })
        || command
            .barcode
            .as_ref()
            .is_some_and(|v| v != &saved.barcode)
        || command
            .physical_library
            .as_ref()
            .is_some_and(|v| v != &saved.serial)
    {
        return Err("请沿用原入库请求的带库、条码、管理域和放入代次".into());
    }
    Ok(())
}

fn read_shared_ie_checkpoint<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<T> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let input = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?;
    let mut bytes = Vec::new();
    input.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err("共享 I/E 请求文件过大".into());
    }
    let saved = serde_json::from_slice(&bytes)?;
    // A previous link or rename can be visible despite a failed directory sync.
    sync_parent(path)?;
    Ok(saved)
}

fn write_shared_ie_checkpoint(path: &std::path::Path, value: &impl serde::Serialize) -> Result<()> {
    let temp = path.with_file_name(format!(".ie-{}.tmp", Uuid::new_v4()));
    write_checkpoint_file(&temp, value)?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    linked?;
    sync_parent(path)?;
    eprintln!("共享 I/E 原请求已保存至 {}", path.display());
    Ok(())
}

fn write_checkpoint_file(path: &std::path::Path, value: &impl serde::Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > 4096 {
        return Err("共享 I/E 请求文件过大".into());
    }
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

fn sync_parent(path: &std::path::Path) -> Result<()> {
    std::fs::File::open(
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

fn return_shared_move(
    client: &FdbClient,
    original: ReturnCheckpoint,
    asynchronous: bool,
) -> Result<()> {
    let domain = original.domain;
    let receipt = client.return_shared_move_home(
        domain,
        &original.serial,
        &original.barcode,
        original.logical,
        original.request,
        original.generation,
    )?;
    // Pin even a null owner. Later polls cannot switch to a different library.
    let resolved = serde_json::from_value(receipt["logical_library"].clone())?;
    let deadline = Instant::now() + Duration::from_secs(900);
    let mut current = receipt;
    loop {
        match current["execution"]["phase"].as_str() {
            Some("succeeded") => {
                crate::print_json(current);
                return Ok(());
            }
            Some(phase @ ("refused" | "expired" | "cancelled" | "claim_ended")) => {
                let reason = match phase {
                    "expired" => "共享收回排队已过期",
                    "cancelled" => "共享收回已取消",
                    "claim_ended" => "共享收回原认领已结束",
                    _ if current["reason"] == "device_rejected" => {
                        "设备明确拒绝共享收回，原操作已结清"
                    }
                    _ => "共享收回被拒绝，原操作已结清",
                };
                crate::print_json(current);
                return Err(reason.into());
            }
            _ if asynchronous => {
                crate::print_json(current);
                return Ok(());
            }
            _ => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            current["wait_error"] = json!("wait_timeout");
            crate::print_json(current);
            return Err("共享收回等待超时，请查询原操作".into());
        }
        std::thread::sleep(remaining.min(Duration::from_secs(1)));
        let budget = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(3));
        if !budget.is_zero() {
            match client
                .clone()
                .with_timeouts(Duration::ZERO, budget)
                .get_ie_intake(domain, &original.serial, original.request)
            {
                Ok(status) => {
                    FdbClient::verify_return_receipt(
                        &status,
                        &original.serial,
                        &original.barcode,
                        resolved,
                        original.request,
                        original.generation,
                    )?;
                    current = status;
                }
                Err(ClientError::NoLeader(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct ReturnCheckpoint {
    domain: Uuid,
    serial: String,
    logical: Option<Uuid>,
    request: Uuid,
    generation: Uuid,
    barcode: String,
}

impl ReturnCheckpoint {
    fn validate_cancel(&self, command: &Intake, domain: Uuid, library: Option<&str>) -> Result<()> {
        if !command.cancel
            || command.deposit_generation.is_some()
            || self.domain != domain
            || self.request.is_nil()
            || self.generation.is_nil()
            || library.is_some_and(|v| {
                v != self.serial && self.logical.is_none_or(|id| v != id.to_string())
            })
            || command
                .physical_library
                .as_ref()
                .is_some_and(|v| v != &self.serial)
            || command.barcode.as_ref().is_some_and(|v| v != &self.barcode)
        {
            return Err("收回请求文件仅可按原管理域、带库和条码取消等槽认领".into());
        }
        Ok(())
    }
}

pub(super) fn validate_shared_targets(
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
) -> Result<()> {
    // Clap propagates global values between command levels and can replace
    // a root-level occurrence with a subcommand occurrence.
    let (mut library, mut pool, mut domain) = (false, false, false);
    for arg in args {
        let bytes = arg.as_ref().as_encoded_bytes();
        if bytes == b"--" {
            break;
        }
        let name = bytes.split(|b| *b == b'=').next().unwrap_or_default();
        let (seen, option) = match name {
            b"--library" | [b'-', b'l', ..] => (&mut library, "-l / --library"),
            b"--pool" | [b'-', b'p', ..] => (&mut pool, "-p / --pool"),
            b"--management-domain" => (&mut domain, "--management-domain"),
            _ => continue,
        };
        if std::mem::replace(seen, true) {
            return Err(format!("共享 I/E 只接受一次 {option}").into());
        }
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
    fn replay_return_after_lost_post_uses_only_the_original_file() {
        use std::io::{BufRead, Read, Write};
        use std::os::unix::net::UnixListener;
        let path = std::env::temp_dir().join(format!("return-{}.json", Uuid::new_v4()));
        let socket = path.with_extension("sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut posts = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /libraries/LIB/admin/tapes/T001L8/return?"));
                let mut length = 0;
                loop {
                    line.clear();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let post: Value = serde_json::from_slice(&body).unwrap();
                posts.push(post.clone());
                if posts.len() == 2 {
                    let reply =
                        json!({"operation":post["request_id"],"execution":{"phase":"succeeded"},
                            "physical_library":post["physical_library"],"logical_library":Uuid::new_v4(),
                            "barcode":"T001L8","deposit_generation":post["handoff_generation"]})
                            .to_string();
                    write!(stream,"HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",reply.len(),reply).unwrap();
                }
            }
            posts
        });
        let client = FdbClient::new([format!("unix:{}", socket.display())])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(3));
        let domain = Uuid::new_v4();
        let generation = Uuid::new_v4();
        let replay = || Move {
            targets: Targets {
                logical_library: None,
                barcodes: vec![],
                request: Some(path.clone()),
            },
            location: None,
            asynchronous: false,
            handoff_generation: None,
        };
        let mut first = replay();
        first.location = Some("homeslot".into());
        first.handoff_generation = Some(generation);
        first.targets.barcodes.push("T001L8".into());
        assert!(move_batch(&client, domain, Some("LIB"), None, first).is_err());
        let saved: ReturnCheckpoint = read_shared_ie_checkpoint(&path).unwrap();
        move_batch(&client, domain, None, None, replay()).unwrap();
        let posts = server.join().unwrap();
        assert_eq!(posts[0], posts[1]);
        assert_eq!(
            posts[0],
            json!({"request_id":saved.request,"handoff_generation":generation,"physical_library":"LIB"})
        );
        for conflict in [
            "pool",
            "generation",
            "barcode",
            "target",
            "library",
            "domain",
        ] {
            let mut command = replay();
            match conflict {
                "generation" => command.handoff_generation = Some(Uuid::new_v4()),
                "barcode" => command.targets.barcodes.push("OTHERL8".into()),
                "target" => command.location = Some("ieslot".into()),
                _ => (),
            }
            let error = move_batch(
                &client,
                if conflict == "domain" {
                    Uuid::new_v4()
                } else {
                    domain
                },
                (conflict == "library").then_some("OTHER"),
                (conflict == "pool").then_some("POOL"),
                command,
            )
            .unwrap_err();
            assert!(error.to_string().contains("原请求参数"), "{error}");
        }
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(socket).unwrap();
    }

    #[test]
    fn intake_recognizes_original_return_checkpoint() {
        let saved = ReturnCheckpoint {
            domain: Uuid::new_v4(),
            serial: "LIB".into(),
            logical: Some(Uuid::new_v4()),
            request: Uuid::new_v4(),
            generation: Uuid::new_v4(),
            barcode: "TEST01L8".into(),
        };
        let IntakeFile::Return(original) = serde_json::from_value(json!(saved)).unwrap() else {
            panic!()
        };
        let mut command = Intake {
            barcode: None,
            physical_library: None,
            deposit_generation: None,
            cancel: true,
            request: None,
        };
        assert!(
            original
                .validate_cancel(&command, saved.domain, None)
                .is_ok()
        );
        assert!(
            original
                .validate_cancel(&command, saved.domain, Some("OTHER"))
                .is_err()
        );
        assert!(
            original
                .validate_cancel(&command, Uuid::new_v4(), None)
                .is_err()
        );
        command.cancel = false;
        assert!(
            original
                .validate_cancel(&command, saved.domain, None)
                .is_err()
        );
    }

    #[test]
    fn interrupted_prepare_preserves_the_original_request() {
        let path = std::env::temp_dir().join(format!("intake-{}.json", Uuid::new_v4()));
        let draft = json!({"request":Uuid::new_v4()});
        write_shared_ie_checkpoint(&path, &draft).unwrap();
        assert!(write_shared_ie_checkpoint(&path, &json!({})).is_err());
        assert!(replace_draft(&path, &draft, |_| Err("模拟写满".into())).is_err());
        assert_eq!(read_shared_ie_checkpoint::<Value>(&path).unwrap(), draft);
        let issued = json!({"source":101});
        replace_draft(&path, &draft, |temp| write_checkpoint_file(temp, &issued)).unwrap();
        assert!(replace_draft(&path, &draft, |temp| write_checkpoint_file(temp, &draft)).is_err());
        assert_eq!(read_shared_ie_checkpoint::<Value>(&path).unwrap(), issued);
        std::fs::remove_file(path).unwrap();
    }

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
    fn shared_move_uses_only_library_before_writing_a_checkpoint() {
        let client = FdbClient::new(["127.0.0.1:1"]).unwrap();
        let path = std::env::temp_dir().join(format!("move-{}.json", Uuid::new_v4()));
        for handoff_generation in [None, Some(Uuid::new_v4())] {
            let command = Move {
                targets: Targets {
                    logical_library: Some(Uuid::new_v4()),
                    barcodes: vec!["T001L8".into()],
                    request: Some(path.clone()),
                },
                location: Some("homeslot".into()),
                asynchronous: true,
                handoff_generation,
            };
            let error =
                move_batch(&client, Uuid::new_v4(), Some("LIB"), None, command).unwrap_err();
            assert!(error.to_string().contains("只使用 -l"));
            assert!(!path.exists());
        }
    }

    #[test]
    fn move_rejects_repeated_library_options_across_command_levels() {
        for option in ["-lUUID", "--library=UUID", "--library"] {
            assert!(validate_shared_targets(["-lSERIAL", "tape", "move", option]).is_err());
        }
        assert!(validate_shared_targets(["-lSERIAL", "tape", "move", "--", "-lBARCODE"]).is_ok());
    }
}
