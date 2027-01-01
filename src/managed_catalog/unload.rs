//! Per-volume lookup of the last confirmed UNLOAD. The original task is
//! authoritative for command replay. This receipt never authorizes a MOVE.
use super::*;

/// A decision for this read version only. It never authorizes a CDB.
#[cfg(feature = "fdb")]
pub(crate) enum WriterReturnPlan {
    Body(Box<PendingWriterBody>),
    FinishIncremental,
    IpOnly,
    ResumeMaintenance,
    Settled,
    VerifyMedia,
}

fn key_for(volume: Uuid) -> Vec<u8> {
    [PREFIX, b"confirmed-unload/1/", volume.as_bytes()].concat()
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Receipt {
    operation: Uuid,
    confirmed: bool,
    binding: Binding,
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Binding {
    namespace: Uuid,
    library: String,
    barcode: String,
    volume: Uuid,
    scan: Uuid,
    index: Vec<u8>,
    handoff: Option<Uuid>,
}

pub(super) fn invalidate(tr: &Transaction, volume: Uuid) {
    tr.clear(&key_for(volume));
}

fn scope_key(volume: Uuid) -> Vec<u8> {
    [PREFIX, b"confirmed-ip-scope/1/", volume.as_bytes()].concat()
}

// A new external deposit can have the old label and catalog head even
// after independent writes. Discard both kinds of proof on this boundary.
pub(super) fn forget_custody(tr: &Transaction, volume: Uuid) {
    invalidate(tr, volume);
    tr.clear(&scope_key(volume));
}

async fn binding_at(
    tr: &Transaction,
    serial: &str,
    scan: Uuid,
    head: ActiveIndexIdentity,
) -> Result<Binding> {
    let volume = head.volume_uuid;
    let placement = control::verified_placement(tr, volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.library_serial != serial {
        return Err(CatalogError::OwnerFenced);
    }
    let namespace = placement.namespace;
    let mut index = Vec::new();
    active_volume::encode_index(&mut index, head);
    let handoff = control::management::handoff::read_at(tr, namespace, serial, None)
        .await?
        .map(|v| v.operation);
    Ok(Binding {
        namespace,
        library: serial.into(),
        barcode: placement.barcode,
        volume,
        scan,
        index,
        handoff,
    })
}

/// The same DP may survive an external write to IP. Record which period of
/// custody actually observed this pair, in the physical settlement transaction.
pub(super) async fn record_pair_at(
    tr: &Transaction,
    serial: &str,
    scan: Uuid,
    head: ActiveIndexIdentity,
) -> Result<()> {
    let binding = binding_at(tr, serial, scan, head).await?;
    let encoded =
        serde_json::to_vec(&binding).map_err(|_| CatalogError::Corrupt("IP 核验范围无法编码"))?;
    tr.set(&scope_key(head.volume_uuid), &encoded);
    Ok(())
}

async fn current(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(Binding, ActiveIndexIdentity, bool)> {
    let (scan, head, deferred) = active_volume::unload_head_at(tr, serial, volume).await?;
    let binding = binding_at(tr, serial, scan.id, head).await?;
    let verified = deferred
        && tr
            .get(&scope_key(volume), false)
            .await?
            .as_deref()
            .and_then(|r| serde_json::from_slice::<Binding>(r).ok())
            .as_ref()
            == Some(&binding);
    Ok((binding, head, verified))
}

/// Bind the preflight to the exact original task before irreversible I/O.
/// A reader with no deferred history must supply a physical dual readback.
pub(super) async fn prepare_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    operation: Uuid,
    checked: Option<ActiveIndexIdentity>,
) -> Result<()> {
    let (binding, head, verified) = current(tr, serial, volume).await?;
    if operation.is_nil() || checked.map_or(!verified, |seen| seen != head) {
        return Err(CatalogError::Incomplete);
    }
    volume_write_binding::require_deferred_release_at(tr, binding.namespace, volume).await?;
    save(
        tr,
        Receipt {
            operation,
            confirmed: false,
            binding,
        },
    )
}

/// The same writer and the same mount are going back to preflight.
/// A normal transition into Reading clears all unload history. Preserve
/// only this still-pending receipt, never any previous confirmed receipt.
#[cfg(feature = "fdb")]
pub(super) async fn preserve_pending_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
    operation: Uuid,
    restore: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let key = key_for(volume);
    let raw = tr.get(&key, false).await?.ok_or(CatalogError::Incomplete)?;
    let pending: Receipt = serde_json::from_slice(&raw).map_err(|_| CatalogError::Incomplete)?;
    if pending.operation != operation
        || pending.confirmed
        || pending.binding != current(tr, serial, volume).await?.0
    {
        return Err(CatalogError::Incomplete);
    }
    restore()?;
    tr.set(&key, &raw);
    Ok(())
}

fn save(tr: &Transaction, receipt: Receipt) -> Result<()> {
    let raw =
        serde_json::to_vec(&receipt).map_err(|_| CatalogError::Corrupt("卸载回执无法编码"))?;
    tr.set(&key_for(receipt.binding.volume), &raw);
    Ok(())
}

/// A later TUR can resolve mechanical state under an original task, but
/// cannot distinguish a lost GOOD from an unsent command and changed media.
#[derive(Clone, Copy)]
pub(crate) enum UnloadEvidence {
    CommandGood,
    Observed,
}

/// Recovery of a pre-existing task can finish without minting a new
/// certificate. Never run a new eligibility check after physical UNLOAD.
pub(super) async fn confirm_at(
    tr: &Transaction,
    volume: Uuid,
    operation: Uuid,
    evidence: UnloadEvidence,
) -> Result<()> {
    if matches!(evidence, UnloadEvidence::Observed) {
        // Under the original, still unsettled task. Leave the robot's
        // reconciliation intact but require fresh media proof for export.
        forget_custody(tr, volume);
        return Ok(());
    }
    if let Some(raw) = tr.get(&key_for(volume), false).await?
        && let Ok(mut candidate) = serde_json::from_slice::<Receipt>(&raw)
        && candidate.operation == operation
        && candidate.binding.volume == volume
        && !candidate.confirmed
    {
        candidate.confirmed = true;
        save(tr, candidate)?;
    }
    Ok(())
}

pub(super) async fn verified_boundary_at(
    tr: &Transaction,
    serial: &str,
    volume: Uuid,
) -> Result<(ActiveIndexIdentity, bool)> {
    let (binding, index, verified) = current(tr, serial, volume).await?;
    volume_write_binding::require_deferred_release_at(tr, binding.namespace, volume).await?;
    Ok((index, verified))
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn fixture_require_no_unload_evidence(&self, volume: Uuid) {
        let tr = self.db.create_trx().unwrap();
        for key in [key_for(volume), scope_key(volume)] {
            assert!(tr.get(&key, false).await.unwrap().is_none());
        }
    }

    pub(crate) async fn reader_unload_boundary(
        &self,
        serial: &str,
        volume: Uuid,
    ) -> Result<(ActiveIndexIdentity, bool)> {
        let tr = self.db.create_trx()?;
        verified_boundary_at(&tr, serial, volume).await
    }
}

/// Validate current work even on a hit. A missing receipt can be replaced
/// only by positive evidence from an independently settled checkpoint.
pub(super) async fn require_export_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    volume: Uuid,
) -> Result<()> {
    volume_write_binding::require_deferred_release_at(tr, ns, volume).await?;
    control::node_attempts::require_no_node_pending_at(tr, volume).await?;
    let (expected, index, verified) = current(tr, serial, volume).await?;
    if ns != expected.namespace {
        return Err(CatalogError::OwnerFenced);
    }
    let raw = tr.get(&key_for(volume), false).await?;
    let saved = raw
        .as_deref()
        .map(serde_json::from_slice::<Receipt>)
        .transpose()
        .map_err(|_| CatalogError::Incomplete)?;
    if saved.as_ref().is_some_and(|r| !r.confirmed) {
        return Err(CatalogError::PoolBusy);
    }
    if !verified && !saved.is_some_and(|r| !r.operation.is_nil() && r.binding == expected) {
        return Err(CatalogError::Incomplete);
    }
    volume_write_binding::require_eviction_preflight(tr, serial, volume, index).await
}

#[cfg(test)]
pub(super) async fn fixture_confirmed(tr: &Transaction, volume: Uuid) -> Option<Uuid> {
    tr.get(&key_for(volume), false)
        .await
        .unwrap()
        .and_then(|raw| {
            let r: Receipt = serde_json::from_slice(&raw).unwrap();
            r.confirmed.then_some(r.operation)
        })
}
