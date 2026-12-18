//! ltfsctl：基于 Rust 客户端库的命令行。给出全部节点地址即可，库自己找 Leader。

use clap::{Parser, Subcommand, ValueEnum};
use tape_rs::client::Client;

mod inventory;
mod lifecycle;
mod logical_library;
mod notify;
mod pool;
mod reading;
mod rename;
mod table;
mod tape_import;

#[derive(Parser)]
#[command(name = "ltfsctl", about = "ltfsd 客户端")]
struct Args {
    /// 节点的客户端接口地址，重复给出
    #[arg(
        short = 'e',
        long = "endpoint",
        env = "TAPE_RS_ENDPOINT",
        hide_env = true,
        required = true
    )]
    endpoints: Vec<String>,
    /// 带库序列号，认证 MOVE 也支持逻辑库 UUID，认证入库须指定目标库
    #[arg(short = 'l', long, global = true)]
    library: Option<String>,
    /// 目标池；文件操作必须提供池 UUID，支持池名的管理操作可按名称选择
    #[arg(short = 'p', long, global = true)]
    pool: Option<String>,
    /// 外部认证网关的管理域。内置网关使用 -e unix:/绝对路径 自动发现
    #[arg(long, global = true)]
    management_domain: Option<uuid::Uuid>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 外部系统通知：持久订阅、SSE 接收和显式确认
    Notify {
        #[command(subcommand)]
        cmd: notify::Command,
    },
    /// FDB 服务：查询、校验下载和持久上传
    Fdb {
        /// 原生文件读取和上传使用的逻辑带库 UUID
        #[arg(long)]
        logical_library: Option<uuid::Uuid>,
        #[command(subcommand)]
        cmd: FdbCmd,
    },
    /// 从 FDB 查询并校验下载已提交文件；必须指定 --library 和 --pool UUID，不覆盖本地文件
    Get { path: String, output: String },
    /// 查询 FDB 中已提交的路径；必须指定 --library 和 --pool UUID，不存在时失败
    Stat { path: String },
    /// 分页列出 FDB 中已提交的文件；--dir 只列直接子项，必须指定 --library 和 --pool UUID
    List {
        #[arg(long)]
        dir: Option<String>,
    },
    /// 各节点的自述
    Cluster,
    /// 带库管理状态
    Library {
        #[command(subcommand)]
        cmd: LibraryCmd,
    },
    /// 驱动器管理状态
    Drive {
        #[command(subcommand)]
        cmd: DriveCmd,
    },
    /// 节点管理状态
    Node {
        #[command(subcommand)]
        cmd: NodeCmd,
    },
    /// 集群管理任务
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// 调用指定带库的 HTTP 管理写入接口；设备任务返回 ID 后须查询终态
    Admin {
        #[arg(value_enum)]
        method: AdminMethod,
        /// `/admin/...` 路径；库由 --library 选择
        route: String,
        /// JSON 请求体；省略时发送空对象
        #[arg(long)]
        body: Option<String>,
    },
    /// 池管理
    Pool {
        /// 目标逻辑带库的 UUID
        #[arg(long, global = true)]
        logical_library: Option<uuid::Uuid>,
        #[command(subcommand)]
        cmd: pool::Command,
    },
    /// 创建和查看物理带库内的逻辑带库
    LogicalLibrary {
        #[command(subcommand)]
        cmd: logical_library::Command,
    },
    /// 磁带归属
    Tape {
        #[command(subcommand)]
        cmd: TapeCmd,
    },
}

#[derive(Subcommand)]
enum FdbCmd {
    /// 原双路径重命名；持久准备、运行、查询或取消
    Rename {
        #[command(subcommand)]
        cmd: rename::Command,
    },
    /// 文件、目录和链接变更；先保存逻辑请求，再提交或查询原请求
    Fs {
        #[command(subcommand)]
        cmd: FdbFilesystemCmd,
    },
    /// FDB 持久化管理任务：查询、重试及取消原请求
    Control {
        #[command(subcommand)]
        cmd: FdbControlCmd,
    },
    /// FDB 驱动器策略
    Drive {
        #[command(subcommand)]
        cmd: FdbDriveCmd,
    },
    /// 查询库级命名空间的路径元数据（不读磁带）
    Stat { path: String },
    /// 按 S3 ListObjectsV2 规则列举池内对象；完整对象键字典序
    List {
        #[arg(long, default_value = "")]
        prefix: String,
        #[arg(long, default_value = "")]
        delimiter: String,
        #[arg(long, default_value_t = 1000)]
        max_keys: usize,
        #[arg(long)]
        continuation_token: Option<String>,
        #[arg(long)]
        start_after: Option<String>,
    },
    /// 库级目录的一页直接子项；内部诊断用途
    Children {
        path: String,
        #[arg(long, default_value_t = 100)]
        limit: usize,
        #[arg(long)]
        after: Option<String>,
    },
    /// 按显式池读取普通文件，校验后发布本地文件；不覆盖已有输出
    Get {
        path: String,
        output: std::path::PathBuf,
    },
    /// 准备上传并保存原请求与正文目录；默认只创建，不写磁带、不预留路径
    Prepare {
        file: std::path::PathBuf,
        path: String,
        /// 保存原请求与正文的目录，目标必须不存在
        #[arg(long)]
        request: std::path::PathBuf,
        /// 覆盖时必须给出当前 FDB 文件版本
        #[arg(long)]
        expected_version: Option<u64>,
        /// 可选诊断约束；省略时由服务端从所选池自动选带
        #[arg(long)]
        barcode: Option<String>,
    },
    /// 使用请求目录内的原正文上传；响应不确定时只查询原身份
    Upload { request: std::path::PathBuf },
    /// 查询已保存请求的持久化结果
    Status {
        request: std::path::PathBuf,
        /// 查询原提交的完整属性与物理身份，无需当前路径或 owner
        #[arg(long)]
        details: bool,
    },
}

#[derive(clap::Args)]
struct ManagementRequestArgs {
    /// 预期的 Active namespace，防止切换后误改另一目录
    #[arg(long)]
    namespace: uuid::Uuid,
    /// 原请求的保存位置；目标必须不存在，文件系统变更使用目录
    #[arg(long)]
    request: std::path::PathBuf,
}

#[derive(Subcommand)]
enum FdbFilesystemCmd {
    /// 查询已提交节点的原属性、扩展属性及原生链接目标；不访问磁带
    Attributes { path: String },
    /// 先保存原意图目录再只读预检；尚不登记任务或写入磁带
    Prepare {
        path: String,
        /// 修改或删除时要求的原逻辑版本；创建时省略
        #[arg(long)]
        expected_version: Option<u64>,
        /// 类型化逻辑变更 JSON，例如 {"kind":"create-directory"}
        #[arg(long)]
        change: String,
        #[command(flatten)]
        save: ManagementRequestArgs,
    },
    /// 提交或重试保存的原请求，等待持久化终态
    Run { request: std::path::PathBuf },
    /// 查询原请求；null 表示尚未登记
    Status { request: std::path::PathBuf },
    /// 取消尚未写入的原请求；已结束时返回首次终态
    Cancel { request: std::path::PathBuf },
}

#[derive(Subcommand)]
enum FdbControlCmd {
    /// 提交或重试保存的原请求，等待持久化终态
    Run { request: std::path::PathBuf },
    /// 查询保存的原请求；null 表示尚未登记
    Status { request: std::path::PathBuf },
    /// 原子取消尚未执行的请求；已结束时返回原终态
    Cancel { request: std::path::PathBuf },
    List {
        /// 管理任务分页目前固定为 100 条
        #[arg(long, default_value_t = 100, value_parser = management_page_limit)]
        limit: usize,
        #[arg(long)]
        after: Option<String>,
    },
}

#[derive(Subcommand)]
enum FdbDriveCmd {
    Show {
        serial: String,
    },
    /// 规范 JSON patch：enabled、role(m/r/g)
    Set {
        serial: String,
        #[arg(long)]
        patch: String,
        #[command(flatten)]
        change: ManagementRequestArgs,
    },
}

fn management_page_limit(value: &str) -> Result<usize, String> {
    if value == "100" {
        Ok(100)
    } else {
        Err("管理任务分页大小固定为100".into())
    }
}

fn run_management_change(
    client: &tape_rs::client::fdb::FdbClient,
    library: &str,
    args: ManagementRequestArgs,
    change: serde_json::Value,
) -> Result<(), Box<dyn std::error::Error>> {
    let prepared = client.prepare_control(library, args.namespace, change)?;
    prepared.save_new(&args.request)?;
    eprintln!(
        "管理请求已保存至 {}；结果未定时保留此文件重试",
        args.request.display()
    );
    print_json(client.run_management_saved(&args.request)?);
    Ok(())
}

fn require_namespace(
    value: &serde_json::Value,
    namespace: uuid::Uuid,
) -> Result<(), Box<dyn std::error::Error>> {
    if value["namespace"] != namespace.to_string() {
        return Err("Active namespace 与命令不符".into());
    }
    Ok(())
}

#[derive(Subcommand)]
enum LibraryCmd {
    /// 只读查询物理库共享布局、预约和当前库存凭证，需要 -l 序列号
    SharedIe,
    /// 列出集群内所有带库
    List {
        #[command(flatten)]
        output: inventory::ListOutput,
    },
    /// 跨节点只读扫描尚未纳管的候选物理带库
    Discover {
        #[command(flatten)]
        output: inventory::ListOutput,
    },
    /// 在线纳管一台已发现的物理带库；提交前持久化请求文件，支持 --request 幂等重试
    Onboard(LibraryOnboardArgs),
    /// 查询物理带库在线纳管进度、阻塞原因与终态回执
    OnboardStatus(LibraryOnboardStatusArgs),
    /// 查询一台带库；单库可省略，多库须指定此参数或 --library
    Show {
        serial: Option<String>,
        #[command(flatten)]
        output: inventory::ShowOutput,
    },
    /// 刷新指定库的设备库存。新扫描省略 --library 时逐库扫描全部配置库
    Rescan(lifecycle::Rescan),
    /// 将整座带库交给外部应用，保留驱动器内的磁带
    Release(LibraryHandoffArgs),
    /// 外部应用停止使用后，引用交还回执重新取得整座带库
    Acquire {
        #[command(flatten)]
        request: LibraryHandoffArgs,
        #[arg(long)]
        release: uuid::Uuid,
    },
    /// 按原操作 ID 查询带库交还或加载状态
    HandoffStatus(LibraryHandoffArgs),
}

#[derive(clap::Args)]
struct LibraryOnboardArgs {
    /// 机械手序列号；恢复/重试原请求时省略并仅传 --request
    changer_serial: Option<String>,
    /// 带库显示名称（可选）
    #[arg(long)]
    name: Option<String>,
    /// 多路径换带器的唯一 FC 目标端口 WWPN（可选）
    #[arg(long)]
    changer_target_port: Option<String>,
    /// 本地请求文件路径；提交前落盘，断网或结果未定时仅传此参数幂等重试
    #[arg(long)]
    request: Option<std::path::PathBuf>,
    #[arg(long, conflicts_with = "jsonpp")]
    json: bool,
    #[arg(long)]
    jsonpp: bool,
}

#[derive(clap::Args)]
struct LibraryOnboardStatusArgs {
    /// 纳管操作 UUID；与 --request 二选一
    operation: Option<uuid::Uuid>,
    /// 原纳管请求文件路径；与 operation UUID 二选一
    #[arg(long)]
    request: Option<std::path::PathBuf>,
    #[arg(long, conflicts_with = "jsonpp")]
    json: bool,
    #[arg(long)]
    jsonpp: bool,
}

#[derive(clap::Args)]
struct LibraryHandoffArgs {
    #[arg(long)]
    namespace: uuid::Uuid,
    #[arg(long)]
    operation: uuid::Uuid,
}

#[derive(Subcommand)]
enum DriveCmd {
    List,
    Show { id: String },
}

#[derive(Subcommand)]
enum NodeCmd {
    List,
    Show { id: String },
}

#[derive(Subcommand)]
enum TaskCmd {
    List,
    Show {
        id: String,
        /// 批次内的原项目 UUID
        #[arg(long)]
        item: Option<uuid::Uuid>,
    },
    Cancel {
        id: String,
        /// 批次内的原项目 UUID
        #[arg(long)]
        item: Option<uuid::Uuid>,
    },
}

#[derive(Clone, ValueEnum)]
enum AdminMethod {
    Post,
    Patch,
    Delete,
}

#[derive(Subcommand)]
enum TapeCmd {
    /// 导入已有 LTFS 索引或刷新已分配卷的 FDB 目录；不格式化或擦除
    Import(tape_import::Command),
    /// 申请一次按原交接取带
    Pickup(lifecycle::Pickup),
    /// 申请一次将新介质放入共享 I/E 槽
    Deposit(lifecycle::Deposit),
    /// 按原放入代次和介质历史归库
    #[command(
        after_help = "共享入库可用 TAPE_RS_ENDPOINT 和 TAPE_RS_MANAGEMENT_DOMAIN 配置认证网关与管理域。"
    )]
    Intake(lifecycle::Intake),
    /// 申请受控取空待核对的共享 I/E 槽
    InspectRemove(lifecycle::InspectRemove),
    /// 列出磁带状态和容量
    List {
        #[command(flatten)]
        output: inventory::ListOutput,
        #[arg(long,value_parser=["decimal","binary"])]
        unit: Option<String>,
    },
    /// 查询磁带详情
    Show {
        barcode: String,
        #[command(flatten)]
        output: inventory::ShowOutput,
    },
    /// 异步检查/初始化磁带并归入池；格式化须 --yes
    Assign(lifecycle::Assign),
    /// 异步证明无引用后解除池归属，不擦除介质
    Unassign(lifecycle::Targets),
    /// 移动介质到 homeslot 或 ieslot，默认等待任务结果
    #[command(
        after_help = "共享 MOVE 可用 TAPE_RS_ENDPOINT 和 TAPE_RS_MANAGEMENT_DOMAIN 配置认证网关与管理域。首次请求须指定 -L。"
    )]
    Move(lifecycle::Move),
    /// 将已分配磁带设为离线；返回管理任务号
    Offline(lifecycle::Offline),
    /// 实际装带验证后解除离线；返回管理任务号
    Online(lifecycle::Targets),
    /// 设置黑名单及离线属性；返回管理任务号
    Set(lifecycle::Set),
    /// 异步核验标签、LTFS 索引和结构；不读取全部文件正文
    Validate(lifecycle::Targets),
    /// 异步原生回收：同池迁移并实读校验，完整覆盖且零引用后重新初始化源带；须 --yes
    Reclaim(lifecycle::Reclaim),
}

fn main() {
    use clap::{CommandFactory, FromArgMatches, parser::ValueSource};
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let shared = matches!(
        &args.cmd,
        Cmd::Tape {
            cmd: TapeCmd::Intake(_) | TapeCmd::Move(_)
        } | Cmd::Library {
            cmd: LibraryCmd::SharedIe
        }
    );
    if shared
        && args.management_domain.is_none()
        && let Some(value) = std::env::var_os("TAPE_RS_MANAGEMENT_DOMAIN")
    {
        args.management_domain = Some(value.to_str().and_then(|s| s.parse().ok()).unwrap_or_else(
            || {
                Args::command()
                    .error(
                        clap::error::ErrorKind::InvalidValue,
                        "TAPE_RS_MANAGEMENT_DOMAIN 必须为 UUID",
                    )
                    .exit()
            },
        ));
    }
    if matches.value_source("endpoints") == Some(ValueSource::EnvVariable)
        && (!shared
            || (args.management_domain.is_none()
                && !matches!(args.endpoints.as_slice(),[endpoint] if endpoint.starts_with("unix:/"))))
    {
        Args::command()
            .error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "此命令须显式指定 -e",
            )
            .exit();
    }
    let mut c = Client::new(args.endpoints.clone());
    let r: Result<(), Box<dyn std::error::Error>> = (|| {
        let no_pool = matches!(
            &args.cmd,
            Cmd::Tape {
                cmd: TapeCmd::Intake(_)
                    | TapeCmd::Pickup(_)
                    | TapeCmd::Deposit(_)
                    | TapeCmd::InspectRemove(_)
            }
        );
        let batch_task = matches!(
            &args.cmd,
            Cmd::Task { cmd: TaskCmd::Show {id,..} | TaskCmd::Cancel {id,..} } if id.starts_with("batch-")
        );
        if no_pool || shared || batch_task {
            lifecycle::validate_shared_options(std::env::args_os().skip(1))?;
        }
        if batch_task && args.library.is_some() {
            return Err("批次任务不接受 -l / --library，请用 --item 指定单项".into());
        }
        if batch_task && args.pool.is_some() {
            return Err("批次任务不接受 --pool".into());
        }
        if no_pool && args.pool.is_some() {
            return Err("共享取放及入库命令不接受 --pool".into());
        }
        if let [endpoint] = args.endpoints.as_slice()
            && endpoint.starts_with("unix:/")
            && args.management_domain.is_none()
        {
            args.management_domain = Some(
                tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?.local_ie_domain()?,
            );
        }
        if args.pool.is_some() && matches!(&args.cmd, Cmd::Library { .. } | Cmd::Task { .. }) {
            return Err("library 与 task 管理命令不接受 --pool".into());
        }
        if args.library.is_some()
            && matches!(
                &args.cmd,
                Cmd::Library {
                    cmd: LibraryCmd::Onboard(_) | LibraryCmd::OnboardStatus(_)
                }
            )
        {
            return Err("library onboard 与 onboard-status 不接受 --library，目标由命令参数或原请求文件确定".into());
        }
        if let Some(serial) = &args.library {
            c = c.with_library(serial.clone())?;
        }
        match args.cmd {
            Cmd::Fdb {
                logical_library,
                cmd,
            } => {
                use tape_rs::client::fdb::{
                    FdbClient, NodeCondition, PreparedManagementRequest, UploadStatus,
                };
                let client = FdbClient::new(args.endpoints.clone())?;
                let client = match logical_library {
                    Some(logical) => client.with_logical_library(logical)?,
                    None => client,
                };
                match cmd {
                    FdbCmd::Rename { cmd } => {
                        rename::run(&client, args.library.as_deref(), args.pool.as_deref(), cmd)?
                    }
                    FdbCmd::Fs { cmd } => {
                        if let FdbFilesystemCmd::Attributes { path } = cmd {
                            let library = args
                                .library
                                .as_deref()
                                .ok_or("FDB fs attributes 必须指定 --library")?;
                            let pool = args
                                .pool
                                .as_deref()
                                .ok_or("FDB fs attributes 必须指定 --pool UUID")?
                                .parse::<uuid::Uuid>()?;
                            print_json(
                                client
                                    .node_attributes(library, pool, &path)?
                                    .unwrap_or(serde_json::Value::Null),
                            );
                        } else if let FdbFilesystemCmd::Prepare {
                            path,
                            expected_version,
                            change,
                            save,
                        } = cmd
                        {
                            let library = args
                                .library
                                .as_deref()
                                .ok_or("FDB fs prepare 必须指定 --library")?;
                            let pool = args
                                .pool
                                .as_deref()
                                .ok_or("FDB fs prepare 必须指定 --pool UUID")?
                                .parse::<uuid::Uuid>()?;
                            use tape_rs::client::FileVersion;
                            if expected_version
                                .is_some_and(|version| version == 0 || version == u64::MAX)
                            {
                                return Err("节点原版本必须大于零且可递增".into());
                            }
                            let parent_path = path
                                .rsplit_once('/')
                                .map(|(p, _)| if p.is_empty() { "/" } else { p })
                                .ok_or("节点路径必须包含父目录")?;
                            let parent = client
                                .stat(library, pool, parent_path)?
                                .ok_or("节点父目录不存在")?;
                            if parent["kind"] != "directory"
                                || parent["namespace"] != save.namespace.to_string()
                            {
                                return Err("节点父目录类型或 namespace 与条件不一致".into());
                            }
                            let parent = FileVersion::Fdb {
                                namespace: save.namespace,
                                inode: parent["id"].as_str().ok_or("父目录缺少 inode")?.parse()?,
                                version: parent["version"].as_u64().ok_or("父目录缺少原版本")?,
                            };
                            let node = if let Some(version) = expected_version {
                                let node =
                                    client.stat(library, pool, &path)?.ok_or("原节点不存在")?;
                                if node["namespace"] != save.namespace.to_string()
                                    || node["version"].as_u64() != Some(version)
                                {
                                    return Err("原节点 namespace 或版本与条件不一致".into());
                                }
                                Some(FileVersion::Fdb {
                                    namespace: save.namespace,
                                    inode: node["id"]
                                        .as_str()
                                        .ok_or("原节点缺少 inode")?
                                        .parse()?,
                                    version,
                                })
                            } else {
                                None
                            };
                            client.prepare_node_mutation(
                                library,
                                pool,
                                &path,
                                NodeCondition { parent, node },
                                serde_json::from_str(&change)?,
                                &save.request,
                            )?;
                            println!(
                                "原节点变更已保存至 {}；尚未登记任务或写带",
                                save.request.display()
                            );
                        } else {
                            if args.library.is_some() || args.pool.is_some() {
                                return Err(
                                    "节点变更作用域来自请求文件，请省略 --library/--pool".into()
                                );
                            }
                            match cmd {
                                FdbFilesystemCmd::Run { request } => {
                                    print_json(client.run_node_mutation_saved(&request)?)
                                }
                                FdbFilesystemCmd::Status { request } => print_json(
                                    client
                                        .node_mutation_status_saved(&request)?
                                        .unwrap_or(serde_json::Value::Null),
                                ),
                                FdbFilesystemCmd::Cancel { request } => {
                                    print_json(client.cancel_node_mutation_saved(&request)?)
                                }
                                FdbFilesystemCmd::Prepare { .. }
                                | FdbFilesystemCmd::Attributes { .. } => unreachable!(),
                            }
                        }
                    }
                    FdbCmd::Control { cmd } => {
                        if let FdbControlCmd::List { limit, after } = cmd {
                            let library = args
                                .library
                                .as_deref()
                                .ok_or("FDB control list 必须指定 --library")?;
                            if args.pool.is_some() {
                                return Err("FDB control 不接受 --pool".into());
                            }
                            print_json(client.list_management(library, limit, after.as_deref())?);
                        } else {
                            if args.library.is_some() || args.pool.is_some() {
                                return Err(
                                    "任务作用域来自请求文件，请省略 --library/--pool".into()
                                );
                            }
                            match cmd {
                                FdbControlCmd::Run { request } => {
                                    print_json(client.run_management_saved(&request)?)
                                }
                                FdbControlCmd::Status { request } => print_json(
                                    client
                                        .management_status(&PreparedManagementRequest::load(
                                            &request,
                                        )?)?
                                        .unwrap_or(serde_json::Value::Null),
                                ),
                                FdbControlCmd::Cancel { request } => {
                                    print_json(client.cancel_management_saved(&request)?)
                                }
                                FdbControlCmd::List { .. } => unreachable!(),
                            }
                        }
                    }
                    FdbCmd::Drive { cmd } => {
                        let library = args
                            .library
                            .as_deref()
                            .ok_or("FDB drive 必须指定 --library")?;
                        if args.pool.is_some() {
                            return Err("FDB drive 不接受 --pool".into());
                        }
                        match cmd {
                            FdbDriveCmd::Show { serial } => {
                                print_json(client.management_policy(library, "drive", &serial)?)
                            }
                            FdbDriveCmd::Set {
                                serial,
                                patch,
                                change,
                            } => {
                                let patch: serde_json::Value = serde_json::from_str(&patch)?;
                                let value = client.management_policy(library, "drive", &serial)?;
                                require_namespace(&value, change.namespace)?;
                                run_management_change(
                                    &client,
                                    library,
                                    change,
                                    serde_json::json!({"kind":"drive","serial":serial,"patch":patch,"revision":value["policy"]["revision"]}),
                                )?;
                            }
                        }
                    }
                    FdbCmd::Stat { path } => {
                        let pool = args
                            .pool
                            .as_deref()
                            .ok_or("FDB stat 必须指定 --pool UUID")?
                            .parse::<uuid::Uuid>()?;
                        let serial = args
                            .library
                            .as_deref()
                            .ok_or("FDB stat 必须指定 --library")?;
                        print_json(client.stat(serial, pool, &path)?.ok_or("路径不存在")?);
                    }
                    FdbCmd::List {
                        prefix,
                        delimiter,
                        max_keys,
                        continuation_token,
                        start_after,
                    } => {
                        let serial = args
                            .library
                            .as_deref()
                            .ok_or("FDB list 必须指定 --library")?;
                        let pool = args
                            .pool
                            .as_deref()
                            .ok_or("FDB list 必须指定 --pool UUID")?
                            .parse::<uuid::Uuid>()?;
                        let options = tape_rs::client::fdb::ListObjectsOptions {
                            prefix,
                            delimiter,
                            max_keys,
                            continuation_token,
                            start_after,
                        };
                        print_json(client.list_objects_v2(serial, pool, &options)?);
                    }
                    FdbCmd::Children { path, limit, after } => {
                        let pool = args
                            .pool
                            .as_deref()
                            .ok_or("FDB children 必须指定 --pool UUID")?
                            .parse::<uuid::Uuid>()?;
                        let serial = args
                            .library
                            .as_deref()
                            .ok_or("FDB children 必须指定 --library")?;
                        print_json(client.list_children(
                            serial,
                            pool,
                            &path,
                            limit,
                            after.as_deref(),
                        )?);
                    }
                    FdbCmd::Get { path, output } => {
                        let serial = args
                            .library
                            .as_deref()
                            .ok_or("FDB get 必须指定 --library")?;
                        let pool = args
                            .pool
                            .as_deref()
                            .ok_or("FDB get 必须指定 --pool UUID")?
                            .parse::<uuid::Uuid>()?;
                        let size = client.download_new(serial, pool, &path, &output)?;
                        println!("已校验下载 {size} 字节至 {}", output.display());
                    }
                    FdbCmd::Prepare {
                        file,
                        path,
                        request,
                        expected_version,
                        barcode,
                    } => {
                        let serial = args
                            .library
                            .as_deref()
                            .ok_or("FDB 准备上传必须显式指定 --library")?;
                        let pool = args
                            .pool
                            .as_deref()
                            .ok_or("FDB 准备上传必须显式指定 --pool UUID")?
                            .parse::<uuid::Uuid>()?;
                        use tape_rs::client::{FileVersion, fdb::UploadCondition};
                        if expected_version
                            .is_some_and(|version| version == 0 || version == u64::MAX)
                        {
                            return Err("覆盖版本必须大于零且可递增".into());
                        }
                        let parent_path = path
                            .rsplit_once('/')
                            .map(|(parent, _)| if parent.is_empty() { "/" } else { parent })
                            .ok_or("上传路径必须包含父目录")?;
                        let baseline = client
                            .stat(
                                serial,
                                pool,
                                if expected_version.is_some() {
                                    &path
                                } else {
                                    parent_path
                                },
                            )?
                            .ok_or("准备上传的父目录或覆盖目标不存在")?;
                        let namespace = baseline["namespace"]
                            .as_str()
                            .ok_or("准备目标缺少 namespace")?
                            .parse::<uuid::Uuid>()?;
                        let condition = if let Some(version) = expected_version {
                            if baseline["kind"] != "file"
                                || baseline["version"].as_u64() != Some(version)
                            {
                                return Err("覆盖目标类型或当前版本与条件不一致".into());
                            }
                            UploadCondition::Replace(FileVersion::Fdb {
                                namespace,
                                inode: baseline["id"]
                                    .as_str()
                                    .ok_or("覆盖目标缺少 inode")?
                                    .parse()?,
                                version,
                            })
                        } else {
                            if baseline["kind"] != "directory" {
                                return Err("上传父节点不是目录".into());
                            }
                            UploadCondition::Create {
                                namespace,
                                parent: baseline["id"]
                                    .as_str()
                                    .ok_or("上传父目录缺少 inode")?
                                    .parse()?,
                            }
                        };
                        client
                            .prepare_file(
                                serial,
                                pool,
                                &path,
                                &file,
                                condition,
                                barcode.as_deref(),
                                &request,
                            )
                            .map_err(|error| {
                                if request.is_dir() {
                                    format!(
                                        "准备失败；请保留原请求目录 {} 并使用 upload 重试：{error}",
                                        request.display()
                                    )
                                } else {
                                    error.to_string()
                                }
                            })?;
                        println!("原上传请求与正文已保存至 {}；尚未写带", request.display());
                    }
                    FdbCmd::Upload { request } => {
                        if args.library.is_some() || args.pool.is_some() {
                            return Err(
                                "FDB 重试的库和池来自请求目录，请省略 --library/--pool".into()
                            );
                        }
                        let committed = client.upload_saved(&request)?;
                        println!(
                            "原上传操作 {} 已提交，FDB 版本 {}",
                            committed.operation(),
                            committed.version()
                        );
                    }
                    FdbCmd::Status { request, details } => {
                        if args.library.is_some() || args.pool.is_some() {
                            return Err(
                                "FDB 结果查询的库和池来自请求目录，请省略 --library/--pool".into(),
                            );
                        }
                        let status = client.status_saved(&request)?;
                        if status == UploadStatus::NotPrepared {
                            println!(
                                "原意图与正文已保存，尚未完成 prepare；请保留目录并使用 upload 重试"
                            );
                        } else if details {
                            match client.saved_receipt(&request)? {
                                Some(receipt) => print_json(receipt.details().clone()),
                                None => println!(
                                    "原请求尚无可确认终态；请保留请求目录，不要重新 prepare"
                                ),
                            }
                        } else {
                            match status {
                                UploadStatus::Committed(version) => {
                                    println!("原上传请求已提交，FDB 版本 {version}")
                                }
                                UploadStatus::Unconfirmed => println!(
                                    "原请求尚无可确认终态；请保留请求目录，不要重新 prepare"
                                ),
                                UploadStatus::NotPrepared => unreachable!("handled local draft"),
                            }
                        }
                    }
                }
            }
            Cmd::Notify { cmd } => notify::run(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                args.library.as_deref(),
                args.pool.as_deref(),
                cmd,
            )?,
            Cmd::Get { path, output } => {
                let (library, pool) =
                    reading::scope(args.library.as_deref(), args.pool.as_deref())?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                let size =
                    client.download_new(library, pool, &path, std::path::Path::new(&output))?;
                println!("已校验下载 {size} 字节至 {output}");
            }
            Cmd::Stat { path } => {
                let (library, pool) =
                    reading::scope(args.library.as_deref(), args.pool.as_deref())?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                print_json(client.stat(library, pool, &path)?.ok_or("路径不存在")?);
            }
            Cmd::List { dir } => {
                let (library, pool) =
                    reading::scope(args.library.as_deref(), args.pool.as_deref())?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                reading::list(&client, library, pool, dir.as_deref())?;
            }
            Cmd::Pool {
                logical_library,
                cmd,
            } => pool::run(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                args.library.as_deref(),
                args.pool.as_deref(),
                logical_library,
                cmd,
            )?,
            Cmd::LogicalLibrary { cmd } => logical_library::run(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                args.library.as_deref(),
                args.pool.as_deref(),
                cmd,
            )?,
            Cmd::Library {
                cmd: LibraryCmd::SharedIe,
            } => {
                let serial = args
                    .library
                    .as_deref()
                    .ok_or("查询共享 I/E 须用 -l 指定物理库序列号")?;
                let domain = args
                    .management_domain
                    .ok_or("查询共享 I/E 需要本机 Unix 入口或指定认证网关管理域")?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                print_json(client.shared_ie_status(domain, serial)?);
            }
            Cmd::Library {
                cmd: LibraryCmd::List { output },
            } => inventory::libraries(c.libraries()?, output)?,
            Cmd::Library {
                cmd: LibraryCmd::Discover { output },
            } => inventory::discover(c.discover_libraries()?, output)?,
            Cmd::Library {
                cmd: LibraryCmd::Onboard(cmd),
            } => {
                use tape_rs::client::fdb::{FdbClient, PreparedLibraryOnboard};
                let client = || FdbClient::new(args.endpoints.clone());
                let receipt = if let Some(serial) = cmd.changer_serial {
                    let req =
                        PreparedLibraryOnboard::new(serial, cmd.name, cmd.changer_target_port)?;
                    let path = pool::durable_onboard_request_path(cmd.request)?;
                    req.save_new(&path)?;
                    eprintln!(
                        "纳管请求已保存至 {} (operation={})；若断网或结果未定，请使用 --request {} 重试或查询状态",
                        path.display(),
                        req.operation(),
                        path.display()
                    );
                    client()?.onboard_library(&req)?
                } else {
                    if cmd.name.is_some() || cmd.changer_target_port.is_some() {
                        return Err(
                            "恢复/重试纳管请求时不得指定 --name 或 --changer-target-port 覆盖原参数"
                                .into(),
                        );
                    }
                    let path = cmd.request.ok_or(
                        "须指定机械手序列号 changer_serial；恢复/重试时省略序列号并指定 --request <文件>",
                    )?;
                    client()?.onboard_library_saved(&path)?
                };
                inventory::onboard_receipt(receipt, cmd.json, cmd.jsonpp)?;
            }
            Cmd::Library {
                cmd: LibraryCmd::OnboardStatus(cmd),
            } => {
                use tape_rs::client::fdb::{FdbClient, PreparedLibraryOnboard};
                let (operation, saved) = match (cmd.operation, cmd.request) {
                    (Some(_), Some(_)) => {
                        return Err("不能同时指定 operation UUID 与 --request 文件".into());
                    }
                    (None, None) => {
                        return Err("须指定 operation UUID 或 --request <文件>".into());
                    }
                    (Some(op), None) => {
                        if op.is_nil() {
                            return Err("纳管 operation UUID 不能为 nil".into());
                        }
                        (op, None)
                    }
                    (None, Some(path)) => {
                        let req = PreparedLibraryOnboard::load(&path)?;
                        (req.operation(), Some(req))
                    }
                };
                let client = FdbClient::new(args.endpoints.clone())?;
                let receipt = match saved {
                    Some(request) => client.onboard_library_status_for_request(&request),
                    None => client.onboard_library_status(operation),
                }?
                .ok_or_else(|| format!("找不到纳管操作 {operation} 的记录"))?;
                inventory::onboard_receipt(receipt, cmd.json, cmd.jsonpp)?;
            }
            Cmd::Library {
                cmd: LibraryCmd::Show { serial, output },
            } => {
                let serial = pool::library_from_client(
                    &mut c,
                    serial.as_deref().or(args.library.as_deref()),
                )?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                inventory::show(
                    client.library_inventory(&serial)?["library"].clone(),
                    output,
                )?;
            }
            Cmd::Library {
                cmd: LibraryCmd::Rescan(command),
            } => {
                if args.pool.is_some() {
                    return Err("library rescan 不接受 --pool".into());
                }
                lifecycle::rescan(
                    &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                    &mut c,
                    args.library.as_deref(),
                    command,
                )?;
            }
            Cmd::Library {
                cmd: LibraryCmd::Release(request),
            } => {
                let serial = args.library.as_deref().ok_or("带库交还须指定 --library")?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                let receipt =
                    client.release_library(serial, request.namespace, request.operation)?;
                let failed = receipt["phase"] == "failed";
                print_json(receipt);
                if failed {
                    return Err("带库交还失败，详情见回执".into());
                }
            }
            Cmd::Library {
                cmd: LibraryCmd::Acquire { request, release },
            } => {
                let serial = args.library.as_deref().ok_or("带库加载须指定 --library")?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                print_json(client.acquire_library(
                    serial,
                    request.namespace,
                    request.operation,
                    release,
                )?);
            }
            Cmd::Library {
                cmd: LibraryCmd::HandoffStatus(request),
            } => {
                let serial = args
                    .library
                    .as_deref()
                    .ok_or("查询交还状态须指定 --library")?;
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                print_json(
                    client
                        .library_handoff_status(serial, request.namespace, request.operation)?
                        .ok_or("找不到原交还或加载回执")?,
                );
            }
            Cmd::Drive { cmd } => match cmd {
                DriveCmd::List => {
                    let library = pool::library_from_client(&mut c, args.library.as_deref())?;
                    print_json(
                        tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?
                            .operational_inventory(&library, "drives", None)?,
                    );
                }
                DriveCmd::Show { id } => {
                    let library = pool::library_from_client(&mut c, args.library.as_deref())?;
                    print_json(
                        tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?
                            .operational_inventory(&library, "drives", Some(&id))?,
                    );
                }
            },
            Cmd::Node { cmd } => match cmd {
                NodeCmd::List => {
                    let library = pool::library_from_client(&mut c, args.library.as_deref())?;
                    print_json(
                        tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?
                            .operational_inventory(&library, "nodes", None)?,
                    );
                }
                NodeCmd::Show { id } => {
                    let library = pool::library_from_client(&mut c, args.library.as_deref())?;
                    print_json(
                        tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?
                            .operational_inventory(&library, "nodes", Some(&id))?,
                    );
                }
            },
            Cmd::Task { cmd } => {
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                match cmd {
                    TaskCmd::List => {
                        let libraries = if let Some(serial) = args.library.as_deref() {
                            vec![serial.to_owned()]
                        } else {
                            c.libraries()?["items"]
                                .as_array()
                                .ok_or("带库列表无效")?
                                .iter()
                                .map(|row| {
                                    row["library_serial"]
                                        .as_str()
                                        .map(str::to_owned)
                                        .ok_or("带库序列号缺失")
                                })
                                .collect::<std::result::Result<Vec<_>, _>>()?
                        };
                        let mut items = Vec::new();
                        for serial in libraries {
                            let context = client.management_context(&serial)?;
                            let namespace = context["namespace"].as_str().ok_or("namespace缺失")?;
                            let mut after = None;
                            loop {
                                let page =
                                    client.management_page(&serial, namespace, after.as_deref())?;
                                for record in page["items"].as_array().ok_or("任务清单无效")?
                                {
                                    let mut row = record.clone();
                                    row["task_id"]=serde_json::json!(tape_rs::management_task_id::ManagementTaskId::from_receipt(record)?.to_string());
                                    items.push(row);
                                }
                                after = page["next"].as_str().map(str::to_owned);
                                if after.is_none() {
                                    break;
                                }
                            }
                        }
                        print_json(serde_json::json!({"version":1,"items":items}));
                    }
                    command => {
                        let (text, item, cancel) = match command {
                            TaskCmd::Show { id, item } => (id, item, false),
                            TaskCmd::Cancel { id, item } => (id, item, true),
                            TaskCmd::List => unreachable!(),
                        };
                        if text.starts_with("batch-") {
                            let domain = args
                                .management_domain
                                .ok_or("批次任务须指定 --management-domain 和认证网关")?;
                            let result = match (cancel, item) {
                                (false, None) => client.get_move_batch(domain, &text)?,
                                (false, Some(item)) => client.get_move_item(domain, &text, item)?,
                                (true, None) => client.cancel_move_batch(domain, &text)?,
                                (true, Some(item)) => {
                                    client.cancel_move_item(domain, &text, item)?
                                }
                            };
                            print_json(result);
                            return Ok(());
                        }
                        if item.is_some() {
                            return Err("--item 只用于 MOVE 批次任务".into());
                        }
                        let id = text.parse::<tape_rs::management_task_id::ManagementTaskId>()?;
                        if args
                            .library
                            .as_ref()
                            .is_some_and(|serial| serial != &id.library)
                        {
                            return Err("任务号与显式带库不符".into());
                        }
                        let result = if cancel {
                            client.cancel_management_task_by_id(&id)?
                        } else {
                            client.management_task_by_id(&id)?
                        };
                        print_json(result.ok_or("原管理任务不存在或已超过保留窗口")?);
                    }
                }
            }
            Cmd::Admin {
                method,
                route,
                body,
            } => {
                let method = match method {
                    AdminMethod::Post => "POST",
                    AdminMethod::Patch => "PATCH",
                    AdminMethod::Delete => "DELETE",
                };
                let body = body
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or_else(|| serde_json::json!({}));
                print_json(c.admin_request(method, &route, body)?);
            }
            Cmd::Tape {
                cmd: TapeCmd::Import(command),
            } => tape_import::run(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::List { output, unit },
            } => inventory::tapes(
                &mut c,
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                args.library.as_deref(),
                args.pool.as_deref(),
                output,
                unit,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Show { barcode, output },
            } => inventory::tape(
                &mut c,
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                args.library.as_deref(),
                args.pool.as_deref(),
                &barcode,
                output,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Assign(command),
            } => lifecycle::assign(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Unassign(command),
            } => lifecycle::unassign(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Pickup(command),
            } => {
                let domain = args
                    .management_domain
                    .ok_or("取带须指定 --management-domain 和认证网关")?;
                lifecycle::pickup(
                    &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                    domain,
                    args.library.as_deref(),
                    command,
                )?;
            }
            Cmd::Tape {
                cmd: TapeCmd::Deposit(command),
            } => {
                let domain = args
                    .management_domain
                    .ok_or("放带须指定 --management-domain 和认证网关")?;
                lifecycle::deposit(
                    &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                    domain,
                    args.library.as_deref(),
                    command,
                )?;
            }
            Cmd::Tape {
                cmd: TapeCmd::Intake(command),
            } => {
                let domain = args
                    .management_domain
                    .ok_or("入库须指定 --management-domain 和认证网关")?;
                lifecycle::intake(
                    &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                    domain,
                    args.library.as_deref(),
                    command,
                )?;
            }
            Cmd::Tape {
                cmd: TapeCmd::InspectRemove(command),
            } => {
                let domain = args
                    .management_domain
                    .ok_or("核对取空须指定 --management-domain 和认证网关")?;
                lifecycle::inspect_remove(
                    &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                    domain,
                    args.library.as_deref(),
                    command,
                )?;
            }
            Cmd::Tape {
                cmd: TapeCmd::Move(command),
            } => {
                let client = tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?;
                if let Some(domain) = args.management_domain {
                    lifecycle::move_batch(
                        &client,
                        domain,
                        args.library.as_deref(),
                        args.pool.as_deref(),
                        command,
                    )?;
                } else {
                    lifecycle::move_tape(
                        &client,
                        &mut c,
                        args.library.as_deref(),
                        args.pool.as_deref(),
                        command,
                    )?;
                }
            }
            Cmd::Tape {
                cmd: TapeCmd::Offline(command),
            } => lifecycle::offline(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Online(command),
            } => lifecycle::online(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Set(command),
            } => lifecycle::set(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Validate(command),
            } => lifecycle::validate(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Tape {
                cmd: TapeCmd::Reclaim(command),
            } => lifecycle::reclaim(
                &tape_rs::client::fdb::FdbClient::new(args.endpoints.clone())?,
                &mut c,
                args.library.as_deref(),
                args.pool.as_deref(),
                command,
            )?,
            Cmd::Cluster => {
                let mut failed = false;
                for e in &args.endpoints {
                    match c.node_status(e) {
                        Ok(j) => println!("{}  {}", e, j),
                        Err(err) => {
                            failed = true;
                            eprintln!("{}  查询失败: {}", e, err);
                        }
                    }
                }
                if failed {
                    return Err("部分节点的集群状态查询失败".into());
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = r {
        eprintln!("错误: {}", e);
        std::process::exit(1);
    }
}

fn print_json(value: serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(&value).unwrap());
}

#[cfg(test)]
mod inventory_cli_tests {
    use super::*;

    #[test]
    fn library_handoff_uses_release_and_acquire_commands() {
        let id = "11111111-1111-4111-8111-111111111111";
        for command in ["release", "acquire", "unload", "load"] {
            let mut args = vec![
                "ltfsctl",
                "-e",
                "localhost:1",
                "library",
                command,
                "--namespace",
                id,
                "--operation",
                id,
            ];
            if matches!(command, "acquire" | "load") {
                args.extend(["--release", id]);
            }
            assert_eq!(
                Args::try_parse_from(args).is_ok(),
                matches!(command, "release" | "acquire")
            );
        }
    }

    #[test]
    fn control_page_size_is_rejected_during_argument_parsing() {
        assert!(
            Args::try_parse_from([
                "ltfsctl",
                "-e",
                "localhost:1",
                "fdb",
                "control",
                "list",
                "--limit",
                "100"
            ])
            .is_ok()
        );
        assert!(
            Args::try_parse_from([
                "ltfsctl",
                "-e",
                "localhost:1",
                "fdb",
                "control",
                "list",
                "--limit",
                "10"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from(["ltfsctl", "-e", "localhost:1", "list", "--pending"]).is_err()
        );
    }

    #[test]
    fn management_cli_has_one_hierarchy_without_nodegroups_or_sync_import() {
        for old in [
            vec!["nodegroup", "list"],
            vec!["fdb", "nodegroup", "list"],
            vec!["fdb", "pool", "list"],
            vec!["fdb", "tape", "import", "TAPE00L8"],
            vec!["tape", "import", "TAPE00L8", "--async"],
            vec!["tape", "validate", "TAPE00L8", "--full-read"],
            vec!["tape", "objects", "TAPE00L8"],
            vec!["tape", "reconcile", "TAPE00L8"],
            vec!["tape", "blacklist", "TAPE00L8", "reason"],
        ] {
            let mut args = vec!["ltfsctl", "-e", "127.0.0.1:7401"];
            args.extend(old);
            assert!(Args::try_parse_from(args).is_err());
        }
        for command in [
            vec!["library", "rescan", "-l", "LIB"],
            vec![
                "tape", "assign", "TAPE00L8", "-l", "LIB", "-p", "archive", "--yes",
            ],
            vec!["tape", "validate", "TAPE00L8", "-l", "LIB", "-p", "archive"],
            vec!["tape", "unassign", "TAPE00L8", "-l", "LIB", "-p", "archive"],
            vec!["tape", "move", "TAPE00L8", "-l", "LIB", "-L", "ieslot"],
            vec![
                "tape", "move", "TAPE00L8", "-l", "LIB", "-L", "ieslot", "--async",
            ],
            vec!["tape", "move", "--request", "original.json"],
            vec![
                "tape",
                "offline",
                "TAPE00L8",
                "TAPE01L8",
                "-o",
                "maintenance",
            ],
            vec!["tape", "offline", "--request", "original.json"],
            vec!["tape", "online", "TAPE00L8", "-l", "LIB", "-p", "archive"],
            vec![
                "tape",
                "set",
                "TAPE00L8",
                "--patch",
                "{\"blacklisted\":true}",
            ],
            vec!["pool", "create", "archive", "-l", "LIB"],
            vec!["pool", "list", "-l", "LIB", "--json"],
            vec!["pool", "show", "archive", "-l", "LIB"],
            vec!["pool", "delete", "archive", "-l", "LIB"],
        ] {
            let mut args = vec!["ltfsctl", "-e", "127.0.0.1:7401"];
            args.extend(command);
            assert!(Args::try_parse_from(args).is_ok());
        }
    }

    #[test]
    fn ee_inventory_options_accept_library_after_the_action() {
        for command in [
            vec!["library", "list", "--json"],
            vec!["library", "show", "SERIAL", "-a", "serial"],
            vec![
                "tape",
                "list",
                "-l",
                "SERIAL",
                "--unit",
                "binary",
                "--no-header",
            ],
            vec![
                "tape", "show", "TAPE00L8", "-l", "SERIAL", "-a", "poolname", "--jsonpp",
            ],
            vec![
                "tape",
                "import",
                "TAPE00L8",
                "TAPE01L8",
                "-l",
                "SERIAL",
                "-p",
                "POOL",
                "-P",
                "/incoming",
                "-R",
            ],
        ] {
            let mut args = vec!["ltfsctl", "-e", "127.0.0.1:7401"];
            args.extend(command);
            assert!(Args::try_parse_from(args).is_ok());
        }
    }
}
