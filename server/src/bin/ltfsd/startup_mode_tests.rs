use super::*;

#[test]
fn startup_without_a_business_mode_requires_the_catalog_bootstrap_configuration() {
    let mut argv = vec![
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7400",
        "--data-dir",
        "/tmp/bootstrap",
    ];
    let args = Args::try_parse_from(&argv).unwrap();
    assert!(require_startup_mode(&args).is_err());
    argv.extend([
        "--fdb-cluster-file",
        "fdb.cluster",
        "--libraries-config",
        "libraries.json",
        "--client-listen",
        "127.0.0.1:7401",
    ]);
    let args = Args::try_parse_from(&argv).unwrap();
    assert!(require_startup_mode(&args).is_ok());
    assert!(is_catalog_bootstrap_mode(&args));
    argv.extend(["--http-vip", "127.0.0.2", "--http-vip-interface", "lo"]);
    assert!(require_startup_mode(&Args::try_parse_from(&argv).unwrap()).is_err());
    argv.push("--fdb-owner-writable");
    let args = Args::try_parse_from(&argv).unwrap();
    assert!(require_startup_mode(&args).is_ok());
    assert!(!is_catalog_bootstrap_mode(&args));
}

#[test]
fn offline_acquire_requires_the_original_operation_and_drain_confirmation() {
    let id = uuid::Uuid::new_v4().to_string();
    let mut argv = vec![
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7400",
        "--data-dir",
        "/tmp/node",
        "--libraries-config",
        "/tmp/libraries.json",
        "--fdb-cluster-file",
        "/tmp/fdb.cluster",
        "--verify-library-acquire-offline",
        "B",
        "--handoff-namespace",
        &id,
        "--verify-acquire-operation",
        &id,
    ];
    assert!(Args::try_parse_from(&argv).is_err());
    argv.push("--confirm-acquire-commands-drained");
    let args = Args::try_parse_from(&argv).unwrap();
    assert!(!is_catalog_bootstrap_mode(&args));
    assert!(require_startup_mode(&args).is_ok());
}

#[test]
fn verify_release_requires_original_identity_and_offline_peers() {
    let mut args = vec![
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7400",
        "--data-dir",
        "/tmp/node",
        "--libraries-config",
        "/tmp/libraries.json",
        "--fdb-cluster-file",
        "/tmp/fdb.cluster",
        "--verify-library-release-offline",
        "CHANGER",
    ];
    assert!(Args::try_parse_from(&args).is_err());
    args.extend([
        "--handoff-namespace",
        "c95fd1f3-c445-4f01-bcec-d3d4b2e3228e",
    ]);
    assert!(Args::try_parse_from(&args).is_err());
    args.extend([
        "--verify-release-operation",
        "dc3f4c57-44dd-4eb1-a98d-1f9ad41b6e76",
    ]);
    assert!(Args::try_parse_from(&args).is_ok());
    args.extend(["--fdb-owner-writable", "--client-listen", "127.0.0.1:7500"]);
    assert!(Args::try_parse_from(&args).is_err());

    let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    assert!(
        require_handoff_peers_offline(&[(1, peer.local_addr().unwrap().to_string())].into())
            .is_err()
    );
    assert!(require_handoff_peers_offline(&[(1, "127.0.0.1".into())].into()).is_err());
}

#[test]
fn drive_service_accepts_the_managed_vip_with_explicit_s3() {
    for mode in ["--fdb-owner-readonly", "--fdb-owner-writable"] {
        assert!(
            Args::try_parse_from([
                "ltfsd",
                "--id",
                "1",
                "--listen",
                "127.0.0.1:7400",
                "--peer",
                "1=127.0.0.1:7400",
                "--data-dir",
                "/tmp/fdb-vip-cli",
                "--libraries-config",
                "/tmp/libs.json",
                "--client-listen",
                "0.0.0.0:7401",
                "--fdb-cluster-file",
                "/tmp/fdb.cluster",
                mode,
                "--fdb-s3",
                "--s3-listen",
                "0.0.0.0:7402",
                "--http-vip",
                "192.0.2.100",
                "--http-vip-interface",
                "eth0",
            ])
            .is_ok(),
            "{mode}"
        );
    }
}

#[test]
fn local_storage_flags_validate_units_limits_and_owner_scope() {
    let base = [
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7400",
        "--peer",
        "1=127.0.0.1:7400",
        "--data-dir",
        "/tmp/fdb-cli",
        "--libraries-config",
        "/tmp/libs.json",
        "--client-listen",
        "127.0.0.1:7500",
        "--fdb-cluster-file",
        "/tmp/fdb.cluster",
        "--fdb-owner-readonly",
    ];
    let defaults = local_storage_budget(&Args::try_parse_from(base).unwrap()).unwrap();
    assert_eq!(defaults.cache_bytes, 128 << 30);
    assert_eq!(defaults.headroom_bytes, 1 << 30);
    let mut configured = base.to_vec();
    configured.extend([
        "--fdb-read-index-mib",
        "96",
        "--fdb-read-cache-mib",
        "64",
        "--fdb-read-spool-mib",
        "32",
        "--fdb-read-headroom-mib",
        "0",
    ]);
    let budget = local_storage_budget(&Args::try_parse_from(configured).unwrap()).unwrap();
    assert_eq!(
        (
            budget.index_bytes,
            budget.cache_bytes,
            budget.download_bytes,
            budget.headroom_bytes
        ),
        (96 << 20, 64 << 20, 32 << 20, 0)
    );
    for flag in [
        "--fdb-read-index-mib",
        "--fdb-read-cache-mib",
        "--fdb-read-spool-mib",
    ] {
        for value in ["0", "18446744073709551615"] {
            let mut invalid = base.to_vec();
            invalid.extend([flag, value]);
            assert!(Args::try_parse_from(invalid).is_err());
        }
    }
    let mut outside_owner = base[..base.len() - 1].to_vec();
    outside_owner.extend(["--fdb-read-cache-mib", "64"]);
    assert!(Args::try_parse_from(outside_owner).is_err());
}

#[test]
fn owner_readonly_requires_fdb_and_rejects_legacy_write_options() {
    let base = [
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7400",
        "--peer",
        "1=127.0.0.1:7400",
        "--data-dir",
        "/tmp/ltfsd-owner-cli",
        "--libraries-config",
        "/tmp/libraries.json",
        "--client-listen",
        "127.0.0.1:7500",
    ];
    let mut allowed = base.to_vec();
    allowed.extend([
        "--fdb-cluster-file",
        "/tmp/fdb.cluster",
        "--fdb-owner-readonly",
    ]);
    assert!(Args::try_parse_from(&allowed).is_ok());
    let mut s3 = allowed.clone();
    s3.extend(["--s3-listen", "0.0.0.0:7402", "--fdb-s3"]);
    assert!(Args::try_parse_from(&s3).is_ok());
    s3.pop();
    assert!(
        Args::try_parse_from(&s3).is_err(),
        "FDB S3 必须显式启用且不能隐式启用 VIP"
    );
    let mut writable = allowed.clone();
    *writable.last_mut().unwrap() = "--fdb-owner-writable";
    assert!(Args::try_parse_from(&writable).is_ok());
    writable.extend(["--fdb-read-cache-mib", "64"]);
    assert!(Args::try_parse_from(&writable).is_ok());
    writable.push("--fdb-owner-readonly");
    assert!(Args::try_parse_from(&writable).is_err());
    let mut missing = base.to_vec();
    missing.push("--fdb-owner-readonly");
    assert!(Args::try_parse_from(&missing).is_err());
    let mut legacy_write = allowed;
    legacy_write.push("--demo-write");
    assert!(Args::try_parse_from(&legacy_write).is_err());
}

#[test]
fn fdb_owner_modes_allow_omitting_libraries_config_for_zero_library_startup() {
    for mode in ["--fdb-owner-readonly", "--fdb-owner-writable"] {
        let args = Args::try_parse_from([
            "ltfsd",
            "--id",
            "1",
            "--listen",
            "127.0.0.1:7400",
            "--peer",
            "1=127.0.0.1:7400",
            "--data-dir",
            "/tmp/ltfsd-zero-lib",
            "--fdb-cluster-file",
            "/tmp/fdb.cluster",
            "--client-listen",
            "127.0.0.1:7500",
            mode,
        ])
        .unwrap();
        assert!(args.libraries_config.is_none());
        assert!(require_startup_mode(&args).is_ok());

        let with_s3 = Args::try_parse_from([
            "ltfsd",
            "--id",
            "1",
            "--listen",
            "127.0.0.1:7400",
            "--peer",
            "1=127.0.0.1:7400",
            "--data-dir",
            "/tmp/ltfsd-zero-lib",
            "--fdb-cluster-file",
            "/tmp/fdb.cluster",
            "--client-listen",
            "127.0.0.1:7500",
            "--s3-listen",
            "0.0.0.0:7402",
            "--fdb-s3",
            mode,
        ])
        .unwrap();
        assert!(with_s3.libraries_config.is_none());
        assert!(with_s3.fdb_s3);
    }
}
