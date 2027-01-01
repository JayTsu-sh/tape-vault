//! Original IP evidence when promoting an incremental DP head to Full.
use super::*;
use crate::scsi::cdb::opcode;
use crate::scsi::onboarding_test_fixture::{
    Fault, FaultAction, LogicalObject, SimCommandTiming, SimLibrary, SimQuirks, SimTransport,
};
use crate::scsi::transport::ScsiTransport;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

fn data_label_seeks(trace: &[SimCommandTiming]) -> usize {
    trace
        .iter()
        .filter(|c| c.cdb == crate::scsi::cdb::locate_16(1, 2, true, false))
        .count()
}

fn before_full_partitions(trace: &[SimCommandTiming]) -> Vec<u8> {
    let mut path: Vec<_> = trace
        .iter()
        .take_while(|c| c.cdb[0] != opcode::WRITE_6)
        .filter(|c| c.cdb[0] == opcode::LOCATE_16)
        .map(|c| c.cdb[3])
        .collect();
    path.dedup();
    path
}

pub(super) fn assert_new_pair(trace: &[SimCommandTiming], records: usize) {
    // New full pair, including the two durability barriers. The final
    // construct read verifies the IP EOD before the return to DP.
    let commands: Vec<_> = trace.iter().map(|cmd| &cmd.cdb).collect();
    let count = |op| commands.iter().filter(|c| c[0] == op).count();
    assert_eq!(count(opcode::WRITE_6), 2 * records);
    assert_eq!(count(opcode::WRITE_FILEMARKS_6), 6);
    assert_eq!(count(opcode::WRITE_ATTRIBUTE), 2);
    let written = commands
        .iter()
        .rposition(|c| c[0] == opcode::WRITE_6)
        .unwrap();
    let mut after = commands[written..]
        .iter()
        .filter(|c| c[0] == opcode::LOCATE_16);
    let ip = crate::scsi::cdb::locate_eod_16(0);
    assert_eq!(
        after.clone().filter(|c| c.as_slice() == ip).count(),
        1,
        "归槽新 IP 只需一次实际 EOD 核验"
    );
    assert_eq!(
        after.next().unwrap().as_slice(),
        crate::scsi::cdb::locate_16(0, crate::ltfs::volume::P0_INDEX_BLOCK - 1, true, false)
    );
    assert_eq!(after.next().unwrap().as_slice(), ip);
}

pub(super) fn assert_old_ip_read(trace: &[SimCommandTiming], sg: bool) {
    assert_old_ip_records(trace, sg, 1);
}

fn assert_old_ip_records(trace: &[SimCommandTiming], sg: bool, records: usize) {
    if sg {
        assert_eq!(
            before_full_partitions(trace),
            [1, 0, 1],
            "SG 应在去 IP 前完成原 DP 实读"
        );
        let before: Vec<_> = trace
            .iter()
            .take_while(|c| c.cdb[0] != opcode::WRITE_6)
            .filter(|c| c.cdb[0] == opcode::LOCATE_16)
            .map(|c| c.cdb.as_slice())
            .collect();
        let index = before.iter().position(|c| c[3] == 0).unwrap();
        let back = before.iter().rposition(|c| c[3] == 0).unwrap();
        assert_eq!(
            before[index],
            crate::scsi::cdb::locate_16(0, 2, true, false)
        );
        assert_eq!(before[back], crate::scsi::cdb::locate_eod_16(0));
        assert_eq!(
            before[index - 1],
            crate::scsi::cdb::locate_16(1, 2, true, false)
        );
        assert!(before[..index].contains(&crate::scsi::cdb::locate_eod_16(1).as_slice()));
        assert_eq!(before[back + 1], crate::scsi::cdb::locate_eod_16(1));
        assert_eq!(
            before[back + 2],
            before[0],
            "回到 DP 后再核验原增量起始标记"
        );
        assert_eq!(*before.last().unwrap(), crate::scsi::cdb::locate_eod_16(1));
        let seeks: Vec<_> = trace
            .iter()
            .take_while(|c| c.cdb[0] != opcode::WRITE_FILEMARKS_6)
            .filter(|c| matches!(c.cdb[0], opcode::LOCATE_16 | opcode::SPACE_6))
            .map(|c| c.cdb.as_slice())
            .collect();
        let eod = crate::scsi::cdb::locate_eod_16(1);
        let local = crate::scsi::cdb::space(3, 0);
        if trace.iter().any(|c| c.cdb[0] == opcode::WRITE_FILEMARKS_6) {
            assert!(seeks.ends_with(&[&eod, &local, &eod]), "封存后仍需独立定位");
        } else {
            assert!(
                seeks.ends_with(&[&eod, &local]),
                "让位前同区复核真实 DP 卷尾"
            );
        }
    } else {
        assert_eq!(
            before_full_partitions(trace),
            [0, 1],
            "归槽写前不应再返回原 IP"
        );
    }
    assert_eq!(
        data_label_seeks(trace),
        usize::from(sg),
        "仅在已有同次装载的控制器证明时复用 DP 卷标"
    );
    // In both orders, IP verification must read both marks, the retained XML
    // and real EOD immediately before returning to DP.
    let on_ip = trace
        .iter()
        .position(|c| c.cdb[0] == opcode::LOCATE_16 && c.cdb[3] == 0)
        .unwrap();
    let to_dp = on_ip
        + trace[on_ip..]
            .iter()
            .position(|c| c.cdb[0] == opcode::LOCATE_16 && c.cdb[3] == 1)
            .unwrap();
    let ip_reads: Vec<_> = trace[..to_dp]
        .iter()
        .rev()
        .filter(|c| c.cdb[0] == opcode::READ_6)
        .take(records + 2)
        .map(|c| c.transferred_bytes.unwrap())
        .collect();
    assert_eq!(ip_reads.len(), records + 2);
    assert_eq!((ip_reads[0], ip_reads[records + 1]), (0, 0));
    assert!(ip_reads[1..=records].iter().all(|n| *n > 0));
    assert_eq!(
        trace[..to_dp]
            .iter()
            .rev()
            .find(|c| c.cdb[0] == opcode::LOCATE_16)
            .unwrap()
            .cdb,
        crate::scsi::cdb::locate_eod_16(0)
    );
}

pub(super) fn no_mutations(commands: &[SimCommandTiming]) {
    assert!(!commands.iter().any(|r| matches!(
        r.cdb[0],
        opcode::WRITE_6 | opcode::WRITE_FILEMARKS_6 | opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD
    )));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，原写驱末次发令后的卷隔离阻止 v6 结清"]
fn sg_a1_original_writer_checks_isolation_at_settlement() {
    run_body_fixture(BodyCase::IncrementalIsolation(
        ordinary_home::Isolation::Volume,
    ));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，空闲 DP Full 末次发令后的卷隔离阻止提升卷头"]
fn idle_dp_full_checks_isolation_at_settlement() {
    run_body_fixture(BodyCase::IncrementalIsolation(
        ordinary_home::Isolation::Idle,
    ));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，接管恢复 v6 时末次发令后的原写驱隔离阻止结清"]
fn sg_a1_takeover_checks_isolation_at_settlement() {
    run_body_fixture(BodyCase::IncrementalIsolation(
        ordinary_home::Isolation::Takeover,
    ));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，缺尾时挂载后的卷隔离阻止封存增量转 Full 计划"]
fn sg_a1_missing_tail_checks_isolation_at_seal() {
    run_body_fixture(BodyCase::IncrementalIsolation(
        ordinary_home::Isolation::Seal,
    ));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，接管 v6 实读期间原写驱隔离阻止补写属性"]
fn sg_a1_takeover_checks_isolation_before_repair() {
    run_body_fixture(BodyCase::IncrementalIsolation(
        ordinary_home::Isolation::Resume,
    ));
}

pub(super) struct Fixture<'a> {
    pub catalog: &'a ManagedCatalog,
    pub serial: &'a str,
    pub route: ActiveLibraryRoute,
    pub epoch: u64,
    pub reservation: crate::scsi::reservation::ReservationKey,
    pub library: &'a SimLibrary,
    pub barcode: &'a str,
    pub settled: crate::managed_catalog::ActiveIndexIdentity,
}

pub(super) async fn idle_dp_full(
    fixture: Fixture<'_>,
    device: &SimTransport,
    multi_record: Option<super::multi_record::Case>,
) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume = settled.volume_uuid;
    let original = library.cartridge(barcode).unwrap();
    device.start_timing(std::time::Instant::now());
    let full = Box::pin(c.checkpoint_deferred_maintenance_at(
        serial,
        route,
        epoch,
        volume,
        reservation,
        device,
        false,
        || true,
        chrono::Utc::now() + chrono::Duration::seconds(301),
    ))
    .await
    .unwrap()
    .unwrap();
    let trace = device.finish_timing();
    assert_old_ip_records(
        &trace,
        true,
        multi_record.map_or(1, super::multi_record::Case::old_records),
    );
    let first_mark = trace
        .iter()
        .position(|c| c.cdb[0] == opcode::WRITE_FILEMARKS_6)
        .unwrap();
    assert_periodic_end(&trace[first_mark..], Vcr::Valid);
    let count = |op| trace.iter().filter(|c| c.cdb[0] == op).count();
    assert_eq!(
        count(opcode::WRITE_6),
        if multi_record.is_some() { 2 } else { 1 }
    );
    let marks: Vec<_> = trace
        .iter()
        .filter(|c| c.cdb[0] == opcode::WRITE_FILEMARKS_6)
        .map(|c| c.cdb.as_slice())
        .collect();
    assert_eq!(
        marks,
        [
            crate::scsi::cdb::write_filemarks_immediate(1),
            crate::scsi::cdb::write_filemarks(1),
            crate::scsi::cdb::write_filemarks(0),
        ]
    );
    assert_eq!(count(opcode::WRITE_ATTRIBUTE), 2);
    assert_eq!(count(opcode::LOAD_UNLOAD), 0);
    assert_eq!(full.generation, settled.generation + 1);
    assert!(!full.incremental);
    let after = library.cartridge(barcode).unwrap();
    assert_eq!(after.partitions[0].objects, original.partitions[0].objects);
    assert_eq!(
        full.location.start_block,
        original.partitions[1].objects.len() as u64 + 1
    );
    let tr = c.db.create_trx().unwrap();
    let history = tr
        .get(
            &active_volume::deferred_maintenance_history_key(full),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((history.len(), history[32]), (435, 4));
    assert_eq!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .unwrap(),
        Some(full)
    );
    assert!(
        volume_write_binding::require_settled_eviction(&tr, serial, volume, full)
            .await
            .is_err()
    );
    drop(tr);

    if let Some(scenario) = multi_record {
        super::multi_record::catch_up(&fixture, device, full, &history, scenario).await;
        return;
    }

    // The original return must copy this exact Full to IP without another DP write.
    device.start_timing(std::time::Instant::now());
    let pair = Box::pin(c.checkpoint_ip_for_unload_in_session(
        serial,
        route,
        epoch,
        volume,
        reservation,
        device,
        true,
        None,
        || true,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(pair.index, full);
    super::ordinary_home::assert_dp_first(
        &device.finish_timing(),
        full,
        &after.partitions[1].objects,
    );
    let pos = device.command_log().len();
    let end = pair.unload_end.unwrap();
    assert_eq!(
        end.confirm_unload_position(device, reservation).unwrap().1,
        after.partitions[1].objects.len() as u64
    );
    assert_eq!(
        &device.command_log()[pos..],
        &[
            opcode::READ_POSITION,
            opcode::SPACE_6,
            opcode::READ_POSITION,
            opcode::READ_ATTRIBUTE
        ]
    );
    assert!(end.into_dispatch().is_none());
    assert_eq!(
        library.cartridge(barcode).unwrap().partitions[1].objects,
        after.partitions[1].objects
    );
    assert_idle_full_settled(&fixture, full, &history).await;
}

pub(super) async fn assert_idle_full_settled(
    fixture: &Fixture<'_>,
    full: crate::managed_catalog::ActiveIndexIdentity,
    history: &[u8],
) {
    let volume = full.volume_uuid;
    let tr = fixture.catalog.db.create_trx().unwrap();
    assert!(
        tr.get(&active_volume::deferred_maintenance_key(volume), false)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .unwrap()
            .is_none()
    );
    volume_write_binding::require_settled_eviction(&tr, fixture.serial, volume, full)
        .await
        .unwrap();
    let source = tr
        .get(
            &active_volume::deferred_maintenance_history_key(full),
            false,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&*source, history);
    let copy = tr
        .get(&active_volume::deferred_ip_catchup_history_key(full), false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((copy.len(), copy[32]), (323, 7));
    assert_eq!(&copy[259..291], &Sha256::digest(history)[..]);
}

pub(super) async fn check_preflight(fixture: Fixture<'_>, device: &SimTransport, idle: bool) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume_id = settled.volume_uuid;
    let original = library.cartridge(barcode).unwrap();
    #[derive(Clone, Copy, PartialEq)]
    enum Trial {
        Sg,
        WrongPartition,
        SpaceError,
        MissingVcr,
        ExtendedDp,
        ReplacedDp,
        ChangedIp,
        ChangedIpAtDpLabel,
        ChangedLabel,
        ColdController,
        RevokedLabel,
        RevokedAtFinalPr,
        BusyProof,
        StaleLabel,
        ConflictingRecord,
        LostToken,
    }
    use Trial::*;
    let unchanged = async || {
        let tr = c.db.create_trx().unwrap();
        assert!(
            tr.get(&active_volume::deferred_maintenance_key(volume_id), false)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume_id)
                .await
                .unwrap(),
            Some(settled)
        );
    };
    let future = chrono::Utc::now() + chrono::Duration::seconds(301);
    if idle {
        for replacement in [None, Some((102, 42))] {
            // Revoke the original grant between the FDB read and the first CDB.
            // A failed qualification must never fall back to an ordinary mount.
            let drive = library.drive(0).fixture_sg_epoch();
            drive.fixture_set_execution_guard(Some((101, 42)));
            let result = Box::pin(c.checkpoint_deferred_maintenance_at(
                serial,
                route,
                epoch,
                volume_id,
                reservation,
                &drive,
                false,
                || {
                    drive.fixture_set_execution_guard(replacement);
                    true
                },
                future,
            ))
            .await;
            assert!(result.is_err());
            assert!(drive.command_log().is_empty());
            unchanged().await;
        }
    }
    let preflight = async |drive: &SimTransport| {
        let mut allowed = true;
        let admit = || std::mem::take(&mut allowed);
        if idle {
            Box::pin(c.checkpoint_deferred_maintenance_at(
                serial,
                route,
                epoch,
                volume_id,
                reservation,
                drive,
                false,
                admit,
                future,
            ))
            .await
        } else {
            Box::pin(c.checkpoint_ip_for_unload(
                serial,
                route,
                epoch,
                volume_id,
                reservation,
                drive,
                true,
                admit,
            ))
            .await
            .map(|done| done.map(|completion| completion.index))
        }
    };
    for case in [
        Sg,
        WrongPartition,
        SpaceError,
        MissingVcr,
        ExtendedDp,
        ReplacedDp,
        ChangedIp,
        ChangedIpAtDpLabel,
        ChangedLabel,
        ColdController,
        RevokedLabel,
        RevokedAtFinalPr,
        BusyProof,
        StaleLabel,
        ConflictingRecord,
        LostToken,
    ] {
        let controller = matches!(
            case,
            ColdController
                | RevokedLabel
                | RevokedAtFinalPr
                | BusyProof
                | StaleLabel
                | ConflictingRecord
                | LostToken
        );
        if idle && controller {
            continue;
        }
        let mut drive = if controller {
            library.drive(0)
        } else {
            library.drive(0).fixture_sg_epoch()
        };
        drive.fixture_set_execution_guard(Some((101, 42)));
        assert_eq!(drive.medium_change_token().is_some(), controller);
        let held = if case == BusyProof {
            crate::ltfs::volume::read_label_pair(&drive).unwrap();
            Some(drive.retained_partition_record(1, 2).unwrap().unwrap())
        } else {
            None
        };
        let changed = Arc::new(AtomicBool::new(false));
        if case == WrongPartition {
            let injected = changed.clone();
            let other = library.drive(0);
            drive.before_command = Some(Box::new(move |cdb| {
                if cdb == crate::scsi::cdb::space(3, 0) {
                    crate::tape::commands::TapeDrive::new(&other)
                        .deferred_locate(0, None)
                        .unwrap();
                    injected.store(true, Ordering::SeqCst);
                }
            }));
        } else if case == SpaceError {
            drive.inject(Fault {
                opcode: opcode::SPACE_6,
                action: FaultAction::HostError(3),
                after: 0,
                remaining: 1,
            });
        } else if case == MissingVcr {
            drive.inject(Fault {
                opcode: opcode::READ_ATTRIBUTE,
                action: FaultAction::GoodShort(4),
                after: 0,
                remaining: 1,
            });
        } else if matches!(
            case,
            ChangedIp | ChangedIpAtDpLabel | LostToken | ExtendedDp | ReplacedDp
        ) {
            // A second handle with the same reservation can write without changing
            // the first handle's epoch. A valid VCR is not a global mutation token.
            library.set_quirks(SimQuirks {
                vcr_never_changes: true,
                ..Default::default()
            });
            let injected = changed.clone();
            let dp_start = settled.location.start_block;
            let replacement = if case == ReplacedDp {
                let LogicalObject::Record(bytes) =
                    &original.partitions[1].objects[dp_start as usize]
                else {
                    panic!("DP 增量")
                };
                let mut record = bytes.to_vec();
                record[0] ^= 1;
                Some(record)
            } else {
                None
            };
            let other = library.drive(0);
            drive.before_command = Some(Box::new(move |cdb| {
                let trigger = if case == ChangedIpAtDpLabel {
                    cdb == crate::scsi::cdb::locate_16(1, 2, true, false)
                } else {
                    cdb[0] == opcode::LOCATE_16 && cdb[3] == u8::from(case == LostToken)
                };
                if trigger && !injected.swap(true, Ordering::SeqCst) {
                    let tape = crate::tape::commands::TapeDrive::new(&other);
                    if let Some(record) = &replacement {
                        tape.deferred_locate(1, Some(dp_start)).unwrap();
                        tape.deferred_write_record(record).unwrap();
                        tape.deferred_filemark(1, false).unwrap();
                        return;
                    }
                    if case == ExtendedDp {
                        tape.deferred_locate(1, None).unwrap();
                        tape.deferred_write_record(b"unaccounted tail").unwrap();
                        return;
                    }
                    tape.deferred_locate(0, Some(crate::ltfs::volume::P0_INDEX_BLOCK))
                        .unwrap();
                    tape.deferred_write_record(b"conflicting IP").unwrap();
                    tape.deferred_filemark(1, false).unwrap();
                }
            }));
        } else if matches!(case, RevokedLabel | RevokedAtFinalPr) {
            crate::ltfs::volume::read_label_pair(&drive).unwrap();
            let other = library.drive(0);
            let injected = changed.clone();
            let eod = original.partitions[1].objects.len() as u64;
            let positioned = AtomicBool::new(false);
            drive.before_command = Some(Box::new(move |cdb| {
                // A final PR query can still succeed after revocation. Move
                // another handle to the same EOD after the append check.
                if cdb == crate::scsi::cdb::locate_16(1, eod, true, false) {
                    positioned.store(true, Ordering::SeqCst);
                }
                let trigger = if case == RevokedAtFinalPr {
                    cdb[0] == opcode::PERSISTENT_RESERVE_IN && positioned.load(Ordering::SeqCst)
                } else {
                    cdb[0] == opcode::LOCATE_16 && cdb[3] == 1
                };
                if trigger && !injected.swap(true, Ordering::SeqCst) {
                    crate::tape::commands::TapeDrive::new(&other)
                        .deferred_locate(1, None)
                        .unwrap();
                }
            }));
        } else if matches!(case, ChangedLabel | StaleLabel | ConflictingRecord) {
            if case == StaleLabel {
                crate::ltfs::volume::read_label_pair(&drive).unwrap();
            }
            assert!(library.with_cartridge_mut(barcode, |cart| {
                let LogicalObject::Record(bytes) = &mut cart.partitions[1].objects[2] else {
                    panic!("DP label")
                };
                let mut label = crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
                label.creator.push_str("-conflict");
                *bytes = label.to_xml().unwrap().to_vec();
            }));
            if case == ConflictingRecord {
                // The controller has just observed the conflicting bytes.
                let tape = crate::tape::commands::TapeDrive::new(&drive);
                tape.deferred_locate(1, Some(2)).unwrap();
                assert!(tape.read_block(&mut [0; 64 << 10]).unwrap() > 0);
            }
        }
        drive.start_timing(std::time::Instant::now());
        let outcome = preflight(&drive).await;
        let trial = drive.finish_timing();
        no_mutations(&trial);
        match case {
            Sg => {
                assert!(outcome.unwrap().is_none());
                assert_old_ip_read(&trial, true);
            }
            WrongPartition | SpaceError => {
                if case == WrongPartition {
                    assert!(changed.load(Ordering::SeqCst));
                    assert!(matches!(
                        outcome,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "延迟正文恢复实际带位不同"
                        ))
                    ));
                } else {
                    assert!(matches!(outcome, Err(crate::error::TapeError::ScsiHost(3))));
                }
                let at = trial
                    .iter()
                    .position(|x| x.cdb == crate::scsi::cdb::space(3, 0))
                    .unwrap();
                assert!(
                    !trial[at + 1..]
                        .iter()
                        .any(|x| matches!(x.cdb[0], opcode::LOCATE_16 | opcode::SPACE_6))
                );
            }
            MissingVcr => {
                assert!(outcome.unwrap().is_none());
                assert_old_ip_read(&trial, true);
            }
            ExtendedDp | ReplacedDp => {
                if case == ReplacedDp {
                    assert_eq!(
                        library.cartridge(barcode).unwrap().partitions[1]
                            .objects
                            .len(),
                        original.partitions[1].objects.len()
                    );
                    assert!(matches!(
                        outcome,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "延迟索引实际构造不同"
                        ))
                    ));
                }
                assert!(changed.load(Ordering::SeqCst));
                assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
                assert!(
                    outcome.is_err(),
                    "SG must check physical DP EOD again after reading IP"
                );
                assert_eq!(before_full_partitions(&trial), [1, 0, 1]);
            }
            ChangedIp | ChangedIpAtDpLabel | LostToken => {
                assert!(changed.load(Ordering::SeqCst));
                assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
                assert!(
                    outcome.is_err(),
                    "a matching VCR hid an IP overwrite through another handle"
                );
                if case != LostToken {
                    assert_eq!(before_full_partitions(&trial), [1, 0]);
                } else {
                    assert_eq!(before_full_partitions(&trial), [0, 1]);
                }
            }
            RevokedLabel | RevokedAtFinalPr => {
                assert!(changed.load(Ordering::SeqCst));
                assert_eq!(data_label_seeks(&trial), 0);
                if case == RevokedAtFinalPr {
                    assert_eq!(trial.last().unwrap().cdb[0], opcode::PERSISTENT_RESERVE_IN);
                    assert!(matches!(
                        outcome,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "归槽期间 DP 分区或位置连续性证据已失效"
                        ))
                    ));
                } else {
                    assert!(outcome.is_err());
                }
            }
            BusyProof => {
                assert!(held.is_some());
                assert_eq!(data_label_seeks(&trial), 0);
                assert!(matches!(
                    outcome,
                    Err(crate::error::TapeError::ReadIntegrity("原分区证明仍在使用"))
                ));
            }
            ColdController => {
                assert!(outcome.unwrap().is_none());
                assert_eq!(data_label_seeks(&trial), 1);
            }
            ChangedLabel | StaleLabel | ConflictingRecord => {
                assert_eq!(
                    data_label_seeks(&trial),
                    usize::from(case != ConflictingRecord)
                );
                assert!(
                    matches!(outcome, Err(crate::error::TapeError::Ltfs(ref reason)) if reason.contains("两分区标签公共字段不一致"))
                );
            }
        }
        unchanged().await;
        library.set_quirks(SimQuirks::default());
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
    }
    // An unavailable fast route must still enforce the original layout and tail.
    // Yield at seal as a safety net. Conflicting evidence must fail even before
    // that second admission check, rather than authorize a normal remount.
    #[derive(Clone, Copy)]
    enum Mismatch {
        VciWithoutTail,
        VciOnFallback,
        LayoutWithoutTail,
        WrongEndWithoutVcr,
        WrongDigest,
    }
    use Mismatch::*;
    for mismatch in [
        VciWithoutTail,
        VciOnFallback,
        LayoutWithoutTail,
        WrongEndWithoutVcr,
        WrongDigest,
    ] {
        let tr = c.db.create_trx().unwrap();
        let history = active_volume::deferred_checkpoint_history_at(&tr, settled)
            .await
            .unwrap()
            .unwrap();
        let key = volume_write_binding::append_tail_key(history.namespace, volume_id);
        let saved = tr.get(&key, false).await.unwrap().unwrap().to_vec();
        let eod = original.partitions[1].objects.len() as u64;
        match mismatch {
            VciWithoutTail | VciOnFallback => {
                tr.clear(&key);
                let other = library.drive(0);
                let mam = crate::ltfs::mam::Mam::with_partition(&other, 1);
                let mut vci = mam.read_vci_deferred().unwrap().unwrap();
                vci.generation -= 1;
                mam.write_vci_deferred(&vci).unwrap();
                assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
            }
            LayoutWithoutTail => {
                tr.clear(&key);
                assert!(library.with_cartridge_mut(barcode, |cart| {
                    for p in [0, 1] {
                        let LogicalObject::Record(bytes) = &mut cart.partitions[p].objects[2]
                        else {
                            panic!("label")
                        };
                        let mut label = crate::ltfs::label::LtfsLabel::parse(bytes).unwrap();
                        label.blocksize *= 2;
                        *bytes = label.to_xml().unwrap().to_vec();
                    }
                }));
            }
            WrongEndWithoutVcr => tr.set(
                &key,
                &volume_write_binding::append_tail(epoch, settled, eod + 1).unwrap(),
            ),
            WrongDigest => {
                let mut other = settled;
                other.sha256[0] ^= 1;
                tr.set(
                    &key,
                    &volume_write_binding::append_tail(epoch, other, eod).unwrap(),
                );
            }
        }
        tr.commit().await.unwrap();
        let drive = library.drive(0).fixture_sg_epoch();
        drive.fixture_set_execution_guard(Some((101, 42)));
        if matches!(mismatch, WrongEndWithoutVcr | VciOnFallback) {
            drive.inject(Fault {
                opcode: opcode::READ_ATTRIBUTE,
                action: FaultAction::GoodShort(4),
                after: 0,
                remaining: 1,
            });
        }
        drive.start_timing(std::time::Instant::now());
        let conflict = preflight(&drive).await;
        let stopped = drive.finish_timing();
        no_mutations(&stopped);
        unchanged().await;
        let tr = c.db.create_trx().unwrap();
        tr.set(&key, &saved);
        tr.commit().await.unwrap();
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
        match mismatch {
            VciWithoutTail | VciOnFallback => {
                assert!(
                    matches!(
                        conflict,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "新鲜 VCI 与 FDB 原索引冲突"
                        ))
                    ),
                    "缺少卷尾时不得忽略新鲜 VCI 冲突"
                );
                if matches!(mismatch, VciOnFallback) {
                    assert_eq!(before_full_partitions(&stopped), [0]);
                } else {
                    assert!(before_full_partitions(&stopped).is_empty());
                }
            }
            LayoutWithoutTail => {
                assert!(
                    matches!(
                        conflict,
                        Err(crate::error::TapeError::ReadIntegrity(
                            "维护恢复卷标块长与 FDB 原准入不同"
                        ))
                    ),
                    "缺少卷尾时仍需核对原布局"
                );
                assert_eq!(before_full_partitions(&stopped), [0, 1]);
            }
            WrongEndWithoutVcr => {
                assert!(matches!(
                    conflict,
                    Err(crate::error::TapeError::ReadIntegrity(
                        "归槽增量 DP 与原追加卷尾不同"
                    ))
                ));
                assert_eq!(before_full_partitions(&stopped), [1]);
            }
            WrongDigest => {
                assert!(conflict.is_err(), "同代卷尾摘要冲突不得退回普通挂载");
                assert!(
                    before_full_partitions(&stopped).is_empty(),
                    "FDB 同代索引摘要冲突时不走带"
                );
            }
        }
    }
    if idle {
        return;
    }
    // An unrelated same-handle seek need not change the block, VCR or global
    // medium token. Test the two observations with the same interference.
    for (on_space, retained) in [(true, false), (false, true), (false, false)] {
        if !on_space && !retained {
            assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
        }
        let original_token = device.medium_change_token().unwrap();
        let moved = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new_cyclic(|weak: &std::sync::Weak<SimTransport>| {
            let mut local = library.drive(0);
            if on_space {
                local = local.fixture_sg_epoch();
            }
            local.fixture_set_execution_guard(Some((101, 42)));
            let handle = weak.clone();
            let trigger = moved.clone();
            let attributes = AtomicUsize::new(0);
            local.before_command = Some(Box::new(move |cmd| {
                let target = if on_space {
                    cmd == crate::scsi::cdb::space(3, 0)
                } else {
                    cmd[0] == opcode::READ_ATTRIBUTE
                        && attributes.fetch_add(1, Ordering::SeqCst) == if retained { 3 } else { 4 }
                };
                if target && !trigger.swap(true, Ordering::SeqCst) {
                    let same = handle.upgrade().unwrap();
                    crate::tape::commands::TapeDrive::new(same.as_ref())
                        .deferred_locate(1, None)
                        .unwrap();
                }
            }));
            local
        });
        interrupted.start_timing(std::time::Instant::now());
        let mut allowed = true;
        let outcome = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            interrupted.as_ref(),
            true,
            || std::mem::take(&mut allowed),
        ))
        .await;
        let trial = interrupted.finish_timing();
        no_mutations(&trial);
        if retained {
            assert_eq!(before_full_partitions(&trial), [1]);
        }
        assert!(moved.load(Ordering::SeqCst));
        if on_space {
            assert!(matches!(
                outcome,
                Err(crate::error::TapeError::ReadIntegrity(
                    "共享记录 S4 连续性证据改变"
                ))
            ));
        } else {
            assert_eq!(interrupted.medium_change_token(), Some(original_token));
            assert!(matches!(
                outcome,
                Err(crate::error::TapeError::ReadIntegrity(
                    "归槽复核 VCR 期间设备会话改变"
                ))
            ));
        }
        unchanged().await;
    }
    // Mount reads the VCR and both VCI hints first. Fail the
    // early VCR or the closing VCR before sealing the plan.
    for after in [3, 4] {
        // Each cold trial starts without the previous trial's IP evidence.
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
        crate::ltfs::volume::read_label_pair(device).unwrap();
        device.start_timing(std::time::Instant::now());
        device.inject(Fault {
            opcode: opcode::READ_ATTRIBUTE,
            action: FaultAction::GoodShort(4),
            after,
            remaining: 1,
        });
        let mut allowed = true;
        let outcome = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            device,
            true,
            || std::mem::take(&mut allowed),
        ))
        .await;
        let trial = device.finish_timing();
        device.clear_faults();
        no_mutations(&trial);
        if after == 3 {
            assert!(outcome.unwrap().is_none());
            assert_eq!(before_full_partitions(&trial), [0, 1, 0, 1]);
        } else {
            assert!(matches!(
                outcome,
                Err(crate::error::TapeError::ReadIntegrity("延迟索引 VCR 丢失"))
            ));
            assert_eq!(before_full_partitions(&trial), [0, 1]);
        }
        unchanged().await;
    }

    // The controller retained both labels and the IP. Two incomplete
    // samples must not turn a later conflicting fresh VCI into a scan hint.
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
    observe_original_ip(device);
    let mam = crate::ltfs::mam::Mam::with_partition(device, 1);
    let mut vci = mam.read_vci_deferred().unwrap().unwrap();
    vci.generation -= 1;
    mam.write_vci_deferred(&vci).unwrap();
    assert_eq!(library.cartridge(barcode).unwrap().vcr, original.vcr);
    device.inject(Fault {
        opcode: opcode::READ_ATTRIBUTE,
        action: FaultAction::GoodShort(4),
        after: 0,
        remaining: 2,
    });
    device.start_timing(std::time::Instant::now());
    let mut allowed = true;
    let conflict = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        device,
        true,
        || std::mem::take(&mut allowed),
    ))
    .await;
    device.clear_faults();
    let trace = device.finish_timing();
    no_mutations(&trace);
    assert!(
        matches!(
            conflict,
            Err(crate::error::TapeError::ReadIntegrity(
                "新鲜 VCI 与 FDB 原索引冲突"
            ))
        ),
        "控制器回退后必须核对重新采得的 VCI"
    );
    assert_eq!(before_full_partitions(&trace), [0]);
    unchanged().await;
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));

    // An actual, intact IP envelope with different bytes must be checked
    // against the retained FDB digest before issuing any positioning CDB.
    assert!(library.with_cartridge_mut(barcode, |cart| {
        let LogicalObject::Record(xml) = &mut cart.partitions[0].objects[5] else {
            panic!("IP index")
        };
        xml[0] ^= 1;
    }));
    observe_original_ip(device);
    device.start_timing(std::time::Instant::now());
    let mut allowed = true;
    let conflict = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        device,
        true,
        || std::mem::take(&mut allowed),
    ))
    .await;
    let trace = device.finish_timing();
    no_mutations(&trace);
    assert!(matches!(
        conflict,
        Err(crate::error::TapeError::ReadIntegrity(
            "归槽保留的 IP 记录与 FDB 不符"
        ))
    ));
    assert!(before_full_partitions(&trace).is_empty());
    unchanged().await;

    // Controller contract on the real simulator lane. Rewriting the retained
    // IP invalidates the combined proof even on the very same handle.
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
    observe_original_ip(device);
    let tape = crate::tape::commands::TapeDrive::new(device);
    let evidence = device.retained_home_read().unwrap().unwrap();
    tape.deferred_locate(0, Some(5)).unwrap();
    tape.deferred_write_record(b"changed index").unwrap();
    assert!(matches!(
        tape.deferred_locate(1, None),
        Err(crate::error::TapeError::ReadIntegrity(
            "归槽期间 DP 分区或位置连续性证据已失效"
        ))
    ));
    drop(evidence);
    assert!(device.retained_home_read().unwrap().is_none());
    unchanged().await;

    // A successful preflight on this load yielded to foreground work before
    // the plan was sealed. Its IP proof must not require a new trip to IP.
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = original.clone()));
    crate::ltfs::volume::read_label_pair(device).unwrap();
    device.start_timing(std::time::Instant::now());
    let mut allowed = true;
    let preflight = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        device,
        true,
        || std::mem::take(&mut allowed),
    ))
    .await
    .unwrap();
    assert!(preflight.is_none());
    let trace = device.finish_timing();
    no_mutations(&trace);
    assert_old_ip_read(&trace, false);
    unchanged().await;
    // The first DP EOD ends the raw head read. The second follows replay
    // and checking the retained IP. Revoke during the mount's closing PR.
    let changed = Arc::new(AtomicBool::new(false));
    let other = library.drive(0);
    let mut drive = library.drive(0);
    drive.fixture_set_execution_guard(Some((101, 42)));
    let eods = AtomicUsize::new(0);
    let fired = changed.clone();
    drive.before_command = Some(Box::new(move |cmd| {
        if cmd == crate::scsi::cdb::locate_eod_16(1) {
            eods.fetch_add(1, Ordering::SeqCst);
        }
        if cmd[0] == opcode::PERSISTENT_RESERVE_IN
            && eods.load(Ordering::SeqCst) == 2
            && !fired.swap(true, Ordering::SeqCst)
        {
            crate::tape::commands::TapeDrive::new(&other)
                .deferred_locate(1, None)
                .unwrap();
        }
    }));
    drive.start_timing(std::time::Instant::now());
    let mut allowed = true;
    let revoked = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        &drive,
        true,
        || std::mem::take(&mut allowed),
    ))
    .await;
    let trace = drive.finish_timing();
    no_mutations(&trace);
    assert!(changed.load(Ordering::SeqCst));
    assert_eq!(before_full_partitions(&trace), [1]);
    assert_eq!(trace.last().unwrap().cdb[0], opcode::PERSISTENT_RESERVE_IN);
    assert!(matches!(
        revoked,
        Err(crate::error::TapeError::ReadIntegrity(
            "归槽期间 DP 分区或位置连续性证据已失效"
        ))
    ));
    unchanged().await;
    assert_eq!(library.fixture_read_position(0).0, 1);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Writer {
    Continuous,
    Reopened,
    Conflict,
    ReplayVci(u8),
    ChangedVcr,
    Moved,
}

pub(super) async fn reject_changed_writer(
    fixture: Fixture<'_>,
    drive: &SimTransport,
    session: Box<crate::ltfs::volume::VolumeSession>,
    fault: Writer,
) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume = settled.volume_uuid;
    match fault {
        Writer::ChangedVcr => assert!(library.with_cartridge_mut(barcode, |cart| cart.vcr += 1)),
        Writer::Moved => drive.inject(Fault {
            opcode: opcode::READ_ATTRIBUTE,
            after: 0,
            remaining: 1,
            action: FaultAction::InterleaveDpLocate,
        }),
        _ => unreachable!(),
    }
    assert!(session.matches_deferred_device(drive, reservation));
    drive.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload_in_session(
        serial,
        route,
        epoch,
        volume,
        reservation,
        drive,
        true,
        Some(session),
        || true,
    ))
    .await;
    assert!(matches!(
        result,
        Err(crate::error::TapeError::ReadIntegrity(_))
    ));
    let trace = drive.finish_timing();
    no_mutations(&trace);
    assert!(
        !trace
            .iter()
            .any(|cmd| matches!(cmd.cdb[0], opcode::SPACE_6 | opcode::READ_6))
    );
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::LOCATE_16)
            .count(),
        usize::from(fault == Writer::Moved)
    );
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::READ_ATTRIBUTE)
            .map(|cmd| [cmd.cdb[8], cmd.cdb[9]])
            .collect::<Vec<_>>(),
        if fault == Writer::Moved {
            vec![[0, 7], [8, 12], [8, 12]]
        } else {
            vec![[0, 7]]
        }
    );
    assert_eq!(
        c.observed_active_volume_index(serial, volume)
            .await
            .unwrap(),
        settled
    );
    let tr = c.db.create_trx().unwrap();
    assert!(
        tr.get(&active_volume::deferred_maintenance_key(volume), false)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .unwrap(),
        Some(settled)
    );
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，v6 重放写成功后 IP 属性回读冲突不得重写"]
fn sg_a1_replay_rejects_conflicting_ip_vci_after_good_writes() {
    run_body_fixture(BodyCase::IncrementalWriterHome(Writer::ReplayVci(0)));
}

#[test]
#[ignore = "隔离 FDB 和模拟 SG，v6 重放写成功后 DP 属性回读冲突不得重写"]
fn sg_a1_replay_rejects_conflicting_dp_vci_after_good_writes() {
    run_body_fixture(BodyCase::IncrementalWriterHome(Writer::ReplayVci(1)));
}

async fn replay_vci_conflict(
    fixture: Fixture<'_>,
    old: &crate::scsi::onboarding_test_fixture::SimCartridge,
    plan: &[u8],
    partition: u8,
) {
    use crate::ltfs::mam::{ATTR_VCI, VolumeCoherencyInfo, vcr_matches};

    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume = settled.volume_uuid;
    let key = active_volume::deferred_maintenance_key(volume);
    #[derive(Clone, Copy, Debug)]
    enum Readback {
        ForeignVolume,
        Generation,
        Block,
        Original,
        Valid,
    }
    use Readback::*;
    // Reopen the sealed plan at the cut before the first DP write.
    let original = VolumeCoherencyInfo::decode(&old.mam[&(partition, ATTR_VCI)].1).unwrap();
    for field in [ForeignVolume, Generation, Block, Original, Valid] {
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = old.clone()));
        let mut replay = library.drive(0).fixture_sg_epoch();
        replay.fixture_set_execution_guard(Some((101, 43)));
        let media = library.clone();
        let id = barcode.to_owned();
        let original = original.clone();
        let writes = AtomicUsize::new(0);
        let readback_seen = Arc::new(AtomicBool::new(false));
        let once = readback_seen.clone();
        replay.before_command = Some(Box::new(move |cmd| {
            if cmd[0] == opcode::WRITE_ATTRIBUTE {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            if cmd[0] == opcode::READ_ATTRIBUTE
                && cmd[7] == partition
                && cmd[8..10] == ATTR_VCI.to_be_bytes()
                && writes.load(Ordering::SeqCst) == 2
                && !once.swap(true, Ordering::SeqCst)
            {
                if matches!(field, Valid) {
                    return;
                }
                assert!(media.with_cartridge_mut(&id, |cart| {
                    let (_, raw) = cart.mam.get_mut(&(partition, ATTR_VCI)).unwrap();
                    let mut hint = VolumeCoherencyInfo::decode(raw).unwrap();
                    assert!(vcr_matches(&hint.vcr, &cart.vcr.to_be_bytes()));
                    assert_eq!(hint.generation, settled.generation + 1);
                    match field {
                        ForeignVolume => hint.volume_uuid = Uuid::new_v4(),
                        Generation => hint.generation += 1,
                        Block => hint.block += 1,
                        Original => {
                            hint.generation = original.generation;
                            hint.block = original.block;
                        }
                        Valid => unreachable!(),
                    }
                    *raw = hint.encode().unwrap();
                }));
            }
        }));
        replay.start_timing(std::time::Instant::now());
        let result = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &replay,
            true,
            || true,
        ))
        .await;
        let trace = replay.finish_timing();
        assert!(readback_seen.load(Ordering::SeqCst));
        let writes: Vec<_> = trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .map(|cmd| (cmd.cdb[7], cmd.status))
            .collect();
        assert_eq!(
            writes,
            [(0, Some(0)), (1, Some(0))],
            "回读 {field:?} 时不得重写"
        );
        if matches!(field, Valid) {
            let done = result.unwrap().unwrap();
            assert_eq!(done.index.generation, settled.generation + 1);
            assert!(done.unload_end.is_none());
            continue;
        }
        assert!(matches!(
            result,
            Err(crate::error::TapeError::ReadIntegrity(_))
        ));
        assert!(!trace.iter().any(|cmd| cmd.cdb[0] == opcode::LOAD_UNLOAD));
        let tr = c.db.create_trx().unwrap();
        assert_eq!(tr.get(&key, false).await.unwrap().as_deref(), Some(plan));
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(settled)
        );
    }
}

pub(super) async fn writer_conflict(
    fault: Writer,
    fixture: Fixture<'_>,
    drive: &SimTransport,
    session: Box<crate::ltfs::volume::VolumeSession>,
) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume = settled.volume_uuid;
    let key = active_volume::deferred_maintenance_key(volume);
    let old = library.cartridge(barcode).unwrap();
    let ip = crate::ltfs::volume::P0_INDEX_BLOCK as usize;
    assert!(library.with_cartridge_mut(barcode, |cart| {
        let LogicalObject::Record(xml) = &mut cart.partitions[0].objects[ip] else {
            panic!("IP")
        };
        xml.push(b' ');
    }));
    let other = library.cartridge(barcode).unwrap();
    assert!(session.matches_deferred_device(drive, reservation));
    drive.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload_in_session(
        serial,
        route,
        epoch,
        volume,
        reservation,
        drive,
        true,
        Some(session),
        || true,
    ))
    .await;
    assert!(matches!(
        result,
        Err(crate::error::TapeError::CommitFailed{stage,source}) if stage=="original_ip" && matches!(*source,crate::error::TapeError::ReadIntegrity("受管索引的摘要或结束文件标记不同"))
    ));
    let trace = drive.finish_timing();
    assert_eq!(
        trace.iter().filter(|t| t.cdb[0] == opcode::WRITE_6).count(),
        1
    );
    assert!(
        !trace
            .iter()
            .any(|t| matches!(t.cdb[0], opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD))
    );
    let written = library.cartridge(barcode).unwrap();
    assert_eq!(written.partitions[0].objects, other.partitions[0].objects);
    assert_eq!(
        written.partitions[1].objects.len(),
        old.partitions[1].objects.len() + 3
    );
    let plan =
        c.db.create_trx()
            .unwrap()
            .get(&key, false)
            .await
            .unwrap()
            .unwrap()
            .to_vec();
    assert_eq!((plan.len(), plan[32]), (355, 6));
    if let Writer::ReplayVci(partition) = fault {
        return Box::pin(replay_vci_conflict(fixture, &old, &plan, partition)).await;
    }
    // Same v6 plan, but process exit occurred before the first DP write.
    // The takeover must verify IP EOD independently even with a valid
    // barrier VCR. Without one it must recheck both physical labels.
    for lose_vcr in [true, false] {
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = old.clone()));
        let mut replay = library.drive(0).fixture_sg_epoch();
        replay.fixture_set_execution_guard(Some((101, 43)));
        let media = library.clone();
        let id = barcode.to_owned();
        let writes = AtomicUsize::new(0);
        let reads = AtomicUsize::new(0);
        replay.before_command = Some(Box::new(move |cmd| {
            if cmd[0] == opcode::WRITE_6 {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            if writes.load(Ordering::SeqCst) == 2
                && cmd[0] == opcode::READ_ATTRIBUTE
                && cmd[8..10] == [0, 9]
                && reads.fetch_add(1, Ordering::SeqCst) == 0
            {
                assert!(media.with_cartridge_mut(&id, |cart| {
                    if !lose_vcr {
                        let LogicalObject::Record(xml) = &mut cart.partitions[0].objects[ip] else {
                            panic!("new IP")
                        };
                        xml.push(b' ');
                        return;
                    }
                    cart.vcr = 0;
                    let LogicalObject::Record(xml) = &mut cart.partitions[1].objects[2] else {
                        panic!("DP label")
                    };
                    let mut label = crate::ltfs::label::LtfsLabel::parse(xml).unwrap();
                    label.creator.push_str("-replayed");
                    *xml = label.to_xml().unwrap().to_vec();
                }));
            }
        }));
        replay.start_timing(std::time::Instant::now());
        let failed = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &replay,
            true,
            || true,
        ))
        .await;
        let trace = replay.finish_timing();
        assert_eq!(
            trace.iter().filter(|t| t.cdb[0] == opcode::WRITE_6).count(),
            2
        );
        assert!(failed.is_err(), "接管不得忽略卷标或新 IP 冲突");
        let after = &trace[trace
            .iter()
            .rposition(|t| t.cdb[0] == opcode::WRITE_6)
            .unwrap()
            + 1..];
        assert!(
            after
                .iter()
                .take_while(|t| t.cdb[0] != opcode::READ_6)
                .any(|t| t.cdb == crate::scsi::cdb::locate_eod_16(0)),
            "接管必须独立定位 IP EOD"
        );
        if lose_vcr {
            assert_eq!(library.cartridge(barcode).unwrap().vcr, 0);
            assert_eq!(
                data_label_seeks(&trace),
                2,
                "接管后 VCR 无效时必须重读 DP 卷标"
            );
            assert!(
                !trace
                    .iter()
                    .any(|t| matches!(t.cdb[0], opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD))
            );
        } else {
            assert_ne!(library.cartridge(barcode).unwrap().vcr, 0);
            assert!(after.iter().any(|t| t.cdb[0] == opcode::READ_6));
        }
        assert_eq!(
            c.db.create_trx()
                .unwrap()
                .get(&key, false)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            plan.as_slice()
        );
    }
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = written.clone()));
    for wrong_labels in [false, true] {
        if wrong_labels {
            assert!(library.with_cartridge_mut(barcode, |cart| {
                cart.partitions[0].objects = old.partitions[0].objects.clone();
                for part in [0, 1] {
                    let LogicalObject::Record(xml) = &mut cart.partitions[part].objects[2] else {
                        panic!("label")
                    };
                    let mut label = crate::ltfs::label::LtfsLabel::parse(xml).unwrap();
                    label.creator.push_str("-foreign");
                    *xml = label.to_xml().unwrap().to_vec();
                }
            }));
        }
        let next = library.drive(0).fixture_sg_epoch();
        next.fixture_set_execution_guard(Some((101, 43)));
        next.start_timing(std::time::Instant::now());
        let retry = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume,
            reservation,
            &next,
            true,
            || true,
        ))
        .await;
        assert!(retry.is_err());
        no_mutations(&next.finish_timing());
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&key, false).await.unwrap().unwrap().as_ref(),
            plan.as_slice()
        );
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(settled)
        );
    }
    assert!(library.with_cartridge_mut(barcode, |cart| {
        cart.partitions[0].objects = old.partitions[0].objects.clone();
        cart.partitions[1].objects[2] = old.partitions[1].objects[2].clone();
    }));
    // The DP was appended, the original IP is intact. A fresh hint from
    // another volume or an impossible generation cannot authorize repair.
    let pending = library.cartridge(barcode).unwrap();
    let tail = volume_write_binding::append_tail_key(route.route.namespace, volume);
    let before =
        c.db.create_trx()
            .unwrap()
            .get(&tail, false)
            .await
            .unwrap()
            .unwrap();
    for (partition, foreign) in [(0, true), (1, true), (0, false), (1, false)] {
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = pending.clone()));
        let other = library.drive(0);
        let mam = crate::ltfs::mam::Mam::with_partition(&other, partition);
        let mut hint = mam.read_vci_deferred().unwrap().unwrap();
        hint.vcr = mam.read_vcr_deferred().unwrap().unwrap().to_vec();
        if foreign {
            hint.volume_uuid = Uuid::new_v4();
        } else if partition == 0 {
            // A target VCI cannot precede the physical IP overwrite.
            hint.generation = settled.generation + 1;
        } else {
            hint.block += 1;
        }
        mam.write_vci_deferred(&hint).unwrap();
        let stored = mam.read_vci_deferred().unwrap().unwrap();
        assert!(crate::ltfs::mam::vcr_matches(&stored.vcr, &hint.vcr));
        assert_eq!(
            (stored.volume_uuid, stored.block, stored.generation),
            (hint.volume_uuid, hint.block, hint.generation)
        );
        assert_eq!(library.cartridge(barcode).unwrap().vcr, pending.vcr);
        let retry = library.drive(0).fixture_sg_epoch();
        retry.fixture_set_execution_guard(Some((101, 44)));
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
        assert!(
            result.is_err(),
            "v6 不得覆盖冲突的新鲜 VCI，分区 {partition}，异卷 {foreign}"
        );
        no_mutations(&retry.finish_timing());
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&key, false).await.unwrap().as_deref(),
            Some(plan.as_slice())
        );
        assert_eq!(
            tr.get(&tail, false).await.unwrap().as_deref(),
            Some(before.as_ref())
        );
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume)
                .await
                .unwrap(),
            Some(settled)
        );
    }
    assert!(library.with_cartridge_mut(barcode, |cart| *cart = pending.clone()));
    // The repaired IP already exists on the last verification mount.
    // Replacing its label must still prevent MAM repair and settlement.
    let mut repair = library.drive(0).fixture_sg_epoch();
    repair.fixture_set_execution_guard(Some((101, 44)));
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    let media = library.clone();
    let id = barcode.to_owned();
    repair.before_command = Some(Box::new(move |cdb| {
        if cdb == crate::scsi::cdb::locate_16(0, 2, true, false)
            && count.fetch_add(1, Ordering::SeqCst) == 1
        {
            assert!(media.with_cartridge_mut(&id, |cart| {
                let LogicalObject::Record(xml) = &mut cart.partitions[0].objects[2] else {
                    panic!("IP label")
                };
                let mut label = crate::ltfs::label::LtfsLabel::parse(xml).unwrap();
                label.creator.push_str("-replaced");
                *xml = label.to_xml().unwrap().to_vec();
            }));
        }
    }));
    repair.start_timing(std::time::Instant::now());
    let result = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume,
        reservation,
        &repair,
        true,
        || true,
    ))
    .await;
    assert_eq!(seen.load(Ordering::SeqCst), 2);
    assert!(result.is_err(), "归槽最终挂载不得忽略卷标冲突");
    let trace = repair.finish_timing();
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
            .count(),
        1
    );
    assert!(
        !trace
            .iter()
            .any(|cmd| matches!(cmd.cdb[0], opcode::WRITE_ATTRIBUTE | opcode::LOAD_UNLOAD))
    );
    assert_eq!(
        c.db.create_trx()
            .unwrap()
            .get(&key, false)
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        plan.as_slice()
    );
    assert!(
        library.with_cartridge_mut(barcode, |cart| cart.partitions[0].objects[2] =
            old.partitions[0].objects[2].clone())
    );
    // Both targets are now physically present. With a stable VCR, the
    // exact original hints can legitimately remain until MAM is repaired.
    for partition in [0, 1] {
        let other = library.drive(0);
        let mam = crate::ltfs::mam::Mam::with_partition(&other, partition);
        let mut hint = mam.read_vci_deferred().unwrap().unwrap();
        assert!(hint.generation <= settled.generation);
        hint.vcr = mam.read_vcr_deferred().unwrap().unwrap().to_vec();
        mam.write_vci_deferred(&hint).unwrap();
    }
    let next = library.drive(0).fixture_sg_epoch();
    next.fixture_set_execution_guard(Some((101, 45)));
    next.start_timing(std::time::Instant::now());
    let done = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume,
        reservation,
        &next,
        true,
        || true,
    ))
    .await
    .unwrap()
    .unwrap();
    assert_eq!(done.index.generation, settled.generation + 1);
    assert_eq!(
        library.cartridge(barcode).unwrap().partitions[1].objects,
        written.partitions[1].objects
    );
    let trace = next.finish_timing();
    assert_eq!(
        trace.iter().filter(|t| t.cdb[0] == opcode::WRITE_6).count(),
        0
    );
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&key, false).await.unwrap().is_none());
    assert!(
        active_volume::deferred_ip_debt_at(&tr, volume)
            .await
            .unwrap()
            .is_none()
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Vcr {
    Valid,
    Missing,
    Changed,
}

pub(super) fn change_vcr_after_vci(drive: &mut SimTransport, media: SimLibrary, id: &'static str) {
    let timing = drive.fixture_timing_handle();
    drive.before_command =
        Some(Box::new(move |cmd| {
            if cmd == crate::scsi::cdb::read_attribute(0, 0, 9, 512)
                && timing.lock().unwrap().as_ref().is_some_and(|(_, trace)| {
                    trace.iter().any(|c| c.cdb[0] == opcode::WRITE_ATTRIBUTE)
                })
            {
                assert!(media.with_cartridge_mut(id, |cart| cart.vcr += 1));
            }
        }));
}

pub(super) fn omit_final_vcr(drive: &SimTransport) {
    // The first read anchors VCR after WFM0. The next two read back the VCI pair.
    drive.inject(Fault {
        opcode: opcode::READ_ATTRIBUTE,
        action: FaultAction::GoodShort(4),
        after: 3,
        remaining: 1,
    });
}

pub(super) fn assert_periodic_end(trace: &[SimCommandTiming], final_vcr: Vcr) {
    super::assert_fresh_checkpoint_mam_reads(trace, &[0, 1]);
    assert!(
        trace
            .iter()
            .filter(|c| c.cdb[0] == opcode::LOCATE_16)
            .all(|c| c.cdb[3] == 1)
    );
    let last = trace
        .iter()
        .rposition(|c| c.cdb[0] == opcode::READ_ATTRIBUTE)
        .unwrap();
    let after = &trace[last + 1..];
    if final_vcr == Vcr::Valid {
        let steps: Vec<_> = after
            .iter()
            .filter(|c| c.cdb[0] != opcode::PERSISTENT_RESERVE_IN)
            .map(|c| c.cdb.as_slice())
            .collect();
        assert_eq!(steps.len(), 2, "周期 VCR 复核后独立定位并核对实际 DP 卷尾");
        assert_eq!(steps[0], crate::scsi::cdb::locate_eod_16(1));
        assert_eq!(steps[1][0], opcode::READ_POSITION);
        assert!(after.iter().all(|c| c.status == Some(0)));
        assert_eq!(after.first().unwrap().cdb[0], opcode::PERSISTENT_RESERVE_IN);
        assert_eq!(after.last().unwrap().cdb[0], opcode::PERSISTENT_RESERVE_IN);
    } else {
        assert!(after.is_empty(), "最后 VCR 复核失败即停止");
    }
}

pub(super) fn assert_writer_home(trace: &[SimCommandTiming]) {
    let vcr: Vec<_> = trace
        .iter()
        .filter(|cmd| cmd.cdb[0] == opcode::READ_ATTRIBUTE && cmd.cdb[8] == 0)
        .map(|cmd| cmd.cdb[9])
        .collect();
    assert_eq!(
        vcr,
        [7, 7, 9, 7, 9, 9, 7],
        "归槽沿用周期增量直接基准，准入与只读区间均取新鲜列表"
    );
    let mut path = vec![1];
    let mut dp_written = false;
    let mut dp_barrier = false;
    let mut old_ip_reads = Vec::new();
    for cmd in trace {
        let c = &cmd.cdb;
        match c[0] {
            opcode::LOCATE_16 => {
                if c[3] == 0 {
                    assert!(dp_barrier, "DP 屏障前禁止切换分区");
                }
                path.push(c[3]);
            }
            opcode::WRITE_6 if path.last() == Some(&1) => dp_written = true,
            opcode::WRITE_FILEMARKS_6
                if dp_written && path.last() == Some(&1) && c[2..5] == [0; 3] =>
            {
                dp_barrier = true
            }
            opcode::READ_6 if path.last() == Some(&0) => {
                old_ip_reads.push(cmd.transferred_bytes.unwrap())
            }
            opcode::WRITE_FILEMARKS_6
                if path.last() == Some(&0) && c[2..5] == [0, 0, 1] && c[1] & 1 == 1 =>
            {
                assert!(matches!(old_ip_reads.as_slice(),[label,0,n,0] if *label>0 && *n>0));
            }
            _ => {}
        }
    }
    path.dedup();
    assert_eq!(path, [1, 0, 1]);
    assert_eq!(data_label_seeks(trace), 1);
}

pub(super) fn assert_retained_home(trace: &[SimCommandTiming]) {
    assert_eq!(
        before_full_partitions(trace),
        [1],
        "旧 IP 仍有有效证明，写前应留在 DP"
    );
    assert_eq!(data_label_seeks(trace), 0);
    let mut path = vec![1];
    for cmd in trace.iter().filter(|c| c.cdb[0] == opcode::LOCATE_16) {
        path.push(cmd.cdb[3]);
    }
    path.dedup();
    assert_eq!(path, [1, 0, 1], "仅为新 IP 写入和新 DP 实读跨区");
}

pub(super) fn verify_return_end(
    end: crate::ltfs::volume::VerifiedUnloadEnd,
    drive: &SimTransport,
    reservation: crate::scsi::reservation::ReservationKey,
    library: &SimLibrary,
    barcode: &str,
) {
    let dp = library.cartridge(barcode).unwrap().partitions[1]
        .objects
        .len() as u64;
    assert_eq!(
        end.confirm_unload_position(drive, reservation).unwrap(),
        (drive.session_epoch().unwrap(), dp)
    );
    let dispatch = end.into_dispatch().expect("保留全入口证明至 UNLOAD");
    drop(dispatch.check_dispatch(drive, reservation).unwrap());
    // Foreign motion need not mutate any data or VCR.
    let token = drive.medium_change_token().unwrap();
    crate::tape::commands::TapeDrive::new(&library.drive(0))
        .deferred_locate(1, Some(2))
        .unwrap();
    assert_eq!(drive.medium_change_token(), Some(token));
    assert!(dispatch.check_dispatch(drive, reservation).is_err());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HomeFault {
    BeforeIp,
    MissingDp,
    ChangedIp,
    LostGuard,
}

pub(super) async fn recover_interruption(fixture: Fixture<'_>, fault: HomeFault) {
    let Fixture {
        catalog: c,
        serial,
        route,
        epoch,
        reservation,
        library,
        barcode,
        settled,
    } = fixture;
    let volume_id = settled.volume_uuid;
    let lost = Arc::new(AtomicBool::new(false));
    let drive = Arc::new_cyclic(|weak: &std::sync::Weak<SimTransport>| {
        let mut drive = match fault {
            HomeFault::BeforeIp | HomeFault::LostGuard | HomeFault::MissingDp => {
                library.drive(0).fixture_sg_epoch()
            }
            HomeFault::ChangedIp => library.drive(0),
        };
        drive.fixture_set_execution_guard(Some((101, 42)));
        if fault == HomeFault::BeforeIp {
            // Opening and closing marks plus the DP barrier have succeeded.
            drive.inject(Fault {
                opcode: opcode::WRITE_FILEMARKS_6,
                after: 3,
                remaining: 1,
                action: FaultAction::HostError(3),
            });
        }
        let media = library.clone();
        let id = barcode.to_owned();
        let writes = AtomicUsize::new(0);
        let removed = lost.clone();
        let handle = weak.clone();
        let vcr_reads = AtomicUsize::new(0);
        drive.before_command = Some(Box::new(move |cmd| {
            if cmd[0] == opcode::WRITE_ATTRIBUTE {
                writes.fetch_add(1, Ordering::SeqCst);
            }
            if fault == HomeFault::LostGuard {
                if writes.load(Ordering::SeqCst) == 2
                    && cmd[0] == opcode::READ_ATTRIBUTE
                    && cmd[8..10] == [0, 9]
                {
                    vcr_reads.fetch_add(1, Ordering::SeqCst);
                }
                if cmd[0] == opcode::PERSISTENT_RESERVE_IN
                    && vcr_reads.load(Ordering::SeqCst) == 2
                    && !removed.swap(true, Ordering::SeqCst)
                {
                    handle.upgrade().unwrap().fixture_set_execution_guard(None);
                }
                return;
            }
            if cmd[0] == opcode::READ_ATTRIBUTE
                && writes.load(Ordering::SeqCst) == 2
                && cmd[7] == 1
                && cmd[8..10] == [0x08, 0x0c]
                && !removed.swap(true, Ordering::SeqCst)
            {
                match fault {
                    HomeFault::BeforeIp | HomeFault::LostGuard => unreachable!(),
                    HomeFault::MissingDp => assert!(media.with_cartridge_mut(&id, |cart| {
                        assert!(cart.mam.remove(&(1, 0x080c)).is_some());
                    })),
                    HomeFault::ChangedIp => {
                        let other = media.drive(0);
                        let mam = crate::ltfs::mam::Mam::with_partition(&other, 0);
                        let mut vci = mam.read_vci_deferred().unwrap().unwrap();
                        vci.generation -= 1;
                        let old = media.cartridge(&id).unwrap().vcr;
                        mam.write_vci_deferred(&vci).unwrap();
                        assert_eq!(media.cartridge(&id).unwrap().vcr, old);
                    }
                }
            }
        }));
        drive
    });
    drive.start_timing(std::time::Instant::now());
    let first = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        drive.as_ref(),
        true,
        || true,
    ))
    .await;
    assert!(fault == HomeFault::BeforeIp || lost.load(Ordering::SeqCst));
    assert!(first.is_err());
    let trace = drive.finish_timing();
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .count(),
        if fault == HomeFault::BeforeIp { 0 } else { 2 }
    );
    assert!(!trace.iter().any(|cmd| cmd.cdb[0] == opcode::LOAD_UNLOAD));
    let tr = c.db.create_trx().unwrap();
    let pending = active_volume::deferred_maintenance_key(volume_id);
    assert!(tr.get(&pending, false).await.unwrap().is_some());
    assert_eq!(
        active_volume::deferred_ip_debt_at(&tr, volume_id)
            .await
            .unwrap(),
        Some(settled)
    );
    drop(tr);
    assert_eq!(
        c.observed_active_volume_index(serial, volume_id)
            .await
            .unwrap(),
        settled
    );
    let mut drive = Arc::try_unwrap(drive).ok().unwrap();
    drive.before_command = None;
    drive.fixture_set_execution_guard(Some((101, 42)));
    if fault == HomeFault::BeforeIp {
        let original = library.cartridge(barcode).unwrap();
        let plan =
            c.db.create_trx()
                .unwrap()
                .get(&pending, false)
                .await
                .unwrap()
                .unwrap()
                .to_vec();
        assert!(library.with_cartridge_mut(barcode, |cart| {
            let LogicalObject::Record(xml) =
                &mut cart.partitions[0].objects[crate::ltfs::volume::P0_INDEX_BLOCK as usize]
            else {
                panic!("IP")
            };
            // Legal XML, identical generation, UUID and coordinates, different digest.
            xml.push(b' ');
        }));
        drive.start_timing(std::time::Instant::now());
        let resumed = Box::pin(c.checkpoint_ip_for_unload(
            serial,
            route,
            epoch,
            volume_id,
            reservation,
            &drive,
            true,
            || true,
        ))
        .await;
        assert!(resumed.is_err(), "不得用不同摘要的旧 IP 恢复覆盖");
        no_mutations(&drive.finish_timing());
        let tr = c.db.create_trx().unwrap();
        assert_eq!(
            tr.get(&pending, false).await.unwrap().unwrap().as_ref(),
            plan.as_slice()
        );
        assert_eq!(
            active_volume::deferred_ip_debt_at(&tr, volume_id)
                .await
                .unwrap(),
            Some(settled)
        );
        assert!(library.with_cartridge_mut(barcode, |cart| *cart = original));
    }
    drive.start_timing(std::time::Instant::now());
    let recovered = Box::pin(c.checkpoint_ip_for_unload(
        serial,
        route,
        epoch,
        volume_id,
        reservation,
        &drive,
        true,
        || true,
    ))
    .await
    .unwrap()
    .unwrap();
    assert!(recovered.unload_end.is_none());
    assert_eq!(recovered.index.generation, settled.generation + 1);
    let trace = drive.finish_timing();
    assert!(!trace.iter().any(|cmd| cmd.cdb[0] == opcode::LOAD_UNLOAD));
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_6)
            .count(),
        usize::from(fault == HomeFault::BeforeIp)
    );
    assert_eq!(
        trace
            .iter()
            .filter(|cmd| cmd.cdb[0] == opcode::WRITE_ATTRIBUTE)
            .count(),
        if fault == HomeFault::BeforeIp {
            2
        } else {
            usize::from(fault != HomeFault::LostGuard)
        }
    );
    let tr = c.db.create_trx().unwrap();
    assert!(tr.get(&pending, false).await.unwrap().is_none());
    assert!(
        active_volume::deferred_ip_debt_at(&tr, volume_id)
            .await
            .unwrap()
            .is_none()
    );
}

fn observe_original_ip(device: &SimTransport) {
    crate::ltfs::volume::read_label_pair(device).unwrap();
    let tape = crate::tape::commands::TapeDrive::new(device);
    let mut buf = vec![0; crate::tape::commands::BATCH_RECORD_BYTES];
    tape.deferred_locate(0, Some(4)).unwrap();
    assert_eq!(tape.deferred_read_index_record(&mut buf).unwrap(), 0);
    assert!(tape.deferred_read_index_record(&mut buf).unwrap() > 0);
    assert!(device.retained_home_read().unwrap().is_none());
    assert_eq!(tape.deferred_read_index_record(&mut buf).unwrap(), 0);
    assert!(device.retained_home_read().unwrap().is_none());
    tape.deferred_locate(0, None).unwrap();
    assert!(device.retained_home_read().unwrap().is_none());
    tape.deferred_position(0, 7).unwrap();
}
