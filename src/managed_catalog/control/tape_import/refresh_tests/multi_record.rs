//! Multi-record Full indexes through the ordinary SG and isolated FDB paths.
use super::*;
use crate::ltfs::index::Xattr;
use crate::ltfs::volume::{LtfsVolume, P0_INDEX_BLOCK};
use crate::managed_catalog::ActiveIndexIdentity;
use crate::scsi::cdb::opcode;
use crate::scsi::onboarding_test_fixture::{
    LogicalObject, SimCartridge, SimPartition, SimTransport,
};
use crate::scsi::reservation::ReservationKey;
use crate::tape::commands::BATCH_RECORD_BYTES;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Case {
    CrossBoundary,
    TwoOldRecords,
    LostSecondWrite,
    IncrementalHome,
}

impl Case {
    pub(super) fn old_records(self) -> usize {
        if self == Self::TwoOldRecords { 2 } else { 1 }
    }
}

pub(super) fn seed(device: &SimTransport, reservation: ReservationKey, scenario: Case) {
    let bytes = if scenario == Case::TwoOldRecords {
        530_000
    } else {
        524_156
    };
    let mut volume = LtfsVolume::mount(device).unwrap();
    volume.set_reservation_guard(Some(reservation));
    // Import real directories without changing the fixture's initial file count.
    // At 524,156 bytes the next four files push both Fulls over 512 KiB.
    let attr = |len| Xattr {
        key: "user.archive".into(),
        value: "x".repeat(len),
        base64: false,
    };
    for i in 0..16 {
        let path = format!("/catalog-{i}");
        volume.create_directory(&path).unwrap();
        volume
            .set_node_xattr(&path, attr(if i == 0 { 1 } else { 32_768 }), true, false)
            .unwrap();
    }
    let mut index = volume.staged_index().clone();
    index.previous_location = Some(index.self_location);
    index.self_location.start_block = volume.append_position() + 1;
    volume
        .set_node_xattr(
            "/catalog-0",
            attr(bytes + 1 - index.to_xml().unwrap().len()),
            false,
            true,
        )
        .unwrap();
    volume.commit().unwrap();
    assert_eq!(volume.index().to_xml().unwrap().len(), bytes);
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，A2 单记录旧 IP 追平双记录 DP Full"]
fn sg_a2_catches_up_two_record_full() {
    run_body_fixture(BodyCase::MultiRecord(Case::CrossBoundary));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，A2 核验旧 IP 两条记录后追平同代 Full"]
fn sg_a2_verifies_two_old_records_before_overwrite() {
    run_body_fixture(BodyCase::MultiRecord(Case::TwoOldRecords));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，A2 第二条 IP 记录结果未知时保留原计划且禁止重发"]
fn sg_a2_unknown_second_ip_record_preserves_original_plan() {
    run_body_fixture(BodyCase::MultiRecord(Case::LostSecondWrite));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，A1 原写驱将增量结清为双记录 DP 和 IP Full"]
fn sg_a1_original_writer_commits_two_record_pair() {
    run_body_fixture(BodyCase::MultiRecord(Case::IncrementalHome));
}

fn two_records(partition: &SimPartition, start: u64) -> Vec<u8> {
    use LogicalObject::{Filemark, Record};
    assert_eq!(partition.flushed, partition.objects.len());
    let [Filemark, Record(first), Record(last), Filemark] =
        &partition.objects[start as usize - 1..]
    else {
        panic!("索引必须包含起止标记和两条记录");
    };
    assert_eq!(first.len(), BATCH_RECORD_BYTES);
    assert!((1..BATCH_RECORD_BYTES).contains(&last.len()));
    [first.as_slice(), last].concat()
}

pub(super) fn assert_pair(cart: &SimCartridge, full: ActiveIndexIdentity) -> [usize; 2] {
    let dp = &cart.partitions[1];
    let xml = two_records(dp, full.location.start_block);
    assert_eq!(<[u8; 32]>::from(Sha256::digest(&xml)), full.sha256);
    let dp_full = LtfsIndex::parse(&xml).unwrap();
    assert_eq!(dp_full.self_location, full.location);
    assert_eq!(dp_full.generation, full.generation);
    let ip_xml = two_records(&cart.partitions[0], P0_INDEX_BLOCK);
    let ip = LtfsIndex::parse(&ip_xml).unwrap();
    assert!(!ip.incremental);
    assert_eq!(ip.generation, full.generation);
    assert_eq!(ip.previous_location, Some(full.location));
    assert_eq!(ip.volume_uuid, full.volume_uuid);
    assert_eq!(ip.self_location.start_block, P0_INDEX_BLOCK);
    assert!(ip.root == dp_full.root, "IP/DP 目录不同");
    [ip_xml.len(), xml.len()]
}

pub(super) async fn catch_up(
    fixture: &incremental_home::Fixture<'_>,
    device: &SimTransport,
    full: ActiveIndexIdentity,
    history: &[u8],
    scenario: Case,
) {
    let c = fixture.catalog;
    let serial = fixture.serial;
    let route = fixture.route;
    let epoch = fixture.epoch;
    let reservation = fixture.reservation;
    let cart = || fixture.library.cartridge(fixture.barcode).unwrap();
    let before = cart();
    let old_ip = &before.partitions[0];
    assert_eq!(
        old_ip.objects.len(),
        P0_INDEX_BLOCK as usize + scenario.old_records() + 1
    );
    let dp = &before.partitions[1];
    let eod = dp.objects.len() as u64;
    c.verify_append_tail(serial, route, epoch, full, eod)
        .await
        .unwrap();
    assert!(
        c.verify_append_tail(serial, route, epoch, full, full.location.start_block + 2)
            .await
            .is_err()
    );
    assert!(
        c.verify_settled_writer_boundary(serial, route, epoch, full, eod)
            .await
            .is_err()
    );

    if scenario == Case::LostSecondWrite {
        unknown_second_write(fixture, device, full).await;
        return;
    }
    device.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload_in_session(
        serial,
        route,
        epoch,
        full.volume_uuid,
        reservation,
        device,
        true,
        None,
        || true,
    ))
    .await
    .unwrap()
    .unwrap();
    let trace = device.finish_timing();
    assert_eq!(result.index, full);
    let mut partitions = vec![1];
    let mut writes = Vec::new();
    let mut old_reads = Vec::new();
    for cmd in &trace {
        match cmd.cdb[0] {
            opcode::LOCATE_16 => partitions.push(cmd.cdb[3]),
            opcode::READ_6 if writes.is_empty() && partitions.last() == Some(&0) => {
                old_reads.push(cmd.transferred_bytes.unwrap());
            }
            opcode::WRITE_6 => {
                assert_eq!(partitions.last(), Some(&0));
                writes.push(cmd.transferred_bytes.unwrap());
            }
            _ => {}
        }
    }
    let expected: Vec<_> = old_ip.objects[P0_INDEX_BLOCK as usize - 1..]
        .iter()
        .map(|object| match object {
            LogicalObject::Filemark => 0,
            LogicalObject::Record(bytes) => bytes.len(),
        })
        .collect();
    assert!(old_reads.ends_with(&expected), "覆盖前旧 IP 缺少记录或标记");
    partitions.dedup();
    assert_eq!(partitions, [1, 0, 1]);
    let after = cart();
    assert!(
        after.partitions[1].objects == dp.objects,
        "追平 IP 改变了 DP"
    );
    let [ip_len, dp_len] = assert_pair(&after, full);
    assert_eq!(writes, [BATCH_RECORD_BYTES, ip_len - BATCH_RECORD_BYTES]);
    super::ordinary_home::assert_dp_first(&trace, full, &dp.objects);
    let expected = [ip_len, dp_len].map(|len| [0, BATCH_RECORD_BYTES, len - BATCH_RECORD_BYTES, 0]);
    let readbacks =
        ip_readback::assert_final_full_readback(&trace, full.location.start_block, false);
    assert_eq!(
        readbacks, expected,
        "IP 和 DP 必须各实读起止标记和两条完整记录"
    );
    let end = result.unload_end.expect("同代追平后需要可复验的 SG 末端");
    assert_eq!(
        end.confirm_unload_position(device, reservation).unwrap().1,
        eod
    );
    c.verify_settled_writer_boundary(serial, route, epoch, full, eod)
        .await
        .unwrap();
    assert!(
        c.verify_settled_writer_boundary(serial, route, epoch, full, eod - 1)
            .await
            .is_err()
    );

    // The original m proves only DP Full. Hide mi in this transaction alone.
    let volume = full.volume_uuid;
    let tr = c.db.create_trx().unwrap();
    tr.clear(&active_volume::deferred_ip_catchup_history_key(full));
    let debt = active_volume::deferred_ip_debt_at(&tr, volume).await;
    let eviction = volume_write_binding::require_settled_eviction(&tr, serial, volume, full).await;
    assert!(matches!(debt, Err(CatalogError::Corrupt(_))), "{debt:?}");
    assert!(
        matches!(eviction, Err(CatalogError::Corrupt(_))),
        "{eviction:?}"
    );
    drop(tr);
    incremental_home::assert_idle_full_settled(fixture, full, history).await;
}

async fn unknown_second_write(
    fixture: &incremental_home::Fixture<'_>,
    device: &SimTransport,
    full: ActiveIndexIdentity,
) {
    use crate::error::TapeError;
    use crate::scsi::onboarding_test_fixture::{Fault, FaultAction};
    let c = fixture.catalog;
    let id = full.volume_uuid;
    let cart = || fixture.library.cartridge(fixture.barcode).unwrap();
    let before = cart();
    device.inject(Fault {
        opcode: opcode::WRITE_6,
        action: FaultAction::HostError(3),
        after: 1,
        remaining: 1,
    });
    let attempt = || {
        Box::pin(c.checkpoint_ip_for_unload_in_session(
            fixture.serial,
            fixture.route,
            fixture.epoch,
            id,
            fixture.reservation,
            device,
            true,
            None,
            || true,
        ))
    };
    device.start_timing(std::time::Instant::now());
    let error = attempt().await.err().expect("第二条 IP WRITE 必须失败");
    assert!(
        matches!(&error, TapeError::CommitFailed { source, .. } if matches!(**source, TapeError::ScsiHost(3))),
        "{error:?}"
    );
    let trace = device.finish_timing();
    let writes: Vec<_> = trace
        .iter()
        .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
        .collect();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].transferred_bytes, Some(BATCH_RECORD_BYTES));
    assert!(writes[1].status.is_none());
    assert!(
        !trace
            .iter()
            .any(|cmd| matches!(cmd.cdb[0], opcode::LOAD_UNLOAD | opcode::WRITE_ATTRIBUTE))
    );
    let partial = cart();
    assert!(partial.partitions[1].objects == before.partitions[1].objects);
    assert!(
        matches!(&partial.partitions[0].objects[P0_INDEX_BLOCK as usize..], [LogicalObject::Record(bytes)] if bytes.len() == BATCH_RECORD_BYTES)
    );
    let verify = || async {
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, id).await.unwrap(),
            Some(full)
        );
        assert!(
            volume_write_binding::require_settled_eviction(&tr, fixture.serial, id, full)
                .await
                .is_err()
        );
        tr.get(&active_volume::deferred_maintenance_key(id), false)
            .await
            .unwrap()
            .unwrap()
            .to_vec()
    };
    let sealed = verify().await;
    assert_eq!((sealed.len(), sealed[32]), (323, 7));
    device.start_timing(std::time::Instant::now());
    assert!(attempt().await.is_err());
    let recovery = device.finish_timing();
    incremental_home::no_mutations(&recovery);
    assert_eq!(verify().await, sealed);
    assert!(cart().partitions[0].objects == partial.partitions[0].objects);
}
