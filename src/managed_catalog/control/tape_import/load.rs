//! 原导入任务的机械检查点。记录已发命令，不以新 owner 许可重放未知命令。
use super::*;
use serde::{Deserialize, Serialize};

pub(in crate::managed_catalog) mod eviction;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapeImportLoadPlan {
    pub source: u16,
    pub destination: u16,
    pub drive_serial: String,
    pub home: Option<u16>,
    pub eviction: Option<TapeImportEvictionPlan>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TapeImportEvictionPlan {
    pub map: crate::changer::element::ElementAddressMap,
    pub drive_serial: String,
    pub source: u16,
    pub barcode: String,
    #[serde(with = "uuid_text")]
    pub volume: Uuid,
    #[serde(with = "uuid_text")]
    pub pool: Uuid,
    pub home: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TapeImportLoadPhase {
    Planned,
    EvictionIssued,
    Evicted,
    MoveIssued,
    Moved,
    LoadIssued,
    Loaded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapeImportLoadProgress {
    pub plan: TapeImportLoadPlan,
    pub phase: TapeImportLoadPhase,
    pub(crate) unload_started: bool,
    pub(crate) unload_observed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    #[serde(with = "uuid_text")]
    nonce: Uuid,
    owner: u64,
    command: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    request: Value,
    plan: TapeImportLoadPlan,
    phase: TapeImportLoadPhase,
    attempt: Option<Attempt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    drive_unload: Option<eviction::DriveUnload>,
}
fn key(import: &TapeImport) -> Vec<u8> {
    let mut key = management::prefix(import.request().namespace(), b'K');
    key.push(b'L');
    append_component(&mut key, import.serial().as_bytes());
    key.extend_from_slice(&import.request().epoch().to_be_bytes());
    key.extend_from_slice(import.request().operation().as_bytes());
    key
}
fn bytes(record: &Record) -> Result<Vec<u8>> {
    Ok(serde_json::to_value(record)
        .map_err(|e| CatalogError::Cache(e.to_string()))?
        .to_string()
        .into_bytes())
}
fn validate_plan(plan: &TapeImportLoadPlan) -> Result<()> {
    validate_serial(&plan.drive_serial)?;
    if plan.drive_serial.contains('/') || plan.drive_serial.chars().any(char::is_whitespace) {
        return Err(CatalogError::Invalid("导入机械计划的驱动器序列号无效"));
    }
    if let Some(eviction) = &plan.eviction {
        validate_barcode(&eviction.barcode)?;
        validate_serial(&eviction.drive_serial)?;
        if eviction.volume.is_nil() || eviction.pool.is_nil() || plan.source == plan.destination {
            return Err(CatalogError::Invalid(
                "导入退带计划的卷、池或驱动器地址无效",
            ));
        }
        if eviction.source == plan.source
            || eviction.home == plan.source
            || eviction.home == eviction.source
            || eviction.home == plan.destination
        {
            return Err(CatalogError::Invalid("导入退带与原目标驱动器或 home 不符"));
        }
    }
    Ok(())
}
pub(super) async fn require_plan_scope(
    tr: &Transaction,
    import: &TapeImport,
    plan: &TapeImportLoadPlan,
) -> Result<()> {
    use management::moves::{MoveLocation, MoveLocationKind};
    let request = import.request();
    let ns = request.namespace();
    let serial = import.serial();
    let expected = request.logical_library();
    let moving = plan.source != plan.destination;
    if expected.is_some() && plan.home.is_none()
        || moving && plan.home.is_some_and(|home| home != plan.source)
    {
        return Err(CatalogError::Invalid("索引导入要求可信且相符的原归位槽"));
    }
    let drive = MoveLocation {
        address: plan.destination,
        kind: MoveLocationKind::Drive,
        drive_serial: Some(plan.drive_serial.clone()),
    };
    logical_libraries::recheck_mechanical_locations(
        tr,
        ns,
        serial,
        request,
        &[&drive],
        if moving { Some(plan.source) } else { plan.home },
    )
    .await?;
    if let Some(eviction) = &plan.eviction {
        if logical_libraries::pool_library_at(tr, ns, serial, eviction.pool).await? != expected {
            return Err(CatalogError::Invalid("导入退带计划跨逻辑带库"));
        }
        let victim = MoveLocation {
            address: eviction.source,
            kind: MoveLocationKind::Drive,
            drive_serial: Some(eviction.drive_serial.clone()),
        };
        let assignment = ManagedCatalog::verified_assignment(tr, serial, &eviction.barcode).await?;
        if management::shared_ie::history::mounted_home(
            tr,
            ns,
            serial,
            &eviction.barcode,
            expected,
            &eviction.map,
            assignment.as_ref(),
        )
        .await?
            != Some(eviction.home)
        {
            return Err(CatalogError::PoolBusy);
        }
        logical_libraries::recheck_eviction(
            tr,
            serial,
            request,
            &victim,
            &eviction.barcode,
            eviction.home,
        )
        .await?;
    }
    Ok(())
}

async fn read_at(tr: &Transaction, import: &TapeImport) -> Result<Option<Record>> {
    let Some(raw) = tr.get(&key(import), false).await? else {
        return Ok(None);
    };
    if raw.len() > 16_384 {
        return Err(CatalogError::Corrupt("导入机械检查点过大"));
    }
    let record: Record =
        serde_json::from_slice(&raw).map_err(|e| CatalogError::Cache(e.to_string()))?;
    validate_plan(&record.plan)?;
    if bytes(&record)?.as_slice() != raw.as_ref()
        || record.version != 1
        || record.request != *import.request().value()
        || record.attempt.as_ref().is_some_and(|a| {
            a.nonce.is_nil()
                || a.owner == 0
                || !matches!(a.command.as_str(), "move" | "load" | "evict")
        })
        || (record.phase == TapeImportLoadPhase::Planned && record.attempt.is_some())
        || (record.phase == TapeImportLoadPhase::MoveIssued
            && !record.attempt.as_ref().is_some_and(|a| a.command == "move"))
        || (record.phase == TapeImportLoadPhase::LoadIssued
            && !record.attempt.as_ref().is_some_and(|a| a.command == "load"))
        || (record.phase == TapeImportLoadPhase::MoveIssued
            && record.plan.source == record.plan.destination)
        || (matches!(
            record.phase,
            TapeImportLoadPhase::EvictionIssued | TapeImportLoadPhase::Evicted
        ) && (record.plan.eviction.is_none()
            || !record
                .attempt
                .as_ref()
                .is_some_and(|a| a.command == "evict")))
        || (record.drive_unload.is_some() && record.plan.eviction.is_none())
    {
        return Err(CatalogError::Corrupt("导入原机械计划、阶段或命令身份不符"));
    }
    Ok(Some(record))
}
fn progress(record: Record) -> TapeImportLoadProgress {
    TapeImportLoadProgress {
        plan: record.plan,
        phase: record.phase,
        unload_started: record.drive_unload.is_some(),
        unload_observed: record
            .drive_unload
            .is_some_and(|unload| unload.observed.is_some()),
    }
}
async fn active_at(
    tr: &Transaction,
    import: &TapeImport,
    owner: u64,
) -> Result<(Value, Option<Record>)> {
    let state = super::state(tr, import, owner).await?;
    let record = read_at(tr, import).await?;
    if record
        .as_ref()
        .and_then(|r| r.attempt.as_ref())
        .is_some_and(|a| a.owner > owner)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok((state, record))
}
pub(super) async fn loaded_for_inventory_at(tr: &Transaction, import: &TapeImport) -> Result<bool> {
    Ok(loaded_drive_at(tr, import).await?.is_some())
}

pub(in crate::managed_catalog::control) async fn loaded_drive_at(
    tr: &Transaction,
    import: &TapeImport,
) -> Result<Option<String>> {
    let Some(record) = read_at(tr, import).await? else {
        return Ok(None);
    };
    if record.phase != TapeImportLoadPhase::Loaded {
        return Ok(None);
    }
    require_plan_scope(tr, import, &record.plan).await?;
    Ok(Some(record.plan.drive_serial))
}

pub(super) async fn planned_drive(
    tr: &Transaction,
    import: &TapeImport,
    drive: &str,
) -> Result<bool> {
    Ok(read_at(tr, import).await?.is_some_and(|record| {
        record.plan.drive_serial == drive
            && !record.plan.eviction.as_ref().is_some_and(|victim| {
                victim.drive_serial == drive && record.phase == TapeImportLoadPhase::Planned
            })
    }))
}

pub(super) async fn require_drive_at(
    tr: &Transaction,
    import: &TapeImport,
    drive: &str,
) -> Result<()> {
    drive_progress(tr, import, drive)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    Ok(())
}

pub(super) async fn drive_progress(
    tr: &Transaction,
    import: &TapeImport,
    drive: &str,
) -> Result<Option<TapeImportLoadProgress>> {
    let Some(record) = read_at(tr, import).await? else {
        return Ok(None);
    };
    if record.plan.drive_serial != drive
        || !matches!(
            record.phase,
            TapeImportLoadPhase::Moved
                | TapeImportLoadPhase::LoadIssued
                | TapeImportLoadPhase::Loaded
        )
    {
        return Ok(None);
    }
    require_plan_scope(tr, import, &record.plan).await?;
    Ok(Some(progress(record)))
}

pub(in super::super) async fn require_settled_at(
    tr: &Transaction,
    import: &TapeImport,
) -> Result<()> {
    if read_at(tr, import).await?.is_some_and(|r| {
        (r.phase == TapeImportLoadPhase::Planned && r.drive_unload.is_some())
            || matches!(
                r.phase,
                TapeImportLoadPhase::EvictionIssued
                    | TapeImportLoadPhase::MoveIssued
                    | TapeImportLoadPhase::LoadIssued
            )
    }) {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}
pub(super) async fn end_refresh_at(
    tr: &Transaction,
    import: &TapeImport,
    volume: Uuid,
) -> Result<()> {
    if let Some(record) = read_at(tr, import).await?
        && record.plan.source == record.plan.destination
    {
        crate::managed_catalog::drive_ownership::end_inspection_at(
            tr,
            import.request().namespace(),
            import.serial(),
            &record.plan.drive_serial,
            volume,
        )
        .await?;
    }
    Ok(())
}

pub(in super::super) fn clear_at(tr: &Transaction, import: &TapeImport) {
    tr.clear(&key(import));
}

pub(super) async fn require_loaded_at(
    tr: &Transaction,
    import: &TapeImport,
    owner: u64,
) -> Result<()> {
    let (state, plan) = active_at(tr, import, owner).await?;
    if state["abort"] == true || !plan.is_some_and(|plan| plan.phase == TapeImportLoadPhase::Loaded)
    {
        return Err(CatalogError::Incomplete);
    }
    Ok(())
}

fn require_media_mechanical_actor(import: &TapeImport, phase: TapeImportLoadPhase) -> Result<()> {
    let allowed = match import.actor {
        MediaActor::Library => true,
        MediaActor::Changer(_) => matches!(
            phase,
            TapeImportLoadPhase::MoveIssued
                | TapeImportLoadPhase::Moved
                | TapeImportLoadPhase::EvictionIssued
                | TapeImportLoadPhase::Evicted
        ),
        MediaActor::Drive { .. } => matches!(
            phase,
            TapeImportLoadPhase::LoadIssued | TapeImportLoadPhase::Loaded
        ),
    };
    if !allowed {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

async fn require_idle_destination(
    tr: &Transaction,
    import: &TapeImport,
    plan: &TapeImportLoadPlan,
) -> Result<()> {
    use crate::managed_catalog::drive_ownership::{Phase, current, owner_key};

    let key = owner_key(
        import.request.namespace(),
        import.serial(),
        &plan.drive_serial,
    );
    if !current(tr, &key)
        .await?
        .is_some_and(|drive| drive.phase == Phase::Idle)
    {
        return Err(CatalogError::PoolBusy);
    }
    Ok(())
}

impl ManagedCatalog {
    pub async fn tape_import_load_progress(
        &self,
        import: &TapeImport,
        owner: u64,
    ) -> Result<Option<TapeImportLoadProgress>> {
        let tr = self.db.create_trx()?;
        let (_, record) = active_at(&tr, import, owner).await?;
        if let Some(record) = &record {
            require_plan_scope(&tr, import, &record.plan).await?;
        }
        Ok(record.map(progress))
    }

    /// 固定原驱动器、地址和 home；重建的调用方只能取回同一计划。
    pub async fn prepare_tape_import_load(
        &self,
        import: &TapeImport,
        owner: u64,
        plan: &TapeImportLoadPlan,
    ) -> Result<TapeImportLoadProgress> {
        if matches!(import.actor, MediaActor::Drive { .. }) {
            return Err(CatalogError::OwnerFenced);
        }
        validate_plan(plan)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let (state, saved) = active_at(&tr, import, owner).await?;
                        require_plan_scope(&tr, import, plan).await?;
                        if let Some(saved) = saved {
                            if saved.plan != *plan {
                                return Err(CatalogError::Invalid("原导入机械计划不能改目标"));
                            }
                            return Ok(progress(saved));
                        }
                        let request = import.request();
                        if native_device::loaded_device_task_at(
                            &tr,
                            import.route(),
                            import.serial(),
                            &plan.drive_serial,
                        )
                        .await?
                        .is_some()
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let source = if plan.source != plan.destination {
                            Some(plan.source)
                        } else {
                            plan.home
                        };
                        let storage: Vec<_> = source
                            .into_iter()
                            .chain(plan.eviction.as_ref().map(|e| e.home))
                            .collect();
                        management::shared_ie::require_return_capacity(
                            &tr,
                            request.namespace(),
                            import.serial(),
                            request.logical_library(),
                            &storage,
                        )
                        .await?;
                        if state["abort"] == true {
                            return Err(CatalogError::PoolImporting);
                        }
                        if let Some(original) =
                            selected_pool::original_tape_at(&tr, import.request()).await?
                            && (plan.source != original.source || plan.home != Some(original.home))
                        {
                            return Err(CatalogError::Invalid(
                                "磁带当前位置或 home 与创建池原预约不一致",
                            ));
                        }
                        let record = Record {
                            version: 1,
                            request: import.request().value().clone(),
                            plan: plan.clone(),
                            phase: TapeImportLoadPhase::Planned,
                            attempt: None,
                            drive_unload: None,
                        };
                        if matches!(import.actor, MediaActor::Changer(_)) {
                            eviction::require_original_drive_at(&tr, import, plan).await?;
                        }
                        if let Some(home) = plan.home {
                            native_device::stage_intake_home_at(&tr, import, home).await?;
                        }
                        tr.set(&key(import), &bytes(&record)?);
                        Ok(progress(record))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }

    /// 每次调用的 nonce 在事务重试之间固定，不能由下一次调用或接管复用。
    pub(crate) async fn issue_tape_import_eviction(
        &self,
        import: &TapeImport,
        owner: u64,
    ) -> Result<Option<Uuid>> {
        self.issue_tape_import_command(
            import,
            owner,
            "evict",
            TapeImportLoadPhase::Planned,
            TapeImportLoadPhase::EvictionIssued,
        )
        .await
    }
    pub(crate) async fn issue_tape_import_move(
        &self,
        import: &TapeImport,
        owner: u64,
    ) -> Result<Option<Uuid>> {
        self.issue_tape_import_command(
            import,
            owner,
            "move",
            TapeImportLoadPhase::Planned,
            TapeImportLoadPhase::MoveIssued,
        )
        .await
    }
    pub async fn issue_tape_import_load(&self, import: &TapeImport, owner: u64) -> Result<bool> {
        self.issue_tape_import_command(
            import,
            owner,
            "load",
            TapeImportLoadPhase::Moved,
            TapeImportLoadPhase::LoadIssued,
        )
        .await
        .map(|command| command.is_some())
    }
    async fn issue_tape_import_command(
        &self,
        import: &TapeImport,
        owner: u64,
        command: &str,
        from: TapeImportLoadPhase,
        to: TapeImportLoadPhase,
    ) -> Result<Option<Uuid>> {
        require_media_mechanical_actor(import, to)?;
        let nonce = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let (state, record) = active_at(&tr, import, owner).await?;
                        if state["abort"] == true
                            && (to != TapeImportLoadPhase::EvictionIssued
                                || !matches!(import.actor, MediaActor::Changer(_)))
                        {
                            return Err(CatalogError::PoolImporting);
                        }
                        let mut record = record.ok_or(CatalogError::Incomplete)?;
                        require_plan_scope(&tr, import, &record.plan).await?;
                        if matches!(import.actor, MediaActor::Changer(_))
                            && to == TapeImportLoadPhase::EvictionIssued
                        {
                            eviction::require_unloaded_at(&tr, import, &record).await?;
                        } else if matches!(import.actor, MediaActor::Changer(_)) {
                            require_idle_destination(&tr, import, &record.plan).await?;
                        }
                        if record.phase == to {
                            return Ok(record.attempt.as_ref().and_then(|attempt| {
                                (attempt.nonce == nonce
                                    && attempt.owner == owner
                                    && attempt.command == command)
                                    .then_some(nonce)
                            }));
                        }
                        let phase_matches = if command == "move" && record.plan.eviction.is_some() {
                            record.phase == TapeImportLoadPhase::Evicted
                        } else {
                            record.phase == from
                        };
                        if !phase_matches
                            || (command == "move" && record.plan.source == record.plan.destination)
                            || (command == "evict" && record.plan.eviction.is_none())
                        {
                            return Err(CatalogError::Invalid("原导入机械命令阶段不符"));
                        }
                        logical_libraries::note_mechanical_observation_stale(
                            &tr,
                            import.request().namespace(),
                            import.serial(),
                        );
                        record.phase = to;
                        record.attempt = Some(Attempt {
                            nonce,
                            owner,
                            command: command.into(),
                        });
                        tr.set(&key(import), &bytes(&record)?);
                        Ok(Some(nonce))
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
    pub(crate) async fn require_tape_import_changer_command(
        &self,
        import: &TapeImport,
        owner: u64,
        phase: TapeImportLoadPhase,
        nonce: Uuid,
    ) -> Result<()> {
        let command = match phase {
            TapeImportLoadPhase::EvictionIssued => "evict",
            TapeImportLoadPhase::MoveIssued => "move",
            _ => return Err(CatalogError::OwnerFenced),
        };
        if !matches!(import.actor, MediaActor::Changer(_)) {
            return Err(CatalogError::OwnerFenced);
        }
        let tr = self.db.create_trx()?;
        let (state, record) = active_at(&tr, import, owner).await?;
        let record = record.ok_or(CatalogError::Incomplete)?;
        if record.phase != phase
            || !record.attempt.as_ref().is_some_and(|attempt| {
                attempt.nonce == nonce && attempt.owner == owner && attempt.command == command
            })
        {
            return Err(CatalogError::OwnerFenced);
        }
        require_plan_scope(&tr, import, &record.plan).await?;
        if phase == TapeImportLoadPhase::EvictionIssued {
            eviction::require_unloaded_at(&tr, import, &record).await?;
        } else {
            if state["abort"] == true {
                return Err(CatalogError::PoolImporting);
            }
            require_idle_destination(&tr, import, &record.plan).await?;
        }
        Ok(())
    }

    pub async fn confirm_tape_import_moved(&self, import: &TapeImport, owner: u64) -> Result<()> {
        self.confirm_tape_import_mechanical(import, owner, TapeImportLoadPhase::Moved)
            .await
    }
    pub async fn confirm_tape_import_evicted(&self, import: &TapeImport, owner: u64) -> Result<()> {
        self.confirm_tape_import_mechanical(import, owner, TapeImportLoadPhase::Evicted)
            .await
    }
    pub async fn confirm_tape_import_loaded(&self, import: &TapeImport, owner: u64) -> Result<()> {
        self.confirm_tape_import_mechanical(import, owner, TapeImportLoadPhase::Loaded)
            .await
    }
    async fn confirm_tape_import_mechanical(
        &self,
        import: &TapeImport,
        owner: u64,
        to: TapeImportLoadPhase,
    ) -> Result<()> {
        require_media_mechanical_actor(import, to)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let (_, record) = active_at(&tr, import, owner).await?;
                        let mut record = record.ok_or(CatalogError::Incomplete)?;
                        if record.phase == to {
                            return Ok(());
                        }
                        let allowed = match to {
                            TapeImportLoadPhase::Evicted => {
                                record.phase == TapeImportLoadPhase::EvictionIssued
                            }
                            TapeImportLoadPhase::Moved => {
                                record.phase == TapeImportLoadPhase::MoveIssued
                                    || (record.phase == TapeImportLoadPhase::Planned
                                        && record.plan.source == record.plan.destination)
                            }
                            TapeImportLoadPhase::Loaded => matches!(
                                record.phase,
                                TapeImportLoadPhase::Moved | TapeImportLoadPhase::LoadIssued
                            ),
                            _ => false,
                        };
                        if !allowed {
                            return Err(CatalogError::Invalid("原导入机械完成阶段不符"));
                        }
                        record.phase = to;
                        let encoded = bytes(&record)?;
                        if matches!(import.actor, MediaActor::Changer(_))
                            && to == TapeImportLoadPhase::Evicted
                        {
                            eviction::confirm_return_at(&tr, import, &record).await?;
                        }
                        tr.set(&key(import), &encoded);
                        if to == TapeImportLoadPhase::Loaded
                            && matches!(import.actor, MediaActor::Drive { .. })
                            && selected_pool::original_tape_at(&tr, import.request())
                                .await?
                                .is_none()
                        {
                            native_device::register_loaded_import_at(
                                &tr,
                                import,
                                &record.plan.drive_serial,
                            )
                            .await?;
                        }
                        Ok(())
                    }
                    .await
                    .map_err(notifications::atomic_error),
                )
            })
            .await?
    }
}

mod uuid_text {
    use serde::{Deserialize, Deserializer, Serializer};
    use uuid::Uuid;

    pub fn serialize<S: Serializer>(
        value: &Uuid,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Uuid, D::Error> {
        let text = String::deserialize(deserializer)?;
        Uuid::parse_str(&text)
            .ok()
            .filter(|id| !id.is_nil() && id.to_string() == text)
            .ok_or_else(|| serde::de::Error::custom("目标 UUID 不规范"))
    }
}
