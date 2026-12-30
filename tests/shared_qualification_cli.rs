#![cfg(feature = "fdb")]

use serde_json::{Value, json};
use std::process::Command;

#[test]
#[ignore = "需要独立 FDB_TEST_CLUSTER，测试资格登记与撤销"]
fn extend_shared_preserves_reviewed_paged_qualification() {
    let cluster = std::env::var_os("FDB_TEST_CLUSTER").unwrap();
    let volume = uuid::Uuid::new_v4().to_string();
    let path = std::env::temp_dir().join(format!("qualification-{volume}.json"));
    let run = |action: &str, record: Option<&Value>, success: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_drive-write-qualification"));
        command.arg("--cluster-file").arg(&cluster).arg(action);
        if let Some(record) = record {
            std::fs::write(&path, serde_json::to_vec(record).unwrap()).unwrap();
            command.arg("--evidence").arg(&path);
        } else {
            command.args(["SIM-LIB", "SIM-DRIVE", &volume]);
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.success(), success, "{action}: {output:?}");
        output.stdout
    };
    let show = || serde_json::from_slice::<Value>(&run("show", None, true)).unwrap();
    let paged = json!({
        "scope": {
            "library_serial": "SIM-LIB", "drive_serial": "SIM-DRIVE",
            "vendor": "SIM", "product": "TEST", "firmware": "A001",
            "volume_uuid": volume, "format_time": "2026-01-01T00:00:00Z",
            "profile": "ltfs-fixed-512k-paged-shared-v1"
        },
        "paged_fixed": {"report_sha256": "1".repeat(64), "ltfs_report_sha256": null},
        "shared_records": null
    });
    let mut extended = paged.clone();
    extended["shared_records"] = json!({
        "report_sha256": "2".repeat(64), "ltfs_report_sha256": "3".repeat(64)
    });

    run("record", Some(&paged), true);
    // Valid JSON padded past the evidence limit must never change admission.
    let mut padded = vec![b' '; 64 * 1024];
    serde_json::to_writer(&mut padded, &extended).unwrap();
    std::fs::write(&path, padded).unwrap();
    for action in ["extend-shared", "record"] {
        let output = Command::new(env!("CARGO_BIN_EXE_drive-write-qualification"))
            .arg("--cluster-file")
            .arg(&cluster)
            .args([action, "--evidence"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("验收证据文件过大"));
        assert_eq!(show(), paged);
    }
    for (field, value) in [
        ("/scope/firmware", json!("A002")),
        ("/scope/format_time", json!("2026-02-01T00:00:00Z")),
        ("/paged_fixed/report_sha256", json!("4".repeat(64))),
        ("/paged_fixed/ltfs_report_sha256", json!("5".repeat(64))),
        ("/paged_fixed", Value::Null),
        ("/shared_records", Value::Null),
        ("/shared_records/ltfs_report_sha256", Value::Null),
        ("/shared_records/report_sha256", json!("0".repeat(64))),
    ] {
        let mut changed = extended.clone();
        *changed.pointer_mut(field).unwrap() = value;
        run("extend-shared", Some(&changed), false);
        assert_eq!(show(), paged, "{field}");
    }
    run("extend-shared", Some(&extended), true);
    assert_eq!(show(), extended);
    // A lost reply permits an exact retry only.
    run("extend-shared", Some(&extended), true);
    let mut other = extended.clone();
    other["shared_records"]["ltfs_report_sha256"] = json!("6".repeat(64));
    run("extend-shared", Some(&other), false);
    assert_eq!(show(), extended);
    run("revoke", None, true);
    run("extend-shared", Some(&extended), false);
    assert_eq!(show(), Value::Null);
    std::fs::remove_file(path).unwrap();
}
