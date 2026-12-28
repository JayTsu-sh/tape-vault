//! 显式门控的物理带库 / Holo 实验室在线发现与动态纳管验收测试入口。
//!
//! 本文件中的真实硬件/实验室验收测试均标记 `#[ignore]` 且额外要求环境变量
//! `TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1`，绝不进入默认 `cargo test`；
//! 纯 JSON 响应解析辅助函数的单元测试不接触硬件，随默认 `cargo test` 执行。
//!
//! ## 环境区分（Holo 与物理带库分开报告）
//! - `TAPE_RS_LAB_KIND=physical` 或 `TAPE_RS_LAB_KIND=holo`（必填，写入验收报告）
//!
//! ## 用例 1：本机只读 `/dev/sg*` + DVCID + PR 发现（不修改任何设备、预留或目录状态）
//! 所需设备状态：本机可见至少一台未纳管且未被其他 `ltfsd` 加锁的物理/Holo 机械手及其驱动器。
//! 环境变量：
//! - `TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1`
//! - `TAPE_RS_LAB_KIND=physical|holo`
//! - `TAPE_RS_LAB_CHANGER_SERIAL=<机械手 VPD 0x80 序列号>`
//! - `TAPE_RS_LAB_DRIVE_SERIALS=<可选，额外核对的预期序列号，始终要求全部 DVCID 驱动器本机 PR 读回>`
//! - `TAPE_RS_LAB_EXPECT_PR_CLEAR=<可选，1 表示断言所有目标设备 PR 为空>`
//!
//! 运行示例：
//! ```bash
//! TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1 \
//! TAPE_RS_LAB_KIND=physical \
//! TAPE_RS_LAB_CHANGER_SERIAL=55L3A78011W9LL01 \
//! cargo test --test online_onboarding_hardware_acceptance \
//!   hardware_readonly_sg_dvcid_and_pr_discovery -- --ignored --nocapture
//! ```
//!
//! ## 用例 2：0 库启动、在线纳管与重启持久性（有状态操作，需授权实验室环境）
//! 所需集群状态：
//! - 已按新契约启动 0 库状态的 `ltfsd` 集群（无 `--libraries-config`）；
//! - 目标机械手及全部关联驱动器无外部 PR 占用（可纳管）。
//!
//! 环境变量：
//! - `TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1`
//! - `TAPE_RS_LAB_KIND=physical|holo`
//! - `TAPE_RS_LAB_FDB_CLUSTER=<上述 ltfsd 实际使用的隔离 FDB cluster 文件，必填，只读核对含隔离登记的清单>`
//! - `TAPE_RS_LAB_ENDPOINTS=<逗号分隔的 HTTP 节点地址，如 10.10.2.71:7401,10.10.2.72:7401,10.10.2.73:7401>`
//! - `TAPE_RS_LAB_CHANGER_SERIAL=<目标机械手序列号>`
//! - `TAPE_RS_LAB_CHANGER_PORT=<可选，FC 多路径消歧 WWPN>`
//! - `TAPE_RS_LAB_LIBRARY_NAME=<可选，显示名称>`
//! - `TAPE_RS_LAB_RESTART_CMD=<可选，用于自动重启集群并验证重启后 FDB 持久恢复的命令>`
//! - `TAPE_RS_LAB_RESTART_ENDPOINTS=<可选，预期重启的节点地址，默认全部 HTTP 节点>`
//! - `TAPE_RS_LAB_INSTANCE_PROBE=<启用重启验收时必填，只读实例取证程序的路径>`
//!   程序按参数接收本次要重启的各节点地址，输出 JSON，例如
//!   `{"10.10.2.71:7401":{"node_id":1,"instance":"当前 ltfsd 的 systemd InvocationID"}}`。
//!   `instance` 应来自目标节点上正在服务的进程，每次进程启动时变化。

use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "fdb")]
use std::path::PathBuf;
#[cfg(feature = "fdb")]
use std::time::{Duration, Instant};

use serde_json::json;
#[cfg(feature = "fdb")]
use tape_rs::client::Client;
use tape_rs::client::fdb::FdbClient;
#[cfg(feature = "fdb")]
use tape_rs::client::fdb::LibraryOnboardOptions;
use tape_rs::daemon::discovery::{DiscoveryFilter, NodeDeviceDiscovery, SgNodeDiscovery};

fn library_inventory_contains(
    payload: &serde_json::Value,
    changer_serial: &str,
) -> Result<bool, String> {
    Ok(library_inventory_serials(payload)?.contains(&changer_serial))
}

fn library_inventory_serials(payload: &serde_json::Value) -> Result<Vec<&str>, String> {
    let items = payload
        .get("items")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("/admin/libraries 应返回 items 数组，实际为：{payload}"))?;
    items
        .iter()
        .map(|item| {
            item.get("library_serial")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("/admin/libraries 条目缺少有效的 library_serial：{item}"))
        })
        .collect()
}

fn require_zero_libraries(payload: &serde_json::Value) -> Result<(), String> {
    let serials = library_inventory_serials(payload)?;
    if !serials.is_empty() {
        return Err(format!(
            "零库验收要求初始带库清单为空，已有带库 {}",
            serials.join("、")
        ));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
async fn check_zero_library_start(
    before: &serde_json::Value,
    catalog: &tape_rs::managed_catalog::ManagedCatalog,
) -> Result<(), String> {
    require_zero_libraries(before)?;
    // 活动路由会排除设备型号不完整的登记，但这些登记仍占用设备。
    let managed = catalog
        .list_managed_libraries()
        .await
        .map_err(|error| format!("核对 FDB 受管清单失败：{error}"))?;
    if let Some(first) = managed.first() {
        return Err(format!(
            "零库验收要求 FDB 受管清单为空，已有带库 {}",
            first.changer_serial
        ));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
fn boot_fdb_once() {
    static BOOT: std::sync::Once = std::sync::Once::new();
    BOOT.call_once(|| {
        // FDB 网络每进程只能启动一次，供同一进程内的验收测试共用。
        std::mem::forget(unsafe { foundationdb::boot() });
    });
}

fn runtime_recovered(
    view: &serde_json::Value,
    previous_inventory: &str,
    owner_ready: impl FnOnce() -> bool,
) -> bool {
    let library = &view["library"];
    library["local_attached"] == true
        && library["active_node"].as_u64().is_some_and(|node| node > 0)
        && library["inventory_observation"]["owner_matches_current"] == true
        && library["inventory_observation"]["observed_at"]
            .as_str()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
            .zip(chrono::DateTime::parse_from_rfc3339(previous_inventory).ok())
            .is_some_and(|(current, previous)| current > previous)
        && owner_ready()
}

#[derive(PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NodeInstance {
    node_id: u8,
    instance: String,
}

fn parse_node_instances(
    stdout: &[u8],
    endpoints: &[String],
) -> Result<BTreeMap<String, NodeInstance>, String> {
    let evidence: BTreeMap<String, NodeInstance> = serde_json::from_slice(stdout)
        .map_err(|error| format!("重启所需进程证据格式无效：{error}"))?;
    let ids: BTreeSet<_> = evidence.values().map(|sample| sample.node_id).collect();
    if ids.len() != endpoints.len()
        || ids.contains(&0)
        || evidence.len() != endpoints.len()
        || endpoints
            .iter()
            .any(|endpoint| !evidence.contains_key(endpoint))
        || evidence.values().any(|sample| {
            sample.instance.is_empty()
                || sample.instance.len() > 128
                || sample.instance.trim() != sample.instance
                || sample.instance.chars().any(char::is_control)
        })
    {
        return Err("重启证据须覆盖全部指定节点，每个节点有唯一 node_id 和有效进程实例标识".into());
    }
    Ok(evidence)
}

fn all_nodes_restarted(
    before: &BTreeMap<String, NodeInstance>,
    after: &BTreeMap<String, NodeInstance>,
) -> bool {
    !before.is_empty()
        && before.len() == after.len()
        && before.iter().all(|(endpoint, previous)| {
            after.get(endpoint).is_some_and(|current| {
                current.node_id == previous.node_id && current.instance != previous.instance
            })
        })
}

#[cfg(feature = "fdb")]
fn read_node_instances(
    program: &std::path::Path,
    endpoints: &[String],
) -> Result<BTreeMap<String, NodeInstance>, String> {
    let output = std::process::Command::new(program)
        .args(endpoints)
        .output()
        .map_err(|error| format!("执行 TAPE_RS_LAB_INSTANCE_PROBE 失败：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "TAPE_RS_LAB_INSTANCE_PROBE 退出失败：{}",
            output.status
        ));
    }
    parse_node_instances(&output.stdout, endpoints)
}

fn validate_drive_pr(
    observations: &[tape_rs::daemon::discovery::DiscoveredDrive],
    dvcid: &BTreeSet<&str>,
    expected: &BTreeSet<String>,
    require_clear: bool,
) -> Result<(), String> {
    for drive in expected {
        if !dvcid.contains(drive.as_str()) {
            return Err(format!("预期驱动器 {drive} 未出现在机械手的 DVCID 列表中"));
        }
    }
    let mut failures = Vec::new();
    for &drive in dvcid {
        match observations.iter().find(|entry| entry.serial == drive) {
            None => failures.push(format!("驱动器 {drive} 未在本机可见")),
            Some(entry) => {
                if let Err(error) = validate_pr(&entry.pr, require_clear) {
                    failures.push(format!("驱动器 {drive} {error}"));
                }
            }
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("；"));
    }
    Ok(())
}

fn validate_pr(
    pr: &tape_rs::daemon::discovery::PrObservation,
    require_clear: bool,
) -> Result<(), String> {
    if let Some(error) = &pr.error {
        return Err(format!("PR IN 检测失败：{error}"));
    }
    if pr.probe_skipped || pr.pr_unsupported || pr.generation.is_none() {
        return Err("缺少有效 PR IN 读回证据".into());
    }
    if require_clear && !pr.is_clear() {
        return Err("PR 未确认清空".into());
    }
    Ok(())
}

fn require_lab_gate() -> String {
    assert_eq!(
        std::env::var("TAPE_RS_LAB_ONBOARD_ACCEPTANCE").as_deref(),
        Ok("1"),
        "必须显式设置 TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1 才能运行硬件/实验室验收测试"
    );
    let kind = std::env::var("TAPE_RS_LAB_KIND")
        .expect("必须设置 TAPE_RS_LAB_KIND=physical 或 TAPE_RS_LAB_KIND=holo 以分开报告结果");
    assert!(
        matches!(kind.as_str(), "physical" | "holo"),
        "TAPE_RS_LAB_KIND 仅允许 physical 或 holo，当前为 {kind}"
    );
    kind
}

#[test]
#[ignore = "需真实 /dev/sg*（物理带库或 Holo 实验室）及 TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1；纯只读发现，不改设备或 PR"]
fn hardware_readonly_sg_dvcid_and_pr_discovery() {
    let lab_kind = require_lab_gate();
    let expected_changer =
        std::env::var("TAPE_RS_LAB_CHANGER_SERIAL").expect("须设置 TAPE_RS_LAB_CHANGER_SERIAL");
    let expected_drives: BTreeSet<String> = std::env::var("TAPE_RS_LAB_DRIVE_SERIALS")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let expect_pr_clear = std::env::var("TAPE_RS_LAB_EXPECT_PR_CLEAR").as_deref() == Ok("1");

    let discovery = SgNodeDiscovery::new();
    let report = discovery
        .discover(&DiscoveryFilter::default())
        .expect("本机 /dev/sg* 只读发现应成功执行");

    let changer = report
        .changers
        .iter()
        .find(|c| c.serial == expected_changer)
        .unwrap_or_else(|| {
            panic!(
                "未在 /dev/sg* 只读发现中找到目标机械手 {expected_changer}，实际发现：{:?}",
                report
                    .changers
                    .iter()
                    .map(|c| &c.serial)
                    .collect::<Vec<_>>()
            )
        });

    assert!(
        changer.dvcid_error.is_none(),
        "机械手 {expected_changer} DVCID 只读查询失败：{:?}",
        changer.dvcid_error
    );
    assert!(
        !changer.dvcid_drive_serials.is_empty(),
        "机械手 {expected_changer} DVCID 关联驱动器列表为空"
    );
    validate_pr(&changer.pr, expect_pr_clear)
        .unwrap_or_else(|error| panic!("机械手 {expected_changer} {error}"));

    let dvcid_set: BTreeSet<&str> = changer
        .dvcid_drive_serials
        .iter()
        .map(String::as_str)
        .collect();
    validate_drive_pr(
        &report.drives,
        &dvcid_set,
        &expected_drives,
        expect_pr_clear,
    )
    .expect("驱动器 PR 只读检测失败");

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "lab_kind": lab_kind,
            "test": "hardware_readonly_sg_dvcid_and_pr_discovery",
            "changer_serial": changer.serial,
            "fc_target_ports": changer.fc_target_ports,
            "multipath_ambiguous": changer.multipath_ambiguous,
            "dvcid_drive_serials": changer.dvcid_drive_serials,
            "changer_pr": changer.pr,
            "drive_pr": report.drives.iter().filter(|drive| dvcid_set.contains(drive.serial.as_str()))
                .map(|drive| (&drive.serial, &drive.pr)).collect::<BTreeMap<_,_>>(),
            "visible_drives": report.drives.len(),
            "warnings": report.warnings,
        }))
        .unwrap()
    );
}

#[test]
#[cfg(feature = "fdb")]
#[ignore = "有状态硬件/实验室验收：验证 0 库启动集群在线纳管与重启持久性，须显式设置 TAPE_RS_LAB_ONBOARD_ACCEPTANCE=1"]
fn hardware_zero_library_online_onboard_and_restart_durability() {
    let lab_kind = require_lab_gate();
    let endpoints: Vec<String> = std::env::var("TAPE_RS_LAB_ENDPOINTS")
        .expect("须设置 TAPE_RS_LAB_ENDPOINTS")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert!(!endpoints.is_empty(), "TAPE_RS_LAB_ENDPOINTS 不能为空");
    let restart = std::env::var("TAPE_RS_LAB_RESTART_CMD")
        .ok()
        .map(|command| {
            let program =
                PathBuf::from(std::env::var_os("TAPE_RS_LAB_INSTANCE_PROBE").expect(
                    "设置重启命令时须提供 TAPE_RS_LAB_INSTANCE_PROBE，以逐节点证明进程已重启",
                ));
            assert!(
                program.is_file(),
                "TAPE_RS_LAB_INSTANCE_PROBE 须指向取证程序文件"
            );
            let selected: Vec<_> = std::env::var("TAPE_RS_LAB_RESTART_ENDPOINTS")
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|endpoint| !endpoint.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_else(|_| endpoints.clone());
            assert!(
                !selected.is_empty()
                    && selected.iter().all(|endpoint| endpoints.contains(endpoint))
                    && selected.iter().collect::<BTreeSet<_>>().len() == selected.len(),
                "重启节点须是 TAPE_RS_LAB_ENDPOINTS 中不重复的地址"
            );
            (command, program, selected)
        });
    let changer_serial =
        std::env::var("TAPE_RS_LAB_CHANGER_SERIAL").expect("须设置 TAPE_RS_LAB_CHANGER_SERIAL");
    let changer_port = std::env::var("TAPE_RS_LAB_CHANGER_PORT").ok();
    let library_name = std::env::var("TAPE_RS_LAB_LIBRARY_NAME").ok();

    let mut client = Client::new(endpoints.clone());
    let fdb_client = FdbClient::new(endpoints.clone()).expect("构造 FdbClient 失败");

    // 验收前置检查必须在创建并提交纳管请求以及执行重启命令之前完成。
    let before = client.libraries().expect("查询初始 /admin/libraries 失败");
    let file = std::env::var("TAPE_RS_LAB_FDB_CLUSTER")
        .expect("须设置目标 ltfsd 使用的 TAPE_RS_LAB_FDB_CLUSTER");
    assert!(
        std::path::Path::new(&file).is_file(),
        "须提供有效的隔离 FDB cluster 文件"
    );
    boot_fdb_once();
    let catalog = tape_rs::managed_catalog::ManagedCatalog::open(Some(&file))
        .expect("打开隔离 FDB 受管清单失败");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(check_zero_library_start(&before, &catalog))
        .unwrap_or_else(|reason| panic!("{reason}"));

    // 2. 跨节点只读发现，确认目标候选带库可纳管
    let discovered = client
        .discover_libraries()
        .expect("调用 GET /admin/libraries/discover 失败");
    let discovery = serde_json::from_value(discovered).expect("发现响应格式无效");
    let port = changer_port
        .as_deref()
        .map(tape_rs::scsi::inquiry::normalize_fc_target_port)
        .transpose()
        .expect("TAPE_RS_LAB_CHANGER_PORT 无效");
    tape_rs::daemon::http::onboard::validate_preflight(
        &discovery,
        &changer_serial,
        port.as_deref(),
    )
    .expect("目标带库未通过只读纳管预检");

    // 3. 按机械手序列号提交幂等在线纳管。
    let initial_receipt = fdb_client
        .onboard_library(
            &changer_serial,
            LibraryOnboardOptions {
                name: library_name,
                changer_target_port: changer_port,
                auto_resume: None,
            },
        )
        .expect("提交在线纳管失败");
    let namespace = initial_receipt["namespace"]
        .as_str()
        .expect("纳管回执缺少目录 UUID")
        .to_owned();

    // 4. 轮询直到终态 online
    let deadline = Instant::now() + Duration::from_secs(180);
    let final_receipt = loop {
        let receipt = fdb_client
            .onboard_library_status(&changer_serial)
            .expect("查询纳管状态失败")
            .expect("纳管记录应已持久化");
        match receipt["phase"].as_str() {
            Some("online") => break receipt,
            Some("blocked") => panic!("在线纳管进入 blocked 状态：{receipt}"),
            _ if Instant::now() >= deadline => {
                panic!("等待在线纳管达到 online 超时，最后状态：{receipt}")
            }
            _ => std::thread::sleep(Duration::from_secs(2)),
        }
    };

    // 5. 确认热纳管后 /admin/libraries 立即包含该带库
    let after = client
        .libraries()
        .expect("纳管后查询 /admin/libraries 失败");
    assert!(
        library_inventory_contains(&after, &changer_serial)
            .expect("纳管后 /admin/libraries 响应格式无效"),
        "纳管完成后 /admin/libraries 未出现 {changer_serial}：{after}"
    );

    // 6. 可选：执行实验室重启命令并验证重启后无需静态配置即可从 FDB 持久恢复
    let mut restart_verified = false;
    if let Some((restart_cmd, instance_probe, restart_endpoints)) = restart {
        let clients: Vec<_> = restart_endpoints
            .iter()
            .map(|endpoint| {
                FdbClient::new([endpoint.clone()])
                    .expect("重启验收节点地址无效")
                    .with_timeouts(Duration::ZERO, Duration::from_secs(6))
            })
            .collect();
        let previous_inventory = fdb_client
            .library(&changer_serial, &namespace)
            .expect("重启前无法读取目标带库库存")["library"]["inventory_observation"]["observed_at"]
            .as_str()
            .expect("重启前缺少库存时间")
            .to_owned();
        let original_instances = read_node_instances(&instance_probe, &restart_endpoints)
            .unwrap_or_else(|error| panic!("重启前无法核验目标节点实例：{error}"));
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(&restart_cmd)
            .status()
            .expect("执行 TAPE_RS_LAB_RESTART_CMD 失败");
        assert!(
            status.success(),
            "TAPE_RS_LAB_RESTART_CMD 退出失败：{status}"
        );
        let restart_deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let current_instances = read_node_instances(&instance_probe, &restart_endpoints);
            let instances_changed = current_instances
                .as_ref()
                .map(|current| all_nodes_restarted(&original_instances, current));
            let runtime_ready = clients.iter().all(|client| {
                client
                    .onboard_library_status(&changer_serial)
                    .is_ok_and(|receipt| {
                        receipt.is_some_and(|receipt| {
                            receipt["namespace"] == namespace
                                && receipt["changer_serial"] == changer_serial
                                && receipt["phase"] == "online"
                        })
                    })
                    && client
                        .library(&changer_serial, &namespace)
                        .is_ok_and(|view| {
                            runtime_recovered(&view, &previous_inventory, || {
                                client.require_library_owner_ready(&changer_serial).is_ok()
                            })
                        })
            });
            if matches!(instances_changed, Ok(true))
                && runtime_ready
                && read_node_instances(&instance_probe, &restart_endpoints).is_ok_and(|after| {
                    current_instances
                        .as_ref()
                        .is_ok_and(|before| *before == after)
                })
            {
                restart_verified = true;
                break;
            }
            assert!(
                Instant::now() < restart_deadline,
                "带库 {changer_serial} 重启验收超时，全部目标节点实例已变化：{instances_changed:?}，库存已更新且运行时已恢复：{runtime_ready}"
            );
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "lab_kind": lab_kind,
            "test": "hardware_zero_library_online_onboard_and_restart_durability",
            "changer_serial": changer_serial,
            "namespace": namespace,
            "initial_phase": initial_receipt["phase"],
            "final_phase": final_receipt["phase"],
            "restart_verified": restart_verified,
        }))
        .unwrap()
    );
}

#[test]
fn persisted_registration_and_inventory_cannot_pass_restart_without_runtime() {
    let mut view = json!({"library": {
        "active_node": 1, "local_attached": false,
        "inventory_observation": {"observed_at": "2026-12-17T10:00:01Z", "owner_matches_current": true}
    }});
    assert!(!runtime_recovered(&view, "2026-12-17T10:00:00Z", || true));
    view["library"]["local_attached"] = json!(true);
    assert!(!runtime_recovered(&view, "2026-12-17T10:00:01Z", || true));
    assert!(runtime_recovered(&view, "2026-12-17T10:00:00Z", || true));
}

#[test]
fn successful_command_and_fresh_inventory_do_not_prove_restart_of_every_node() {
    let endpoints = vec!["a:7401".to_owned(), "b:7401".to_owned()];
    let parse = |value: serde_json::Value| {
        parse_node_instances(&serde_json::to_vec(&value).unwrap(), &endpoints).unwrap()
    };
    let snapshot = |a, b| {
        json!({
            "a:7401": {"node_id": 1, "instance": a},
            "b:7401": {"node_id": 2, "instance": b},
        })
    };
    let original = parse(snapshot("instance-a", "instance-b"));
    let view = json!({"library": {
        "active_node": 1, "local_attached": true,
        "inventory_observation": {"observed_at": "2026-12-17T10:00:31Z", "owner_matches_current": true}
    }});
    let command = std::process::Command::new("true").status().unwrap();
    assert!(command.success());
    assert!(runtime_recovered(&view, "2026-12-17T10:00:00Z", || true));
    assert!(!all_nodes_restarted(
        &original,
        &parse(snapshot("instance-a", "instance-b"))
    ));
    assert!(!all_nodes_restarted(
        &original,
        &parse(snapshot("new-a", "instance-b"))
    ));
    assert!(all_nodes_restarted(
        &original,
        &parse(snapshot("new-a", "new-b"))
    ));
    let aliases =
        br#"{"a:7401":{"node_id":1,"instance":"new-a"},"b:7401":{"node_id":1,"instance":"new-b"}}"#;
    assert!(parse_node_instances(aliases, &endpoints).is_err());
}

#[test]
fn changed_process_and_fresh_changer_inventory_require_a_serving_drive() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Duration;

    let endpoints = vec!["lab:7401".to_owned()];
    let before = parse_node_instances(
        br#"{"lab:7401":{"node_id":1,"instance":"old"}}"#,
        &endpoints,
    )
    .unwrap();
    let after = parse_node_instances(
        br#"{"lab:7401":{"node_id":1,"instance":"new"}}"#,
        &endpoints,
    )
    .unwrap();
    let view = json!({"library": {
        "active_node": 1, "local_attached": true,
        "inventory_observation": {"observed_at": "2026-12-17T10:00:31Z", "owner_matches_current": true}
    }});
    assert!(all_nodes_restarted(&before, &after));
    for (status, value, expected) in [
        (
            503,
            json!({"ready": false, "detail": "带库当前没有可服务驱动器"}),
            false,
        ),
        (
            200,
            json!({"ready": true, "mode": "fdb-metadata-readonly"}),
            false,
        ),
        (
            200,
            json!({"ready": true, "mode": "fdb-owner-writable"}),
            true,
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /readyz?library=CH-01 HTTP/1.1\r\n");
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            let body = value.to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let client = FdbClient::new([address.to_string()])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_secs(2));
        assert_eq!(
            runtime_recovered(&view, "2026-12-17T10:00:00Z", || client
                .require_library_owner_ready("CH-01")
                .is_ok()),
            expected
        );
        sender.join().unwrap();
    }
}

#[test]
fn zero_library_acceptance_rejects_existing_library_even_with_different_target() {
    let occupied = json!({"items": [{"library_serial": "LIB-A"}]});
    assert_eq!(library_inventory_contains(&occupied, "LIB-B"), Ok(false));
    let error = require_zero_libraries(&occupied).unwrap_err();
    assert!(error.contains("LIB-A"), "{error}");
    assert!(require_zero_libraries(&json!({"items": []})).is_ok());
}

#[test]
fn library_inventory_contains_handles_empty_items() {
    let empty = json!({ "items": [] });
    assert_eq!(library_inventory_contains(&empty, "CH-01"), Ok(false));
}

#[test]
fn library_inventory_contains_matches_single_library_response() {
    let payload = json!({
        "items": [
            {
                "name": "lab-ts4300",
                "model": "3573-TL",
                "library_serial": "55L3A78011W9LL01",
                "active_node": 1
            }
        ]
    });
    assert_eq!(
        library_inventory_contains(&payload, "55L3A78011W9LL01"),
        Ok(true)
    );
    assert_eq!(
        library_inventory_contains(&payload, "OTHER-SERIAL"),
        Ok(false)
    );
}

#[test]
fn library_inventory_contains_rejects_wrong_json_shapes() {
    let cluster_shape = json!({
        "libraries": [{ "changer_serial": "55L3A78011W9LL01" }]
    });
    assert!(library_inventory_contains(&cluster_shape, "55L3A78011W9LL01").is_err());

    let missing_serial = json!({ "items": [{ "name": "no-serial" }] });
    assert!(library_inventory_contains(&missing_serial, "55L3A78011W9LL01").is_err());
}

#[cfg(feature = "onboarding-test-fixtures")]
#[test]
fn clear_pr_requires_every_dvcid_drive_without_an_explicit_inventory() {
    use tape_rs::daemon::discovery::SimTopology;
    use tape_rs::scsi::reservation::{self, ReservationKey};
    let library = tape_rs::scsi::onboarding_test_fixture::SimLibrary::new(2, 1, 1);
    let topology = SimTopology::new();
    topology.attach_changer(1, "/dev/sg1", &library, 1, None);
    topology.attach_drive(1, "/dev/sg2", &library, 0, 1, None);
    topology.attach_drive(1, "/dev/sg3", &library, 1, 1, None);
    let occupied = library.drive_as(1, 9);
    let key = ReservationKey::new(9, 1);
    reservation::fence(&occupied, key).unwrap();
    let report = topology
        .discovery_for(1)
        .discover(&DiscoveryFilter::default())
        .unwrap();
    let dvcid = report.changers[0]
        .dvcid_drive_serials
        .iter()
        .map(String::as_str)
        .collect();
    validate_drive_pr(&report.drives, &dvcid, &BTreeSet::new(), false).unwrap();
    let mut incomplete = report.drives.clone();
    incomplete[0].pr = tape_rs::daemon::discovery::PrObservation::unsupported();
    assert!(validate_drive_pr(&incomplete, &dvcid, &BTreeSet::new(), false).is_err());
    incomplete[0].pr = tape_rs::daemon::discovery::PrObservation::probe_error("故障注入");
    assert!(validate_drive_pr(&incomplete, &dvcid, &BTreeSet::new(), false).is_err());
    let result = validate_drive_pr(&report.drives, &dvcid, &BTreeSet::new(), true);
    assert!(result.unwrap_err().contains("SIMDRV0001"));
    reservation::release_and_unregister(&occupied, key).unwrap();
    let report = topology
        .discovery_for(1)
        .discover(&DiscoveryFilter::default())
        .unwrap();
    assert!(validate_drive_pr(&report.drives, &dvcid, &BTreeSet::new(), true).is_ok());
}

#[test]
fn default_pr_checks_need_drive_evidence() {
    let error =
        validate_drive_pr(&[], &BTreeSet::from(["D1"]), &BTreeSet::new(), false).unwrap_err();
    assert!(error.contains("D1"));
}

#[cfg(all(feature = "fdb", feature = "onboarding-test-fixtures"))]
#[tokio::test]
#[ignore = "需要空白隔离 FDB_TEST_CLUSTER，不打开真实设备"]
async fn isolated_registration_stops_zero_library_acceptance() {
    use tape_rs::managed_catalog::{LibraryOnboardInput, ManagedCatalog};
    use uuid::Uuid;
    let file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb_once();
    let catalog = ManagedCatalog::open(Some(&file)).unwrap();
    let before = json!({"items":[]});
    check_zero_library_start(&before, &catalog).await.unwrap();
    let serial = Uuid::new_v4().to_string();
    catalog
        .admit_library_onboard(LibraryOnboardInput {
            namespace: Uuid::new_v4(),
            changer_serial: serial.clone(),
            drive_serials: vec![format!("D-{serial}")],
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            auto_resume: None,
        })
        .await
        .unwrap();
    // 仅在隔离测试库内模拟旧格式登记缺失设备型号。
    let db = foundationdb::Database::new(Some(&file)).unwrap();
    let tr = db.create_trx().unwrap();
    let mut key = b"tape-rs/catalog/22/\x84/L/".to_vec();
    key.extend_from_slice(serial.as_bytes());
    key.extend_from_slice(&[0, 0]);
    let raw = tr.get(&key, false).await.unwrap().unwrap();
    let mut entry: serde_json::Value = serde_json::from_slice(&raw).unwrap();
    entry["device_models"] = json!({});
    tr.set(&key, &serde_json::to_vec(&entry).unwrap());
    tr.commit().await.unwrap();
    assert!(
        catalog
            .list_active_managed_libraries()
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(catalog.list_managed_libraries().await.unwrap().len(), 1);
    let result = check_zero_library_start(&before, &catalog).await;
    assert!(result.unwrap_err().contains(&serial));
}
