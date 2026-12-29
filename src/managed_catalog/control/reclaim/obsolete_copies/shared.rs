use super::*;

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
            if decision.is_some() {
                let original = copy_records::decode_copy(
                    &tr.get(&copy_key(intent.namespace, intent.file_id, copy), false)
                        .await
                        .unwrap()
                        .unwrap(),
                )
                .unwrap();
                if matches!(original.origin, CopyOrigin::DeferredBody { .. }) {
                    let mut forged = raw.to_vec();
                    forged[8] ^= 1;
                    assert!(matches!(
                        obsolete_at(&tr, &parent, &reverse, &forged).await,
                        Err(CatalogError::Corrupt("旧版本延迟正文来源或反向引用不同"))
                    ));
                }
            }
            eligible.push(decision.map(|(key, marker, receipt)| {
                retired.push((key, marker, reverse));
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
            assert!(requests::prefix_has_rows(&isolated, &prefix).await.unwrap());
            isolated.clear(&keep);
            assert!(!requests::prefix_has_rows(&isolated, &prefix).await.unwrap());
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
        // Project only the selected C/V pairs into this disposable FDB to
        // test the real catalog consumer. No sweep progress or erase authority.
        let applied = self.db.create_trx().unwrap();
        for (key, marker, reverse) in retired {
            applied.set(&key, &marker);
            applied.clear(&reverse);
        }
        applied.commit().await.unwrap();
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
