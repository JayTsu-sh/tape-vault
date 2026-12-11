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
