//! Resolve the requested library before authorization. Pin the deposit only after authorization.
use super::*;

#[derive(Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareIntake {
    pub(crate) management_domain: Uuid,
    pub(crate) request_id: Uuid,
    pub(crate) library: String,
    pub(crate) barcode: String,
}

fn key(domain: Uuid, principal: Uuid, id: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-ie/intake-proof/1/",
        domain.as_bytes(),
        principal.as_bytes(),
        id.as_bytes(),
    ]
    .concat()
}

async fn resolve(
    tr: &Transaction,
    routes: &BTreeMap<String, ActiveLibraryRoute>,
    input: &PrepareIntake,
) -> Result<MoveBatchScope> {
    require_management_domain(tr, input.management_domain).await?;
    validate_barcode(&input.barcode)?;
    if input.request_id.is_nil() {
        return Err(CatalogError::Invalid("入库请求 ID 无效"));
    }
    let mut scope = routes.contains_key(&input.library).then(|| MoveBatchScope {
        library_serial: input.library.clone(),
        logical_library: None,
    });
    if let Ok(id) = Uuid::parse_str(&input.library)
        && !id.is_nil()
        && id.to_string() == input.library
    {
        ManagedCatalog::require_complete_managed_routes_at(tr, routes).await?;
        for (serial, &route) in routes {
            let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
            if logical_libraries::library_exists_at(tr, ns, serial, id).await? {
                if scope.is_some() {
                    return Err(CatalogError::Invalid("带库标识不唯一"));
                }
                scope = Some(MoveBatchScope {
                    library_serial: serial.clone(),
                    logical_library: Some(id),
                });
            }
        }
    }
    scope.ok_or(CatalogError::Invalid("入库目标库无效"))
}

impl ManagedCatalog {
    pub(crate) async fn intake_scope(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        input: &PrepareIntake,
    ) -> Result<MoveBatchScope> {
        resolve(&self.db.create_trx()?, routes, input).await
    }

    pub(crate) async fn prepare_intake(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        principal: Uuid,
        input: &PrepareIntake,
        scope: &MoveBatchScope,
    ) -> Result<Value> {
        let proof = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    input
                        .pin(&tr, routes, principal, scope, proof)
                        .await
                        .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

fn verify(
    saved: &Value,
    serial: &str,
    logical: Option<Uuid>,
    barcode: &str,
    request: Option<&IntakeRequest>,
) -> Result<()> {
    if saved["physical_library"] != serial
        || saved["logical_library"] != json!(logical)
        || saved["barcode"] != barcode
        || request.is_some_and(|r| saved["deposit_generation"] != json!(r.deposit_generation))
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    Ok(())
}

pub(super) async fn require_original(
    tr: &Transaction,
    domain: Uuid,
    principal: Uuid,
    serial: &str,
    barcode: &str,
    request: &IntakeRequest,
    source: u16,
) -> Result<()> {
    let saved = read::<Value>(tr, &key(domain, principal, request.request_id))
        .await?
        .ok_or(CatalogError::IdempotencyMismatch)?;
    if request.management_domain != Some(domain)
        || saved["source"] != source
        || saved["source_proofs"] != json!(request.source_proofs)
        || request.source_proofs.is_none()
    {
        return Err(CatalogError::IdempotencyMismatch);
    }
    verify(
        &saved,
        serial,
        request.logical_library,
        barcode,
        Some(request),
    )
}

impl PrepareIntake {
    async fn pin(
        &self,
        tr: &Transaction,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
        principal: Uuid,
        scope: &MoveBatchScope,
        proof: Uuid,
    ) -> Result<Value> {
        let input = self;
        let domain = self.management_domain;
        let id = self.request_id;
        let serial = &scope.library_serial;

        if &resolve(tr, routes, input).await? != scope {
            return Err(CatalogError::OwnerFenced);
        }
        let ns = routing::require_drive_ha_namespace(tr, serial, routes[serial]).await?;
        let key = key(domain, principal, id);
        if let Some(saved) = read::<Value>(tr, &key).await? {
            verify(&saved, serial, scope.logical_library, &input.barcode, None)?;
            return Ok(saved);
        }
        require_direct_id(tr, serial, id).await?;
        if task_at(tr, ns, serial, id).await?.is_some()
            || waiting::current(tr, ns, serial, id).await?.is_some()
        {
            return Err(CatalogError::IdempotencyMismatch);
        }
        let view = library_observations::MoveInventory::new(tr, ns, serial);
        let inventory = view.ie_inventory().await?.ok_or(CatalogError::Incomplete)?;
        let source = inventory
            .slots
            .iter()
            .find_map(|(&address, label)| {
                (label.as_ref() == Some(&input.barcode)).then_some(address)
            })
            .ok_or(CatalogError::Incomplete)?;
        let generation = door::deposit_at(tr, serial, source)
            .await?
            .ok_or(CatalogError::Incomplete)?
            .generation;
        let request = IntakeRequest {
            version: None,
            management_domain: None,
            source_proofs: None,
            request_id: id,
            physical_library: scope.logical_library.is_none().then(|| serial.clone()),
            logical_library: scope.logical_library,
            handoff_generation: None,
            deposit_generation: Some(generation),
        };
        candidate(
            &view,
            domain,
            principal,
            &input.barcode,
            SourceRequest::Direct(&request),
        )
        .await?;
        let receipt = json!({"source":source,"source_proofs":{(input.barcode.clone()):proof},"management_domain":domain,"request_id":id,"physical_library":serial,"logical_library":scope.logical_library,"barcode":input.barcode,"deposit_generation":generation});
        write(tr, &key, &receipt)?;
        Ok(receipt)
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER，无设备访问"]
async fn prepare_intake_reuses_inventory_during_admission() {
    use super::super::tests::new_physical_library;
    use library_observations::INVENTORY_POINT_READS;

    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let (serial, domain, ns, route, claim) = new_physical_library(&catalog).await;
    let principal = Uuid::new_v4();
    let barcode = "IE001L8";
    let identity = Uuid::new_v4();
    let deposit = door::Deposit {
        generation: Uuid::new_v4(),
        layout: Uuid::new_v4(),
        barcode: barcode.into(),
        placement: [7; 24],
        quarantined: false,
        media_identity: Some(identity),
    };
    let tr = catalog.db.create_trx().unwrap();
    write(&tr, &door::deposit_key(&serial, 101), &deposit).unwrap();
    tr.commit().await.unwrap();
    let mut inventory = json!({
        "library_serial":serial,"owner":claim.node,"round":claim.round,
        "observed_at":chrono::Utc::now().to_rfc3339(),
        "scsi_vendor_id":"SIM","scsi_product_id":"SIM-CHANGER","scsi_firmware_revision":"0001",
        "num_of_slots":4,"num_of_ieslots":1,
        "slot_layout":{"storage_start":1001,"ie_start":101},
        "move_map":{"transport_start":0,"transport_count":1,"storage_start":1001,"storage_count":4,
            "ie_start":101,"ie_count":1,"dt_start":1,"dt_count":1},
        "volumes":[{"barcode":barcode,"address":101,"element_type":3,"medium_type":1,
            "source_address":null,"home_slot":null,"media_identity":identity}],
        "drives":[{"serial":"SIMDRV0000","address":1,"barcode":null}]
    });
    catalog
        .record_changer_inventory_sample(
            &serial,
            route,
            claim,
            &inventory,
            Some(&BTreeMap::from([(101, deposit.placement)])),
        )
        .await
        .unwrap();
    let routes = BTreeMap::from([(serial.clone(), route)]);
    let input = PrepareIntake {
        management_domain: domain,
        request_id: Uuid::new_v4(),
        library: serial.clone(),
        barcode: barcode.into(),
    };
    let scope = catalog.intake_scope(&routes, &input).await.unwrap();
    INVENTORY_POINT_READS.set(0);
    // Admission must still reject a deposit without a configured shared I/E layout.
    let error = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::Incomplete));
    assert_eq!(INVENTORY_POINT_READS.get(), 1);
    assert!(
        read::<Value>(
            &catalog.db.create_trx().unwrap(),
            &key(domain, principal, input.request_id)
        )
        .await
        .unwrap()
        .is_none()
    );

    // Seed a verified historical departure and the controlled layout in the
    // isolated catalog, then exercise successful preparation and replay.
    let tr = catalog.db.create_trx().unwrap();
    write(
        &tr,
        &physical_key(&serial, b'l', &[]),
        &SharedIeLayout {
            robot_only: false,
            generation: deposit.layout,
            slots: BTreeSet::from([101]),
        },
    )
    .unwrap();
    let map = serde_json::from_value(inventory["move_map"].clone()).unwrap();
    history::record(
        &tr,
        &serial,
        &SharedExport {
            namespace: ns,
            operation: Uuid::new_v4(),
            principal,
            logical_library: None,
            layout: deposit.layout,
            plan: MovePlan {
                version: 1,
                barcode: barcode.into(),
                captured_at: inventory["observed_at"].as_str().unwrap().into(),
                map,
                source: MoveLocation {
                    address: 1001,
                    kind: MoveLocationKind::Storage,
                    drive_serial: None,
                },
                destination: MoveLocation {
                    address: 101,
                    kind: MoveLocationKind::ImportExport,
                    drive_serial: None,
                },
                home_address: Some(1001),
            },
        },
    )
    .await
    .unwrap();
    tr.commit().await.unwrap();
    INVENTORY_POINT_READS.set(0);
    let receipt = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap();
    assert_eq!(receipt["source"], 101);
    assert_eq!(receipt["deposit_generation"], json!(deposit.generation));
    assert_eq!(INVENTORY_POINT_READS.get(), 1);

    inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    inventory["volumes"] = json!([]);
    catalog
        .record_changer_inventory(&serial, route, claim, &inventory)
        .await
        .unwrap();
    INVENTORY_POINT_READS.set(0);
    assert_eq!(
        catalog
            .prepare_intake(&routes, principal, &input, &scope)
            .await
            .unwrap(),
        receipt
    );
    assert_eq!(INVENTORY_POINT_READS.get(), 0);
    let input = PrepareIntake {
        request_id: Uuid::new_v4(),
        ..input
    };
    INVENTORY_POINT_READS.set(0);
    let error = catalog
        .prepare_intake(&routes, principal, &input, &scope)
        .await
        .unwrap_err();
    assert!(matches!(error.domain(), CatalogError::Incomplete));
    assert_eq!(INVENTORY_POINT_READS.get(), 1);
}
