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
        let inventory = library_observations::current_ie_inventory_at(tr, ns, serial)
            .await?
            .ok_or(CatalogError::Incomplete)?;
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
            tr,
            ns,
            serial,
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
