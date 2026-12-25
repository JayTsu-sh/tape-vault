use super::*;

#[test]
fn s3_listener_must_receive_both_vip_and_internal_forwarding() {
    assert!(validate_s3_listen(Some("0.0.0.0:7402"), 7402).is_ok());
    assert!(validate_s3_listen(None, 7402).is_ok());
    for value in [
        "127.0.0.1:7402",
        "192.0.2.100:7402",
        "0.0.0.0:7403",
        "0.0.0.0:0",
        "[::]:7402",
    ] {
        assert!(validate_s3_listen(Some(value), 7402).is_err(), "{value}");
    }
}

#[test]
fn enabling_s3_requires_the_managed_vip() {
    let result = Args::try_parse_from([
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7001",
        "--data-dir",
        "/tmp/s3-cli-unused",
        "--client-listen",
        "0.0.0.0:7401",
        "--s3-listen",
        "0.0.0.0:7402",
    ]);
    assert!(result.is_err());
    assert!(result.err().unwrap().to_string().contains("--http-vip"));
}

#[test]
fn s3_inflight_settings_require_listener_and_are_mutually_exclusive() {
    let base = [
        "ltfsd",
        "--id",
        "1",
        "--listen",
        "127.0.0.1:7001",
        "--data-dir",
        "/tmp/unused",
        "--peer",
        "1=127.0.0.1:7001",
        "--client-listen",
        "0.0.0.0:7401",
        "--fdb-cluster-file",
        "fdb.cluster",
        "--fdb-owner-readonly",
        "--http-vip",
        "192.0.2.50",
        "--http-vip-interface",
        "eth0",
    ];
    let parse = |extra: &[&str]| Args::try_parse_from(base.iter().chain(extra));
    assert!(parse(&["--s3-max-inflight", "8"]).is_err());
    assert!(parse(&["--config", "config.toml"]).is_err());
    let s3 = ["--s3-listen", "0.0.0.0:7402", "--fdb-s3"];
    let parse_s3 = |extra: &[&str]| parse(&[s3.as_slice(), extra].concat());
    assert!(parse_s3(&[]).is_ok());
    assert_eq!(
        parse_s3(&["--s3-max-inflight", "256"])
            .unwrap()
            .s3_max_inflight,
        Some(256)
    );
    assert!(parse_s3(&["--config", "config.toml"]).is_ok());
    for value in ["0", "257", "invalid"] {
        assert!(parse_s3(&["--s3-max-inflight", value]).is_err());
    }
    assert!(parse_s3(&["--s3-max-inflight", "16", "--config", "config.toml"]).is_err());
}
