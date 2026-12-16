//! Return-to-home proof is distinct from empty-medium proof. Unassignment
//! requires both while the original format claim still prevents new writes.
use super::*;
use crate::changer::element::{ElementAddressMap, ElementStatus};

#[derive(Debug, PartialEq, Eq)]
pub struct ReclaimFormatHomeEvidence {
    owner: u64,
    plan: ReclaimFormatPlan,
    source: TapeImportSource,
    command: ReclaimMediaCommand,
}
pub(super) fn validate_receipt(
    intent: &Value,
    owner: u64,
    raw: &[u8],
) -> Result<ReclaimMediaCommand> {
    let command = ReclaimMediaCommand::decode(raw)?;
    let spec = ReclaimSpec::parse(&intent["change"])?;
    let plan = command.plan();
    if command.intent() != intent
        || (command.owner() != owner
            && !(volume_write_binding::is_drive_epoch(owner)
                && volume_write_binding::is_drive_epoch(command.owner())
                && command.owner() < owner))
        || !spec.unassign()
        || plan.action != ReclaimMediaAction::Move
        || plan.barcode != spec.barcode()
        || plan.volume != spec.volume()
        || plan.destination != plan.home
        || plan.source < plan.map.dt_start
        || plan.source - plan.map.dt_start >= plan.map.dt_count
    {
        return Err(CatalogError::Invalid(
            "回收归位证明改变原初始化、条码、home 或驱动位置",
        ));
    }
    Ok(command)
}
impl ReclaimFormatHomeEvidence {
    pub(super) fn receipt(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        plan: &ReclaimFormatPlan,
        proof: &ReclaimFormatCommitEvidence,
    ) -> Result<Vec<u8>> {
        if self.owner != owner || self.plan != *plan || self.source != *proof.source() {
            return Err(CatalogError::OwnerFenced);
        }
        let raw = self.command.encode()?;
        validate_receipt(reservation.intent(), owner, &raw)?;
        Ok(raw)
    }
    pub(crate) fn from_read(
        reservation: &ReclaimReservation,
        plan: &ReclaimFormatPlan,
        proof: &ReclaimFormatCommitEvidence,
        command: &ReclaimMediaCommand,
        map: &ElementAddressMap,
        rows: &[ElementStatus],
    ) -> Result<Self> {
        proof.require(plan, plan.owner())?;
        validate_receipt(reservation.intent(), plan.owner(), &command.encode()?)?;
        if !command.plan().condition(map, rows, Some(false), true)? {
            return Err(CatalogError::Incomplete);
        }
        Ok(Self {
            owner: plan.owner(),
            plan: plan.clone(),
            source: proof.source().clone(),
            command: command.clone(),
        })
    }
    pub(super) async fn require_at(
        &self,
        tr: &Transaction,
        reservation: &ReclaimReservation,
        owner: u64,
        plan: &ReclaimFormatPlan,
        proof: &ReclaimFormatCommitEvidence,
    ) -> Result<Vec<u8>> {
        let raw = self.receipt(reservation, owner, plan, proof)?;
        mechanics::require_confirmed_at(tr, reservation, owner, &self.command).await?;
        Ok(raw)
    }
}

pub(in crate::managed_catalog::control::reclaim) fn empty_key(
    reservation: &ReclaimReservation,
) -> Vec<u8> {
    let mut key = reservation.journal_key();
    key.push(b'H');
    key
}

pub(super) fn clear_empty_at(tr: &Transaction, reservation: &ReclaimReservation) {
    tr.clear(&empty_key(reservation));
}

pub(in crate::managed_catalog::control::reclaim) async fn empty_at(
    tr: &Transaction,
    reservation: &ReclaimReservation,
    owner: u64,
) -> Result<Option<ReclaimFormatCommitEvidence>> {
    let Some(raw) = tr.get(&empty_key(reservation), false).await? else {
        return Ok(None);
    };
    let plan = at(tr, reservation, owner)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let source = crate::ltfs::recovery::IndexSourceIdentity::from_bytes(&raw)
        .map_err(|e| CatalogError::Cache(e.to_string()))?;
    let evidence = ReclaimFormatCommitEvidence::from_empty_head(&plan, owner, source.head())?;
    if source != evidence.source().identity {
        return Err(CatalogError::Corrupt(
            "回收归位保存的空卷证明改变原初始化目标",
        ));
    }
    Ok(Some(evidence))
}

impl ManagedCatalog {
    pub(crate) async fn reclaim_formatted_for_home(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
    ) -> Result<Option<(ReclaimFormatPlan, ReclaimFormatCommitEvidence)>> {
        let tr = self.db.create_trx()?;
        drive_pair::require_execution_at(&tr, reservation, owner).await?;
        Ok(empty_at(&tr, reservation, owner)
            .await?
            .map(|evidence| (evidence.plan.clone(), evidence)))
    }

    pub(crate) async fn seal_reclaim_formatted_for_home(
        &self,
        reservation: &ReclaimReservation,
        owner: u64,
        plan: &ReclaimFormatPlan,
        evidence: &ReclaimFormatCommitEvidence,
    ) -> Result<()> {
        evidence.require(plan, owner)?;
        if !reservation.spec().unassign() || !volume_write_binding::is_drive_epoch(owner) {
            return Err(CatalogError::OwnerFenced);
        }
        let encoded = evidence.source().identity.to_bytes();
        self.db
            .run(|tr, _| {
                let encoded = &encoded;
                async move {
                    requests::retry_result(
                        async {
                            if at(&tr, reservation, owner).await?.as_ref() != Some(plan) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            gates_at(&tr, reservation, owner, Some(&plan.goal)).await?;
                            let key = empty_key(reservation);
                            if let Some(saved) = tr.get(&key, false).await? {
                                if saved.as_ref() != encoded.as_slice() {
                                    return Err(CatalogError::Corrupt("回收归位改变原空卷证明"));
                                }
                            } else {
                                tr.set(&key, encoded);
                            }
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}
