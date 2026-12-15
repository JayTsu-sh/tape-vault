//! The transaction consumes exactly one permission. Missing commit acknowledgement
//! cannot create a new permission on retry, even if the lock still looks available.
use super::*;

#[derive(Clone, Copy)]
pub(crate) enum StationTask<'a> {
    Export(&'a ExportDispatch),
    Intake(&'a intake::IntakeTask),
}

fn intent_key(serial: &str, operation: Uuid, releasing: bool) -> Vec<u8> {
    physical_key(
        serial,
        if releasing { 0x1d } else { 0x1c },
        operation.as_bytes(),
    )
}

pub(super) async fn require_no_acquisition(
    tr: &Transaction,
    serial: &str,
    operation: Uuid,
) -> Result<()> {
    if tr
        .get(&intent_key(serial, operation, false), false)
        .await?
        .is_some()
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

impl ManagedCatalog {
    pub(crate) async fn claim_station_command(
        &self,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        task: StationTask<'_>,
    ) -> Result<bool> {
        let (serial, operation, address, release, gate) = match task {
            StationTask::Export(g) if !g.robot_only => {
                let release = match g.phase {
                    DispatchPhase::Locking if g.started_by(claim) && !g.cancel_requested => None,
                    DispatchPhase::Unlocking { token }
                    | DispatchPhase::Cleaning {
                        token: Some(token), ..
                    } => Some(token),
                    _ => return Err(CatalogError::OwnerFenced),
                };
                (
                    &g.scope.library_serial,
                    g.name(),
                    g.binding.plan.destination.address,
                    release,
                    serde_json::to_vec(g),
                )
            }
            StationTask::Intake(t) => {
                let release = match t.phase {
                    IntakePhase::Locking if t.started_by(claim) && !t.cancel_requested => None,
                    IntakePhase::Unlocking { lock, .. } => Some(lock),
                    _ => return Err(CatalogError::OwnerFenced),
                };
                (
                    &t.scope.library_serial,
                    t.request.request_id,
                    t.plan.source.address,
                    release,
                    serde_json::to_vec(t),
                )
            }
            _ => return Err(CatalogError::OwnerFenced),
        };
        let gate = &gate.map_err(|_| CatalogError::Corrupt("原站锁任务编码失败"))?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        rescan::require_changer_inflight_at(&tr, ns, serial, claim).await?;
                        let current = tr
                            .get(&native_device::library_gate(ns, serial), false)
                            .await?;
                        if current.as_deref() != Some(gate.as_slice()) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let key = intent_key(serial, operation, release.is_some());
                        if tr.get(&key, false).await?.is_some() {
                            return Ok(false);
                        }
                        let phase = if release.is_some() { "unlock" } else { "lock" };
                        write(
                            &tr,
                            &key,
                            &json!({
                                "namespace": ns, "claim": claim, "operation": operation,
                                "address": address, "phase": phase, "token": release
                            }),
                        )?;
                        Ok(true)
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}
