use super::*;
use crate::managed_catalog::body_layouts;

#[derive(Clone, Copy)]
enum RetainedSource {
    SplitOriginal,
    Replacement,
}

struct RetiredMember {
    copy: Vec<u8>,
    reverse: Vec<u8>,
    original: Vec<u8>,
    receipt: Vec<u8>,
}

impl ManagedCatalog {
    pub(in crate::managed_catalog) async fn assert_shared_reclaim(
        &self,
        route: ActiveLibraryRoute,
        barcode: &str,
        intents: &[ActiveFileIntent],
        owner: drive_ownership::DriveReadOwner,
        epoch: u64,
        library: crate::scsi::onboarding_test_fixture::SimLibrary,
        root: &std::path::Path,
        target: Option<(&str, String)>,
        live_originals: Option<&[Vec<u8>]>,
    ) {
        if target.is_some() {
            Box::pin(self.assert_retired_shared_receipt(&intents[1])).await;
        }
        let first = &intents[0];
        let serial = &first.library_serial;
        let media = library.drive_as(0, u32::from(owner.claim.node));
        Box::pin(crate::daemon::drive::fixture_http_deferred_singleton(
            crate::daemon::executor::DeviceCatalog {
                catalog: std::sync::Arc::new(self.clone()),
                serial: serial.clone(),
                route,
                storage: Default::default(),
            },
            owner.clone(),
            epoch,
            first.pool_id.unwrap(),
            crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
            library.clone(),
            0,
            false,
            false,
            false,
            false,
            // Exercise the read-only S3 lifecycle when all four original
            // versions must survive through the paired reclaim.
            live_originals.is_none(),
            live_originals.is_some(),
            None,
        ))
        .await;
        let assignment = self
            .tape_assignment(serial, barcode)
            .await
            .unwrap()
            .unwrap();
        let claim = DeviceClaim {
            node: 1,
            round: 103,
        };
        self.fence_test_changer(serial, route, claim).await.unwrap();
        let request = ManagementRequest::parse(json!({
            "version": 1, "library": serial, "namespace": first.namespace,
            "epoch": 1, "operation": Uuid::new_v4(),
            "change": {"kind":"media-reclaim", "pool":first.pool_id.unwrap(),
                "barcode": barcode, "volume":first.volume_id,
                "revision":assignment.revision, "confirm_format":true, "unassign":false}
        }))
        .unwrap();
        self.admit_drive_reclaim(serial, route, &request)
            .await
            .unwrap();
        let parent = self
            .next_changer_reclaim_preparation(serial, route, claim)
            .await
            .unwrap()
            .unwrap();
        let tr = self.db.create_trx().unwrap();
        // The changer reservation alone cannot bypass paired drive ownership.
        let fenced = self
            .step_reclaim_obsolete_copies(&parent, claim.round)
            .await
            .unwrap_err();
        assert!(matches!(fenced.domain(), CatalogError::OwnerFenced));
        assert!(tr.get(&key(&parent), false).await.unwrap().is_none());
        if let Some((dest, drive)) = target {
            drop(tr);
            Box::pin(self.assert_shared_pair_reclaim(
                &parent,
                route,
                claim,
                library,
                root,
                [(barcode, owner.drive), (dest, drive)],
                live_originals,
            ))
            .await;
            return;
        }
        let mut eligible = Vec::new();
        let mut retired = Vec::new();
        for intent in intents {
            let copy = reservation::receipt_stub(intent).copy_id;
            let reverse = volume_key(
                intent.volume_id,
                intent.volume_scan_id,
                intent.namespace,
                intent.file_id,
                copy,
            );
            let raw = tr.get(&reverse, false).await.unwrap().unwrap();
            let decision = obsolete_at(&tr, &parent, &reverse, &raw).await.unwrap();
            if let Some((_, _, receipt)) = &decision {
                let copy = copy_key(intent.namespace, intent.file_id, copy);
                let original = tr.get(&copy, false).await.unwrap().unwrap().to_vec();
                retired.push(RetiredMember {
                    copy,
                    reverse: reverse.clone(),
                    original: original.clone(),
                    receipt: receipt.clone(),
                });
                let original = copy_records::decode_copy(&original).unwrap();
                if matches!(original.origin, CopyOrigin::DeferredBody { .. }) {
                    let mut forged = raw.to_vec();
                    forged[8] ^= 1;
                    assert!(matches!(
                        obsolete_at(&tr, &parent, &reverse, &forged).await,
                        Err(CatalogError::Corrupt("旧版本延迟正文来源或反向引用不同"))
                    ));
                }
            }
            eligible.push(decision.map(|(_, _, receipt)| {
                let proof: serde_json::Value = serde_json::from_slice(&receipt).unwrap();
                proof["authority"]["kind"].clone()
            }));
        }
        assert_eq!(
            eligible,
            [
                Some(json!("superseded")),
                Some(json!("deleted_inode")),
                None,
                None
            ]
        );
        // Each live neighbor is by itself a blocker for the volume-wide
        // zero-reference check. Only project this view in a discarded RYW txn.
        let prefix = volume_prefix(&parent);
        for survivor in &intents[2..] {
            let isolated = self.db.create_trx().unwrap();
            let page = read_page(&isolated, &prefix, None, 16, false)
                .await
                .unwrap();
            assert!(page.next.is_none());
            let keep = volume_key(
                survivor.volume_id,
                survivor.volume_scan_id,
                survivor.namespace,
                survivor.file_id,
                reservation::receipt_stub(survivor).copy_id,
            );
            for (key, _) in page.items {
                if key != keep {
                    isolated.clear(&key);
                }
            }
            assert!(retained_at(&isolated, &parent).await.unwrap());
            isolated.clear(&keep);
            assert!(!retained_at(&isolated, &parent).await.unwrap());
        }
        // Remove only the current version's checkpoint in this discarded
        // transaction. Neither the newer head nor its receipt suffices alone.
        let ns = first.namespace;
        let file = first.file_id;
        let head =
            decode_head(&tr.get(&head_key(ns, file), false).await.unwrap().unwrap()).unwrap();
        let primary = copy_records::decode_copy(
            &tr.get(&copy_key(ns, file, head.copy_id), false)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(primary.volume_generation, 0);
        let source = reservation::deferred_body_source_at(&tr, ns, file, head.copy_id, &primary)
            .await
            .unwrap();
        let reverse = volume_key(
            first.volume_id,
            first.volume_scan_id,
            ns,
            file,
            reservation::receipt_stub(first).copy_id,
        );
        let raw = tr.get(&reverse, false).await.unwrap().unwrap();
        for (key, _) in body_layouts::deferred_layout_rows(&source).unwrap() {
            let damaged = self.db.create_trx().unwrap();
            damaged.clear(&key);
            assert!(
                obsolete_at(&damaged, &parent, &reverse, &raw)
                    .await
                    .is_err(),
                "missing current layout must block retirement"
            );
        }
        let binding = body_layouts::binding_at(&tr, ns, file, head.copy_id)
            .await
            .unwrap()
            .unwrap();
        let quarantined = self.db.create_trx().unwrap();
        quarantined.set(&binding.fixture_read_quarantine_key(), b"body_integrity");
        assert!(matches!(
            obsolete_at(&quarantined, &parent, &reverse, &raw).await,
            Err(CatalogError::MediaUnavailable)
        ));
        let inherited = self.db.create_trx().unwrap();
        let digest_page =
            project_metadata_version(&inherited, ns, file, head.copy_id, &primary).await;
        assert!(
            obsolete_at(&inherited, &parent, &reverse, &raw)
                .await
                .unwrap()
                .is_some()
        );
        inherited.clear(&digest_page);
        assert!(
            matches!(
                obsolete_at(&inherited, &parent, &reverse, &raw).await,
                Err(CatalogError::Incomplete)
            ),
            "missing inherited digest must block retirement"
        );
        drop(inherited);
        tr.clear(&active_volume::generation_key(
            primary.volume_id,
            source.receipt.volume_generation,
        ));
        assert!(obsolete_at(&tr, &parent, &reverse, &raw).await.is_err());
        drop(tr);
        // Exercise the real page transaction in the isolated catalog, below
        // the copy-coverage gates. Never create a format goal or issue FORMAT.
        self.assert_shared_sweep(&parent, retired).await;
        self.assert_unsealed_source_rejected(&parent, claim.round, &media)
            .await;
        for (ordinal, intent) in intents.iter().enumerate() {
            let copy = reservation::receipt_stub(intent).copy_id;
            assert_eq!(
                self.physical_copy(ns, intent.file_id, copy)
                    .await
                    .unwrap()
                    .is_some(),
                ordinal >= 2
            );
        }
        assert_eq!(
            self.physical_copy(ns, file, head.copy_id).await.unwrap(),
            Some(primary)
        );
    }

    // Re-read the post-overwrite medium. Even a genuine matching physical
    // capture plus a complete sweep cannot replace the sealed migration ledger.
    async fn assert_unsealed_source_rejected(
        &self,
        parent: &ReclaimReservation,
        owner: u64,
        media: &crate::scsi::onboarding_test_fixture::SimTransport,
    ) {
        use crate::ltfs::{
            mam::Mam,
            recovery::{RecoveryBudget, capture_complete_index_source},
            volume::read_label_pair,
        };
        use crate::tape::commands::TapeDrive;
        let label = read_label_pair(media).unwrap();
        let proof = {
            let source = capture_complete_index_source(
                &TapeDrive::new(media),
                &label,
                &RecoveryBudget::default(),
            )
            .unwrap();
            let medium = Mam::new(media).read_medium_identity().unwrap();
            ReclaimFormatSourceEvidence::from_read(parent, owner, &source, medium, &label).unwrap()
        };
        let trace = media.fixture_command_log_handle();
        let count = trace.lock().unwrap().len();
        let err = self
            .prepare_reclaim_format(parent, owner, Uuid::new_v4(), &proof)
            .await
            .unwrap_err();
        assert!(matches!(err.domain(), CatalogError::Incomplete), "{err:?}");
        assert_eq!(trace.lock().unwrap().len(), count);
        let tr = self.db.create_trx().unwrap();
        assert!(
            tr.get(&source::own_format_key(parent), false)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn assert_shared_sweep(
        &self,
        parent: &ReclaimReservation,
        mut retired: Vec<RetiredMember>,
    ) {
        let prefix = volume_prefix(parent);
        let cursor = key(parent);
        // Foreign references sort before the real scan. A full page of them
        // must survive the sweep and cannot be mistaken for end of scan.
        let before = self.db.create_trx().unwrap();
        let mut foreign = Vec::new();
        for _ in 0..16 {
            let reverse = volume_key(
                parent.spec().volume(),
                Uuid::from_u128(1),
                Uuid::new_v4(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            );
            before.set(&reverse, &[1; 40]);
            foreign.push(reverse);
        }
        let all = read_page(&before, &prefix, None, 32, false).await.unwrap();
        assert!(all.next.is_none());
        let page = sweep_page_at(&before, parent).await.unwrap();
        assert!(!page.complete());
        assert_eq!((page.scanned, page.compacted()), (16, 0));
        before.commit().await.unwrap();
        // An existing retirement receipt with a live reverse row must reject
        // the entire next page, including any earlier eligible member.
        let receipt_key =
            |reverse: &[u8]| [cursor.as_slice(), b"r", &reverse[prefix.len()..]].concat();
        let collision = self.db.create_trx().unwrap();
        retired.sort_by(|a, b| a.reverse.cmp(&b.reverse));
        let last = retired.last().unwrap();
        collision.set(&receipt_key(&last.reverse), &last.receipt);
        assert!(matches!(
            sweep_page_at(&collision, parent).await,
            Err(CatalogError::Corrupt("旧版本已有回收回执却仍保留 V"))
        ));
        let previous = collision.get(&cursor, false).await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<ReclaimObsoleteProgress>(&previous).unwrap(),
            page
        );
        assert_eq!(
            read_page(&collision, &prefix, None, 32, false)
                .await
                .unwrap()
                .items,
            all.items
        );
        for member in &retired {
            assert_eq!(
                collision.get(&member.copy, false).await.unwrap().as_deref(),
                Some(member.original.as_slice())
            );
            assert_eq!(
                collision
                    .get(&receipt_key(&member.reverse), false)
                    .await
                    .unwrap()
                    .as_deref(),
                (member.reverse == last.reverse).then_some(member.receipt.as_slice())
            );
        }
        drop(collision);
        let resume = self.db.create_trx().unwrap();
        let committed = sweep_page_at(&resume, parent).await.unwrap();
        assert!(committed.complete());
        assert_eq!(committed.compacted(), 2);
        resume.commit().await.unwrap();

        let check = self.db.create_trx().unwrap();
        let saved = check.get(&cursor, false).await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_slice::<ReclaimObsoleteProgress>(&saved).unwrap(),
            committed
        );
        let remaining = read_page(&check, &prefix, None, 32, false).await.unwrap();
        assert!(remaining.next.is_none());
        let expected: Vec<_> = all
            .items
            .into_iter()
            .filter(|(reverse, _)| !retired.iter().any(|m| m.reverse == *reverse))
            .collect();
        assert_eq!(remaining.items, expected);
        for member in retired {
            let original = copy_records::decode_copy(&member.original).unwrap();
            let raw = check.get(&member.copy, false).await.unwrap().unwrap();
            assert!(matches!(
                copy_records::decode_stored_copy(&raw).unwrap(),
                copy_records::StoredCopy::Reclaimed {version,origin} if version == original.version && origin == original.origin
            ));
            assert_eq!(
                check
                    .get(&receipt_key(&member.reverse), false)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(member.receipt.as_slice())
            );
        }
        // Project only the foreign references in a disposable view. Even
        // after local migration they must keep the format gate closed.
        for (reverse, _) in remaining.items {
            if !foreign.contains(&reverse) {
                check.clear(&reverse);
            }
        }
        assert!(retained_at(&check, parent).await.unwrap());
        for reverse in foreign {
            assert_eq!(
                check.get(&reverse, false).await.unwrap().as_deref(),
                Some([1u8; 40].as_slice())
            );
        }
        assert!(matches!(
            native_device::require_volume_unreferenced_at(
                &check,
                parent.namespace(),
                parent.spec().volume()
            )
            .await,
            Err(CatalogError::Invalid(_))
        ));
    }
}

// Reuse the real metadata publication to derive the new version's layout,
// inheritance proof and digest pages. Only the disposable RYW view sees it.
async fn project_metadata_version(
    tr: &Transaction,
    ns: Uuid,
    file: Uuid,
    original: Uuid,
    primary: &PhysicalCopy,
) -> Vec<u8> {
    let id = Uuid::new_v4();
    let mut next = primary.clone();
    next.version += 1;
    let rows = body_layouts::prepare_inherited_body_layout_at(
        tr,
        ns,
        file,
        &(original, primary.clone()),
        &(id, next.clone()),
    )
    .await
    .unwrap();
    for (key, value) in rows {
        tr.set(&key, &value);
    }
    let copy = encode_physical_copy(&next).unwrap();
    let mut reverse = next.version.to_be_bytes().to_vec();
    reverse.extend_from_slice(&Sha256::digest(&copy));
    tr.set(
        &volume_key(next.volume_id, next.volume_scan_id, ns, file, id),
        &reverse,
    );
    tr.set(&copy_key(ns, file, id), &copy);
    tr.set(
        &head_key(ns, file),
        &encode_head(&FileHead {
            copy_id: id,
            version: next.version,
            size: next.size,
        }),
    );
    let binding = body_layouts::binding_at(tr, ns, file, id)
        .await
        .unwrap()
        .unwrap();
    let page = body_layouts::fixture_range_key(&binding, 0).unwrap();
    assert!(tr.get(&page, false).await.unwrap().is_some());
    page
}

impl ManagedCatalog {
    // Project source retirement into a discarded read-your-writes transaction.
    // The paired executor below independently exercises the committed transition.
    pub(in crate::managed_catalog) async fn assert_retired_shared_receipt(
        &self,
        intent: &ActiveFileIntent,
    ) {
        let tr = self.db.create_trx().unwrap();
        let request = intent.request();
        let ns = intent.namespace;
        let volume = intent.volume_id;
        let key = op_key(ns, intent.request_epoch, intent.operation_id);
        let terminal = tr.get(&key, false).await.unwrap().unwrap();
        target_reference::require_legacy_result(&key, &terminal).unwrap();
        let PublishOutcome::AlreadyApplied(version) =
            requests::reservation_terminal_result(&terminal, &request.fingerprint()).unwrap()
        else {
            panic!("共享 PUT 原请求终态不匹配");
        };
        assert_eq!(version, 1);
        let read = || upload_receipts::retained_at(&tr, &request, &terminal, version, None);
        let (_, original) = read().await.unwrap();
        let scan_key = scan_key(volume, intent.volume_scan_id);
        let (scan, serial, state) =
            decode_scan_manifest(&tr.get(&scan_key, false).await.unwrap().unwrap()).unwrap();
        assert!(state == ScanState::Ready);
        let copy_key = copy_key(ns, intent.file_id, original.copy_id);
        let copy =
            copy_records::decode_copy(&tr.get(&copy_key, false).await.unwrap().unwrap()).unwrap();
        let reverse = volume_key(volume, scan.id, ns, intent.file_id, original.copy_id);
        let placement = control::verified_placement(&tr, volume)
            .await
            .unwrap()
            .unwrap();
        tr.clear(&control::placement_key(volume));
        assert!(read().await.is_err());
        tr.set(
            &scan_key,
            &encode_scan_manifest(scan, &serial, ScanState::Retired),
        );
        tr.clear(&ready_volume_key(volume));
        let marker = copy_records::encode_reclaimed_copy(copy.version, copy.origin);
        let reference = tr.get(&reverse, false).await.unwrap().unwrap();
        tr.set(&copy_key, &marker);
        tr.clear(&reverse);
        // Even the complete tombstone cannot coexist with a stale barcode binding.
        assert!(read().await.is_err());
        tr.clear(&control::barcode_key(&serial, &placement.barcode));
        assert!(read().await.is_err());
        tr.clear(&control::assignment_key(&serial, &placement.barcode));
        tr.clear(&control::namespace_assignment_key(
            ns,
            placement.pool_id,
            &serial,
            &placement.barcode,
        ));
        assert_eq!(read().await.unwrap().1, original);
        tr.clear(&copy_key);
        assert!(read().await.is_err(), "缺少原副本回收标记仍确认了回执");
        tr.set(&copy_key, &marker);
        tr.set(&reverse, &reference);
        assert!(read().await.is_err(), "原副本反向引用仍在却确认了回执");
        tr.clear(&reverse);
        assert_eq!(read().await.unwrap().1, original);
        let source = source_key(volume, scan.id);
        let identity = tr.get(&source, false).await.unwrap().unwrap();
        let (index, count) = index_evidence::decode_source(volume, scan, &identity).unwrap();
        if intent.volume_generation == scan.generation + 1 {
            let mut head = index.head();
            head.sha256[0] ^= 1;
            let wrong = crate::ltfs::recovery::IndexSourceIdentity::new(
                head,
                index.predecessors().to_vec(),
            )
            .unwrap();
            tr.set(&source, &index_evidence::encode_source(&wrong, count));
            assert!(
                read().await.is_err(),
                "同代导入索引摘要改变后仍确认了原回执"
            );
        }
        tr.clear(&source);
        assert!(read().await.is_err());
        tr.set(&source, &identity);
        tr.set(
            &ready_volume_key(volume),
            &encode_ready_volume(scan, &serial),
        );
        assert!(read().await.is_err());
        tr.clear(&ready_volume_key(volume));
        tr.set(
            &scan_key,
            &encode_scan_manifest(scan, "WRONG-LIBRARY", ScanState::Retired),
        );
        assert!(read().await.is_err());
        tr.set(
            &scan_key,
            &encode_scan_manifest(scan, &serial, ScanState::Ready),
        );
        assert!(read().await.is_err());
    }

    async fn assert_shared_pair_reclaim(
        &self,
        parent: &ReclaimReservation,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        library: crate::scsi::onboarding_test_fixture::SimLibrary,
        root: &std::path::Path,
        drives: [(&str, String); 2],
        live_originals: Option<&[Vec<u8>]>,
    ) {
        use crate::managed_catalog::{ReclaimDriveBinding, ReclaimLayoutEvidence};
        let serial = parent.serial();
        let robot = library.changer();
        let mut changer = crate::changer::commands::MediumChanger::new(&robot);
        let map = changer.load_address_map().unwrap().clone();
        let rows = changer.read_all_status().unwrap();
        let mut bindings = Vec::new();
        for (i, (barcode, drive_serial)) in drives.into_iter().enumerate() {
            let tape = self
                .tape_assignment(serial, barcode)
                .await
                .unwrap()
                .unwrap();
            bindings.push(ReclaimDriveBinding {
                barcode: barcode.into(),
                drive_serial,
                volume: tape.volume_id.unwrap(),
                revision: tape.revision,
                address: map.dt_start + i as u16,
                home: map.storage_start + i as u16,
            });
        }
        let evidence = ReclaimLayoutEvidence::from_read(
            parent,
            claim.round,
            bindings.remove(0),
            bindings.remove(0),
            &map,
            &rows,
        )
        .unwrap();
        self.prepare_drive_reclaim_layout(parent, claim, &evidence)
            .await
            .unwrap();
        let work = self
            .colocated_reclaim_work(serial, route, claim.node)
            .await
            .unwrap()
            .unwrap();
        let epoch = self
            .claim_reclaim_drive_pair(parent, work.claim)
            .await
            .unwrap();
        assert!(
            !self
                .confirm_reclaim_drive_permission(
                    parent,
                    epoch,
                    &work.layout.source.drive_serial,
                    work.claim.source
                )
                .await
                .unwrap()
        );
        assert!(
            self.confirm_reclaim_drive_permission(
                parent,
                epoch,
                &work.layout.destination.drive_serial,
                work.claim.destination
            )
            .await
            .unwrap()
        );
        let wrong = self
            .require_reclaim_source_drive_claim(
                parent,
                epoch,
                &work.layout.destination.drive_serial,
                work.claim.destination,
            )
            .await
            .unwrap_err();
        assert!(matches!(wrong.domain(), CatalogError::OwnerFenced));
        self.assert_quarantined_source_rejected(parent, epoch).await;
        let control = crate::daemon::executor::DeviceCatalog {
            catalog: std::sync::Arc::new(self.clone()),
            serial: serial.to_owned(),
            route,
            storage: Default::default(),
        };
        let files = crate::daemon::file_service::FileService::new(root.join("reclaim")).unwrap();
        let step = || {
            Box::pin(
                crate::daemon::drive::BorrowedReclaimDrive::fixture_pair_step(
                    &control,
                    files.clone(),
                    &work,
                    epoch,
                    &library,
                ),
            )
        };
        let (expected_files, expected_bytes, retained) = match live_originals {
            Some(_) => (4, 575_587, RetainedSource::SplitOriginal),
            None => (3, 4096 + 99, RetainedSource::Replacement),
        };
        let mut retired = None;
        for _ in 0..24 {
            step().await;
            if let Some(plan) = self.reclaim_format_plan(parent, epoch).await.unwrap() {
                let child = retired.expect("应已检查退休后的原子请求");
                assert!(
                    self.reclaim_read_source(parent, epoch, &child)
                        .await
                        .is_err()
                );
                self.assert_late_reference_blocks_format(parent, epoch, &plan)
                    .await;
                step().await;
                let result = self.reserved_reclaim_status(parent, epoch).await.unwrap();
                assert_eq!(result["phase"], "completed");
                assert_eq!(result["migrated_logical_files"], expected_files);
                assert_eq!(result["migrated_logical_bytes"], expected_bytes);
                assert_eq!(result["initialization_attempts"], 1);
                let tape = self
                    .tape_assignment(serial, &work.layout.source.barcode)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(tape.volume_id, Some(plan.output()));
                assert_ne!(plan.output(), parent.spec().volume());
                let target = library.drive_as(1, u32::from(claim.node));
                let mounted = crate::ltfs::volume::LtfsVolume::mount(&target).unwrap();
                let check = |key: &str, expected: &[u8]| {
                    let mut actual = Vec::new();
                    mounted.read_file_to_writer(key, &mut actual).unwrap();
                    assert_eq!(actual.len(), expected.len(), "{key}");
                    assert!(actual == expected, "{key} 迁移后正文不一致");
                };
                if let Some(originals) = live_originals {
                    assert_eq!(originals.len(), 4);
                    for (i, expected) in originals.iter().enumerate() {
                        check(&format!("shared-{i}"), expected);
                    }
                } else {
                    check("shared-0", &[0x44; 4096]);
                    check("shared-2", &[0x33; 99]);
                    check("shared-3", &[]);
                    assert!(mounted.index().find_file("shared-1").is_none());
                }
                return;
            }
            if retired.is_none() {
                retired = self
                    .check_retained_deferred_source(parent, epoch, retained)
                    .await;
            }
        }
        panic!(
            "未进入格式化准备，最后状态 {:?}",
            self.reserved_reclaim_status(parent, epoch).await
        );
    }

    async fn assert_quarantined_source_rejected(&self, parent: &ReclaimReservation, epoch: u64) {
        let path = pool_catalog_path(parent.spec().pool(), b"/shared-2").unwrap();
        let current = self
            .resolve_reclaim_file_source(parent, epoch, &path)
            .await
            .unwrap()
            .unwrap();
        let key = current
            .layout_binding()
            .unwrap()
            .fixture_read_quarantine_key();
        let tr = self.db.create_trx().unwrap();
        assert!(tr.get(&key, false).await.unwrap().is_none());
        tr.set(&key, b"body_integrity");
        tr.commit().await.unwrap();
        let err = self
            .resolve_reclaim_file_source(parent, epoch, &path)
            .await
            .unwrap_err();
        assert!(matches!(err.domain(), CatalogError::MediaUnavailable));
        assert!(
            self.reclaim_uploads_page(parent, epoch, None, 16)
                .await
                .unwrap()
                .items
                .is_empty()
        );
        let restore = self.db.create_trx().unwrap();
        assert_eq!(
            &restore.get(&key, false).await.unwrap().unwrap()[..],
            b"body_integrity"
        );
        restore.clear(&key);
        restore.commit().await.unwrap();
    }

    async fn check_retained_deferred_source(
        &self,
        parent: &ReclaimReservation,
        epoch: u64,
        retained: RetainedSource,
    ) -> Option<crate::managed_catalog::ActiveFileRequest> {
        let page = self
            .reclaim_uploads_page(parent, epoch, None, 16)
            .await
            .unwrap();
        let retained_path = match retained {
            RetainedSource::SplitOriginal => "/shared-1",
            RetainedSource::Replacement => "/shared-0",
        };
        for request in page.items {
            if request.ltfs_path().unwrap() != retained_path {
                continue;
            }
            let original = self
                .reclaim_read_source(parent, epoch, &request)
                .await
                .unwrap();
            let read = original.source();
            let metadata = read.metadata();
            if self
                .physical_copy(request.namespace, request.file_id, metadata.head.copy_id)
                .await
                .unwrap()
                .is_some()
            {
                continue;
            }
            // The retired copy is no longer available to ordinary reads. The
            // original child still owns a narrowly scoped, revocable proof.
            let authority = read.retained_authority().unwrap();
            let binding = read.layout_binding().unwrap();
            assert_eq!(metadata.copy.volume_generation, 0);
            self.require_read_plan_binding(binding, read.binding_location())
                .await
                .unwrap();
            let tr = self.db.create_trx().unwrap();
            authority.require_at(&tr, epoch).await.unwrap();
            // Change the source claim only inside a discarded transaction.
            // The caller still presents the exact original epoch and ledger.
            let lost = self.db.create_trx().unwrap();
            let layout = layout::at(&lost, parent).await.unwrap().unwrap();
            let key = drive_ownership::owner_key(
                parent.namespace(),
                parent.serial(),
                &layout.source.drive_serial,
            );
            let mut record = drive_ownership::current(&lost, &key)
                .await
                .unwrap()
                .unwrap();
            record.claim.round += 1;
            drive_ownership::store(&lost, &key, record).unwrap();
            let err = authority.require_at(&lost, epoch).await.unwrap_err();
            assert!(matches!(err.domain(), CatalogError::OwnerFenced), "{err:?}");
            let source = reservation::deferred_body_source_at(
                &tr,
                request.namespace,
                request.file_id,
                metadata.head.copy_id,
                &metadata.copy,
            )
            .await
            .unwrap();
            // Reconstruct only the C/V/x rows from immediately before this
            // retirement in two discarded RYW transactions. Keep the original
            // sealed child, actual destination readback and file version.
            let file = ReclaimFile::from_request(&request).unwrap();
            let ns = request.namespace;
            let copy = metadata.head.copy_id;
            let reverse = volume_key(
                metadata.copy.volume_id,
                metadata.copy.volume_scan_id,
                ns,
                request.file_id,
                copy,
            );
            let mut receipt = walk::verification_key(parent, &file);
            receipt[domain(ns, b'v').len() - 1] = b'x';
            for corrupt in [true, false] {
                let view = self.db.create_trx().unwrap();
                let mut raw = source.reverse_record(&metadata.copy).unwrap();
                if corrupt {
                    raw[8] ^= 1;
                }
                view.set(
                    &copy_key(ns, request.file_id, copy),
                    authority.original_record(),
                );
                view.set(&reverse, &raw);
                view.clear(&receipt);
                let result =
                    Box::pin(retirement::retire_at(&view, parent, epoch, &file, &request)).await;
                if corrupt {
                    assert!(
                        matches!(
                            result,
                            Err(CatalogError::Corrupt("退休前延迟正文倒排指纹改变"))
                        ),
                        "{result:?}"
                    );
                    assert_eq!(
                        view.get(&reverse, false).await.unwrap().as_deref(),
                        Some(raw.as_slice())
                    );
                    assert!(view.get(&receipt, false).await.unwrap().is_none());
                } else {
                    assert!(result.unwrap());
                }
            }
            let missing = self.db.create_trx().unwrap();
            missing.set(
                &copy_key(ns, request.file_id, copy),
                authority.original_record(),
            );
            let raw = source.reverse_record(&metadata.copy).unwrap();
            missing.set(&reverse, &raw);
            missing.clear(&receipt);
            // The original split member uses the imported scan identity.
            // Its overwritten neighbor uses a later observed DP generation.
            let (_, imported) = lookup::verify_deferred_body_baseline_at(&missing, &source)
                .await
                .unwrap();
            assert_eq!(
                imported.is_some(),
                matches!(retained, RetainedSource::SplitOriginal)
            );
            let base = if imported.is_some() {
                source_key(metadata.copy.volume_id, metadata.copy.volume_scan_id)
            } else {
                active_volume::generation_key(metadata.copy.volume_id, source.baseline.generation)
            };
            assert!(missing.get(&base, false).await.unwrap().is_some());
            missing.clear(&base);
            assert!(
                Box::pin(retirement::retire_at(
                    &missing, parent, epoch, &file, &request
                ))
                .await
                .is_err()
            );
            assert_eq!(
                missing.get(&reverse, false).await.unwrap().as_deref(),
                Some(raw.as_slice())
            );
            assert!(missing.get(&receipt, false).await.unwrap().is_none());
            tr.clear(&active_volume::generation_key(
                metadata.copy.volume_id,
                source.receipt.volume_generation,
            ));
            assert!(authority.require_at(&tr, epoch).await.is_err());
            let quarantined = self.db.create_trx().unwrap();
            quarantined.set(&binding.fixture_read_quarantine_key(), b"body_integrity");
            assert!(matches!(
                authority.require_at(&quarantined, epoch).await,
                Err(CatalogError::MediaUnavailable)
            ));
            return Some(request);
        }
        None
    }

    async fn assert_late_reference_blocks_format(
        &self,
        parent: &ReclaimReservation,
        epoch: u64,
        plan: &crate::managed_catalog::ReclaimFormatPlan,
    ) {
        assert!(!plan.issued());
        assert_eq!(plan.attempt(), 0);
        // A reference from another scan arriving after the migration
        // audit must still block the first irreversible command.
        let foreign = volume_key(
            parent.spec().volume(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let before = self.db.create_trx().unwrap();
        assert!(!retained_at(&before, parent).await.unwrap());
        before.set(&foreign, &[1; 40]);
        before.commit().await.unwrap();
        let rejected = self
            .admit_reclaim_format(parent, epoch, plan)
            .await
            .unwrap_err();
        assert!(
            matches!(
                rejected.domain(),
                CatalogError::Invalid("源卷仍有其他版本、扫描或命名空间的保留引用，不能格式化")
            ),
            "{rejected:?}"
        );
        assert_eq!(
            self.reclaim_format_plan(parent, epoch)
                .await
                .unwrap()
                .as_ref(),
            Some(plan)
        );
        let restore = self.db.create_trx().unwrap();
        assert_eq!(
            &restore.get(&foreign, false).await.unwrap().unwrap()[..],
            &[1; 40]
        );
        restore.clear(&foreign);
        restore.commit().await.unwrap();
    }
}
