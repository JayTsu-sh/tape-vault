use super::*;
use crate::daemon::executor::operation_guard::Guard;
use crate::daemon::media_write::reconcile_active_media_on_takeover;
use crate::daemon::node_media::{execute_for_owner, source_shape_allows};
use crate::ltfs::recovery::TailKind;
use crate::ltfs::volume::LtfsVolume;
use crate::managed_catalog::{
    ActiveIndexIdentity, CatalogError, FilesystemNodeTask, FilesystemNodeTaskKind,
    FilesystemNodeTaskState, NodeMutation, RecallRequest, ResolvedPath, VolumePlacement,
    WriteRecall,
};

fn lost(error: impl std::fmt::Display) -> ReadError {
    ReadError::Lost(format!("节点任务待恢复核验：{error}"))
}

// Failure to seal a maintenance plan grants no mutation. Keep the
// serving permit for the original node or rename task.
pub(super) fn retryable_node_io(error: &TapeError) -> bool {
    matches!(
        error,
        TapeError::PoolBusy { .. }
            | TapeError::MaintenanceBusy { .. }
            | TapeError::MediaUnavailable { .. }
            | TapeError::NotReady(_)
    )
}

pub(super) fn waiting(error: CatalogError) -> ReadError {
    match error.domain() {
        CatalogError::Incomplete
        | CatalogError::PoolBusy
        | CatalogError::PoolImporting
        | CatalogError::MediaUnavailable
        | CatalogError::OwnerFenced => ReadError::Busy(error.to_string()),
        _ => lost(error),
    }
}

// Writing already owns durable per-volume intents and proofs. Preserve
// those and the serving permit until the original operation can resume.
fn require_unwritten(
    state: FilesystemNodeTaskState,
    reason: &str,
) -> std::result::Result<(), ReadError> {
    match state {
        FilesystemNodeTaskState::Queued | FilesystemNodeTaskState::Prepared => Ok(()),
        _ => Err(ReadError::Busy(reason.to_owned())),
    }
}

#[test]
fn refused_rename_recalls_wait_without_losing_execution_after_writing_starts() {
    use FilesystemNodeTaskState::*;
    assert!(require_unwritten(Prepared, "refused").is_ok());
    assert!(
        matches!(require_unwritten(Writing,"refused"),Err(ReadError::Busy(reason)) if reason=="refused")
    );
}

impl Worker {
    pub(super) async fn recover_node<'a>(
        &self,
        volume: LtfsVolume<'a>,
        active: &ActiveDrive,
        epoch: u64,
        id: uuid::Uuid,
    ) -> Result<LtfsVolume<'a>> {
        let control = &self.control;
        let Some(attempt) = control
            .catalog
            .pending_node_mutation_attempt(&control.serial, control.route, epoch, id)
            .await
            .map_err(catalog)?
        else {
            return Ok(volume);
        };
        let (window, operation) = attempt.request_identity();
        let task = control
            .catalog
            .node_mutation_task(&control.serial, control.route, window, operation)
            .await
            .map_err(catalog)?
            .ok_or_else(|| unavailable("待恢复节点尝试缺少原任务"))?;
        let budget = usize::try_from(control.storage.index_bytes)
            .map_err(|error| unavailable(error.to_string()))?;
        Ok(Box::pin(execute_for_owner(
            &control.catalog,
            volume,
            control.route,
            active.claim.reservation(),
            epoch,
            &task,
            budget,
        ))
        .await?
        .into_volume())
    }

    pub(super) async fn reject_node(&self, task: &FilesystemNodeTask, reason: &str) -> Result<()> {
        let control = &self.control;
        let mut message = String::new();
        for ch in reason.chars() {
            if message.len() + ch.len_utf8() > 500 {
                break;
            }
            message.push(if ch.is_control() { ' ' } else { ch });
        }
        let result = match task.kind {
            FilesystemNodeTaskKind::SingleNode => {
                control
                    .catalog
                    .reject_node_mutation_task(
                        &control.serial,
                        control.route,
                        control.route.initial_owner_epoch,
                        task.request_epoch,
                        task.operation,
                        &message,
                    )
                    .await
            }
            FilesystemNodeTaskKind::Rename => {
                control
                    .catalog
                    .reject_node_rename_task(
                        &control.serial,
                        control.route,
                        control.route.initial_owner_epoch,
                        task.request_epoch,
                        task.operation,
                        &message,
                    )
                    .await
            }
        };
        result.map_err(catalog)?;
        Ok(())
    }

    pub(super) async fn advance_node(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        cursor: &mut Option<Vec<u8>>,
    ) -> std::result::Result<(), ReadError> {
        let control = &self.control;
        let route = control.route;
        let audit = route.initial_owner_epoch;
        let serial = &control.serial;
        let mut page = control
            .catalog
            .pending_node_mutation_tasks(serial, route, audit, cursor.as_deref(), 1)
            .await;
        if cursor.is_some() && matches!(page, Err(CatalogError::Invalid(_))) {
            *cursor = None;
            page = control
                .catalog
                .pending_node_mutation_tasks(serial, route, audit, None, 1)
                .await;
        }
        let page = page.map_err(waiting)?;
        *cursor = page.next;
        let Some(task) = page.items.into_iter().next() else {
            return Ok(());
        };
        if task.kind == FilesystemNodeTaskKind::Rename {
            return Box::pin(self.advance_rename(active, permit, &task)).await;
        }
        if task.state == FilesystemNodeTaskState::Writing {
            // An unresolved physical attempt never migrates to another drive.
            return Ok(());
        }
        let Some(candidate) = control
            .catalog
            .write_recall_drive(serial, route, &self.drive, task.pool, true)
            .await
            .map_err(waiting)?
            .filter(|candidate| candidate.claim == active.claim)
        else {
            return Ok(());
        };
        let budget = usize::try_from(control.storage.index_bytes).map_err(lost)?;
        let (_, request) = control
            .catalog
            .node_mutation_task_request(
                serial,
                route,
                audit,
                task.request_epoch,
                task.operation,
                budget,
            )
            .await
            .map_err(waiting)?;
        let baseline = match control
            .catalog
            .check_node_mutation_request(route, audit, &request)
            .await
        {
            Ok(value) => value,
            Err(CatalogError::Invalid(reason)) => {
                return self.reject_node(&task, reason).await.map_err(lost);
            }
            Err(error) => return Err(waiting(error)),
        };
        let target = match &baseline.current {
            Some(ResolvedPath::File { copy, .. }) => Some(copy.volume_id),
            _ => None,
        };
        let loaded = active.owner.as_ref().map(|owner| owner.volume);
        let new_link = matches!(request.mutation(), NodeMutation::CreateSymlink { .. });
        if let Some(id) = loaded.filter(|id| target.is_none_or(|target| target == *id)) {
            let local = control
                .catalog
                .drive_node_candidates(route, &task, Some(id), new_link, None)
                .await
                .map_err(waiting)?;
            if let Some(placement) = local.items.into_iter().next() {
                let epoch = self
                    .claim_writer(active, permit, active.claim.round, id)
                    .await?;
                let outcome = self
                    .run_node(
                        active, permit, epoch, &task, &request, &baseline, &placement, budget,
                    )
                    .await;
                match outcome {
                    Ok(true) => return Ok(()),
                    Ok(false) => {}
                    Err(error) if retryable_node_io(&error) => return Ok(()),
                    Err(TapeError::Refused { reason }) => {
                        let current = control
                            .catalog
                            .node_mutation_task(serial, route, task.request_epoch, task.operation)
                            .await
                            .map_err(waiting)?;
                        if current.is_some_and(|current| {
                            matches!(
                                current.state,
                                FilesystemNodeTaskState::Queued | FilesystemNodeTaskState::Prepared
                            )
                        }) {
                            return self.reject_node(&task, &reason).await.map_err(lost);
                        }
                        return Err(lost(reason));
                    }
                    Err(error) => return Err(lost(error)),
                }
            }
        }

        self.recall_node_volume(active, &task, target, new_link, candidate.densities)
            .await
    }

    pub(super) async fn recall_node_volume(
        &self,
        active: &ActiveDrive,
        task: &FilesystemNodeTask,
        target: Option<uuid::Uuid>,
        new_link: bool,
        densities: u16,
    ) -> std::result::Result<(), ReadError> {
        let control = &self.control;
        let route = control.route;
        let serial = &control.serial;
        let loaded = active.owner.as_ref().map(|owner| owner.volume);
        // Give ready owners a chance to finish current reads and prefer the
        // already loaded copy whenever this task fixes the file's primary volume.
        if active
            .recalled_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return Ok(());
        }
        let devices = control
            .catalog
            .drive_ha_devices(serial, route)
            .await
            .map_err(waiting)?
            .ok_or_else(|| ReadError::Busy("逐驱路由已改变".into()))?;
        let drives: Vec<&str> = devices
            .iter()
            .filter(|device| *device != serial)
            .map(String::as_str)
            .collect();
        let mut after = None;
        loop {
            let page = control
                .catalog
                .drive_node_candidates(route, task, target, new_link, after.as_deref())
                .await
                .map_err(waiting)?;
            if let Some(placement) = page.items.into_iter().find(|placement| {
                Some(placement.volume_id) != loaded
                    && crate::daemon::scheduling::barcode_density(&placement.barcode)
                        .is_some_and(|density| densities & recall_density(density) != 0)
            }) {
                let outcome = control
                    .catalog
                    .request_drive_recall(
                        serial,
                        route,
                        &RecallRequest {
                            id: task.operation,
                            volume: placement.volume_id,
                            pool: task.pool,
                            timeout: Duration::from_secs(600),
                            yield_after: None,
                            write: Some(WriteRecall {
                                avoid_node: None,
                                resume: None,
                                member: None,
                                upload: None,
                                node_epoch: Some(task.request_epoch),
                                rotate_writer: true,
                                capacity_required: None,
                            }),
                        },
                        &drives,
                    )
                    .await;
                if let Err(error) = outcome {
                    if error.recall_rejected() {
                        let reason = error.to_string();
                        require_unwritten(task.state, &reason)?;
                        return self
                            .reject_node(task, &reason)
                            .await
                            // Another executor may have advanced to Writing.
                            .map_err(|e| ReadError::Busy(e.to_string()));
                    }
                    return Err(waiting(error));
                }
                return Ok(());
            }
            after = page.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_node(
        &self,
        active: &mut ActiveDrive,
        permit: &Permission,
        epoch: u64,
        task: &FilesystemNodeTask,
        request: &crate::managed_catalog::NodeMutationRequest,
        baseline: &crate::managed_catalog::NodeMutationBaseline,
        placement: &VolumePlacement,
        budget: usize,
    ) -> Result<bool> {
        let control = &self.control;
        let serial = &control.serial;
        let route = control.route;
        let id = placement.volume_id;
        // A retained synchronous node plan must start from a settled legacy
        // index boundary. Ordinary idle checkpoints intentionally preserve IP
        // debt, so waiting for the periodic worker cannot make this task ready.
        // Finish the original deferred proofs before admitting any node WRITE.
        Box::pin(self.checkpoint_ip_maintenance_if_due(active, permit, true, || true)).await?;
        let key = active.claim.reservation();
        let _activity = permit.begin_device_activity(active.claim.round)?;
        let checked = Guard::new(&active.device, || {
            futures_executor::block_on(
                control
                    .catalog
                    .require_volume_writer(serial, route, epoch, id),
            )
            .map_err(catalog)?;
            reservation::verify_holder(&active.device, key)
        });
        let head = control
            .catalog
            .active_loaded_volume_head(serial, &placement.barcode, route, epoch)
            .await
            .map_err(catalog)?
            .filter(|head| head.volume_id == id && head.online && !head.blacklisted)
            .ok_or_else(|| unavailable("节点任务目标卷不可写入"))?;
        active.session = None;
        active.read_session = None;
        let mut volume = LtfsVolume::mount(&checked)?;
        volume.set_reservation_guard(Some(key));
        let actual = ActiveIndexIdentity::from(volume.verified_recovery_index_construct()?);
        if actual.volume_uuid != id {
            return Err(TapeError::OwnershipLost {
                device: self.drive.clone(),
                detail: "节点任务实际卷与原目标不符".into(),
            });
        }
        if actual != head.index || volume.recovery().dp.tail != TailKind::Complete {
            volume = self.recover_node(volume, active, epoch, id).await?;
            volume = reconcile_active_media_on_takeover(&control.catalog, volume, serial, epoch)
                .await?
                .into_volume();
        }
        if !volume.writable() || !source_shape_allows(volume.index(), request, baseline) {
            return Ok(false);
        }
        let committed = Box::pin(execute_for_owner(
            &control.catalog,
            volume,
            route,
            key,
            epoch,
            task,
            budget,
        ))
        .await?;
        active.session = committed.into_volume().into_session();
        Ok(true)
    }
}
