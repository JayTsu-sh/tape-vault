//! Operator evidence can freeze issuance immediately. Only a separate attested
//! decision can dismiss a dispute or change the active label.
use super::*;

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Dispute,
    Confirm,
    Relabel,
    Backfill,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryReview {
    pub(crate) request_id: Uuid,
    evidence_id: Uuid,
    media_identity: Uuid,
    barcode: String,
    action: Action,
    expected_revision: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drive_return_operation: Option<Uuid>,
    new_barcode: Option<String>,
    history: Option<HistoryEntry>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    revision: Uuid,
    identity: Uuid,
    disputed: bool,
    // A conflict with a different cartridge was dismissed. Its witness
    // did not attest the identity bound to this label.
    needs_identity_witness: bool,
    retired: bool,
}

fn revision_key(serial: &str, barcode: &str) -> Vec<u8> {
    physical_key(serial, 0x07, barcode.as_bytes())
}

pub(super) async fn has_revision(tr: &Transaction, serial: &str, barcode: &str) -> Result<bool> {
    Ok(tr
        .get(&revision_key(serial, barcode), false)
        .await?
        .is_some())
}

// A barcode-only robot cannot establish an identity. For settlement only,
// require confirmation of this exact label, plus the separate command proof.
pub(in super::super) async fn confirmed_label_identity(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
    expected: Uuid,
) -> Result<Uuid> {
    let saved = read::<Revision>(tr, &revision_key(serial, barcode))
        .await?
        .filter(|r| {
            !r.disputed && !r.retired && !r.needs_identity_witness && r.revision == expected
        })
        .ok_or(CatalogError::OwnerFenced)?;
    if check_identity(tr, serial, barcode, saved.identity, false).await? != Some(expected) {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(saved.identity)
}

fn dispute_key(identity: Uuid) -> Vec<u8> {
    [PREFIX, b"shared-ie/dispute/1/", identity.as_bytes()].concat()
}

fn identity_revision(identity: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-ie/identity-revision/1/",
        identity.as_bytes(),
    ]
    .concat()
}

pub(in super::super) async fn revision(
    tr: &Transaction,
    serial: &str,
    barcode: &str,
    identity: Uuid,
) -> Result<Option<Uuid>> {
    let saved = read::<Revision>(tr, &revision_key(serial, barcode)).await?;
    if saved
        .as_ref()
        .is_some_and(|r| r.disputed || r.retired || r.identity != identity)
        || tr.get(&dispute_key(identity), false).await?.is_some()
    {
        return Err(CatalogError::Invalid("介质身份待核对"));
    }
    read::<Uuid>(tr, &identity_revision(identity)).await
}

impl HistoryReview {
    async fn require_outside_or_deposited(
        &self,
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        barcode: &str,
    ) -> Result<()> {
        match library_observations::current_barcode_location_at(tr, ns, serial, barcode).await? {
            Some(None) => Ok(()),
            Some(Some((3, address))) => {
                let deposit = door::deposit_at(tr, serial, address)
                    .await?
                    .ok_or(CatalogError::Incomplete)?;
                if deposit.quarantined
                    || deposit.barcode != barcode
                    || deposit.media_identity != Some(self.media_identity)
                    || library_observations::current_ie_inventory_at(tr, ns, serial)
                        .await?
                        .is_none_or(|inv| inv.ie_media.get(&address) != Some(&self.media_identity))
                    || library_observations::current_ie_generation_at(
                        tr,
                        ns,
                        serial,
                        address,
                        Some(barcode),
                    )
                    .await?
                        != Some(deposit.placement)
                {
                    return Err(CatalogError::OwnerFenced);
                }
                Ok(())
            }
            _ => Err(CatalogError::PoolBusy),
        }
    }
    async fn backfill(&self, tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
        let entry = self.history.as_ref().ok_or(CatalogError::Incomplete)?;
        let map = coverage_geometry(tr, ns, serial)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        native_device::require_library_available(tr, ns, serial).await?;
        exclusion::require_available_at(tr, ns, serial).await?;
        require_unreserved_barcode_at(tr, serial, &entry.barcode).await?;
        logical_libraries::require_business_scope_at(tr, ns, serial, entry.logical_library).await?;
        self.require_outside_or_deposited(tr, ns, serial, &entry.barcode)
            .await?;
        if entry.barcode != self.barcode
            || entry.home.wrapping_sub(map.storage_start) >= map.storage_count
            || moves::pending_at(tr, ns, serial).await?.is_some()
        {
            return Err(CatalogError::Invalid("补录归属或 home 与当前记录冲突"));
        }
        check_identity(tr, serial, &self.barcode, self.media_identity, true).await?;
        save(
            tr,
            serial,
            MediaHistory {
                namespace: ns,
                logical_library: entry.logical_library,
                barcode: entry.barcode.clone(),
                home: entry.home,
                map,
                first_export: self.request_id,
                outside: true,
            },
        )
        .await
    }

    async fn relabel(
        &self,
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        new: &str,
        revision: Uuid,
    ) -> Result<()> {
        let old = &self.barcode;
        validate_barcode(new)?;
        native_device::require_library_available(tr, ns, serial).await?;
        exclusion::require_available_at(tr, ns, serial).await?;
        self.require_outside_or_deposited(tr, ns, serial, new)
            .await?;
        if moves::pending_at(tr, ns, serial).await?.is_some()
            || library_observations::current_barcode_location_at(tr, ns, serial, old).await?
                != Some(None)
            || intake::waiting::ordered(tr, ns, serial)
                .await?
                .iter()
                .any(|wait| wait.involves(old, new, self.media_identity))
        {
            return Err(CatalogError::PoolBusy);
        }
        for label in [old.as_str(), new] {
            require_unreserved_barcode_at(tr, serial, label).await?;
            if ManagedCatalog::verified_assignment(tr, serial, label)
                .await?
                .is_some()
                || moves::home_at(tr, ns, serial, label).await?.is_some()
                || checked_native_home(tr, ns, serial, label, None)
                    .await?
                    .is_some()
            {
                return Err(CatalogError::Invalid(
                    "换标涉及池或其他 home 记录，须先核对",
                ));
            }
        }
        check_identity(tr, serial, old, self.media_identity, true).await?;
        let mut history = read::<MediaHistory>(tr, &barcode_key(serial, old))
            .await?
            .ok_or(CatalogError::Invalid("换标缺少历史归属"))?;
        checked_home(
            tr,
            ns,
            serial,
            old,
            history.logical_library,
            history.outside,
        )
        .await?;
        let new_label = physical_key(serial, 0x01, new.as_bytes());
        for key in [
            new_label.clone(),
            revision_key(serial, new),
            barcode_key(serial, new),
        ] {
            if tr.get(&key, false).await?.is_some() {
                return Err(CatalogError::Invalid("新条码已有历史"));
            }
        }
        if !history.outside && !reverse_home_matches(tr, serial, history.home, old).await? {
            return Err(CatalogError::Incomplete);
        }
        if !history.outside
            && logical_libraries::storage_library_at(tr, ns, serial, history.home)
                .await?
                .map(|(id, _)| id)
                != history.logical_library
        {
            return Err(CatalogError::Invalid("换标历史 home 归属不符"));
        }
        history.barcode = new.to_owned();
        if !history.outside {
            write(tr, &home_key(serial, history.home), &new)?;
        }
        write(tr, &barcode_key(serial, new), &history)?;
        write(tr, &new_label, &self.media_identity)?;
        write(tr, &identity_key(self.media_identity), &(serial, new))?;
        write(
            tr,
            &revision_key(serial, new),
            &Revision {
                revision,
                identity: self.media_identity,
                disputed: false,
                needs_identity_witness: false,
                retired: false,
            },
        )
    }
}

impl ManagedCatalog {
    pub(crate) async fn review_ie_history(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        input: &HistoryReview,
    ) -> Result<Value> {
        validate_barcode(&input.barcode)?;
        if input.history.is_some() != (input.action == Action::Backfill)
            || [
                input.evidence_id,
                input.request_id,
                input.media_identity,
                principal,
            ]
            .iter()
            .any(Uuid::is_nil)
            || input
                .drive_return_operation
                .is_some_and(|id| id.is_nil() || input.action != Action::Confirm)
            || input.new_barcode.is_some() != (input.action == Action::Relabel)
        {
            return Err(CatalogError::Invalid("身份核对请求无效"));
        }
        // Request IDs are only unique within one physical library. The
        // identity revision spans libraries and must survive transaction retries.
        let revision = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    input
                        .apply(&tr, serial, route, domain, principal, revision)
                        .await
                        .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

impl HistoryReview {
    async fn apply(
        &self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
        domain: Uuid,
        principal: Uuid,
        revision: Uuid,
    ) -> Result<Value> {
        let input = self;
        let label = &self.barcode;
        let identity = self.media_identity;

        require_management_domain(tr, domain).await?;
        let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
        let receipt_key = physical_key(serial, 0x08, input.request_id.as_bytes());
        let mut receipt = json!({"revision":revision,"request":input,"principal":principal,"domain":domain,"namespace":ns});
        if let Some(saved) = read::<Value>(tr, &receipt_key).await? {
            let original: Uuid = serde_json::from_value(saved["revision"].clone())
                .map_err(|_| CatalogError::Corrupt("介质身份核对回执缺少修订"))?;
            receipt["revision"] = json!(original);
            if saved != receipt {
                return Err(CatalogError::IdempotencyMismatch);
            }
            return Ok(saved);
        }
        handoff::drive::require_admitting(tr, ns, serial).await?;
        let consumed = physical_key(serial, b'E', input.evidence_id.as_bytes());
        if tr.get(&consumed, false).await?.is_some() {
            return Err(CatalogError::IdempotencyMismatch);
        }
        let key = revision_key(serial, label);
        let current = read::<Revision>(tr, &key).await?;
        if current.as_ref().map(|r| r.revision) != input.expected_revision
            || current.as_ref().is_some_and(|r| {
                r.retired
                    || match input.action {
                        Action::Dispute => r.disputed,
                        _ => r.identity != identity,
                    }
            })
        {
            return Err(CatalogError::OwnerFenced);
        }
        let freeze = dispute_key(identity);
        let mut label_identity = identity;
        match input.action {
            Action::Backfill => input.backfill(tr, ns, serial).await?,
            Action::Dispute => {
                // Conflicting evidence may refer to a previous label of this identity.
                // Never install a mapping just to record or dismiss a dispute.
                if let Some(prior) = &current
                    && prior.identity != identity
                    && read::<Uuid>(tr, &physical_key(serial, 0x01, label.as_bytes())).await?
                        != Some(prior.identity)
                {
                    return Err(CatalogError::OwnerFenced);
                }
                if tr.get(&freeze, false).await?.is_some() {
                    return Err(CatalogError::PoolBusy);
                }
                write(tr, &freeze, &(serial, label, revision))?;
            }
            Action::Confirm if current.as_ref().is_some_and(|r| r.needs_identity_witness) => {
                // Only new, independently authorized evidence for the original
                // cartridge can renew its in-flight operation.
                // expected_revision pins this label. A review under a different
                // label may have independently advanced the cartridge revision.
                check_identity(tr, serial, label, identity, false).await?;
                if read::<Uuid>(tr, &physical_key(serial, 0x01, label.as_bytes())).await?
                    != Some(identity)
                {
                    return Err(CatalogError::OwnerFenced);
                }
            }
            Action::Confirm => {
                let original = read::<(String, String, Uuid)>(tr, &freeze).await?;
                if !current.as_ref().is_some_and(|r| {
                    r.disputed && original == Some((serial.to_owned(), label.clone(), r.revision))
                }) {
                    return Err(CatalogError::OwnerFenced);
                }
                // Dismissing evidence about another cartridge must not transfer
                // an already bound label to the subject of the dispute.
                if let Some(bound) =
                    read::<Uuid>(tr, &physical_key(serial, 0x01, label.as_bytes())).await?
                {
                    if read::<(String, String)>(tr, &identity_key(bound)).await?
                        != Some((serial.to_owned(), label.clone()))
                    {
                        return Err(CatalogError::OwnerFenced);
                    }
                    label_identity = bound;
                }
                tr.clear(&freeze);
            }
            Action::Relabel => {
                input
                    .relabel(
                        tr,
                        ns,
                        serial,
                        input
                            .new_barcode
                            .as_deref()
                            .ok_or(CatalogError::Incomplete)?,
                        revision,
                    )
                    .await?
            }
        }
        write(
            tr,
            &key,
            &Revision {
                revision,
                identity: label_identity,
                disputed: input.action == Action::Dispute,
                needs_identity_witness: label_identity != identity,
                retired: input.action == Action::Relabel,
            },
        )?;
        if label_identity != identity {
            write(tr, &identity_revision(label_identity), &revision)?;
        }
        write(tr, &identity_revision(identity), &revision)?;
        if let Some(operation) = input.drive_return_operation {
            batches::drive_return::confirm_operation(
                tr, ns, serial, domain, operation, identity, revision,
            )
            .await?;
        }
        write(tr, &receipt_key, &receipt)?;
        tr.set(&consumed, input.request_id.as_bytes());
        Ok(receipt)
    }
}
