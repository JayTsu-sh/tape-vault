//! Explicit mechanical maintenance on the existing guarded device thread.
//! A persisted phase is an intent, never proof that a CDB did not execute.
use super::fdb_observations::{Context, Publication, Publisher, bounded_error, publish};
use super::*;
use crate::changer::element::{ElementAddressMap, ElementStatus};
use crate::managed_catalog::{
    CatalogError, ManagementRequest, MoveExecution, MoveFailure, MoveLocation, MoveLocationKind,
    MovePhase, MovePlan, MoveRejection,
};

use serde_json::Value;

fn refused(detail: impl Into<String>) -> TapeError {
    TapeError::Refused {
        reason: detail.into(),
    }
}
pub(super) struct Snapshot {
    pub(super) map: ElementAddressMap,
    pub(super) rows: Vec<ElementStatus>,
    pub(super) observation: Value,
}
impl Snapshot {
    pub(super) fn capture(context: &Context<'_>) -> Result<Self> {
        if !context.ready() {
            return Err(context.lost("机械操作缺少当前 Serving 许可".into()));
        }
        if let Some(reason) = context.identity_error() {
            return Err(context.lost(reason));
        }
        for device in &context.active.devices {
            reservation::verify_holder(device.dev.as_ref(), context.active.key)?;
        }
        let (map, rows) = management::elements(&context.active.devices)?;
        let changer = context
            .active
            .devices
            .iter()
            .find(|d| d.kind == DeviceKind::Changer)
            .ok_or_else(|| refused("没有换带器"))?;
        let descriptor = crate::scsi::inquiry::standard_inquiry(changer.dev.as_ref())?;
        let observation = management::observation_from_elements(
            &context.active.devices,
            context.node,
            context.active.round,
            &map,
            &rows,
            &descriptor,
        )?;
        // DVCID may contain vendor/model text. Bind each DTE through the same
        // strict unique configured-drive mapping used by the observation.
        let inventory = inventory_elements(&context.active.devices, &rows, true)?;
        let mut rows = rows;
        for drive in inventory.drives {
            rows.iter_mut()
                .find(|e| e.address == drive.addr)
                .expect("mapped DTE")
                .drive_id = Some(context.active.devices[drive.dev].serial.clone());
        }
        Ok(Self {
            map,
            rows,
            observation,
        })
    }
    pub(super) fn at(&self, address: u16) -> Result<&ElementStatus> {
        self.rows
            .iter()
            .find(|e| e.address == address)
            .ok_or_else(|| refused(format!("完整库存缺少元素 {address:#06x}")))
    }
    pub(super) fn barcode(&self, barcode: &str) -> Result<&ElementStatus> {
        self.rows
            .iter()
            .find(|e| e.full && e.volume_tag.as_deref() == Some(barcode))
            .ok_or_else(|| refused(format!("完整库存中未找到条码 {barcode}")))
    }
    pub(super) fn enabled(element: &ElementStatus, access: bool) -> Result<()> {
        if element.exception || element.disabled || access && element.accessible != Some(true) {
            return Err(refused(format!(
                "元素{:#06x}不可移动：Access={:?} Except={} ED={} ASC/ASCQ={:02x}/{:02x}",
                element.address,
                element.accessible,
                element.exception,
                element.disabled,
                element.asc,
                element.ascq,
            )));
        }
        Ok(())
    }
    pub(super) fn location(element: &ElementStatus) -> Result<MoveLocation> {
        let kind = match element.element_type {
            ElementType::Storage => MoveLocationKind::Storage,
            ElementType::ImportExport => MoveLocationKind::ImportExport,
            ElementType::DataTransfer => MoveLocationKind::Drive,
            ElementType::Transport => return Err(refused("机械手中的介质必须先核实原搬带结果")),
        };
        Ok(MoveLocation {
            address: element.address,
            kind,
            drive_serial: if kind == MoveLocationKind::Drive {
                element.drive_id.clone()
            } else {
                None
            },
        })
    }
    pub(super) fn robot(&self) -> Result<()> {
        for transport in self
            .rows
            .iter()
            .filter(|e| e.element_type == ElementType::Transport)
        {
            Self::enabled(transport, false)?;
            if transport.full {
                return Err(refused("机械手被占用，保留原计划核对"));
            }
        }
        Ok(())
    }
    fn plan(
        &self,
        request: &ManagementRequest,
        home: Option<&MovePlan>,
        resources: Option<&crate::logical_library::LogicalLibraryResources>,
    ) -> Result<MovePlan> {
        self.robot()?;
        let barcode = request.value()["change"]["barcode"]
            .as_str()
            .expect("barcode");
        let source = self.barcode(barcode)?;
        if source.is_cleaning() {
            return Err(refused("清洗带不支持运维搬带"));
        }
        Self::enabled(source, source.element_type != ElementType::DataTransfer)?;
        let source_location = Self::location(source)?;
        if home.is_some_and(|h| h.map != self.map) {
            return Err(refused("当前地址map与原home证明不符"));
        }
        let learned = match source.element_type {
            ElementType::Storage => Some(source.address),
            ElementType::DataTransfer => source.source_address.filter(|a| {
                u32::from(*a) >= u32::from(self.map.storage_start)
                    && u32::from(*a)
                        < u32::from(self.map.storage_start) + u32::from(self.map.storage_count)
            }),
            _ => None,
        };
        let home_address = home.and_then(|h| h.home_address).or(learned);
        if learned.zip(home_address).is_some_and(|(a, b)| a != b) {
            return Err(refused("介质当前来源与已保存home不一致"));
        }
        let destination = match request.value()["change"]["destination"].as_str() {
            Some("homeslot") => {
                self.at(home_address.ok_or_else(|| refused("没有可信home，不能任意选择存储槽"))?)?
            }
            Some("ieslot") if source.element_type == ElementType::ImportExport => source,
            Some("ieslot") => self
                .rows
                .iter()
                .filter(|e| e.element_type == ElementType::ImportExport && !e.full)
                .filter(|e| Self::enabled(e, true).is_ok())
                .filter(|e| resources.is_none_or(|r| r.ie_slots.contains(&e.address)))
                .min_by_key(|e| e.address)
                .ok_or_else(|| refused("请求范围内没有可访问的空I/E槽"))?,
            _ => return Err(refused("未知搬带目标")),
        };
        Self::enabled(destination, true)?;
        if destination.full && destination.address != source.address {
            return Err(refused("原定目标槽已占用"));
        }
        let plan = MovePlan {
            version: 1,
            barcode: barcode.into(),
            captured_at: self.observation["observed_at"]
                .as_str()
                .expect("time")
                .into(),
            map: self.map.clone(),
            source: source_location,
            destination: Self::location(destination)?,
            home_address,
        };
        plan.validate().map_err(|e| refused(e.to_string()))?;
        Ok(plan)
    }
    fn reconcile(&self, plan: &MovePlan) -> Result<bool> {
        if self.map != plan.map {
            return Err(refused("地址map改变，保留原计划，禁止重选目标"));
        }
        self.robot()?;
        let actual = self.barcode(&plan.barcode)?;
        if actual.is_cleaning() {
            return Err(refused("原条码现在被识别为清洗带"));
        }
        let destination = self.at(plan.destination.address)?;
        Self::enabled(destination, true)?;
        if Self::location(actual)? == plan.destination {
            if plan.source.address != plan.destination.address && self.at(plan.source.address)?.full
            {
                return Err(refused("目标已有原条码但原源位置被占用，需核对"));
            }
            return Ok(true);
        }
        if Self::location(actual)? != plan.source || destination.full {
            return Err(refused("原条码不在原源位置或原目标被占用，保留检查点核对"));
        }
        Self::enabled(actual, actual.element_type != ElementType::DataTransfer)?;
        Ok(false)
    }
}

#[derive(Clone)]
struct Diagnostic {
    detail: String,
    permanent: bool,
}
pub(super) struct Job {
    pub request: ManagementRequest,
    plan: Option<MovePlan>,
    execution: Option<MoveExecution>,
    unload_attempted: bool,
    move_attempted: bool,
    diagnostic: Option<Diagnostic>,
    completion: Option<super::fdb_observations::Completion>,
    publishing: bool,
    failure: Option<MoveFailure>,
    pub evicted_drive: Option<usize>,
    pub succeeded: bool,
}
impl Job {
    pub(super) fn new(request: ManagementRequest, task: &Value) -> Result<Self> {
        let execution = if task["execution"].is_null() {
            None
        } else {
            Some(
                MoveExecution::parse(task["execution"].clone(), &request)
                    .map_err(|e| refused(e.to_string()))?,
            )
        };
        // An existing Unloading intent may already have submitted its command.
        // A new owner cannot infer completion/abort from a new epoch alone.
        let unload_attempted = execution
            .as_ref()
            .is_some_and(|e| e.phase != MovePhase::Prepared);
        let move_attempted = execution
            .as_ref()
            .is_some_and(|e| e.phase == MovePhase::Moving);
        let failure = execution
            .as_ref()
            .and_then(|e| e.non_execution.as_ref())
            .map(|p| MoveFailure::Rejected {
                rejection: p.rejection().expect("validated MOVE rejection"),
                detail: p.error.clone(),
            });
        Ok(Self {
            request,
            plan: execution.as_ref().map(|e| e.plan.clone()),
            execution,
            unload_attempted,
            move_attempted,
            diagnostic: None,
            completion: None,
            publishing: false,
            failure,
            evicted_drive: None,
            succeeded: false,
        })
    }
    pub(super) fn diagnostic_identity(&self) -> String {
        format!(
            "{} 条码={} 原目标={} 已确认阶段={:?}",
            self.request.operation(),
            self.request.value()["change"]["barcode"]
                .as_str()
                .expect("barcode"),
            self.request.value()["change"]["destination"]
                .as_str()
                .expect("destination"),
            self.execution.as_ref().map(|e| e.phase)
        )
    }
    fn accept(&mut self, receipt: Value) -> Publication<bool> {
        if receipt["status"] != "running" {
            self.succeeded = receipt["status"] == "succeeded";
            return Publication::Confirmed(true);
        }
        match MoveExecution::parse(receipt["execution"].clone(), &self.request) {
            Ok(execution) => {
                if let Some(proof) = &execution.non_execution {
                    self.failure = Some(MoveFailure::Rejected {
                        rejection: proof.rejection().expect("validated MOVE rejection"),
                        detail: proof.error.clone(),
                    });
                }
                self.execution = Some(execution);
                Publication::Confirmed(false)
            }
            Err(error) => Publication::Failed {
                detail: error.to_string(),
                permanent: true,
            },
        }
    }
    pub(super) fn poll(
        &mut self,
        context: Context<'_>,
        publisher: &mut Publisher,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<Publication<bool>> {
        let catalog = &context.control.catalog;
        let serial = &context.control.serial;
        let route = context.control.route;
        let round = context.active.round;
        if let Some(diagnostic) = self.diagnostic.clone() {
            if self.execution.is_none() {
                return Ok(self.fail_preparation(&context, runtime, &diagnostic.detail));
            }
            let result = publish(
                &context,
                runtime,
                catalog.defer_media_move(serial, route, round, &self.request, &diagnostic.detail),
            );
            return Ok(match result {
                Publication::Confirmed(_) => {
                    self.diagnostic = None;
                    Publication::Failed {
                        detail: diagnostic.detail,
                        permanent: diagnostic.permanent,
                    }
                }
                Publication::Failed { detail, permanent } => Publication::Failed {
                    detail: format!(
                        "机械诊断回执未确认：{detail}；原诊断：{}",
                        diagnostic.detail
                    ),
                    permanent: permanent || diagnostic.permanent,
                },
                other => other.map(|_| false),
            });
        }
        if self.plan.is_none() {
            let home = match publish(
                &context,
                runtime,
                catalog.active_tape_home_plan(
                    serial,
                    route,
                    round,
                    self.request.value()["change"]["barcode"]
                        .as_str()
                        .expect("barcode"),
                ),
            ) {
                Publication::Confirmed(home) => home,
                other => return Ok(other.map(|_| false)),
            };
            let resources = match publish(
                &context,
                runtime,
                catalog.active_mechanical_resources(serial, route, round, &self.request),
            ) {
                Publication::Confirmed(resources) => resources,
                other => return Ok(other.map(|_| false)),
            };
            match Snapshot::capture(&context)
                .and_then(|s| s.plan(&self.request, home.as_ref(), resources.as_ref()))
            {
                Ok(plan) => self.plan = Some(plan),
                Err(error) if ownership_lost(&error) => return Err(error),
                Err(error) => {
                    self.diagnostic = Some(Diagnostic {
                        detail: bounded_error(&error.to_string()),
                        permanent: false,
                    });
                    return Ok(Publication::Confirmed(false));
                }
            }
        }
        // Reconfirm/adopt the original plan, including after a lost prepare ACK.
        let result = publish(&context, runtime, async {
            match catalog
                .prepare_media_move(
                    serial,
                    route,
                    round,
                    &self.request,
                    self.plan.as_ref().expect("plan"),
                )
                .await
            {
                Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => {
                    Ok(Err(error.to_string()))
                }
                result => result.map(Ok),
            }
        });
        match result {
            Publication::Confirmed(Err(detail)) => {
                self.diagnostic = Some(Diagnostic {
                    detail: bounded_error(&detail),
                    permanent: false,
                });
                return Ok(Publication::Confirmed(false));
            }
            Publication::Confirmed(Ok(receipt)) => match self.accept(receipt) {
                Publication::Confirmed(true) => return Ok(Publication::Confirmed(true)),
                Publication::Confirmed(false) => {}
                other => return Ok(other),
            },
            other => return Ok(other.map(|_| false)),
        }
        if let Some(MoveFailure::Rejected { rejection, detail }) = &self.failure
            && self
                .execution
                .as_ref()
                .is_some_and(|e| e.non_execution.is_none())
        {
            let result = publish(
                &context,
                runtime,
                catalog.record_media_move_rejection(
                    serial,
                    route,
                    round,
                    &self.request,
                    *rejection,
                    detail,
                ),
            );
            return Ok(match result {
                Publication::Confirmed(receipt) => self.accept(receipt),
                other => other.map(|_| false),
            });
        }
        if self.publishing {
            if self.completion.is_none() {
                publisher.poll(context, runtime)?;
                let Some(completion) = publisher.take_completion() else {
                    return Ok(Publication::Confirmed(false));
                };
                self.completion = Some(completion);
            }
            let completion = self.completion.as_ref().expect("original confirmed sample");
            if let Some(failure) = &self.failure {
                return Ok(publish(
                    &context,
                    runtime,
                    catalog.fail_rejected_media_move(
                        serial,
                        route,
                        round,
                        &self.request,
                        &completion.captured_at,
                        failure,
                    ),
                )
                .map(|_| true));
            }
            return Ok(publish(
                &context,
                runtime,
                catalog.complete_media_move(
                    serial,
                    route,
                    round,
                    &self.request,
                    &completion.captured_at,
                ),
            )
            .map(|receipt| {
                self.succeeded = receipt["status"] == "succeeded";
                true
            }));
        }
        match self.advance(&context, runtime) {
            Ok(Publication::Confirmed(Some(snapshot))) => {
                publisher.request_sample(round, snapshot.observation);
                self.publishing = true;
                Ok(Publication::Confirmed(false))
            }
            Ok(Publication::Failed { detail, permanent }) => {
                self.diagnostic = Some(Diagnostic {
                    detail: bounded_error(&detail),
                    permanent,
                });
                // First persist the permanent diagnostic, then let the shared
                // controller stop this round. No CDB is issued between these polls.
                Ok(if permanent {
                    Publication::Confirmed(false)
                } else {
                    Publication::Failed {
                        detail,
                        permanent: false,
                    }
                })
            }
            Ok(other) => Ok(other.map(|_| false)),
            Err(error) if ownership_lost(&error) => Err(error),
            Err(error) => {
                let detail = bounded_error(&error.to_string());
                self.diagnostic = Some(Diagnostic {
                    detail: detail.clone(),
                    permanent: false,
                });
                Ok(Publication::Failed {
                    detail,
                    permanent: false,
                })
            }
        }
    }

    fn fail_preparation(
        &self,
        context: &Context<'_>,
        runtime: &tokio::runtime::Runtime,
        detail: &str,
    ) -> Publication<bool> {
        publish(
            context,
            runtime,
            context.control.catalog.fail_unprepared_media_move(
                &context.control.serial,
                context.control.route,
                context.active.round,
                &self.request,
                detail,
            ),
        )
        .map(|_| true)
    }
    fn advance(
        &mut self,
        context: &Context<'_>,
        runtime: &tokio::runtime::Runtime,
    ) -> Result<Publication<Option<Snapshot>>> {
        let original_plan = self.plan.clone().expect("prepared plan");
        let plan = &original_plan;
        let snapshot = Snapshot::capture(context)?;
        let at_destination = snapshot.reconcile(plan)?;
        if self.failure.is_some() {
            if at_destination {
                return Err(refused(
                    "确认未执行的原命令与当前目标库存矛盾；保留原证明与占用核对",
                ));
            }
            return Ok(Publication::Confirmed(Some(snapshot)));
        }
        if at_destination {
            return Ok(Publication::Confirmed(Some(snapshot)));
        }
        let phase = self.execution.as_ref().expect("running execution").phase;
        if phase == MovePhase::Moving && self.move_attempted {
            return Err(refused("原MOVE结果仍未确认；保留原计划，禁止重复MOVE"));
        }
        let source = snapshot.at(plan.source.address)?;
        let drive = if plan.source.kind == MoveLocationKind::Drive {
            let serial = plan.source.drive_serial.as_ref().expect("drive serial");
            Some(
                context
                    .active
                    .devices
                    .iter()
                    .position(|d| d.kind == DeviceKind::Drive && &d.serial == serial)
                    .ok_or_else(|| refused("原驱动序列号不在配置设备组中"))?,
            )
        } else {
            None
        };
        // No other executor operation runs during this poll. The controller drops
        // this mount before returning to the read/idle-unload dispatch loop, even
        // when a CDB fails. The shared gate already excludes new hardware reads.
        self.evicted_drive = drive;
        if drive.is_some()
            && phase == MovePhase::Unloading
            && source.accessible != Some(true)
            && self.unload_attempted
        {
            return Err(refused(
                "原UNLOAD阶段仍不可访问（Access=0）；保留检查点等待完成/中止核对，禁止重复UNLOAD",
            ));
        }
        let next = if drive.is_some()
            && (phase == MovePhase::Prepared || source.accessible != Some(true))
        {
            MovePhase::Unloading
        } else {
            MovePhase::Moving
        };
        if phase == MovePhase::Moving && next == MovePhase::Unloading {
            return Err(refused(
                "MOVE阶段驱动再次不可访问，禁止回退阶段或盲目重放UNLOAD",
            ));
        }
        let staged = publish(context, runtime, async {
            match context
                .control
                .catalog
                .stage_media_move(
                    &context.control.serial,
                    context.control.route,
                    context.active.round,
                    &self.request,
                    next,
                )
                .await
            {
                Err(error) if matches!(error.domain(), CatalogError::Invalid(_)) => Ok(Err(error)),
                result => result.map(Ok),
            }
        });
        match staged {
            Publication::Confirmed(Err(detail)) if phase == MovePhase::Prepared => {
                // No UNLOAD/MOVE intent has been acknowledged or issued here.
                // The failure transaction rechecks the persisted phase and identity.
                self.failure = Some(MoveFailure::Prepared(bounded_error(&detail.to_string())));
                return Ok(Publication::Confirmed(Some(snapshot)));
            }
            Publication::Confirmed(Err(error))
                if phase == MovePhase::Unloading
                    && next == MovePhase::Moving
                    && MoveFailure::is_offline_denial(&error) =>
            {
                // Recheck the original drive after the catalog rejects MOVE.
                // Its Access bit must confirm the original unload effect.
                let fresh = Snapshot::capture(context)?;
                if fresh.reconcile(plan)? || fresh.at(plan.source.address)?.accessible != Some(true)
                {
                    return Err(refused("尚未核实原驱动器已完成退带，保留原占用"));
                }
                self.failure = Some(MoveFailure::UnloadedOnline(bounded_error(
                    &error.to_string(),
                )));
                return Ok(Publication::Confirmed(Some(fresh)));
            }
            Publication::Confirmed(Err(error)) => return Err(refused(error.to_string())),
            Publication::Confirmed(Ok(receipt)) => match self.accept(receipt) {
                Publication::Confirmed(false) => {}
                Publication::Confirmed(true) => return Ok(Publication::Confirmed(None)),
                other => return Ok(other.map(|_| None)),
            },
            other => return Ok(other.map(|_| None)),
        }
        // The phase ACK may have taken seconds: sample again and check the exact
        // original source/target before issuing this one command.
        let fresh = Snapshot::capture(context)?;
        if fresh.reconcile(plan)? {
            return Ok(Publication::Confirmed(Some(fresh)));
        }
        let source = fresh.at(plan.source.address)?;
        if next == MovePhase::Unloading {
            if source.accessible == Some(true) && phase != MovePhase::Prepared {
                return Ok(Publication::Confirmed(None));
            }
            // Keep this proof across a lost phase ACK, but mark the attempt
            // before entering any synchronous device call, including errors.
            self.unload_attempted = true;
            TapeDrive::new(
                context.active.devices[drive.expect("unload drive")]
                    .dev
                    .as_ref(),
            )
            .unload()?;
        } else {
            Snapshot::enabled(source, true)?;
            let changer = context
                .active
                .devices
                .iter()
                .find(|d| d.kind == DeviceKind::Changer)
                .expect("verified changer");
            let mut changer = MediumChanger::new(changer.dev.as_ref());
            if changer.load_address_map()? != &plan.map {
                return Err(refused("MOVE前地址map已改变，保留原计划"));
            }
            // A transport error does not prove that the original MOVE stopped.
            // Keep observing its fixed postcondition instead of issuing it again.
            self.move_attempted = true;
            if let Err(error) =
                changer.move_medium_once(plan.source.address, plan.destination.address)
            {
                let rejection = match &error {
                    TapeError::Busy { .. } => Some(MoveRejection::Busy),
                    TapeError::ScsiStatus { status, .. } => {
                        MoveRejection::from_status(*status, None)
                    }
                    TapeError::ScsiCommand {
                        status,
                        sense: Some(sense),
                        ..
                    } => {
                        // Deferred or malformed sense cannot prove the current MOVE was rejected.
                        sense.current_condition().and_then(|(key, asc, ascq)| {
                            MoveRejection::from_status(*status, Some([key, asc, ascq]))
                        })
                    }
                    _ => None,
                };
                let Some(rejection) = rejection else {
                    return Err(error);
                };
                self.failure = Some(MoveFailure::Rejected {
                    rejection,
                    detail: bounded_error(&error.to_string()),
                });
            }
        }
        // Never issue UNLOAD and MOVE together. The next poll first rechecks
        // ownership, the saved phase, and a fresh complete inventory.
        Ok(Publication::Confirmed(None))
    }
}

#[cfg(test)]
#[path = "executor_fdb_move_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "executor_fdb_move_fault_tests.rs"]
mod fault_tests;
