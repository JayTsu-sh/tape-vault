use super::*;
use crate::managed_catalog::drive_ownership::{self, DriveReadOwner, Phase};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    drive: String,
    claim: DeviceClaim,
}

fn prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = library_prefix(ns, serial, b'E');
    key.push(b'a');
    key
}

pub(super) async fn blocking_reads_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Vec<Uuid>> {
    let prefix = prefix(ns, serial);
    let mut after = None;
    loop {
        let page = read_page(tr, &prefix, after.as_deref(), 16, false).await?;
        let mut blocking = Vec::new();
        for (key, raw) in page.items {
            let operation = uuid_from(&key[prefix.len()..])?;
            let activity: Activity = serde_json::from_slice(&raw)
                .map_err(|_| CatalogError::Corrupt("交还读活动记录损坏"))?;
            activity.claim.validate()?;
            // A newer ready owner has fenced the old LUN and settled its recovery.
            let superseded = if activity.drive == serial {
                drive_ownership::recall::ready_changer_at(tr, ns, serial)
                    .await?
                    .is_some_and(|claim| claim.round > activity.claim.round)
            } else {
                drive_ownership::current(
                    tr,
                    &drive_ownership::owner_key(ns, serial, &activity.drive),
                )
                .await?
                .is_some_and(|owner| {
                    owner.claim.round > activity.claim.round
                        && matches!(
                            owner.phase,
                            Phase::Idle | Phase::Reading { .. } | Phase::UnassignedLoaded
                        )
                })
            };
            if superseded {
                tr.clear(&key);
            } else {
                blocking.push(operation);
            }
        }
        if !blocking.is_empty() || page.next.is_none() {
            return Ok(blocking);
        }
        after = page.next;
    }
}

pub(in crate::managed_catalog) fn record_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
    operation: Uuid,
) -> Vec<u8> {
    let mut key = prefix(ns, serial);
    key.extend_from_slice(operation.as_bytes());
    let raw = serde_json::to_vec(&Activity {
        drive: device.to_owned(),
        claim,
    })
    .expect("读活动可编码");
    tr.set(&key, &raw);
    key
}

impl ManagedCatalog {
    /// Hold the release gate over a loaded media-read turn, including its coalesced readers.
    pub(crate) async fn begin_release_read_activity(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<Vec<u8>> {
        let operation = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_ownership::require_at(&tr, serial, route, owner).await?;
                        drive::require_admitting(&tr, ns, serial).await?;
                        Ok(record_at(
                            &tr,
                            ns,
                            serial,
                            &owner.drive,
                            owner.claim,
                            operation,
                        ))
                    }
                    .await,
                )
            })
            .await?
    }

    /// Only the exact actor holding this private key may report a confirmed turn.
    pub(crate) async fn finish_release_read_activity(&self, key: &[u8]) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                tr.clear(key);
                Ok(())
            })
            .await?;
        Ok(())
    }
}
