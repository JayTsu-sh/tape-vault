use super::*;

use tape_rs::scsi::cdb::opcode;
use tape_rs::scsi::device::ScsiResult;
use tape_rs::scsi::transport::ScsiTransport;

struct SasTransport {
    device: tape_rs::scsi::onboarding_test_fixture::SimTransport,
    registered: Arc<AtomicBool>,
    interrupt: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
}
impl ScsiTransport for SasTransport {
    fn verified_non_fc(&self) -> bool {
        true
    }
    fn identity(&self) -> &str {
        self.device.identity()
    }
    fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> tape_rs::error::Result<ScsiResult> {
        self.device.execute_no_data(cdb, timeout)
    }
    fn execute_read(
        &self,
        cdb: &[u8],
        data: &mut [u8],
        timeout: u32,
    ) -> tape_rs::error::Result<ScsiResult> {
        if cdb[0] == opcode::PERSISTENT_RESERVE_IN
            && self.interrupt.load(Ordering::Acquire)
            && self.registered.load(Ordering::Acquire)
        {
            self.failed.store(true, Ordering::Release);
            return Err(tape_rs::error::TapeError::ScsiHost(3));
        }
        self.device.execute_read(cdb, data, timeout)
    }
    fn execute_write(
        &self,
        cdb: &[u8],
        data: &[u8],
        timeout: u32,
    ) -> tape_rs::error::Result<ScsiResult> {
        let result = self.device.execute_write(cdb, data, timeout)?;
        if cdb[0] == opcode::PERSISTENT_RESERVE_OUT && cdb[1] & 0x1f == 0 {
            self.registered.store(true, Ordering::Release);
        }
        Ok(result)
    }
}
async fn sas_restart(auto_resume: bool) {
    let cluster_file = std::env::var("FDB_TEST_CLUSTER").unwrap();
    boot_fdb();
    let catalog = Arc::new(ManagedCatalog::open(Some(&cluster_file)).unwrap());
    let suffix = Uuid::new_v4().simple().to_string();
    let serial = format!("FIRST-{suffix}");
    let drive = format!("DRVF-{suffix}");
    let lib = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
    lib.enable_changer_pr();
    let topology = SimTopology::new();
    let arm = lib.clone();
    topology.attach_custom(1, "/dev/sg10", Some(serial.clone()), None, move || {
        Ok(Box::new(SasTransport {
            device: arm.changer_as(1),
            registered: Arc::new(AtomicBool::new(false)),
            failed: Arc::new(AtomicBool::new(false)),
            interrupt: Arc::new(AtomicBool::new(false)),
        }))
    });
    let interrupt = Arc::new(AtomicBool::new(true));
    let failed = Arc::new(AtomicBool::new(false));
    let registered = Arc::new(AtomicBool::new(false));
    let lib2 = lib.clone();
    let stop = interrupt.clone();
    let observed = failed.clone();
    topology.attach_custom(1, "/dev/sg11", Some(drive.clone()), None, move || {
        Ok(Box::new(SasTransport {
            device: lib2.drive_as(0, 1),
            registered: registered.clone(),
            failed: observed.clone(),
            interrupt: stop.clone(),
        }))
    });
    let cluster = ClusterHarness::start_zero_library(catalog.clone(), topology.clone()).await;
    let addr = cluster.follower_addr();

    let (status, body) = http_request(
        addr,
        "PUT",
        &format!("/admin/libraries/{serial}/onboarding"),
        &[],
        Some(&json!({"auto_resume": auto_resume})),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let blocked = wait_onboard_blocked(addr, &serial).await;
    assert!(
        blocked["reason"]
            .as_str()
            .unwrap()
            .contains(&format!("drive_fence_failed({drive})")),
        "{blocked}"
    );
    assert!(failed.load(Ordering::Acquire));
    let before_pr = reservation::read_status(&lib.drive_as(0, 1)).unwrap();
    assert_eq!(before_pr.keys.len(), 1);
    assert!(before_pr.holder.is_none());
    use tape_rs::client::fdb::{FdbClient, LibraryOnboardOptions};
    let write_count = || {
        topology
            .command_log()
            .into_iter()
            .filter(|(_, _, opcode)| *opcode == opcode::PERSISTENT_RESERVE_OUT)
            .count()
    };
    let before = write_count();
    let data_root = cluster.shutdown_keep_data();
    interrupt.store(false, Ordering::Release);
    let restarted = ClusterHarness::start_from_fdb_in_dir(
        data_root,
        catalog,
        topology.clone(),
        Arc::new(|_| Ok(Vec::new())),
        Some(&suffix),
    )
    .await;
    let reader = restarted.nodes[0].addr;
    let submitter = restarted.nodes[1].addr;
    let namespace = blocked["namespace"].clone();
    if !auto_resume {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let serial_for_sdk = serial.clone();
        let receipt = tokio::task::spawn_blocking(move || {
            FdbClient::new([reader.to_string()])
                .unwrap()
                .onboard_library_status(&serial_for_sdk)
                .unwrap()
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(receipt["phase"], "blocked", "{receipt}");
        assert_eq!(receipt["namespace"], namespace);
        assert_eq!(write_count(), before, "默认阻塞期间和重启后不得发出 PR OUT");
        let serial_for_sdk = serial.clone();
        let accepted = tokio::task::spawn_blocking(move || {
            FdbClient::new([submitter.to_string()])
                .unwrap()
                .onboard_library(&serial_for_sdk, LibraryOnboardOptions::default())
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(accepted["namespace"], namespace);
    }
    let online = wait_onboard_phase_online(reader, &serial, auto_resume).await;
    let after = reservation::read_status(&lib.drive_as(0, 1)).unwrap();
    assert_eq!(after.keys.len(), 1);
    assert_eq!(
        after.holder,
        Some((after.keys[0], reservation::PR_TYPE_EXCLUSIVE_ACCESS))
    );
    assert_ne!(before_pr.keys, after.keys);

    assert_eq!(online["namespace"], namespace);
    assert!(online["changer_target_port"].is_null());
    restarted.shutdown();
}

#[tokio::test]
#[ignore = "隔离 FDB 与模拟 SAS，不访问设备"]
async fn sas_manual_restart() {
    sas_restart(false).await;
}
#[tokio::test]
#[ignore = "隔离 FDB 与模拟 SAS，不访问设备"]
async fn sas_auto_restart() {
    sas_restart(true).await;
}
