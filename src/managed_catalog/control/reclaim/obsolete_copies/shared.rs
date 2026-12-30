use super::*;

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
    ) {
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
            owner,
            epoch,
            first.pool_id.unwrap(),
            crate::daemon::file_service::FileService::new(root.join("spool")).unwrap(),
            library,
            0,
            false,
            false,
            false,
            false,
            true,
            false,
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
