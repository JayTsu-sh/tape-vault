//! Changer and drive claims over one immutable assignment plan.
use super::*;
use crate::managed_catalog::drive_read_owner::{self, Phase};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AssignmentProof {
    claim: DriveReadClaim,
    source: Value,
}

pub(crate) struct AssignmentWork {
    pub(crate) request: ManagementRequest,
    pub(crate) execution: Option<AssignExecution>,
    pub(crate) owner: u64,
    pub(crate) source: Option<NativeMediaSource>,
}

fn proof_key(request: &ManagementRequest, serial: &str) -> Vec<u8> {
    identity_key(
        request.namespace(),
        serial,
        b'F',
        request.epoch(),
        request.operation(),
    )
}

async fn proof_at(
    tr: &Transaction,
    request: &ManagementRequest,
    serial: &str,
) -> Result<Option<AssignmentProof>> {
    tr.get(&proof_key(request, serial), false)
        .await?
        .map(|raw| {
            serde_json::from_slice(&raw)
                .map_err(|_| CatalogError::Corrupt("原分配格式化设备证明损坏"))
        })
        .transpose()
}

fn drive_serial(plan: &AssignPlan) -> &str {
    plan.drive
        .drive_serial
        .as_deref()
        .expect("validated drive scope")
}

pub(super) async fn require_actor_stage(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    actor: &MediaActor,
    execution: &AssignExecution,
    next: AssignPhase,
) -> Result<()> {
    let drive = drive_serial(&execution.plan);
    let allowed = match actor {
        MediaActor::Library => true,
        MediaActor::Changer(_) => {
            matches!(execution.phase, AssignPhase::Prepared | AssignPhase::Moving)
                && matches!(next, AssignPhase::Moving | AssignPhase::Threading)
                && drive_read_owner::current(tr, &drive_read_owner::owner_key(ns, serial, drive))
                    .await?
                    .is_some_and(|record| record.phase == Phase::Idle)
        }
        MediaActor::Drive {
            serial: current, ..
        } => {
            drive == current
                && matches!(
                    execution.phase,
                    AssignPhase::Threading | AssignPhase::Inspecting | AssignPhase::Formatting
                )
                && matches!(
                    next,
                    AssignPhase::Threading | AssignPhase::Inspecting | AssignPhase::Formatting
                )
        }
    };
    if !allowed {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn publish_assigned_drive_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    request: &ManagementRequest,
    plan: &AssignPlan,
    source: &NativeMediaSource,
) -> Result<()> {
    let proof = proof_at(tr, request, serial)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if proof.source != native_media::source_value(source) {
        return Err(CatalogError::Invalid("分配原格式证明与当前确认不符"));
    }
    let volume = source.index().volume_uuid;
    let key = drive_read_owner::owner_key(ns, serial, drive_serial(plan));
    let record = drive_read_owner::current(tr, &key)
        .await?
        .filter(|record| record.claim == proof.claim && record.phase == Phase::Idle)
        .ok_or(CatalogError::OwnerFenced)?;
    drive_read_owner::store(
        tr,
        &key,
        drive_read_owner::Record {
            phase: Phase::Reading { volume },
            ..record
        },
    )?;
    tr.clear(&proof_key(request, serial));
    Ok(())
}

impl ManagedCatalog {
    pub(crate) async fn admit_drive_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &ManagementRequest,
    ) -> Result<Value> {
        require_request(serial, route, request)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if let Some(task) =
                            read_task_at(&tr, ns, serial, request.epoch(), request.operation())
                                .await?
                        {
                            if task["fingerprint"] != request.fingerprint() {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            return Ok(task);
                        }
                        handoff::drive::require_admitting(&tr, ns, serial).await?;
                        if drive_read_owner::recall::ready_changer_at(&tr, ns, serial)
                            .await?
                            .is_none()
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if request.epoch() != window(&tr, ns).await?.accepting {
                            return Err(CatalogError::Invalid("分配任务代次已关闭"));
                        }
                        let change = &request.value()["change"];
                        let barcode = change["barcode"].as_str().expect("barcode");
                        let pool = Uuid::parse_str(change["pool"].as_str().expect("pool"))
                            .expect("pool UUID");
                        selected_pool::require_tape_available(&tr, ns, serial, barcode).await?;
                        replicated_pools::require_independent_at(&tr, ns, pool).await?;
                        logical_libraries::require_business_scope_at(
                            &tr,
                            ns,
                            serial,
                            request.logical_library(),
                        )
                        .await?;
                        logical_libraries::mechanical_resources_at(&tr, ns, serial, request)
                            .await?;
                        enqueue_at(&tr, serial, request).await
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn next_changer_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
    ) -> Result<Option<AssignmentWork>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let (request, execution, owner) =
            if let Some(task) = moves::pending_at(&tr, ns, serial).await? {
                if task["request"]["change"]["kind"] != "media-assign" {
                    return Ok(None);
                }
                let request = ManagementRequest::parse(task["request"].clone())?;
                let execution = AssignExecution::parse(task["execution"].clone(), &request)?;
                let owner = task["owner_epoch"].as_u64().expect("task owner");
                (request, Some(execution), owner)
            } else {
                if exclusion::current_at(&tr, ns, serial).await?.is_some()
                    || drive_read_owner::recall::pending(&tr, ns, serial)
                        .await?
                        .is_some()
                {
                    return Ok(None);
                }
                let Some((request, _)) =
                    rescan::queued_changer_task_at(&tr, ns, serial, "media-assign").await?
                else {
                    return Ok(None);
                };
                (request, None, claim.round)
            };
        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
        let source = match proof_at(&tr, &request, serial).await? {
            Some(proof) => native_media::source(&proof.source)?,
            None => None,
        };
        Ok(Some(AssignmentWork {
            request,
            execution,
            owner,
            source,
        }))
    }

    pub(crate) async fn prepare_changer_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
        request: &ManagementRequest,
        plan: &AssignPlan,
    ) -> Result<Value> {
        self.prepare_assign(
            AssignScope {
                serial,
                route,
                owner: claim.round,
                actor: MediaActor::Changer(claim),
            },
            request,
            plan,
        )
        .await
    }

    pub(crate) async fn stage_changer_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
        request: &ManagementRequest,
        step: (AssignPhase, Option<Uuid>),
    ) -> Result<bool> {
        self.stage_assign(
            AssignScope {
                serial,
                route,
                owner: claim.round,
                actor: MediaActor::Changer(claim),
            },
            request,
            step.0,
            step.1,
        )
        .await
        .map(|(_, issued)| issued)
    }

    pub(crate) async fn reject_changer_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        self.reject_assign(
            AssignScope {
                serial,
                route,
                owner: claim.round,
                actor: MediaActor::Changer(claim),
            },
            request,
            detail,
        )
        .await
    }

    pub(crate) async fn complete_changer_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
        request: &ManagementRequest,
        proof: (&NativeMediaSource, &Value),
    ) -> Result<Value> {
        self.complete_assign(
            AssignScope {
                serial,
                route,
                owner: claim.round,
                actor: MediaActor::Changer(claim),
            },
            request,
            proof.0,
            AssignInventory::Changer(claim, proof.1),
        )
        .await
    }

    pub(crate) async fn drive_assign_work(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DriveReadClaim,
    ) -> Result<Option<AssignmentWork>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if !routing::drive_mode_at(&tr, serial).await? {
            return Ok(None);
        }
        let Some(task) = moves::pending_at(&tr, ns, serial).await? else {
            return Ok(None);
        };
        if task["request"]["change"]["kind"] != "media-assign" {
            return Ok(None);
        }
        let request = ManagementRequest::parse(task["request"].clone())?;
        let execution = AssignExecution::parse(task["execution"].clone(), &request)?;
        if drive_serial(&execution.plan) != drive
            || !matches!(
                execution.phase,
                AssignPhase::Threading | AssignPhase::Inspecting | AssignPhase::Formatting
            )
        {
            return Ok(None);
        }
        let owner = task["owner_epoch"].as_u64().expect("task owner");
        MediaActor::Drive {
            serial: drive.into(),
            claim,
        }
        .require(&tr, serial, route, owner)
        .await?;
        let source = match proof_at(&tr, &request, serial).await? {
            Some(proof) if proof.claim == claim => native_media::source(&proof.source)?,
            _ => None,
        };
        Ok(Some(AssignmentWork {
            request,
            execution: Some(execution),
            owner,
            source,
        }))
    }

    pub(crate) async fn check_drive_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: (&str, DriveReadClaim, u64),
        request: &ManagementRequest,
        phase: AssignPhase,
    ) -> Result<()> {
        let (drive, claim, owner) = authority;
        let tr = self.db.create_trx()?;
        let actor = MediaActor::Drive {
            serial: drive.into(),
            claim,
        };
        let ns = actor.require(&tr, serial, route, owner).await?;
        let (_, execution) = owned(&tr, serial, ns, owner, request).await?;
        if execution.phase != phase || drive_serial(&execution.plan) != drive {
            return Err(CatalogError::OwnerFenced);
        }
        let policy = extensions::settings(&tr, ns, drive).await?;
        if policy["enabled"] != true
            || !policy["role"]
                .as_str()
                .is_some_and(|role| role.contains('m'))
        {
            return Err(CatalogError::OwnerFenced);
        }
        eligible(&tr, serial, request, &execution.plan).await
    }

    pub(crate) async fn stage_drive_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: (&str, DriveReadClaim, u64),
        request: &ManagementRequest,
        step: (AssignPhase, Option<Uuid>),
    ) -> Result<bool> {
        let (drive, claim, owner) = authority;
        self.stage_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Drive {
                    serial: drive.into(),
                    claim,
                },
            },
            request,
            step.0,
            step.1,
        )
        .await
        .map(|(_, issued)| issued)
    }

    pub(crate) async fn finish_drive_assign_baseline(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: (&str, DriveReadClaim, u64),
        request: &ManagementRequest,
        source: &NativeMediaSource,
    ) -> Result<()> {
        let (drive, claim, owner) = authority;
        let actor = &MediaActor::Drive {
            serial: drive.into(),
            claim,
        };
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = actor.require(&tr, serial, route, owner).await?;
                        let (_, execution) = owned(&tr, serial, ns, owner, request).await?;
                        if execution.phase != AssignPhase::Formatting
                            || drive_serial(&execution.plan) != drive
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        eligible(&tr, serial, request, &execution.plan).await?;
                        let source = native_media::source_value(source);
                        if let Some(saved) = proof_at(&tr, request, serial).await? {
                            if saved.source != source {
                                return Err(CatalogError::Invalid("空卷基线与原格式证据不符"));
                            }
                        }
                        let evidence = serde_json::to_vec(&AssignmentProof { claim, source })
                            .map_err(|_| CatalogError::Corrupt("空卷基线证明无法编码"))?;
                        tr.set(&proof_key(request, serial), &evidence);
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }
}

impl ManagedCatalog {
    pub(crate) async fn drive_assign_candidates(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
        request: &ManagementRequest,
        candidate_drives: &[String],
        density: u16,
    ) -> Result<(
        u64,
        Vec<String>,
        Option<crate::logical_library::LogicalLibraryResources>,
    )> {
        let tr = self.db.create_trx()?;
        let ns = MediaActor::Changer(claim)
            .require(&tr, serial, route, claim.round)
            .await?;
        let resources =
            logical_libraries::mechanical_resources_at(&tr, ns, serial, request).await?;
        let pool = Uuid::parse_str(request.value()["change"]["pool"].as_str().expect("pool"))
            .expect("validated pool ID");
        let raw = tr
            .get(&pool_key(ns, pool), false)
            .await?
            .ok_or(CatalogError::Invalid("原分配池不存在"))?;
        let revision = decode_pool(pool, &raw)?.revision;
        let mut available = Vec::new();
        for drive in candidate_drives {
            if !drive_read_owner::current(&tr, &drive_read_owner::owner_key(ns, serial, drive))
                .await?
                .is_some_and(|record| {
                    record.phase == Phase::Idle && record.write_densities & density != 0
                })
            {
                continue;
            }
            let policy = extensions::settings(&tr, ns, drive).await?;
            if policy["enabled"] == true
                && policy["role"]
                    .as_str()
                    .is_some_and(|role| role.contains('m'))
            {
                available.push(drive.clone());
            }
        }
        Ok((revision, available, resources))
    }

    pub(crate) async fn reject_drive_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: (&str, DriveReadClaim, u64),
        request: &ManagementRequest,
        detail: &str,
    ) -> Result<Value> {
        let (drive, claim, owner) = authority;
        self.check_drive_assign(serial, route, authority, request, AssignPhase::Inspecting)
            .await?;
        self.reject_assign(
            AssignScope {
                serial,
                route,
                owner,
                actor: MediaActor::Drive {
                    serial: drive.into(),
                    claim,
                },
            },
            request,
            detail,
        )
        .await
    }

    pub(crate) async fn recover_drive_assign(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DriveReadClaim,
        densities: (u16, u16),
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns =
                            routing::require_expected_active_namespace(&tr, serial, Some(route))
                                .await?;
                        if !routing::drive_mode_at(&tr, serial).await? {
                            return Ok(false);
                        }
                        let Some(task) = moves::pending_at(&tr, ns, serial).await? else {
                            return Ok(false);
                        };
                        if task["request"]["change"]["kind"] != "media-assign" {
                            return Ok(false);
                        }
                        let request = ManagementRequest::parse(task["request"].clone())?;
                        let execution =
                            AssignExecution::parse(task["execution"].clone(), &request)?;
                        if drive_serial(&execution.plan) != drive {
                            return Ok(false);
                        }
                        if !handoff::drive::allow_inflight(&tr, ns, serial).await? {
                            return Err(CatalogError::OwnerFenced);
                        }
                        handoff::drive::require_unsealed(&tr, ns, serial).await?;
                        let key = drive_read_owner::owner_key(ns, serial, drive);
                        let record = drive_read_owner::current(&tr, &key)
                            .await?
                            .filter(|record| record.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        match record.phase {
                            Phase::Idle => return Ok(true),
                            Phase::Fencing { .. } => {}
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        drive_read_owner::store(
                            &tr,
                            &key,
                            drive_read_owner::Record {
                                phase: Phase::Idle,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }
}
