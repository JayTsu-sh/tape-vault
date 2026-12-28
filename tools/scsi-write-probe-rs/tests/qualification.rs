use std::process::Command;

#[test]
fn qualification_plan_exposes_both_approved_geometries_without_opening_device() {
    for (size, commands, advance) in [("256", 32, 513), ("2048", 256, 4097)] {
        let output = Command::new(env!("CARGO_BIN_EXE_scsi-write-probe-rs"))
            .args(["--plan", size])
            .output()
            .unwrap();
        assert!(output.status.success());
        let plan = String::from_utf8(output.stdout).unwrap();
        assert!(plan.contains(&format!("\"write_commands\":{commands}")));
        assert!(plan.contains(&format!("\"eod_advance\":{advance}")));
        assert!(plan.contains("\"body_barrier_filemarks\":0"));
        assert!(plan.contains("\"filemark_count\":1"));
    }
}
