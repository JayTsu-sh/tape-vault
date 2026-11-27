//! A physical library has one outstanding drive recall. Only the invocation
//! that commits a movement intent may issue its CDB. Successors observe it.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DriveRecall {
    pub(crate) id: Uuid,
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) barcode: String,
    pub(crate) expires_unix_ms: u64,
    pub(crate) phase: RecallPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write: Option<WriteRecall>,
    admitted_step: Option<Uuid>,
}

impl DriveRecall {
    pub(crate) fn unstarted(&self) -> bool {
        matches!(
            self.phase,
            RecallPhase::Waiting
                | RecallPhase::Offered { .. }
                | RecallPhase::Accepted {
                    plan: RecallPlan { eviction: None, .. }
                }
        )
    }

    pub(crate) fn expired(&self) -> bool {
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .is_ok_and(|now| now.as_millis() >= u128::from(self.expires_unix_ms))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, tag = "phase", rename_all = "snake_case")]
pub(crate) enum RecallPhase {
    Waiting,
    Unthreading {
        plan: RecallPlan,
    },
    Unthreaded {
        plan: RecallPlan,
    },
    Returning {
        plan: RecallPlan,
        changer: DriveReadClaim,
    },
    Offered {
        plan: RecallPlan,
    },
    Accepted {
        plan: RecallPlan,
    },
    Moving {
        plan: RecallPlan,
        changer: DriveReadClaim,
    },
    Moved {
        plan: RecallPlan,
        changer: DriveReadClaim,
    },
    Threading {
        plan: RecallPlan,
        changer: DriveReadClaim,
    },
}

impl RecallPhase {
    pub(crate) fn state(&self) -> &'static str {
        match self {
            Self::Waiting | Self::Offered { .. } | Self::Accepted { .. } => "waiting",
            Self::Unthreaded { .. } | Self::Moved { .. } => "recovering",
            Self::Unthreading { .. }
            | Self::Returning { .. }
            | Self::Moving { .. }
            | Self::Threading { .. } => "unconfirmed",
        }
    }

    pub(crate) fn plan(&self) -> Option<&RecallPlan> {
        match self {
            Self::Waiting => None,
            Self::Unthreading { plan }
            | Self::Unthreaded { plan }
            | Self::Returning { plan, .. }
            | Self::Offered { plan }
            | Self::Accepted { plan }
            | Self::Moving { plan, .. }
            | Self::Moved { plan, .. }
            | Self::Threading { plan, .. } => Some(plan),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallPlan {
    pub(crate) drive: String,
    pub(crate) claim: DriveReadClaim,
    pub(crate) density: u16,
    pub(crate) source: u16,
    pub(crate) destination: u16,
    pub(crate) eviction: Option<RecallEviction>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallEviction {
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) barcode: String,
    pub(crate) home: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriteRecall {
    pub(crate) avoid_node: Option<u8>,
}

pub(crate) struct RecallRequest {
    pub(crate) id: Uuid,
    pub(crate) volume: Uuid,
    pub(crate) pool: Uuid,
    pub(crate) expires_unix_ms: u64,
    pub(crate) write: Option<WriteRecall>,
}

pub(crate) struct RecallCandidate<'a> {
    pub(crate) drive: &'a str,
    pub(crate) density: u16,
    pub(crate) source: u16,
    pub(crate) destination: u16,
    pub(crate) loaded: Option<(&'a str, u16)>,
}

fn recall_key(ns: Uuid, serial: &str) -> Vec<u8> {
    [PREFIX, b"drive-recall/1/", ns.as_bytes(), serial.as_bytes()].concat()
}

fn changer_key(ns: Uuid, serial: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-recall-changer/1/",
        ns.as_bytes(),
        serial.as_bytes(),
    ]
    .concat()
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Changer {
    claim: DriveReadClaim,
    previous: Option<DriveReadClaim>,
    ready: bool,
}

fn invalid() -> CatalogError {
    CatalogError::Corrupt("驱动器冷读检查点无效")
}

async fn load<T: serde::de::DeserializeOwned>(tr: &Transaction, key: &[u8]) -> Result<Option<T>> {
    tr.get(key, false)
        .await?
        .map(|raw| serde_json::from_slice(&raw).map_err(|_| invalid()))
        .transpose()
}

fn write<T: Serialize>(tr: &Transaction, key: &[u8], value: &T) -> Result<()> {
    tr.set(key, &serde_json::to_vec(value).map_err(|_| invalid())?);
    Ok(())
}

pub(in crate::managed_catalog) async fn pending(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<Option<DriveRecall>> {
    let Some(recall) = load::<DriveRecall>(tr, &recall_key(ns, serial)).await? else {
        return Ok(None);
    };
    if recall.id.is_nil()
        || recall.volume.is_nil()
        || recall.pool.is_nil()
        || recall.expires_unix_ms == 0
        || matches!(recall.phase, RecallPhase::Waiting) != recall.admitted_step.is_none()
        || recall.admitted_step.is_some_and(|id| id.is_nil())
    {
        return Err(invalid());
    }
    control::validate_barcode(&recall.barcode)?;
    if let Some(plan) = recall.phase.plan() {
        control::validate_physical_serial(&plan.drive)?;
        plan.claim.validate()?;
        if plan.source == plan.destination || !plan.density.is_power_of_two() {
            return Err(invalid());
        }
        if let Some(eviction) = &plan.eviction {
            control::validate_barcode(&eviction.barcode)?;
            if eviction.volume.is_nil()
                || eviction.pool.is_nil()
                || eviction.volume == recall.volume
                || eviction.barcode == recall.barcode
                || eviction.home == plan.source
                || eviction.home == plan.destination
            {
                return Err(invalid());
            }
        }
        match &recall.phase {
            RecallPhase::Returning { changer, .. }
            | RecallPhase::Moving { changer, .. }
            | RecallPhase::Moved { changer, .. }
            | RecallPhase::Threading { changer, .. } => changer.validate()?,
            _ => {}
        }
    }
    Ok(Some(recall))
}

async fn changer_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<Option<Changer>> {
    let value = load::<Changer>(tr, &changer_key(ns, serial)).await?;
    if let Some(changer) = value {
        changer.claim.validate()?;
        if let Some(old) = changer.previous {
            old.validate()?;
            if old.node == changer.claim.node || old.round >= changer.claim.round {
                return Err(invalid());
            }
        }
    }
    Ok(value)
}

async fn require_changer(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    claim: DriveReadClaim,
) -> Result<()> {
    if !changer_at(tr, ns, serial)
        .await?
        .is_some_and(|c| c.claim == claim && c.ready)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_drive_fence_available(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
) -> Result<()> {
    if pending(tr, ns, serial)
        .await?
        .and_then(|r| r.phase.plan().cloned())
        .is_some_and(|plan| plan.drive == drive)
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

async fn require_target(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    recall: &DriveRecall,
) -> Result<()> {
    let placement = control::verified_placement(tr, recall.volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.namespace != ns
        || placement.library_serial != serial
        || placement.pool_id != recall.pool
        || placement.barcode != recall.barcode
    {
        return Err(CatalogError::OwnerFenced);
    }
    control::logical_libraries::require_business_pool_at(tr, ns, serial, recall.pool).await?;
    if drive_write_owner::volume_has_writer(tr, ns, recall.volume).await? {
        return Err(CatalogError::OwnerFenced);
    }
    if recall.write.is_some() {
        drive_write_owner::require_appendable_at(tr, ns, serial, recall.pool, recall.volume)
            .await?;
    }
    Ok(())
}

async fn require_plan(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    recall: &DriveRecall,
    plan: &RecallPlan,
    expected: Phase,
) -> Result<Record> {
    require_target(tr, ns, serial, recall).await?;
    require_read_role(tr, ns, &plan.drive).await?;
    control::logical_libraries::require_automatic_resource_claims(
        tr,
        ns,
        serial,
        recall.pool,
        &plan.drive,
        Some(plan.source),
    )
    .await?;
    let state = current(tr, &owner_key(ns, serial, &plan.drive))
        .await?
        .filter(|record| {
            record.claim == plan.claim
                && record.phase == expected
                && record.densities & plan.density != 0
        })
        .ok_or(CatalogError::OwnerFenced)?;
    if let Some(write) = recall.write {
        if plan.eviction.is_some() {
            return Err(CatalogError::OwnerFenced);
        }
        let policy = control::management::extensions::settings(tr, ns, &plan.drive).await?;
        if state.write_densities & plan.density == 0
            || write.avoid_node == Some(plan.claim.node)
            || !policy["role"]
                .as_str()
                .is_some_and(|role| role.contains('m'))
        {
            return Err(CatalogError::OwnerFenced);
        }
    }
    if let Some(old) = plan.eviction.as_ref().filter(|_| expected != Phase::Idle) {
        if drive_write_owner::volume_has_writer(tr, ns, old.volume).await? {
            return Err(CatalogError::OwnerFenced);
        }
        let placement = control::verified_placement(tr, old.volume)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if placement.namespace != ns
            || placement.library_serial != serial
            || placement.pool_id != old.pool
            || placement.barcode != old.barcode
        {
            return Err(CatalogError::OwnerFenced);
        }
        let assignment = ManagedCatalog::verified_assignment(tr, serial, &old.barcode).await?;
        if let Some(home) =
            ManagedCatalog::native_device_home_at(tr, ns, serial, &old.barcode, assignment.as_ref())
                .await?
            && home != old.home
        {
            return Err(CatalogError::OwnerFenced);
        }
        control::logical_libraries::require_automatic_resource_claims(
            tr,
            ns,
            serial,
            old.pool,
            &plan.drive,
            Some(old.home),
        )
        .await?;
    }
    Ok(state)
}

pub(super) async fn require_recalled_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
) -> Result<Uuid> {
    let ns = read_namespace(tr, serial, route).await?;
    let recall = pending(tr, ns, serial)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if recall.volume != owner.volume {
        return Err(CatalogError::OwnerFenced);
    }
    let (RecallPhase::Moved { plan, .. } | RecallPhase::Threading { plan, .. }) = &recall.phase
    else {
        return Err(CatalogError::OwnerFenced);
    };
    if plan.claim != owner.claim || plan.drive != owner.drive {
        return Err(CatalogError::OwnerFenced);
    }
    require_plan(tr, ns, serial, &recall, plan, Phase::Idle).await?;
    Ok(ns)
}

impl ManagedCatalog {
    pub(crate) async fn begin_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
    ) -> Result<Option<DriveReadClaim>> {
        claim.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        let previous = match changer_at(&tr, ns, serial).await? {
                            Some(old) if old.claim == claim && !old.ready => {
                                return Ok(old.previous);
                            }
                            Some(old)
                                if old.ready
                                    && old.claim.node != claim.node
                                    && old.claim.round < claim.round =>
                            {
                                Some(old.claim)
                            }
                            Some(_) => return Err(CatalogError::OwnerFenced),
                            None => None,
                        };
                        write(
                            &tr,
                            &changer_key(ns, serial),
                            &Changer {
                                claim,
                                previous,
                                ready: false,
                            },
                        )?;
                        Ok(previous)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        let saved = changer_at(&tr, ns, serial)
                            .await?
                            .filter(|c| c.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        write(
                            &tr,
                            &changer_key(ns, serial),
                            &Changer {
                                ready: true,
                                ..saved
                            },
                        )
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn check_recall_changer(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DriveReadClaim,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        require_changer(&tr, ns, serial, claim).await
    }

    pub(crate) async fn confirm_idle_read_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DriveReadClaim,
        densities: (u16, u16),
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        require_read_role(&tr, ns, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        let phase = Phase::Idle;
                        if record.claim != claim
                            || !(matches!(record.phase, Phase::Fencing { .. })
                                || record.phase == phase)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        store(
                            &tr,
                            &key,
                            Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn idle_read_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<DriveReadClaim>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        Ok(current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|record| record.phase == Phase::Idle)
            .map(|record| record.claim))
    }

    pub(crate) async fn select_recall_plan(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        recall: &DriveRecall,
        candidate: RecallCandidate<'_>,
    ) -> Result<Option<RecallPlan>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        let Some(record) = current(&tr, &owner_key(ns, serial, candidate.drive)).await? else {
            return Ok(None);
        };
        let eviction = match (record.phase, candidate.loaded) {
            (Phase::Idle, None) => None,
            (Phase::Reading { volume }, Some((barcode, home))) => {
                let placement = control::verified_placement(&tr, volume)
                    .await?
                    .ok_or(CatalogError::Incomplete)?;
                if placement.barcode != barcode {
                    return Ok(None);
                }
                Some(RecallEviction {
                    volume,
                    pool: placement.pool_id,
                    barcode: placement.barcode,
                    home,
                })
            }
            _ => return Ok(None),
        };
        let plan = RecallPlan {
            drive: candidate.drive.into(),
            claim: record.claim,
            density: candidate.density,
            source: candidate.source,
            destination: candidate.destination,
            eviction,
        };
        match require_plan(&tr, ns, serial, recall, &plan, record.phase).await {
            Ok(_) => Ok(Some(plan)),
            Err(error)
                if matches!(
                    error.domain(),
                    CatalogError::OwnerFenced
                        | CatalogError::Invalid(_)
                        | CatalogError::PoolBusy
                        | CatalogError::Incomplete
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn request_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        request: &RecallRequest,
        drives: &[&str],
    ) -> Result<Option<DriveRecall>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        if let Some(recall) = pending(&tr, ns, serial).await? {
                            if !recall.unstarted() || !recall.expired() {
                                return Ok(Some(recall));
                            }
                            tr.clear(&recall_key(ns, serial));
                        }
                        for drive in drives {
                            if current(&tr, &owner_key(ns, serial, drive))
                                .await?
                                .is_some_and(|r| {
                                    r.phase
                                        == Phase::Reading {
                                            volume: request.volume,
                                        }
                                })
                            {
                                return Ok(None);
                            }
                        }
                        let placement = control::verified_placement(&tr, request.volume)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let recall = DriveRecall {
                            id: request.id,
                            volume: request.volume,
                            pool: request.pool,
                            expires_unix_ms: request.expires_unix_ms,
                            barcode: placement.barcode,
                            phase: RecallPhase::Waiting,
                            write: request.write,
                            admitted_step: None,
                        };
                        require_target(&tr, ns, serial, &recall).await?;
                        control::native_device::require_library_available(&tr, ns, serial).await?;
                        write(&tr, &recall_key(ns, serial), &recall)?;
                        Ok(Some(recall))
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn pending_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Option<DriveRecall>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        pending(&tr, ns, serial).await
    }

    pub(crate) async fn advance_drive_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        authority: DriveReadClaim,
        original: &DriveRecall,
        next: &RecallPhase,
    ) -> Result<bool> {
        let admitted_step = Some(Uuid::new_v4());
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        let saved = pending(&tr, ns, serial).await?;
                        if saved.as_ref() != Some(original) {
                            // Only the invocation that durably advanced the step can
                            // dispatch it, including when FDB retries a lost commit reply.
                            return Ok(saved.is_some_and(|r| {
                                r.id == original.id
                                    && r.phase == *next
                                    && r.admitted_step == admitted_step
                            }));
                        }
                        if original.unstarted() && original.expired() {
                            return Ok(false);
                        }
                        let expected = next.plan().ok_or(CatalogError::OwnerFenced)?;
                        let eviction = expected.eviction.as_ref();
                        let reading = || {
                            eviction
                                .map(|e| Phase::Reading { volume: e.volume })
                                .ok_or(CatalogError::OwnerFenced)
                        };
                        let draining = || {
                            eviction
                                .map(|e| Phase::Draining { volume: e.volume })
                                .ok_or(CatalogError::OwnerFenced)
                        };
                        let on_drive = authority == expected.claim;
                        let is_original_plan = original.phase.plan() == Some(expected);
                        let mut drive_change = None;
                        let phase = match (&original.phase, next) {
                            (RecallPhase::Waiting, RecallPhase::Offered { .. }) => {
                                require_changer(&tr, ns, serial, authority).await?;
                                eviction
                                    .map_or(Phase::Idle, |e| Phase::Reading { volume: e.volume })
                            }
                            (RecallPhase::Offered { .. }, RecallPhase::Accepted { .. })
                                if is_original_plan && on_drive && eviction.is_none() =>
                            {
                                Phase::Idle
                            }
                            (RecallPhase::Offered { .. }, RecallPhase::Unthreading { .. })
                                if is_original_plan && on_drive =>
                            {
                                drive_change = Some(draining()?);
                                reading()?
                            }
                            (RecallPhase::Unthreading { .. }, RecallPhase::Unthreaded { .. })
                                if is_original_plan && on_drive =>
                            {
                                draining()?
                            }
                            (
                                RecallPhase::Unthreaded { .. },
                                RecallPhase::Returning { changer, .. },
                            ) if is_original_plan && *changer == authority => {
                                require_changer(&tr, ns, serial, authority).await?;
                                draining()?
                            }
                            (
                                RecallPhase::Returning { changer, .. },
                                RecallPhase::Accepted { .. },
                            ) if is_original_plan && authority.round >= changer.round => {
                                require_changer(&tr, ns, serial, authority).await?;
                                drive_change = Some(Phase::Idle);
                                draining()?
                            }
                            (RecallPhase::Accepted { .. }, RecallPhase::Moving { changer, .. })
                                if is_original_plan && *changer == authority =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                Phase::Idle
                            }
                            (
                                RecallPhase::Moving { changer, .. },
                                RecallPhase::Moved { changer: saved, .. },
                            ) if is_original_plan
                                && changer == saved
                                && authority.round >= changer.round =>
                            {
                                require_changer(&tr, ns, serial, authority).await?;
                                Phase::Idle
                            }
                            (
                                RecallPhase::Moved { changer, .. },
                                RecallPhase::Threading { changer: saved, .. },
                            ) if is_original_plan && changer == saved && on_drive => Phase::Idle,
                            _ => return Err(CatalogError::OwnerFenced),
                        };
                        let record =
                            require_plan(&tr, ns, serial, original, expected, phase).await?;
                        if let Some(phase) = drive_change {
                            store(
                                &tr,
                                &owner_key(ns, serial, &expected.drive),
                                Record { phase, ..record },
                            )?;
                        }
                        let updated = DriveRecall {
                            phase: next.clone(),
                            admitted_step,
                            ..original.clone()
                        };
                        if matches!(
                            next,
                            RecallPhase::Moving { .. } | RecallPhase::Returning { .. }
                        ) {
                            control::logical_libraries::note_mechanical_observation_stale(
                                &tr, ns, serial,
                            );
                        }
                        write(&tr, &recall_key(ns, serial), &updated)?;
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn cancel_unstarted_recall(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        id: Uuid,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = read_namespace(&tr, serial, route).await?;
                        if pending(&tr, ns, serial)
                            .await?
                            .is_some_and(|r| r.id == id && r.unstarted())
                        {
                            tr.clear(&recall_key(ns, serial));
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn require_recalled_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        require_recalled_at(&self.db.create_trx()?, serial, route, owner)
            .await
            .map(|_| ())
    }

    pub(crate) async fn publish_recalled_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        if require_at(&tr, serial, route, owner).await.is_ok() {
                            return Ok(());
                        }
                        let ns = require_recalled_at(&tr, serial, route, owner).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        store(
                            &tr,
                            &key,
                            Record {
                                phase: Phase::Reading {
                                    volume: owner.volume,
                                },
                                ..record
                            },
                        )?;
                        tr.clear(&recall_key(ns, serial));
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }
}
