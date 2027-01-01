use super::nodes::waiting;
use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::daemon::media_write::reconcile_active_media_on_takeover;
use crate::daemon::rename_media::{NodeRenameExecution, NodeRenameVolumeOutcome};
use crate::ltfs::volume::LtfsVolume;
use crate::managed_catalog::{
    CatalogError, FilesystemNodeTask, FilesystemNodeTaskState, NodeRenameAttempt,
    NodeRenameAttemptPhase, NodeRenameGlobalPlan, NodeRenameManifest, NodeRenameProjectionSpool,
    NodeRenameRequest, NodeRenameVolumeIntent, NodeRenameVolumeProjection, ResolvedPath,
};
use uuid::Uuid;

fn work_error(error: CatalogError) -> ReadError {
    match error.domain() {
        // Another drive can advance the same immutable group and page.
        CatalogError::Invalid(_) => ReadError::Busy(error.to_string()),
        _ => waiting(error),
    }
}

fn io_error(error: TapeError) -> ReadError {
    if super::nodes::retryable_node_io(&error) {
        ReadError::Busy(error.to_string())
    } else {
        ReadError::Lost(error.to_string())
    }
}

#[test]
fn checkpoint_contention_keeps_node_and_rename_permits() {
    let busy = TapeError::MaintenanceBusy {
        library: "test".into(),
    };
    assert!(super::nodes::retryable_node_io(&busy));
    assert!(matches!(io_error(busy), ReadError::Busy(_)));
    let lost = TapeError::OwnershipLost {
        device: "test".into(),
        detail: "fenced".into(),
    };
    assert!(!super::nodes::retryable_node_io(&lost));
    assert!(matches!(io_error(lost), ReadError::Lost(_)));
}

struct RenameWork<'a> {
    control: &'a DeviceCatalog,
    task: &'a FilesystemNodeTask,
    request: &'a NodeRenameRequest,
    manifest: NodeRenameManifest,
    spool: NodeRenameProjectionSpool,
}

impl RenameWork<'_> {
    async fn projection(
        &mut self,
        mounted: &LtfsVolume<'_>,
    ) -> crate::managed_catalog::Result<NodeRenameVolumeProjection> {
        let control = self.control;
        let audit = control.route.initial_owner_epoch;
        let budget = control.storage.index_bytes;
        let catalog = &control.catalog;
        let baseline = catalog
            .check_node_rename_request(control.route, audit, self.request)
            .await?;
        let mut guard = Box::pin(catalog.build_node_rename_volume_guard(
            control.route,
            audit,
            &self.manifest,
            &mut self.spool,
            mounted.index().volume_uuid,
            budget,
        ))
        .await?;
        let mut source =
            guard.physical_source(&baseline, &mut self.spool, mounted.index(), budget)?;
        Box::pin(catalog.build_node_rename_volume_projection(
            control.route,
            audit,
            &self.manifest,
            &mut self.spool,
            &mut source,
            budget,
        ))
        .await
    }

    async fn global(
        &mut self,
        worker: &Worker,
        active: &mut ActiveDrive,
        permit: &Permission,
        densities: u16,
    ) -> std::result::Result<Option<NodeRenameGlobalPlan>, ReadError> {
        let route = self.control.route;
        let audit = route.initial_owner_epoch;
        let catalog = &self.control.catalog;
        if self.task.state == FilesystemNodeTaskState::Writing {
            return Box::pin(catalog.node_rename_held_global_plan(route, audit, &self.manifest))
                .await
                .map(Some)
                .map_err(work_error);
        }
        if let Some(global) =
            Box::pin(catalog.node_rename_global_plan(route, audit, &self.manifest))
                .await
                .map_err(work_error)?
        {
            return Ok(Some(global));
        }
        let mut capture = match catalog
            .resume_node_rename_participants(route, audit, &self.manifest, &mut self.spool)
            .await
        {
            Ok(capture) => capture,
            Err(CatalogError::Incomplete) => {
                let Some(id) = active.owner.as_ref().map(|owner| owner.volume) else {
                    worker
                        .recall_node_volume(active, self.task, None, false, densities)
                        .await?;
                    return Ok(None);
                };
                if catalog
                    .drive_node_candidates(route, self.task, Some(id), false, None)
                    .await
                    .map_err(work_error)?
                    .items
                    .is_empty()
                {
                    worker
                        .recall_node_volume(active, self.task, None, false, densities)
                        .await?;
                    return Ok(None);
                }
                catalog
                    .begin_node_rename_participants(
                        route,
                        audit,
                        &self.manifest,
                        &mut self.spool,
                        Some(id),
                    )
                    .await
                    .map_err(work_error)?
            }
            Err(error) => return Err(work_error(error)),
        };
        while !capture.complete() {
            let volumes = catalog
                .node_rename_next_participant_volumes(route, audit, &capture, &mut self.spool)
                .await
                .map_err(work_error)?;
            for id in volumes {
                if catalog
                    .node_rename_volume_plan(route, audit, &self.manifest, id)
                    .await
                    .map_err(work_error)?
                    .is_some()
                {
                    continue;
                }
                if active.owner.as_ref().is_none_or(|owner| owner.volume != id) {
                    worker
                        .recall_node_volume(active, self.task, Some(id), false, densities)
                        .await?;
                    return Ok(None);
                }
                Box::pin(self.media(worker, active, permit, id, None)).await?;
            }
            catalog
                .next_node_rename_participants_page(route, audit, &mut capture, &mut self.spool)
                .await
                .map_err(work_error)?;
        }
        Box::pin(catalog.finish_node_rename_participants(route, audit, &capture))
            .await
            .map(Some)
            .map_err(work_error)
    }

    async fn arm(
        &self,
        global: &NodeRenameGlobalPlan,
    ) -> std::result::Result<NodeRenameAttempt, ReadError> {
        let catalog = &self.control.catalog;
        let route = self.control.route;
        let audit = route.initial_owner_epoch;
        let mut prior = catalog
            .node_rename_attempt(route, audit, global)
            .await
            .map_err(work_error)?;
        if let Some(attempt) = &mut prior {
            if matches!(
                attempt.phase(),
                NodeRenameAttemptPhase::Writing | NodeRenameAttemptPhase::Publishing
            ) {
                return Ok(attempt.clone());
            }
            if attempt.phase() == NodeRenameAttemptPhase::ClosingPrepared {
                catalog
                    .close_prepared_node_rename_attempt(route, audit, attempt)
                    .await
                    .map_err(work_error)?;
            }
        }
        let mut attempt = match prior {
            Some(attempt) if attempt.phase() != NodeRenameAttemptPhase::ClosedPrepared => attempt,
            _ => catalog
                .begin_node_rename_attempt_preparation(route, audit, global, Uuid::new_v4())
                .await
                .map_err(work_error)?,
        };
        while attempt.phase() == NodeRenameAttemptPhase::Preparing {
            catalog
                .next_node_rename_attempt_preparation_page(route, audit, &mut attempt)
                .await
                .map_err(work_error)?;
        }
        Box::pin(catalog.admit_node_rename_attempt(route, audit, &mut attempt))
            .await
            .map_err(work_error)?;
        Ok(attempt)
    }

    async fn media(
        &mut self,
        worker: &Worker,
        active: &mut ActiveDrive,
        permit: &Permission,
        id: Uuid,
        attempt: Option<(&NodeRenameAttempt, NodeRenameVolumeIntent)>,
    ) -> std::result::Result<(), ReadError> {
        let control = self.control;
        let route = control.route;
        let audit = route.initial_owner_epoch;
        let catalog = &control.catalog;
        let round = active.claim.round;
        let epoch = worker.claim_writer(active, permit, round, id).await?;
        if attempt.is_none() {
            Box::pin(worker.checkpoint_ip_maintenance_if_due(active, permit, true, || true))
                .await
                .map_err(io_error)?;
        }
        let key = active.claim.reservation();
        let _activity = permit.begin_device_activity(round).map_err(io_error)?;
        active.session = None;
        active.read_session = None;
        let checked = Guard::new(&active.device, || {
            futures_executor::block_on(catalog.require_volume_writer(
                &control.serial,
                route,
                epoch,
                id,
            ))
            .map_err(super::catalog)?;
            reservation::verify_holder(&active.device, key)
        });
        let mut mounted = LtfsVolume::mount(&checked).map_err(io_error)?;
        mounted.set_reservation_guard(Some(key));
        if mounted
            .verified_recovery_index_construct()
            .map_err(io_error)?
            .volume_uuid
            != id
        {
            return Err(ReadError::Lost("rename 实际卷与原参与卷不符".into()));
        }
        let Some((attempt, mut intent)) = attempt else {
            let mounted =
                reconcile_active_media_on_takeover(catalog, mounted, &control.serial, epoch)
                    .await
                    .map_err(io_error)?
                    .into_volume();
            let mut projection = self.projection(&mounted).await.map_err(work_error)?;
            checked.verify_proof().map_err(io_error)?;
            catalog
                .save_node_rename_volume_plan(route, audit, &self.manifest, &mut projection)
                .await
                .map_err(work_error)?;
            return Ok(());
        };
        let execution = NodeRenameExecution::for_drive(
            catalog,
            route,
            key,
            permit,
            control.storage.index_bytes,
            epoch,
        )
        .map_err(io_error)?;
        let result = Box::pin(execution.execute(mounted, attempt, &intent, None))
            .await
            .map_err(io_error)?;
        let outcome = result.outcome().clone();
        let mounted = result.into_volume();
        if matches!(outcome, NodeRenameVolumeOutcome::Observed(_)) {
            active.session = mounted.into_session();
            return Ok(());
        }
        let mut projection = self.projection(&mounted).await.map_err(work_error)?;
        if let NodeRenameVolumeOutcome::Closed(closed) = outcome {
            intent = Box::pin(catalog.admit_node_rename_rebased_intent(
                route,
                epoch,
                attempt,
                &closed,
                &mut projection,
                Uuid::new_v4(),
            ))
            .await
            .map_err(work_error)?;
        }
        let result = Box::pin(execution.execute(mounted, attempt, &intent, Some(projection)))
            .await
            .map_err(io_error)?;
        active.session = result.into_volume().into_session();
        Ok(())
    }
}

impl Worker {
    pub(super) async fn advance_rename(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        task: &FilesystemNodeTask,
    ) -> std::result::Result<(), ReadError> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let audit = route.initial_owner_epoch;
        let catalog = &control.catalog;
        let budget = usize::try_from(control.storage.index_bytes)
            .map_err(|error| ReadError::Lost(error.to_string()))?;
        let Some(candidate) = catalog
            .write_recall_drive(serial, route, &self.drive, task.pool, true)
            .await
            .map_err(work_error)?
            .filter(|candidate| candidate.claim == active.claim)
        else {
            return Ok(());
        };
        let (mut task, request) = Box::pin(catalog.node_rename_task_request(
            serial,
            route,
            audit,
            task.request_epoch,
            task.operation,
            budget,
        ))
        .await
        .map_err(work_error)?;
        if task.state == FilesystemNodeTaskState::Queued {
            let baseline = match catalog
                .check_node_rename_request(route, audit, &request)
                .await
            {
                Ok(value) => value,
                Err(CatalogError::Invalid(reason)) => {
                    return self.reject_node(&task, reason).await.map_err(io_error);
                }
                Err(error) => return Err(work_error(error)),
            };
            let mut fixed = [Some(&baseline.source), baseline.target.as_ref()]
                .into_iter()
                .flatten()
                .filter_map(|value| match value {
                    ResolvedPath::File { copy, .. } => Some(copy.volume_id),
                    _ => None,
                })
                .peekable();
            if fixed.peek().is_none() {
                let mut after = None;
                loop {
                    let page = catalog
                        .drive_node_candidates(route, &task, None, false, after.as_deref())
                        .await
                        .map_err(work_error)?;
                    if !page.items.is_empty() {
                        break;
                    }
                    let Some(next) = page.next else {
                        return Ok(());
                    };
                    after = Some(next);
                }
            }
            for volume in fixed {
                if catalog
                    .drive_node_candidates(route, &task, Some(volume), false, None)
                    .await
                    .map_err(work_error)?
                    .items
                    .is_empty()
                {
                    return Ok(());
                }
            }
            task = Box::pin(catalog.prepare_node_rename_task(
                serial,
                route,
                audit,
                task.request_epoch,
                task.operation,
                budget,
            ))
            .await
            .map_err(work_error)?;
        }
        let manifest = match task.state {
            FilesystemNodeTaskState::Prepared => {
                let inputs = Box::pin(catalog.capture_prepared_node_rename_inputs(
                    serial,
                    route,
                    audit,
                    task.request_epoch,
                    task.operation,
                    budget,
                ))
                .await
                .map_err(work_error)?;
                let mut capture =
                    Box::pin(catalog.resume_node_rename_manifest_capture(route, audit, &inputs))
                        .await
                        .map_err(work_error)?;
                while !capture.summary().complete {
                    Box::pin(catalog.next_node_rename_manifest_page(route, audit, &mut capture))
                        .await
                        .map_err(work_error)?;
                }
                catalog
                    .finish_node_rename_manifest_capture(route, audit, &capture)
                    .await
                    .map_err(work_error)?
            }
            FilesystemNodeTaskState::Writing => catalog
                .node_rename_held_manifest(serial, route, audit, task.request_epoch, task.operation)
                .await
                .map_err(work_error)?,
            _ => return Ok(()),
        };
        let spool = Box::pin(catalog.build_node_rename_projection_spool(
            route,
            audit,
            &manifest,
            control.storage.index_bytes,
        ))
        .await
        .map_err(work_error)?;
        let mut work = RenameWork {
            control,
            task: &task,
            request: &request,
            manifest,
            spool,
        };
        let Some(global) = Box::pin(work.global(self, active, permit, candidate.densities)).await?
        else {
            return Ok(());
        };
        let mut attempt = Box::pin(work.arm(&global)).await?;
        if attempt.phase() == NodeRenameAttemptPhase::Writing {
            let mut missing = None;
            for page in 0..attempt.prepared_pages() {
                for intent in
                    Box::pin(catalog.node_rename_volume_intents(route, audit, &attempt, page))
                        .await
                        .map_err(work_error)?
                {
                    if catalog
                        .node_rename_observation(route, audit, &intent)
                        .await
                        .map_err(work_error)?
                        .is_some()
                    {
                        continue;
                    }
                    let id = intent.volume();
                    if active
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.volume == id)
                    {
                        Box::pin(work.media(self, active, permit, id, Some((&attempt, intent))))
                            .await?;
                    } else {
                        missing.get_or_insert(id);
                    }
                }
            }
            if let Some(id) = missing {
                let Some(current) = catalog
                    .node_mutation_task(serial, route, task.request_epoch, task.operation)
                    .await
                    .map_err(work_error)?
                else {
                    return Ok(());
                };
                return self
                    .recall_node_volume(active, &current, Some(id), false, candidate.densities)
                    .await;
            }
            attempt = catalog
                .node_rename_attempt(route, audit, &global)
                .await
                .map_err(work_error)?
                .ok_or_else(|| ReadError::Lost("rename 原组消失".into()))?;
            Box::pin(catalog.seal_node_rename_s4s(route, audit, &mut attempt))
                .await
                .map_err(work_error)?;
        }
        while catalog
            .release_node_rename_publication_page(route, audit, &mut attempt)
            .await
            .map_err(work_error)?
        {}
        Box::pin(catalog.publish_node_rename_attempt(route, audit, &attempt, budget))
            .await
            .map_err(work_error)?;
        Ok(())
    }

    pub(super) async fn recover_rename<'a>(
        &self,
        volume: LtfsVolume<'a>,
        active: &ActiveDrive,
        permit: &Permission,
        epoch: u64,
        task: &FilesystemNodeTask,
        id: Uuid,
    ) -> Result<LtfsVolume<'a>> {
        if task.state != FilesystemNodeTaskState::Writing {
            return Ok(volume);
        }
        let control = &self.control;
        let catalog = &control.catalog;
        let route = control.route;
        let audit = route.initial_owner_epoch;
        let manifest = catalog
            .node_rename_held_manifest(
                &control.serial,
                route,
                audit,
                task.request_epoch,
                task.operation,
            )
            .await
            .map_err(super::catalog)?;
        let global = Box::pin(catalog.node_rename_held_global_plan(route, audit, &manifest))
            .await
            .map_err(super::catalog)?;
        let attempt = catalog
            .node_rename_attempt(route, audit, &global)
            .await
            .map_err(super::catalog)?
            .ok_or_else(|| unavailable("rename Writing 原组缺失"))?;
        if attempt.phase() != NodeRenameAttemptPhase::Writing {
            return Ok(volume);
        }
        for page in 0..attempt.prepared_pages() {
            let intents =
                Box::pin(catalog.node_rename_volume_intents(route, audit, &attempt, page))
                    .await
                    .map_err(super::catalog)?;
            if let Some(intent) = intents.into_iter().find(|intent| intent.volume() == id) {
                let execution = NodeRenameExecution::for_drive(
                    catalog,
                    route,
                    active.claim.reservation(),
                    permit,
                    control.storage.index_bytes,
                    epoch,
                )?;
                return Ok(Box::pin(execution.execute(volume, &attempt, &intent, None))
                    .await?
                    .into_volume());
            }
        }
        Ok(volume)
    }
}
