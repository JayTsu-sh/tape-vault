//! Fixed empty-volume records and commit fault boundaries. No device or mount.
use super::*;
use crate::ltfs::mkltfs::{MkltfsOptions, reset_partition_records};
use crate::scsi::reservation::{PR_TYPE_EXCLUSIVE_ACCESS, ReservationKey};
use crate::scsi::{cdb, device::ScsiResult, sense::SenseInfo, transport::ScsiTransport};
use std::cell::{Cell, RefCell};

fn recipe(partition: u8) -> (LtfsLabel, LtfsIndex) {
    let opts = MkltfsOptions {
        volume_uuid: Some(uuid::Uuid::from_u128(7)),
        quick: true,
        ..Default::default()
    };
    let records =
        reset_partition_records(&opts, "2026-01-01T00:00:00.000000000Z", partition).unwrap();
    assert_eq!(
        records.iter().map(Option::is_some).collect::<Vec<_>>(),
        [true, false, true, false, false, true, false]
    );
    (
        LtfsLabel::parse(records[2].as_ref().unwrap()).unwrap(),
        LtfsIndex::parse(records[5].as_ref().unwrap()).unwrap(),
    )
}

#[test]
fn on_tape_layout_matches_what_ibm_ltfs_requires() {
    let (mut label, ip) = recipe(0);
    let (other, dp) = recipe(1);
    assert_eq!((label.location, other.location), ('a', 'b'));
    label.location = 'b';
    assert_eq!(label.to_xml().unwrap(), other.to_xml().unwrap());
    assert_eq!(label.format_time, "2026-01-01T00:00:00.000000000Z");
    assert_eq!(
        ip.self_location,
        IndexLocation {
            partition: 'a',
            start_block: 5
        }
    );
    assert_eq!(
        dp.self_location,
        IndexLocation {
            partition: 'b',
            start_block: 5
        }
    );
    assert_eq!(ip.previous_location, Some(dp.self_location));
    assert_eq!((ip.generation, dp.generation), (1, 1));
    assert!(dp.previous_location.is_none());
}

// Only the commands used by DP sync are accepted. No simulated medium.
struct Fault {
    fail: &'static str,
    written: RefCell<Vec<u8>>,
    calls: RefCell<Vec<u8>>,
}
fn good(transferred: usize) -> Result<ScsiResult> {
    Ok(ScsiResult {
        status: 0,
        sense: SenseInfo::from_bytes(&[]),
        transferred,
        duration_ms: 1,
    })
}
impl ScsiTransport for Fault {
    fn identity(&self) -> &str {
        "commit-test"
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
        if cdb[0] == 0x5e {
            let lost = self.fail == "guard_pre" || !self.calls.borrow().is_empty();
            let holder = ReservationKey::new(if lost { 2 } else { 1 }, 4);
            buf.fill(0);
            buf[8..16].copy_from_slice(&holder.0.to_be_bytes());
            match cdb[1] {
                0 => {
                    buf[7] = 8;
                    return good(16);
                }
                1 => {
                    buf[7] = 16;
                    buf[21] = PR_TYPE_EXCLUSIVE_ACCESS;
                    return good(24);
                }
                _ => panic!("unexpected PR service action"),
            }
        }
        if cdb[0] == 0x8c && self.fail == "vci" {
            return Err(TapeError::NotReady("测试读取 VCR 失败".into()));
        }
        assert_eq!(cdb, cdb::read_position());
        if self.fail == "locate" {
            return Err(TapeError::NotReady("测试定位失败".into()));
        }
        buf.fill(0);
        buf[1] = 1;
        buf[7] = 7;
        good(20)
    }
    fn execute_write(&self, cdb: &[u8], buf: &[u8], _: u32) -> Result<ScsiResult> {
        assert_eq!(cdb[0], 0x0a);
        self.calls.borrow_mut().push(cdb[0]);
        assert_eq!(LtfsIndex::parse(buf).unwrap().generation, 2);
        self.written.borrow_mut().extend_from_slice(buf);
        if self.fail == "index_records" {
            return Err(TapeError::NotReady("测试索引写入回执丢失".into()));
        }
        good(buf.len())
    }
    fn execute_no_data(&self, cdb: &[u8], _: u32) -> Result<ScsiResult> {
        self.calls.borrow_mut().push(cdb[0]);
        let stage = if cdb == cdb::write_filemarks_immediate(1) {
            "opening_fm"
        } else if cdb == cdb::write_filemarks(1) {
            "closing_fm"
        } else if cdb == cdb::write_filemarks(0) {
            "barrier"
        } else if cdb[0] == 0x92 {
            "index_partition"
        } else {
            panic!("unexpected command {cdb:?}")
        };
        if stage == self.fail {
            return Err(TapeError::NotReady("测试提交回执丢失".into()));
        }
        good(0)
    }
}

#[test]
fn commit_faults_and_reservation_loss_freeze_without_publish_or_retry() {
    for (stage, expected) in [
        ("guard_pre", 0),
        ("locate", 0),
        ("opening_fm", 1),
        ("index_records", 2),
        ("closing_fm", 3),
        ("index_partition", 4),
        ("guard", 3),
        ("barrier", 4),
        ("vci", 4),
    ] {
        let device = Fault {
            fail: stage,
            written: Default::default(),
            calls: Default::default(),
        };
        let (label, index) = recipe(1);
        let scan = |partition| recovery::PartitionScan {
            partition,
            eod: 7,
            last_index: None,
            tail: recovery::TailKind::Complete,
            hint_used: false,
            back_steps: 0,
            budget_exhausted: false,
            notes: vec![],
        };
        let mut volume = LtfsVolume {
            device: &device,
            drive: TapeDrive::new(&device),
            mam: Mam::new(&device),
            label,
            working: index.clone(),
            index: index.clone(),
            committed_construct: CommittedIndexConstruct {
                volume_uuid: index.volume_uuid,
                generation: 1,
                location: index.self_location,
                sha256: [0; 32],
                incremental: false,
            },
            mount_chain: Vec::new(),
            #[cfg(feature = "fdb")]
            commit_vcr: None,
            #[cfg(feature = "fdb")]
            append_witness: None,
            #[cfg(feature = "fdb")]
            paged_checkpoint_eod: None,
            block_size: DEFAULT_BLOCK_SIZE,
            write_buffer: None,
            read_buffer: Default::default(),
            p1_write_head: 7,
            dirty: true,
            last_dp_index: Some(index.self_location),
            last_dp_incremental: None,
            last_ip: Some((1, 5)),
            incremental_depth: 0,
            incremental_limit: 5,
            recovery: RecoveryReport {
                dp: scan(1),
                ip: scan(0),
                chain_ok: true,
                history_checked: false,
                chain_depth: 0,
                incremental_depth: 0,
                last_dp_full_time: None,
                chain_truncated_by_budget: false,
                ip_debt: false,
                append_ok: true,
                append_position: Some(7),
                notes: vec![],
            },
            writable: true,
            restricted_reason: None,
            hash_policy: HashPolicy::default(),
            reservation_guard: stage
                .starts_with("guard")
                .then(|| ReservationKey::new(1, 4)),
            deferred_recovery: None,
            deferred_mount: None,
            guarded_baseline: None,
            #[cfg(feature = "fdb")]
            deferred_fixed_group: None,
        };
        let result = if stage == "index_partition" {
            volume.commit()
        } else {
            volume.sync()
        };
        assert!(
            matches!(result,Err(TapeError::CommitFailed{stage:ref actual,..}) if actual==stage),
            "{stage}: {result:?}"
        );
        assert!(!volume.writable());
        assert_eq!(volume.index().generation, 1);
        assert!(matches!(
            volume.sync(),
            Err(TapeError::RecoveryRestricted { .. })
        ));
        assert_eq!(device.calls.borrow().len(), expected);
        if matches!(stage, "barrier" | "vci") {
            // A new owner can find the complete DP construct even though
            // the old writer must keep the previously published generation.
            let replay = CompletedDp {
                record: device.written.borrow().clone(),
                read: Cell::new(false),
            };
            let scan = recovery::scan_partition(
                &TapeDrive::new(&replay),
                1,
                'b',
                volume.label(),
                &recovery::RecoveryBudget::default(),
                Some(8),
            )
            .unwrap();
            assert_eq!(scan.tail, recovery::TailKind::Complete);
            assert_eq!(scan.last_index.unwrap().index.generation, 2);
        }
    }
}

// Fixed post-crash evidence: DP opening mark at 7, index at 8, closing mark at 9.
struct CompletedDp {
    record: Vec<u8>,
    read: Cell<bool>,
}
impl ScsiTransport for CompletedDp {
    fn identity(&self) -> &str {
        "recovered-dp"
    }
    fn execute_no_data(&self, cdb: &[u8], _: u32) -> Result<ScsiResult> {
        assert!(cdb == cdb::locate_eod_16(1) || cdb == cdb::locate_16(1, 8, true, false));
        good(0)
    }
    fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
        if cdb == cdb::read_position() {
            buf.fill(0);
            buf[1] = 1;
            buf[7] = 10;
            return good(20);
        }
        assert_eq!(cdb[0], 0x08);
        if self.read.replace(true) {
            let mut mark = good(0)?;
            mark.sense.filemark = true;
            return Ok(mark);
        }
        buf[..self.record.len()].copy_from_slice(&self.record);
        good(self.record.len())
    }
    fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
        panic!("recovery must not write")
    }
}

#[test]
fn deferred_mount_latches_conflict_and_does_not_issue_again() {
    let library = crate::scsi::onboarding_test_fixture::SimLibrary::new(1, 2, 1);
    let device = library.drive(0);
    for raw_status in [false, true] {
        let probe = DeferredMountProbe {
            inner: &device,
            expected_handle: device.guarded_handle_id(),
            failure: std::cell::RefCell::new(None),
        };
        let result = probe.issue(|| {
            if raw_status {
                Ok(ScsiResult {
                    status: 0x18,
                    sense: SenseInfo::from_bytes(&[]),
                    transferred: 0,
                    duration_ms: 0,
                })
            } else {
                Err(TapeError::ReservationConflict {
                    device: "simulated".into(),
                })
            }
        });
        assert!(result.is_err());
        assert!(probe.failure.borrow().is_some());
        assert!(
            probe
                .issue(|| panic!("lost ownership must not issue a second command"))
                .is_err()
        );
    }
}

#[test]
fn deferred_mount_preserves_first_path_requalification_failure() {
    let library = crate::scsi::onboarding_test_fixture::SimLibrary::new(1, 2, 1);
    let device = library.drive(0);
    let probe = DeferredMountProbe {
        inner: &device,
        expected_handle: device.guarded_handle_id(),
        failure: std::cell::RefCell::new(None),
    };
    let error = probe
        .issue(|| {
            Err(TapeError::OwnershipLost {
                device: "simulated".into(),
                detail: "路径已重新核验，发出磁带 READ 前须重新完成读取准入".into(),
            })
        })
        .unwrap_err();
    assert!(error.to_string().contains("路径已重新核验"));
    assert!(probe.failure.borrow().is_some());
    let repeated = probe
        .issue(|| panic!("latched path failure must not issue again"))
        .unwrap_err();
    assert_eq!(error.to_string(), repeated.to_string());
}

#[test]
fn deferred_mount_latches_changed_pinned_handle_without_further_dispatch() {
    struct Handle(Cell<Option<uuid::Uuid>>);
    impl ScsiTransport for Handle {
        fn identity(&self) -> &str {
            "simulated"
        }
        fn guarded_handle_id(&self) -> Option<uuid::Uuid> {
            self.0.get()
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("unexpected command")
        }
        fn execute_read(&self, _: &[u8], _: &mut [u8], _: u32) -> Result<ScsiResult> {
            panic!("unexpected command")
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("unexpected command")
        }
    }
    let handle = uuid::Uuid::new_v4();
    let transport = Handle(Cell::new(Some(handle)));
    let probe = DeferredMountProbe {
        inner: &transport,
        expected_handle: Some(handle),
        failure: RefCell::new(None),
    };
    let failure = probe
        .issue(|| {
            transport.0.set(None);
            Err(TapeError::ReadIntegrity("原设备执行通道已改变，禁止发令"))
        })
        .unwrap_err();
    assert!(failure.to_string().contains("禁止发令"));
    assert_eq!(
        probe
            .issue(|| panic!("no later dispatch"))
            .unwrap_err()
            .to_string(),
        failure.to_string()
    );
    let probe = DeferredMountProbe {
        inner: &transport,
        expected_handle: Some(handle),
        failure: RefCell::new(None),
    };
    assert!(
        probe
            .issue(|| panic!("changed handle must be checked before dispatch"))
            .is_err()
    );
}

#[cfg(feature = "fdb")]
#[test]
fn deferred_recovery_mount_returns_original_failure_and_stops_actual_reads() {
    use crate::ltfs::mkltfs::mkltfs;
    use crate::scsi::onboarding_test_fixture::{SimCartridge, SimLibrary, SimTransport};
    struct FaultingMount {
        inner: SimTransport,
        read_count: Cell<usize>,
        fail_read: usize,
        failed: Cell<bool>,
    }
    impl ScsiTransport for FaultingMount {
        crate::scsi::transport::forward_fc_path!(inner);
        fn identity(&self) -> &str {
            self.inner.identity()
        }
        fn session_epoch(&self) -> Option<u64> {
            self.inner.session_epoch()
        }
        fn medium_change_token(&self) -> Option<[u8; 32]> {
            self.inner.medium_change_token()
        }
        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            assert!(
                !self.failed.get(),
                "latched mount must issue no additional actual CDB"
            );
            self.inner.execute_no_data(cdb, timeout)
        }
        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            assert!(
                !self.failed.get(),
                "latched mount must issue no additional actual CDB"
            );
            if cdb.first() == Some(&crate::scsi::cdb::opcode::READ_6) {
                self.read_count.set(self.read_count.get() + 1);
                if self.read_count.get() == self.fail_read {
                    self.failed.set(true);
                    return Err(TapeError::OwnershipLost {
                        device: "simulated".into(),
                        detail: "路径已重新核验，发出磁带 READ 前须重新完成读取准入".into(),
                    });
                }
            }
            self.inner.execute_read(cdb, data, timeout)
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("mount recovery must not write")
        }
    }
    let library = SimLibrary::new(1, 1, 1);
    library
        .insert_cartridge(SimCartridge::blank("L00001L8", 8 << 30), 0)
        .unwrap();
    library.load_into_drive("L00001L8", 0).unwrap();
    let key = ReservationKey::new(1, 1);
    let device = library.drive(0);
    mkltfs(&device, &MkltfsOptions::default()).unwrap();
    crate::scsi::reservation::fence(&device, key).unwrap();
    // The first read is the volume label; a later read is in the recovered index path.
    for fail_read in [1, 3] {
        let fault = FaultingMount {
            inner: library.drive(0),
            read_count: Cell::new(0),
            fail_read,
            failed: Cell::new(false),
        };
        let result = LtfsVolume::mount_for_deferred_recovery(&fault, key);
        let error = result
            .err()
            .expect("injected path failure must refuse the mount");
        assert!(fault.failed.get());
        assert!(error.to_string().contains("路径已重新核验"), "{error}");
    }
}

#[cfg(feature = "fdb")]
#[test]
fn steady_batch_timing_counts_threshold_and_retains_first_maximum() {
    use std::time::Duration;
    let mut timing = FixedWriteTiming::default();
    assert_eq!((timing.count, timing.slow, timing.longest_index), (0, 0, 0));
    for (index, ms) in [(2, 89), (3, 90), (4, 102), (5, 102)] {
        timing.record(index, Duration::from_millis(ms));
    }
    assert_eq!((timing.count, timing.slow, timing.longest_index), (4, 3, 4));
    assert_eq!(timing.elapsed, Duration::from_millis(383));
    assert_eq!(timing.longest, Duration::from_millis(102));
}

#[cfg(feature = "fdb")]
#[test]
fn fixed_original_group_unknown_second_member_never_restores_or_barriers() {
    use crate::ltfs::mkltfs::{MkltfsOptions, mkltfs};
    use crate::scsi::cdb::opcode;
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction, SimCartridge, SimLibrary};
    use crate::scsi::reservation::{ReservationKey, fence};

    let library = SimLibrary::new(1, 1, 1);
    library
        .insert_cartridge(SimCartridge::blank("G00001L8", 8 << 30), 0)
        .unwrap();
    library.load_into_drive("G00001L8", 0).unwrap();
    let device = library.drive(0);
    mkltfs(&device, &MkltfsOptions::default()).unwrap();
    let key = ReservationKey::new(1, 1);
    fence(&device, key).unwrap();
    device.fixture_set_execution_guard(Some((1, 1)));
    let mut volume = LtfsVolume::mount(&device).unwrap();
    volume.set_reservation_guard(Some(key));
    let (start, _lane) = volume.first_deferred_body_start().unwrap();
    volume.begin_deferred_fixed_group().unwrap();
    let data = vec![0x58; 8 << 20];
    assert_eq!(
        volume
            .append_deferred_managed_file(
                "/first",
                &mut data.as_slice(),
                None,
                data.len() as u64,
                2,
                key
            )
            .unwrap(),
        data.len() as u64
    );
    let before = device.command_log().len();
    device.inject(Fault {
        opcode: opcode::WRITE_6,
        action: FaultAction::GoodShort(1),
        after: 0,
        remaining: 1,
    });
    assert!(
        volume
            .append_deferred_managed_file(
                "/second",
                &mut data.as_slice(),
                None,
                data.len() as u64,
                2,
                key
            )
            .is_err()
    );
    assert!(!volume.writable());
    let trace = device.command_log();
    assert_eq!(&trace[before..], &[opcode::WRITE_6]);
    assert!(
        volume
            .append_deferred_managed_file(
                "/second",
                &mut data.as_slice(),
                None,
                data.len() as u64,
                2,
                key
            )
            .is_err()
    );
    assert!(
        volume
            .persist_original_body_append(key, start.block + 32)
            .is_err()
    );
    assert_eq!(device.command_log(), trace);
}

#[cfg(feature = "fdb")]
#[test]
fn ip_catchup_rejects_changed_label_on_final_remount_before_barrier() {
    use crate::ltfs::mkltfs::mkltfs;
    use crate::scsi::onboarding_test_fixture::{LogicalObject, SimCartridge, SimLibrary};
    let library = SimLibrary::new(1, 1, 1);
    let barcode = "L00001L8";
    library
        .insert_cartridge(SimCartridge::blank(barcode, 8 << 30), 0)
        .unwrap();
    library.load_into_drive(barcode, 0).unwrap();
    let key = ReservationKey::new(1, 1);
    let device = library.drive(0);
    mkltfs(&device, &MkltfsOptions::default()).unwrap();
    crate::scsi::reservation::fence(&device, key).unwrap();
    let mut volume = LtfsVolume::mount_recovery_labels(&device, key, true).unwrap();
    let dp = volume.verified_deferred_recovery_index_construct().unwrap();
    let plan = DeferredCheckpointDescription {
        base: dp,
        dp,
        ip_sha256: volume
            .recovery
            .ip
            .last_index
            .as_ref()
            .unwrap()
            .construct_sha256,
        incremental_proof: None,
        body_end: dp.location.start_block - 1,
        update_time: volume.index.update_time.clone(),
        source_proof: [1; 32],
        after_view: [2; 32],
    };
    // Both short index records still fit. Their hashes cannot detect this change.
    assert!(library.with_cartridge_mut(barcode, |tape| {
        let LogicalObject::Record(bytes) = &mut tape.partitions[0].objects[2] else {
            panic!("missing IP label")
        };
        let mut altered = LtfsLabel::parse(bytes).unwrap();
        altered.blocksize = 256 * 1024;
        *bytes = altered.to_xml().unwrap().to_vec();
    }));
    let start = device.command_log().len();
    let result =
        volume.verify_deferred_full_checkpoint_on_media(&plan, key, CheckpointOrigin::Other);
    assert!(
        result.is_err(),
        "a changed label cannot prove the original IP"
    );
    assert!(!device.command_log()[start..].iter().any(|op| matches!(
        *op,
        cdb::opcode::WRITE_6 | cdb::opcode::WRITE_FILEMARKS_6 | cdb::opcode::WRITE_ATTRIBUTE
    )));
}
