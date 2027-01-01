//! Ordinary DP Full with only the matching IP outstanding (A2).
use super::*;
use crate::managed_catalog::ActiveIndexIdentity;
use crate::scsi::cdb::{self, opcode};
use crate::scsi::onboarding_test_fixture::{
    Fault, FaultAction, LogicalObject, SimCartridge, SimCommandTiming, SimTransport,
};
use incremental_home::{Fixture, no_mutations};

pub(super) fn assert_dp_first(
    trace: &[SimCommandTiming],
    full: ActiveIndexIdentity,
    original_dp: &[LogicalObject],
) {
    let mut partitions = vec![1];
    let mut seeks = Vec::new();
    for cmd in trace {
        if cmd.cdb[0] == opcode::LOCATE_16 {
            partitions.push(cmd.cdb[3]);
            seeks.push(cmd.cdb.as_slice());
        } else if cmd.cdb == cdb::write_filemarks(0) {
            assert_eq!(cmd.status, Some(0));
            seeks.push(cmd.cdb.as_slice());
        } else if matches!(cmd.cdb[0], opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6) {
            assert_eq!(partitions.last(), Some(&0));
        }
    }
    partitions.dedup();
    assert_eq!(partitions, [1, 0, 1]);
    let dp = cdb::locate_16(1, full.location.start_block - 1, true, false);
    let eod = cdb::locate_eod_16(1);
    let label = cdb::locate_16(1, 2, true, false);
    assert!(
        seeks.starts_with(&[
            &dp,
            &eod,
            &cdb::write_filemarks(0),
            &dp,
            &eod,
            &label,
            &cdb::locate_16(0, 2, true, false)
        ]),
        "应在去 IP 途中读取 DP 卷标，实际顺序 {seeks:?}"
    );
    assert_eq!(seeks.iter().filter(|seek| **seek == label).count(), 1);
    // Both reads of the unchanged DP must include the exact original
    // records and filemarks, including a short final record after 512 KiB.
    let expected: Vec<_> = original_dp[full.location.start_block as usize - 1..]
        .iter()
        .map(|object| match object {
            LogicalObject::Filemark => 0,
            LogicalObject::Record(bytes) => bytes.len(),
        })
        .collect();
    assert!(
        matches!(&expected[..], [0, records @ .., 0] if !records.is_empty() && records.iter().all(|n|*n > 0))
    );
    let barrier = trace
        .iter()
        .position(|cmd| cmd.cdb == cdb::write_filemarks(0))
        .unwrap();
    for phase in [&trace[..barrier], &trace[barrier + 1..]] {
        let start = phase.iter().position(|cmd| cmd.cdb == dp).unwrap();
        let stop = phase.iter().position(|cmd| cmd.cdb == eod).unwrap();
        let reads: Vec<_> = phase[start + 1..stop]
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::READ_6)
            .map(|cmd| cmd.transferred_bytes.unwrap())
            .collect();
        assert_eq!(reads, expected, "DP 屏障前后均须实读完整 Full");
    }
    let old_ip = cdb::locate_16(0, crate::ltfs::volume::P0_INDEX_BLOCK - 1, true, false);
    let first_write = trace
        .iter()
        .position(|cmd| cmd.cdb[0] == opcode::WRITE_6)
        .unwrap();
    let prior = &trace[..first_write];
    for part in [1, 0] {
        let label = cdb::locate_16(part, 2, true, false);
        let reads: Vec<_> = prior
            .iter()
            .enumerate()
            .filter(|(_, cmd)| cmd.cdb == label)
            .map(|(n, _)| &prior[n + 1])
            .collect();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].cdb[0], opcode::READ_6);
        assert!(reads[0].transferred_bytes.unwrap() > 0);
    }
    let begin = prior.iter().position(|cmd| cmd.cdb == old_ip).unwrap();
    let stop = prior
        .iter()
        .position(|cmd| cmd.cdb == cdb::locate_eod_16(0))
        .unwrap();
    let records: Vec<_> = prior[begin..stop]
        .iter()
        .filter(|cmd| cmd.cdb[0] == opcode::READ_6)
        .map(|cmd| cmd.transferred_bytes.unwrap())
        .collect();
    assert!(
        matches!(&records[..], [0, contents @ .., 0] if !contents.is_empty() && contents.iter().all(|n|*n>0))
    );
    assert_fresh_ip_dp_readbacks(trace, full.location.start_block);
    assert_fresh_checkpoint_mam_reads(trace, &[0, 0, 1, 1]);
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，原 v7 结清后同卷追加、按版本读取并归槽"]
fn ordinary_a2_settled_v7_allows_append_and_versioned_get_before_home() {
    run_body_fixture(BodyCase::IncrementalHomeUnload(IncrementalHome::AfterV7));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，双记录 v7 实读后中断，原任务换届接管归槽并按版本回读"]
fn ordinary_a2_takeover_after_final_readback_resumes_original_home() {
    run_body_fixture(BodyCase::IncrementalHomeUnload(
        IncrementalHome::InterruptedV7,
    ));
}

pub(super) async fn original_receipt(
    c: &ManagedCatalog,
    route: ActiveLibraryRoute,
    intent: &crate::managed_catalog::ActiveFileIntent,
) -> (crate::managed_catalog::CommitReceipt, Vec<u8>) {
    let crate::managed_catalog::UploadReceiptOutcome::Committed(original) = c
        .active_upload_receipt(&intent.request(), route, 1 << 20)
        .await
        .unwrap()
    else {
        panic!("原发布回执丢失")
    };
    assert_eq!(
        (original.receipt.file_id, original.version),
        (intent.file_id, 1)
    );
    assert_eq!(original.receipt.operation_id, intent.operation_id);
    let key = crate::managed_catalog::upload_receipts::record_key(
        intent.namespace,
        intent.request_epoch,
        intent.operation_id,
    );
    let tr = c.db.create_trx().unwrap();
    let raw = tr.get(&key, false).await.unwrap().unwrap();
    (original.receipt, raw.to_vec())
}

pub(super) async fn v7_history(
    tr: &foundationdb::Transaction,
    full: ActiveIndexIdentity,
) -> Vec<u8> {
    assert!(!full.incremental);
    crate::managed_catalog::reservation::require_deferred_ip_catchup_at(tr, full)
        .await
        .unwrap();
    let source = active_volume::deferred_checkpoint_history_at(tr, full)
        .await
        .unwrap()
        .unwrap();
    let record = tr
        .get(
            &active_volume::deferred_maintenance_history_key(full),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((record.len(), record[32]), (323, 7));
    assert_eq!(record[259..291], source.plan_sha);
    assert!(
        tr.get(&active_volume::deferred_ip_catchup_history_key(full), false)
            .await
            .unwrap()
            .is_none()
    );
    record.to_vec()
}

impl ManagedCatalog {
    pub(crate) async fn fixture_settled_v7(&self, full: ActiveIndexIdentity, sealed: &[u8]) {
        let tr = self.db.create_trx().unwrap();
        assert!(
            active_volume::deferred_ip_debt_at(&tr, full.volume_uuid)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            tr.get(
                &active_volume::deferred_maintenance_key(full.volume_uuid),
                false
            )
            .await
            .unwrap()
            .is_none()
        );
        assert_eq!(v7_history(&tr, full).await, sealed);
    }

    pub(crate) async fn fixture_interrupted_v7(
        &self,
        full: ActiveIndexIdentity,
        original: &crate::managed_catalog::ActiveFileIntent,
        trace: &[SimCommandTiming],
        before: &SimCartridge,
        after: &SimCartridge,
    ) -> Vec<u8> {
        use crate::tape::commands::BATCH_RECORD_BYTES;
        assert_dp_first(trace, full, &before.partitions[1].objects);
        assert!(after.partitions[1].objects == before.partitions[1].objects);
        let lengths = multi_record::assert_pair(after, full);
        assert_eq!(
            ip_readback::assert_final_full_readback(trace, full.location.start_block, false),
            lengths.map(|n| [0, BATCH_RECORD_BYTES, n - BATCH_RECORD_BYTES, 0])
        );
        let mut writes = Vec::new();
        let mut attributes = Vec::new();
        let mut marks = 0;
        for cmd in trace {
            match cmd.cdb[0] {
                opcode::WRITE_6 => {
                    assert_eq!(cmd.status, Some(0));
                    writes.push(cmd.transferred_bytes.unwrap());
                }
                opcode::WRITE_ATTRIBUTE => {
                    assert_eq!(cmd.status, Some(0));
                    attributes.push(cmd.cdb[7]);
                }
                opcode::WRITE_FILEMARKS_6 if cmd.cdb != cdb::write_filemarks(0) => {
                    assert_eq!(cmd.status, Some(0));
                    assert_eq!(cmd.cdb[2..5], [0, 0, 1]);
                    marks += 1;
                }
                opcode::LOAD_UNLOAD => panic!("结清之前不得退带"),
                _ => {}
            }
        }
        assert_eq!(
            writes,
            [BATCH_RECORD_BYTES, lengths[0] - BATCH_RECORD_BYTES]
        );
        assert_eq!(attributes, [0, 1]);
        assert_eq!(marks, 2);
        let tr = self.db.create_trx().unwrap();
        let volume = full.volume_uuid;
        let tail = tr
            .get(
                &volume_write_binding::append_tail_key(original.namespace, volume),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            volume_write_binding::current_append_eod(&tail, original.owner_epoch, full).unwrap(),
            Some(before.partitions[1].objects.len() as u64)
        );
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(full)
        );
        for key in [
            active_volume::deferred_maintenance_history_key(full),
            active_volume::deferred_ip_catchup_history_key(full),
        ] {
            assert!(tr.get(&key, false).await.unwrap().is_none());
        }
        let sealed = tr
            .get(&active_volume::deferred_maintenance_key(volume), false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((sealed.len(), sealed[32]), (323, 7));
        sealed.to_vec()
    }

    pub(crate) fn fixture_assert_ordinary_home(
        trace: &[SimCommandTiming],
        full: ActiveIndexIdentity,
        request: &crate::managed_catalog::ActiveFileRequest,
        extent: &Extent,
        before: &SimCartridge,
        after: &SimCartridge,
    ) {
        let dp = &before.partitions[1].objects;
        assert_dp_first(trace, full, dp);
        assert_eq!(after.partitions[1].objects, *dp);
        let index = |part: usize, block: u64| {
            let LogicalObject::Record(xml) = &after.partitions[part].objects[block as usize] else {
                panic!("缺少分区 {part} 的同代 Full 记录")
            };
            if part == 1 {
                assert_eq!(<[u8; 32]>::from(Sha256::digest(xml)), full.sha256);
            }
            (LtfsIndex::parse(xml).unwrap(), xml.len())
        };
        let (dp, dp_len) = index(1, full.location.start_block);
        assert!(!dp.incremental);
        assert_eq!(dp.generation, full.generation);
        let path = request.ltfs_path().unwrap();
        let file = dp.find_file(&path).expect("DP Full 缺少追加文件");
        assert_eq!(file.length, request.expected_size);
        assert_eq!(file.extents, std::slice::from_ref(extent));
        let (ip, ip_len) = index(0, crate::ltfs::volume::P0_INDEX_BLOCK);
        let unload = trace
            .iter()
            .position(|cmd| cmd.cdb == cdb::load_unload(false))
            .unwrap();
        let readbacks = ip_readback::assert_final_full_readback(
            &trace[..unload],
            full.location.start_block,
            false,
        );
        assert_eq!(
            readbacks,
            [[0, ip_len, 0], [0, dp_len, 0]],
            "退带前须实读新 IP、同代 DP 和两端文件标记"
        );
        assert!(ip.root == dp.root, "同代 IP/DP 目录不同");
        assert_eq!(
            (ip.volume_uuid, ip.generation),
            (full.volume_uuid, full.generation)
        );
        assert!(!ip.incremental);
        assert_eq!(ip.previous_location, Some(full.location));
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Case {
    Direct,
    Recovery,
    MissingAfterIp,
    StableVcr,
    StableRecovery,
    MissingMember,
    MissingTail,
    Isolation(Isolation),
    Controller,
    Reset,
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，直接 DP Full 按原组核验后仅补同代 IP"]
fn ordinary_a2_direct_full_checks_original_before_ip() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Direct));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，v7 双卷标冲突和 VCI 中断后仅恢复原 IP"]
fn ordinary_a2_recovery_rechecks_both_labels_and_never_rewrites_ip() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Recovery));
}

#[test]
#[ignore = "隔离 FDB，VCR 不变化时只修复原 IP 提示"]
fn ordinary_a2_unchanged_vcr_repairs_original_ip_hint() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::StableVcr));
}

#[test]
#[ignore = "隔离 FDB，首份 VCI 写入中断后按实读目标和原 IP 身份恢复"]
fn ordinary_a2_unchanged_vcr_recovers_written_ip() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::StableRecovery));
}

#[test]
#[ignore = "隔离 FDB，IP 落带后缺少 VCR 时必须重新核验双卷标"]
fn ordinary_a2_missing_post_ip_vcr_keeps_both_labels() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::MissingAfterIp));
}

#[test]
#[ignore = "隔离 FDB，非首成员缺失时不向设备发令"]
fn ordinary_a2_missing_retired_member_blocks_copy() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::MissingMember));
}

#[test]
#[ignore = "隔离 FDB，缺尾时核验双卷标再按原 v3 结清"]
fn ordinary_a2_missing_tail_keeps_independent_mount() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::MissingTail));
}

#[test]
#[ignore = "隔离 FDB，缺失卷尾时挂载后到达的隔离阻止封存"]
fn ordinary_a2_missing_tail_checks_isolation_at_seal() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Isolation(Isolation::Seal)));
}

#[test]
#[ignore = "隔离 FDB，接管恢复 v7 时末次发令后迟到的原写驱隔离阻止结清"]
fn ordinary_a2_takeover_stale_tail_checks_isolation_at_settlement() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Isolation(Isolation::Takeover)));
}

#[test]
#[ignore = "隔离 FDB，缺失卷尾时末次发令后的卷隔离阻止结清"]
fn ordinary_a2_missing_tail_checks_isolation_at_settlement() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Isolation(Isolation::Volume)));
}

#[test]
#[ignore = "隔离 FDB，提供分区代次的控制器也必须重读普通 DP 和卷标"]
fn ordinary_a2_controller_cannot_replace_physical_reads() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Controller));
}

#[test]
#[ignore = "隔离 FDB，DP 屏障后另一入口复位不得覆盖 IP"]
fn ordinary_a2_reset_before_label_keeps_original_attempt() {
    run_body_fixture(BodyCase::OrdinaryHome(Case::Reset));
}

pub(super) async fn direct(
    fixture: Fixture<'_>,
    device: &SimTransport,
    sibling: &crate::managed_catalog::ActiveFileIntent,
    scenario: Case,
) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled: full,
    } = fixture;
    let volume = full.volume_uuid;
    let original = library.cartridge(barcode).unwrap();
    let tail = volume_write_binding::append_tail_key(route.route.namespace, volume);
    let history = active_volume::deferred_maintenance_history_key(full);
    let copy = active_volume::deferred_ip_catchup_history_key(full);
    let pending = active_volume::deferred_maintenance_key(volume);
    let attempt = || {
        Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            device,
            true,
            || true,
        ))
    };
    if let Case::Isolation(fault) = scenario {
        return Box::pin(late_isolation(fixture, device, fault, None)).await;
    }
    if matches!(scenario, Case::StableVcr | Case::StableRecovery) {
        use crate::scsi::onboarding_test_fixture::SimQuirks;
        library.set_quirks(SimQuirks {
            vcr_never_changes: true,
            ..Default::default()
        });
        let cold = scenario == Case::StableRecovery;
        if cold {
            device.inject(Fault {
                opcode: opcode::WRITE_ATTRIBUTE,
                action: FaultAction::HostError(3),
                after: 0,
                remaining: 1,
            });
            device.start_timing(std::time::Instant::now());
            assert!(attempt().await.is_err());
            let interrupted = device.finish_timing();
            let tr = c.db.create_trx().unwrap();
            assert_eq!(tr.get(&pending, false).await.unwrap().unwrap()[32], 7);
            assert_eq!(
                interrupted
                    .iter()
                    .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
                    .count(),
                1
            );
            assert_eq!(library.cartridge(barcode).unwrap().mam, original.mam);
        }
        device.start_timing(std::time::Instant::now());
        let done = attempt().await.unwrap().unwrap();
        assert_eq!(done.index, full);
        let trace = device.finish_timing();
        let attrs: Vec<_> = trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .map(|cmd| cmd.cdb[7])
            .collect();
        assert_eq!(attrs, [0]);
        assert_eq!(
            trace
                .iter()
                .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
                .count(),
            usize::from(!cold)
        );
        let after = library.cartridge(barcode).unwrap();
        assert_eq!(after.vcr, original.vcr);
        assert_eq!(after.partitions[1].objects, original.partitions[1].objects);
        return;
    }
    if scenario == Case::MissingAfterIp {
        let mut drive = library.drive(0).fixture_sg_epoch();
        drive.fixture_set_execution_guard(Some((101, 42)));
        let log = drive.fixture_command_log_handle();
        let faults = drive.fixture_fault_handle();
        let media = library.clone();
        let id = barcode.to_owned();
        let injected = std::sync::atomic::AtomicBool::new(false);
        drive.before_command = Some(Box::new(move |cmd| {
            if cmd[0] == opcode::READ_ATTRIBUTE
                && log.lock().unwrap().contains(&opcode::WRITE_6)
                && !injected.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                assert!(media.with_cartridge_mut(&id, |cart| change_block_size(cart, 1)));
                faults.lock().unwrap().push(Fault {
                    opcode: opcode::READ_ATTRIBUTE,
                    action: FaultAction::GoodShort(4),
                    after: 0,
                    remaining: 1,
                });
            }
        }));
        drive.start_timing(std::time::Instant::now());
        let lost = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &drive,
            true,
            || true,
        ))
        .await;
        let trace = drive.finish_timing();
        assert!(matches!(
            lost,
            Err(crate::error::TapeError::ReadIntegrity(
                "普通 IP 追平写后缺少有效 VCR"
            ))
        ));
        assert!(trace.iter().any(|cmd| cmd.cdb[0] == opcode::WRITE_6));
        assert!(
            !trace
                .iter()
                .any(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
        );
        device.start_timing(std::time::Instant::now());
        assert!(
            attempt().await.is_err(),
            "目标 IP 已写实但 DP 卷标改变，不得结清"
        );
        let cold = device.finish_timing();
        no_mutations(&cold);
        for part in [1, 0] {
            assert!(
                cold.iter()
                    .any(|cmd| cmd.cdb == cdb::locate_16(part, 2, true, false))
            );
        }
        let tr = c.db.create_trx().unwrap();
        assert_eq!(tr.get(&pending, false).await.unwrap().unwrap()[32], 7);
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(full)
        );
        assert!(
            library.with_cartridge_mut(barcode, |cart| cart.partitions[1].objects[2] =
                original.partitions[1].objects[2].clone())
        );
        drop(tr);
        device.start_timing(std::time::Instant::now());
        assert_eq!(attempt().await.unwrap().unwrap().index, full);
        let recovered = device.finish_timing();
        assert!(!recovered.iter().any(|cmd| cmd.cdb[0] == opcode::WRITE_6));
        assert_eq!(
            recovered
                .iter()
                .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
                .count(),
            2
        );
        return;
    }
    if scenario == Case::Recovery {
        return Box::pin(recover(fixture, device, sibling)).await;
    }
    if scenario == Case::MissingMember {
        c.fixture_remove_deferred_body_proof(sibling).await.unwrap();
        device.start_timing(std::time::Instant::now());
        assert!(attempt().await.is_err());
        assert!(device.finish_timing().is_empty());
        let tr = c.db.create_trx().unwrap();
        assert!(tr.get(&pending, false).await.unwrap().is_none());
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(full)
        );
        return;
    }
    if scenario == Case::MissingTail {
        let tr = c.db.create_trx().unwrap();
        tr.clear(&tail);
        tr.commit().await.unwrap();
        let other = library.drive(0).fixture_sg_epoch();
        other.fixture_set_execution_guard(Some((101, 42)));
        let mut changed = false;
        other.start_timing(std::time::Instant::now());
        let lost = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &other,
            true,
            || {
                if other.command_log().contains(&opcode::READ_6) {
                    other.fixture_set_execution_guard(Some((102, 42)));
                    changed = true;
                }
                true
            },
        ))
        .await;
        assert!(changed);
        assert!(lost.is_err(), "封存回调不得把原任务移交给新许可");
        no_mutations(&other.finish_timing());
        assert!(
            c.db.create_trx()
                .unwrap()
                .get(&pending, false)
                .await
                .unwrap()
                .is_none()
        );

        device.start_timing(std::time::Instant::now());
        let result = attempt().await.unwrap().unwrap();
        let trace = device.finish_timing();
        let labels: Vec<_> = trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::LOCATE_16)
            .take(2)
            .map(|cmd| cmd.cdb.as_slice())
            .collect();
        assert_eq!(
            labels,
            [
                cdb::locate_16(1, 2, true, false),
                cdb::locate_16(0, 2, true, false)
            ]
        );
        assert_eq!(result.index, full);
        assert!(result.unload_end.is_none());
        let tr = c.db.create_trx().unwrap();
        let plan = tr.get(&history, false).await.unwrap().unwrap();
        assert_eq!((plan.len(), plan[32]), (323, 3));
        volume_write_binding::require_settled_eviction(&tr, serial, volume, full)
            .await
            .unwrap();
        return;
    }
    if scenario == Case::Controller {
        let drive = library.drive(0);
        drive.fixture_set_execution_guard(Some((101, 42)));
        drive.start_timing(std::time::Instant::now());
        let done = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &drive,
            true,
            || true,
        ))
        .await
        .unwrap()
        .unwrap();
        assert_eq!(done.index, full);
        assert_dp_first(
            &drive.finish_timing(),
            full,
            &original.partitions[1].objects,
        );
        if let Some(end) = done.unload_end {
            assert!(end.into_dispatch().is_none());
        }
        return;
    }
    if scenario == Case::Reset {
        let mut drive = library.drive(0).fixture_sg_epoch();
        drive.fixture_set_execution_guard(Some((101, 42)));
        let other = library.clone();
        drive.before_command = Some(Box::new(move |cmd| {
            if cmd == cdb::locate_16(1, 2, true, false) {
                other.reset_drive(0);
            }
        }));
        drive.start_timing(std::time::Instant::now());
        assert!(
            Box::pin(c.checkpoint_ip_for_unload(
                serial,
                route,
                epoch,
                volume,
                reservation,
                &drive,
                true,
                || true,
            ))
            .await
            .is_err()
        );
        let trace = drive.finish_timing();
        assert_eq!(
            trace
                .iter()
                .filter(|cmd| cmd.cdb == cdb::write_filemarks(0))
                .count(),
            1
        );
        assert!(!trace.iter().any(|cmd| matches!(
            cmd.cdb[0],
            opcode::WRITE_6 | opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD
        )));
        let tr = c.db.create_trx().unwrap();
        assert_eq!(tr.get(&pending, false).await.unwrap().unwrap()[32], 7);
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(full)
        );
        drop(tr);
        crate::scsi::reservation::fence(device, reservation).unwrap();
        let done = attempt().await.unwrap().unwrap();
        assert_eq!(done.index, full);
        assert!(done.unload_end.is_none());
        return;
    }
    // The first member alone is insufficient even when its DP Full is intact.
    c.fixture_toggle_deferred_debt_base(sibling).await.unwrap();
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    assert!(device.finish_timing().is_empty());
    c.fixture_toggle_deferred_debt_base(sibling).await.unwrap();
    let tr = c.db.create_trx().unwrap();
    let saved = tr.get(&tail, false).await.unwrap().unwrap().to_vec();
    tr.clear(&tail);
    tr.commit().await.unwrap();
    let other = library.drive(0);
    let mam = crate::ltfs::mam::Mam::with_partition(&other, 1);
    let mut vci = mam.read_vci_deferred().unwrap().unwrap();
    vci.generation -= 1;
    mam.write_vci_deferred(&vci).unwrap();
    assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
    device.start_timing(std::time::Instant::now());
    let mut first = true;
    let actual = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume,
        reservation,
        device,
        true,
        || std::mem::take(&mut first),
    ))
    .await;
    no_mutations(&device.finish_timing());
    assert!(
        matches!(
            actual,
            Err(crate::error::TapeError::ReadIntegrity(
                "新鲜 VCI 与 FDB 原索引冲突"
            ))
        ),
        "缺少当前卷尾不能掩盖新鲜 VCI 冲突"
    );
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&pending, false).await.unwrap().is_none());
    tr.set(&tail, &saved);
    tr.commit().await.unwrap();

    // A replacement grant cannot take over an admitted operation, even
    // if the previous writer's PR is still visible to this handle.
    for replacement in [None, Some((102, 42))] {
        let other = library.drive(0).fixture_sg_epoch();
        other.fixture_set_execution_guard(Some((101, 42)));
        let mut first = true;
        other.start_timing(std::time::Instant::now());
        let result = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &other,
            true,
            || {
                other.fixture_set_execution_guard(replacement);
                std::mem::take(&mut first)
            },
        ))
        .await;
        assert!(other.finish_timing().is_empty(), "失权后禁止探测设备");
        assert!(result.is_err());
    }
    // Save the original cursor to model an old observation after a
    // successful copy. Immutable m must prevent another IP attempt.
    let debt = active_volume::fixture_deferred_ip_debt_key(volume);
    let cursor = &debt[..debt.len() - 1];
    let tr = c.db.create_trx().unwrap();
    let original_debt = tr.get(&debt, false).await.unwrap().unwrap();
    let original_cursor = tr.get(cursor, false).await.unwrap().unwrap();
    drop(tr);
    c.fixture_conflict_ip_seal(volume);
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    no_mutations(&device.finish_timing());
    assert!(
        c.db.create_trx()
            .unwrap()
            .get(&pending, false)
            .await
            .unwrap()
            .is_none()
    );

    device.start_timing(std::time::Instant::now());
    let result = attempt().await.unwrap().unwrap();
    assert_eq!(result.index, full);
    assert_dp_first(
        &device.finish_timing(),
        full,
        &original.partitions[1].objects,
    );
    let end = result.unload_end.unwrap();
    assert_eq!(
        end.confirm_unload_position(device, reservation).unwrap().1,
        original.partitions[1].objects.len() as u64
    );
    assert!(end.into_dispatch().is_none());
    assert_eq!(
        library.cartridge(barcode).unwrap().partitions[1].objects,
        original.partitions[1].objects
    );
    let tr = c.db.create_trx().unwrap();
    volume_write_binding::require_settled_eviction(&tr, serial, volume, full)
        .await
        .unwrap();
    let record = v7_history(&tr, full).await;
    let closed_cursor = tr.get(cursor, false).await.unwrap().unwrap();
    tr.clear(&history);
    tr.set(&copy, &record);
    assert!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .is_err()
    );
    drop(tr);
    let tr = c.db.create_trx().unwrap();
    tr.set(cursor, &original_cursor);
    tr.set(&debt, &original_debt);
    tr.commit().await.unwrap();
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    assert!(device.finish_timing().is_empty());
    let tr = c.db.create_trx().unwrap();
    tr.set(cursor, &closed_cursor);
    tr.clear(&debt);
    tr.commit().await.unwrap();
    assert_eq!(
        c.active_upload_result(&sibling.request(), route)
            .await
            .unwrap(),
        Some(PublishOutcome::AlreadyApplied(1))
    );
}

fn change_block_size(cart: &mut SimCartridge, part: usize) {
    let LogicalObject::Record(bytes) = &mut cart.partitions[part].objects[2] else {
        panic!("原卷标缺失")
    };
    let mut label = crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
    label.blocksize = 256 * 1024;
    *bytes = label.to_xml().unwrap().to_vec();
}

async fn recover(
    f: Fixture<'_>,
    device: &SimTransport,
    sibling: &crate::managed_catalog::ActiveFileIntent,
) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled: full,
    } = f;
    let volume = full.volume_uuid;
    let key = active_volume::deferred_maintenance_key(volume);
    let original = library.cartridge(barcode).unwrap();
    let attempt = || {
        Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            device,
            true,
            || true,
        ))
    };
    let pending = || async {
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(full)
        );
        tr.get(&key, false).await.unwrap().unwrap().to_vec()
    };
    // Both short XML records still fit. A pair of matching but false
    // labels must not supersede the original ordinary admissions.
    assert!(library.with_cartridge_mut(barcode, |cart| {
        change_block_size(cart, 0);
        change_block_size(cart, 1);
    }));
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    let trace = device.finish_timing();
    let effects: Vec<_> = trace
        .iter()
        .filter(|cmd| {
            matches!(
                cmd.cdb[0],
                opcode::WRITE_6
                    | opcode::WRITE_FILEMARKS_6
                    | opcode::WRITE_ATTRIBUTE
                    | opcode::LOAD_UNLOAD
            )
        })
        .map(|cmd| cmd.cdb.as_slice())
        .collect();
    assert_eq!(effects, [cdb::write_filemarks(0)]);
    let sealed = pending().await;
    assert_eq!((sealed.len(), sealed[32]), (323, 7));
    for force in [false, true] {
        device.start_timing(std::time::Instant::now());
        assert!(
            Box::pin(c.checkpoint_deferred_maintenance_with_policy(
                serial,
                route,
                epoch,
                volume,
                reservation,
                device,
                force,
                || true,
            ))
            .await
            .is_err()
        );
        no_mutations(&device.finish_timing());
        assert_eq!(pending().await, sealed);
        assert!(
            library.with_cartridge_mut(barcode, |cart| cart.partitions[1].objects[2] =
                original.partitions[1].objects[2].clone())
        );
    }
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));

    // With the old IP intact, neither an idle resume nor forced recovery
    // may discard a fresh conflicting VCI or ignore a failed attribute read.
    for force in [false, true] {
        for part in [Some(1), Some(0), None] {
            if let Some(part) = part {
                let other = library.drive(0);
                let mam = crate::ltfs::mam::Mam::with_partition(&other, part);
                let mut vci = mam.read_vci_deferred().unwrap().unwrap();
                if part == 1 {
                    vci.generation -= 1;
                } else {
                    vci.generation = full.generation;
                }
                mam.write_vci_deferred(&vci).unwrap();
                assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
            } else {
                device.inject(Fault {
                    opcode: opcode::READ_ATTRIBUTE,
                    action: FaultAction::HostError(3),
                    after: 0,
                    remaining: 1,
                });
            }
            device.start_timing(std::time::Instant::now());
            let result = Box::pin(c.checkpoint_deferred_maintenance_with_policy(
                serial,
                route,
                epoch,
                volume,
                reservation,
                device,
                force,
                || true,
            ))
            .await;
            let trace = device.finish_timing();
            assert!(result.is_err(), "VCI 不可信，force={force} part={part:?}");
            no_mutations(&trace);
            assert_eq!(pending().await, sealed);
            assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
        }
    }

    // A correctly checksummed v5 cannot claim an ordinary source.
    let mut paged = sealed.clone();
    paged[32] = 5;
    let mut hash = Sha256::new();
    hash.update(b"tape-rs/deferred-ip-maintenance/1");
    hash.update(volume.as_bytes());
    hash.update(&paged[32..]);
    paged[..32].copy_from_slice(&hash.finalize());
    let tr = c.db.create_trx().unwrap();
    tr.set(&key, &paged);
    tr.commit().await.unwrap();
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    assert!(device.finish_timing().is_empty());
    let tr = c.db.create_trx().unwrap();
    tr.set(&key, &sealed);
    tr.commit().await.unwrap();

    // An open v7 needs the original members again, even on cold recovery.
    c.fixture_toggle_deferred_debt_base(sibling).await.unwrap();
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    assert!(device.finish_timing().is_empty());
    c.fixture_toggle_deferred_debt_base(sibling).await.unwrap();
    assert_eq!(pending().await, sealed);

    let other = library.drive(0);
    let mam = crate::ltfs::mam::Mam::with_partition(&other, 0);
    // The IP now completes, but only the first VCI succeeds.
    device.inject(Fault {
        opcode: opcode::WRITE_ATTRIBUTE,
        action: FaultAction::HostError(3),
        after: 1,
        remaining: 1,
    });
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    let trace = device.finish_timing();
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
            .count(),
        1
    );
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .count(),
        2
    );
    assert_eq!(pending().await, sealed);
    let written = library.cartridge(barcode).unwrap();
    assert_eq!(
        written.partitions[1].objects,
        original.partitions[1].objects
    );

    // An unrelated fresh IP hint cannot justify an already completed IP.
    let mut ip = mam.read_vci_deferred().unwrap().unwrap();
    assert_eq!(ip.generation, full.generation);
    ip.generation += 1;
    mam.write_vci_deferred(&ip).unwrap();
    assert_eq!(library.cartridge(barcode).unwrap().vcr, written.vcr);
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    no_mutations(&device.finish_timing());
    assert_eq!(pending().await, sealed);
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = written.clone()));

    // Change only the DP label after the repeat mount verified the target.
    // The independent final mount must reject this before repairing MAM.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let mut retry = library.drive(0).fixture_sg_epoch();
    retry.fixture_set_execution_guard(Some((101, 43)));
    let changed = std::sync::Arc::new(AtomicBool::new(false));
    let injected = changed.clone();
    let count = AtomicUsize::new(0);
    let media = library.clone();
    let id = barcode.to_owned();
    retry.before_command = Some(Box::new(move |cmd| {
        if cmd == cdb::locate_16(0, 2, true, false) {
            count.fetch_add(1, Ordering::SeqCst);
        } else if count.load(Ordering::SeqCst) == 2
            && cmd[0] == opcode::LOCATE_16
            && !injected.swap(true, Ordering::SeqCst)
        {
            assert!(media.with_cartridge_mut(&id, |cart| change_block_size(cart, 1)));
        }
    }));
    retry.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume,
        reservation,
        &retry,
        true,
        || true,
    ))
    .await;
    assert!(changed.load(Ordering::SeqCst));
    assert!(result.is_err(), "最后挂载的 DP 卷标不同，不得结清");
    no_mutations(&retry.finish_timing());
    assert_eq!(pending().await, sealed);
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = written.clone()));

    // The final mount passed, but a new, fresh conflicting IP hint appears
    // before MAM repair samples the device again. It must not be overwritten.
    let mut late = library.drive(0).fixture_sg_epoch();
    late.fixture_set_execution_guard(Some((101, 44)));
    let log = late.fixture_command_log_handle();
    let changed = std::sync::Arc::new(AtomicBool::new(false));
    let injected = changed.clone();
    let sibling = library.drive(0);
    late.before_command = Some(Box::new(move |cmd| {
        if cmd[0] == opcode::READ_ATTRIBUTE
            && log.lock().unwrap().contains(&opcode::WRITE_FILEMARKS_6)
            && !injected.swap(true, Ordering::SeqCst)
        {
            crate::ltfs::mam::Mam::with_partition(&sibling, 0)
                .write_vci_deferred(&ip)
                .unwrap();
        }
    }));
    late.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume,
        reservation,
        &late,
        true,
        || true,
    ))
    .await;
    assert!(changed.load(Ordering::SeqCst));
    assert!(result.is_err(), "属性修复阶段发现新鲜 VCI 冲突，不得覆盖");
    assert!(!late.finish_timing().iter().any(|cmd| matches!(
        cmd.cdb[0],
        opcode::WRITE_ATTRIBUTE | opcode::WRITE_6 | opcode::LOAD_UNLOAD
    )));
    assert_eq!(pending().await, sealed);
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = written.clone()));

    // Only the missing DP attribute may be written. Its response is lost
    // after the drive applies it, so a retry must verify both without writing.
    device.inject(Fault {
        opcode: opcode::WRITE_ATTRIBUTE,
        action: FaultAction::LoseAttributeReply,
        after: 0,
        remaining: 1,
    });
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    let lost = device.finish_timing();
    let attrs: Vec<_> = lost
        .iter()
        .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
        .map(|cmd| (cmd.cdb[7], cmd.status))
        .collect();
    assert_eq!(attrs, [(1, None)]);
    assert!(
        !lost
            .iter()
            .any(|cmd| matches!(cmd.cdb[0], opcode::WRITE_6 | opcode::LOAD_UNLOAD))
    );
    assert_eq!(pending().await, sealed);
    for part in [0, 1] {
        let mam = crate::ltfs::mam::Mam::with_partition(&other, part);
        let vci = mam.read_vci_deferred().unwrap().unwrap();
        assert_eq!(vci.generation, full.generation);
        assert!(crate::ltfs::mam::vcr_matches(
            &vci.vcr,
            &mam.read_vcr_deferred().unwrap().unwrap()
        ));
    }

    device.start_timing(std::time::Instant::now());
    let done = attempt().await.unwrap().unwrap();
    assert_eq!(done.index, full);
    assert!(done.unload_end.is_none());
    let trace = device.finish_timing();
    assert!(
        !trace
            .iter()
            .any(|cmd| matches!(cmd.cdb[0], opcode::WRITE_6 | opcode::LOAD_UNLOAD))
    );
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .count(),
        0
    );
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&key, false).await.unwrap().is_none());
    assert_eq!(
        tr.get(
            &active_volume::deferred_maintenance_history_key(full),
            false
        )
        .await
        .unwrap()
        .unwrap()
        .as_ref(),
        sealed.as_slice()
    );
    volume_write_binding::require_settled_eviction(&tr, serial, volume, full)
        .await
        .unwrap();
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Isolation {
    Seal,
    Resume,
    Takeover,
    Volume,
    Idle,
}

// Pause the public operation when it yields to FDB after the mount or
// physical pair. No production hook, device command or extra catalog key.
pub(super) async fn late_isolation(
    f: Fixture<'_>,
    device: &SimTransport,
    fault: Isolation,
    mut session: Option<Box<crate::ltfs::volume::VolumeSession>>,
) {
    let takeover = matches!(fault, Isolation::Takeover | Isolation::Resume);
    let before_seal = fault == Isolation::Seal;
    use crate::managed_catalog::DeviceClaim;
    use crate::managed_catalog::drive_ownership::{current, owner_key, store};
    use crate::scsi::reservation::{FenceOutcome, fence_expected};
    use std::task::Poll;

    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled: base,
    } = f;
    let ns = route.route.namespace;
    let volume = base.volume_uuid;
    let tail = volume_write_binding::append_tail_key(ns, volume);
    let pending = active_volume::deferred_maintenance_key(volume);
    let tr = c.db.create_trx().unwrap();
    let original = volume_write_binding::release_writer_owner_at(&tr, ns, volume, epoch)
        .await
        .unwrap();
    drop(tr);
    let mut successor;
    let (writer_epoch, key, drive, version) = if takeover {
        // v6 has both indices on tape but no VCI. v7 has not overwritten IP.
        let before = library.cartridge(barcode).unwrap();
        if base.incremental {
            device.inject(Fault {
                opcode: opcode::WRITE_ATTRIBUTE,
                action: FaultAction::HostError(3),
                after: 0,
                remaining: 1,
            });
        } else {
            assert!(library.with_cartridge_mut(barcode, |cart| change_block_size(cart, 1)));
        }
        assert!(
            Box::pin(c.checkpoint_ip_for_unload_in_session(
                serial,
                route,
                epoch,
                volume,
                reservation,
                device,
                true,
                session.take(),
                || true,
            ))
            .await
            .is_err()
        );
        if !base.incremental {
            assert!(library.with_cartridge_mut(barcode, |cart| *cart = before));
        }
        let mut next = original.clone();
        next.claim = DeviceClaim {
            node: 2,
            round: 102,
        };
        let key = next.claim.reservation();
        successor = library.drive_as(0, 2).fixture_sg_epoch();
        successor.fixture_set_execution_guard(Some((next.claim.round, 43)));
        assert!(matches!(
            fence_expected(&successor, key, Some(reservation)).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        let tr = c.db.create_trx().unwrap();
        let owner = owner_key(ns, serial, &next.drive);
        let mut record = current(&tr, &owner).await.unwrap().unwrap();
        record.claim = next.claim;
        store(&tr, &owner, record).unwrap();
        tr.commit().await.unwrap();
        let new_epoch = c.bind_volume_writer(serial, route, &next).await.unwrap();
        assert!(new_epoch > epoch);
        if fault == Isolation::Resume {
            // The post-mount check is read-only. Commit the isolation before
            // that transaction obtains its read version.
            use std::sync::atomic::{AtomicBool, Ordering};
            let once = AtomicBool::new(false);
            let catalog = c.clone();
            let serial = serial.to_owned();
            let owner = original.clone();
            successor.before_command = Some(Box::new(move |cmd| {
                if cmd[0] == opcode::READ_6 && !once.swap(true, Ordering::SeqCst) {
                    futures_executor::block_on(report_isolation(
                        &catalog, &serial, route, &owner, epoch, true,
                    ));
                }
            }));
        }
        (
            new_epoch,
            key,
            &successor,
            if base.incremental { 6 } else { 7 },
        )
    } else if base.incremental && !before_seal {
        (
            epoch,
            reservation,
            device,
            if fault == Isolation::Idle { 4 } else { 6 },
        )
    } else {
        let tr = c.db.create_trx().unwrap();
        tr.clear(&tail);
        tr.commit().await.unwrap();
        (epoch, reservation, device, 3)
    };
    let tr = c.db.create_trx().unwrap();
    let saved_tail = tr.get(&tail, false).await.unwrap();
    assert_eq!(
        saved_tail.is_some(),
        takeover || (base.incremental && !before_seal)
    );
    if let Some(raw) = &saved_tail {
        assert_eq!(
            volume_write_binding::current_append_eod(raw, writer_epoch, base)
                .unwrap()
                .is_some(),
            !takeover
        );
    }
    drop(tr);
    let start = drive.command_log().len();
    let after_mount = before_seal || fault == Isolation::Resume;
    let boundary = if after_mount {
        opcode::READ_6
    } else {
        opcode::WRITE_ATTRIBUTE
    };
    let mut work = Box::pin(async {
        if fault == Isolation::Idle {
            c.checkpoint_deferred_maintenance_at(
                serial,
                route,
                writer_epoch,
                volume,
                key,
                drive,
                false,
                || true,
                chrono::Utc::now() + chrono::Duration::seconds(301),
            )
            .await
        } else {
            c.checkpoint_ip_for_unload_in_session(
                serial,
                route,
                writer_epoch,
                volume,
                key,
                drive,
                true,
                session,
                || true,
            )
            .await
            .map(|done| done.map(|completion| completion.index))
        }
    });
    std::future::poll_fn(|cx| {
        assert!(
            work.as_mut().poll(cx).is_pending(),
            "未在设备完成后等待 FDB"
        );
        if drive.command_log()[start..].contains(&boundary) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    let issued = drive.command_log();
    assert_eq!(
        issued[start..]
            .iter()
            .filter(|&&op| op == opcode::WRITE_ATTRIBUTE)
            .count(),
        if after_mount { 0 } else { 2 }
    );
    if takeover && base.incremental {
        assert!(
            !issued[start..].contains(&opcode::WRITE_6),
            "接管不得重写 v6 索引"
        );
    }
    let tr = c.db.create_trx().unwrap();
    let plan = tr.get(&pending, false).await.unwrap();
    assert_eq!(
        plan.as_ref().map(|p| p[32]),
        (!before_seal).then_some(version)
    );
    drop(tr);
    if fault != Isolation::Resume {
        report_isolation(c, serial, route, &original, epoch, takeover).await;
    }
    let result = work.await;

    if base.incremental {
        // A second attempt under the still-active restriction must leave
        // the original plan untouched before even remounting the volume.
        assert!(
            Box::pin(c.checkpoint_ip_for_unload(
                serial,
                route,
                writer_epoch,
                volume,
                key,
                drive,
                true,
                || true,
            ))
            .await
            .is_err()
        );
    }
    let tr = c.db.create_trx().unwrap();
    assert_eq!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .unwrap(),
        Some(base),
        "实读后出现隔离，不得结清"
    );
    assert!(result.is_err());
    assert_eq!(
        c.observed_active_volume_index(serial, volume)
            .await
            .unwrap(),
        base
    );
    assert_eq!(drive.command_log().len(), issued.len());
    assert_eq!(
        tr.get(&pending, false).await.unwrap().as_deref(),
        plan.as_deref()
    );
    assert_eq!(
        tr.get(&tail, false).await.unwrap().as_deref(),
        saved_tail.as_deref()
    );
    let mut target = base;
    if base.incremental {
        target.generation += 1;
    }
    assert!(
        tr.get(
            &active_volume::deferred_maintenance_history_key(target),
            false
        )
        .await
        .unwrap()
        .is_none()
    );
}

async fn report_isolation(
    c: &ManagedCatalog,
    serial: &str,
    route: ActiveLibraryRoute,
    original: &crate::managed_catalog::drive_ownership::DriveReadOwner,
    epoch: u64,
    takeover: bool,
) {
    use crate::managed_catalog::WriteFault;
    let error = TapeMonitorError {
        operation: "write".into(),
        cdb: vec![10, 0, 0, 0, 0, 0],
        observed_at: crate::ltfs::label::ltfs_time_now(),
        status: Some(2),
        sense_key: Some(4),
        asc: Some(0x44),
        ascq: Some(0),
        raw_sense: vec![0x72, 4, 0x44, 0, 0, 0, 0, 0],
        received_sense_len: 8,
        message: "原写驱迟到的故障报告".into(),
    };
    c.record_write_isolation(
        serial,
        route,
        original,
        Some(epoch),
        Uuid::new_v4(),
        if takeover {
            WriteFault::Drive
        } else {
            WriteFault::Volume
        },
        &error,
        None,
    )
    .await
    .unwrap();
}
