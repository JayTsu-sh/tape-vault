//! Authoritative FDB registry for managed physical libraries and online
//! current onboarding records.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::*;

const SCHEMA_VERSION: u8 = 2;
const CERT_LIMIT: usize = 16_384;
const ONBOARD_FROZEN_INDEX: u64 = 1;
const ONBOARD_INITIAL_OWNER_EPOCH: u64 = 2;
const MAX_REASON_LEN: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedPhysicalLibrary {
    /// 首次准入确认的标准 INQUIRY 厂商和型号，按完整设备序列号索引。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub device_models: BTreeMap<String, (String, String)>,
    pub changer_serial: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
    pub namespace: Uuid,
    pub created_at_millis: u64,
}

impl ManagedPhysicalLibrary {
    pub(crate) fn has_complete_models(&self) -> bool {
        complete_models(
            std::iter::once(&self.changer_serial).chain(&self.drive_serials),
            &self.device_models,
        )
    }
    pub fn to_library_config(&self) -> crate::daemon::multilib::LibraryConfig {
        crate::daemon::multilib::LibraryConfig {
            changer_serial: self.changer_serial.clone(),
            changer_target_port: self.changer_target_port.clone(),
            drive_serials: self.drive_serials.clone(),
        }
    }

    pub fn device_serials(&self) -> Vec<String> {
        let mut devices = self.drive_serials.clone();
        devices.push(self.changer_serial.clone());
        devices.sort();
        devices
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryOnboardPhase {
    Onboarding,
    Blocked,
    Online,
}

impl LibraryOnboardPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Onboarding => "onboarding",
            Self::Blocked => "blocked",
            Self::Online => "online",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryOnboardRecord {
    pub changer_serial: String,
    pub namespace: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changer_target_port: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_changer_target_port: Option<String>,
    pub drive_serials: Vec<String>,
    pub phase: LibraryOnboardPhase,
    pub auto_resume: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_at_millis: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryOnboardInput {
    pub changer_serial: String,
    pub namespace: Uuid,
    pub name: Option<String>,
    pub changer_target_port: Option<String>,
    pub requested_changer_target_port: Option<String>,
    pub auto_resume: Option<bool>,
    pub drive_serials: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LibraryOnboardOutcome {
    Admitted {
        library: ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
        record: LibraryOnboardRecord,
    },
    Resumed {
        library: ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
        record: LibraryOnboardRecord,
    },
    Existing {
        library: ManagedPhysicalLibrary,
        route: ActiveLibraryRoute,
        record: LibraryOnboardRecord,
    },
    Conflict(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedOnboardInput {
    changer_serial: String,
    namespace: Uuid,
    name: Option<String>,
    changer_target_port: Option<String>,
    requested_changer_target_port: Option<String>,
    auto_resume: Option<bool>,
    drive_serials: Vec<String>,
    devices: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredLibrary {
    version: u8,
    #[serde(flatten)]
    library: ManagedPhysicalLibrary,
}

#[derive(Serialize, Deserialize)]
struct StoredOnboardRecord {
    version: u8,
    #[serde(flatten)]
    record: LibraryOnboardRecord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OnboardCheck {
    pub id: Uuid,
    pub changer: DeviceClaim,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OnboardCheckStart {
    Started,
    AlreadyOnline,
    WaitingToResume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OnboardDriveProof {
    check: Uuid,
    claim: DeviceClaim,
}

pub(crate) const ONBOARD_CHECK_WINDOW: std::time::Duration = std::time::Duration::from_millis(750);
pub(crate) const ONBOARD_PROOF_TIMEOUT: &str =
    "onboard_proof_timeout: 多轮核验未在许可内收齐设备证明";

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn library_prefix() -> Vec<u8> {
    let mut out = key(LIBRARY_REGISTRY_KIND);
    out.extend_from_slice(b"L/");
    out
}

pub(super) fn library_key(changer_serial: &str) -> Vec<u8> {
    let mut out = library_prefix();
    append_component(&mut out, changer_serial.as_bytes());
    out
}

// Keep this generation marker when a catalog is removed. A prepared request
// for an empty serial must not cross an intervening registration and removal.
fn library_generation_key(serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_REGISTRY_KIND);
    out.extend_from_slice(b"G/");
    append_component(&mut out, serial.as_bytes());
    out
}

async fn library_generation_at(tr: &Transaction, serial: &str) -> Result<Option<Uuid>> {
    tr.get(&library_generation_key(serial), false)
        .await?
        .as_deref()
        .map(|raw| {
            Uuid::from_slice(raw)
                .ok()
                .filter(|id| !id.is_nil())
                .ok_or(CatalogError::Corrupt("受管带库登记代次无效"))
        })
        .transpose()
}

fn device_owner_key(device_serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_REGISTRY_KIND);
    out.extend_from_slice(b"D/");
    append_component(&mut out, device_serial.as_bytes());
    out
}

fn onboard_record_key(changer_serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"A/");
    append_component(&mut out, changer_serial.as_bytes());
    out
}

fn onboard_fc_switch_key(serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"FCP/");
    append_component(&mut out, serial.as_bytes());
    out
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
enum OnboardFcSwitch {
    Preparing {
        token: Uuid,
        revision: u64,
        previous_index: Option<u64>,
    },
    AwaitingRaft(u64),
    Active {
        revision: u64,
        index: u64,
    },
}

async fn onboard_fc_switch_at(tr: &Transaction, serial: &str) -> Result<Option<OnboardFcSwitch>> {
    read_onboard_proof(tr, &onboard_fc_switch_key(serial)).await
}

pub(super) async fn require_onboard_changer_round_at(
    tr: &Transaction,
    serial: &str,
    claim: DeviceClaim,
) -> Result<()> {
    match onboard_fc_switch_at(tr, serial).await? {
        None => Ok(()),
        Some(OnboardFcSwitch::Active { index, .. }) if claim.round > index => Ok(()),
        _ => Err(CatalogError::OwnerFenced),
    }
}

fn onboard_retry_key(serial: &str, device: Option<&str>) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"T/");
    append_component(&mut out, serial.as_bytes());
    if let Some(device) = device {
        append_component(&mut out, device.as_bytes());
    }
    out
}

fn clear_onboard_retries(tr: &Transaction, serial: &str) {
    let prefix = onboard_retry_key(serial, None);
    tr.clear_range(&prefix, &prefix_end(&prefix));
}

#[derive(Serialize, Deserialize)]
struct OnboardRetry {
    delay_millis: u64,
    not_before_millis: u64,
}

const ONBOARD_RETRY_BASE_MILLIS: u64 = 500;
const ONBOARD_RETRY_MAX_MILLIS: u64 = 8_000;

async fn may_advance_onboard_at(tr: &Transaction, record: &LibraryOnboardRecord) -> Result<bool> {
    if record.phase != LibraryOnboardPhase::Blocked {
        return Ok(true);
    }
    if !record.auto_resume {
        return Ok(false);
    }
    let retry: Option<OnboardRetry> =
        read_onboard_proof(tr, &onboard_retry_key(&record.changer_serial, None)).await?;
    // Previously created current records have no retry row. The next failure
    // establishes a durable delay for those records too.
    Ok(retry.is_none_or(|retry| retry.not_before_millis <= now_millis()))
}

pub(super) async fn require_onboard_advance_at(tr: &Transaction, serial: &str) -> Result<()> {
    if let Some(record) = pending_onboard_at(tr, serial).await?
        && !may_advance_onboard_at(tr, &record).await?
    {
        return Err(CatalogError::OnboardPaused);
    }
    Ok(())
}

pub(super) async fn require_device_onboard_advance_at(
    tr: &Transaction,
    serial: &str,
    device: &str,
) -> Result<()> {
    let Some(record) = pending_onboard_at(tr, serial).await? else {
        return Ok(());
    };
    if !may_advance_onboard_device_at(tr, &record, device).await? {
        return Err(CatalogError::OnboardPaused);
    }
    Ok(())
}

async fn may_advance_onboard_device_at(
    tr: &Transaction,
    record: &LibraryOnboardRecord,
    device: &str,
) -> Result<bool> {
    if !may_advance_onboard_at(tr, record).await?
        || matches!(
            onboard_fc_switch_at(tr, &record.changer_serial).await?,
            Some(OnboardFcSwitch::Preparing { .. } | OnboardFcSwitch::AwaitingRaft(_))
        )
    {
        return Ok(false);
    }
    let retry: Option<OnboardRetry> =
        read_onboard_proof(tr, &onboard_retry_key(&record.changer_serial, Some(device))).await?;
    Ok(retry.is_none_or(|retry| retry.not_before_millis <= now_millis()))
}

async fn defer_onboard_retry_at(
    tr: &Transaction,
    serial: &str,
    device: Option<&str>,
    now: u64,
) -> Result<()> {
    let key = onboard_retry_key(serial, device);
    let previous: Option<OnboardRetry> = read_onboard_proof(tr, &key).await?;
    if previous
        .as_ref()
        .is_some_and(|retry| retry.not_before_millis > now)
    {
        return Ok(());
    }
    let delay_millis = previous.map_or(ONBOARD_RETRY_BASE_MILLIS, |retry| {
        retry
            .delay_millis
            .saturating_mul(2)
            .min(ONBOARD_RETRY_MAX_MILLIS)
    });
    let retry = OnboardRetry {
        delay_millis,
        not_before_millis: now.saturating_add(delay_millis),
    };
    tr.set(&key, &serde_json::to_vec(&retry).unwrap());
    Ok(())
}

fn onboard_check_key(serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"C/");
    append_component(&mut out, serial.as_bytes());
    out
}

fn onboard_raft_registration_key(namespace: Uuid) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"R/");
    out.extend_from_slice(namespace.as_bytes());
    out
}

fn onboard_drive_proof_key(serial: &str, drive: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"P/");
    append_component(&mut out, serial.as_bytes());
    append_component(&mut out, drive.as_bytes());
    out
}

async fn read_onboard_proof<T: serde::de::DeserializeOwned>(
    tr: &Transaction,
    key: &[u8],
) -> Result<Option<T>> {
    decode_onboard_proof(tr.get(key, false).await?)
}

async fn onboard_by_serial_at(
    tr: &Transaction,
    serial: &str,
) -> Result<Option<LibraryOnboardRecord>> {
    let Some(raw) = tr.get(&onboard_record_key(serial), false).await? else {
        if tr.get(&library_key(serial), false).await?.is_some() {
            return Err(CatalogError::Corrupt(
                "受管带库缺少当前纳管记录，无法确认首次上线",
            ));
        }
        return Ok(None);
    };
    Ok(Some(decode_record_for_serial(serial, &raw)?))
}

fn decode_record_for_serial(serial: &str, raw: &[u8]) -> Result<LibraryOnboardRecord> {
    let record = decode_onboard_record(raw)?;
    if record.changer_serial != serial {
        return Err(CatalogError::Corrupt("纳管记录与机械手序列号不符"));
    }
    Ok(record)
}

const ONBOARD_READ_BATCH_SIZE: usize = 64;

async fn first_pending_onboard_in_snapshot<Read, Bytes>(
    serials: &[&str],
    start_read: impl Fn(Vec<u8>) -> Read,
) -> Result<Option<LibraryOnboardRecord>>
where
    Read: std::future::Future<Output = Result<Option<Bytes>>>,
    Bytes: AsRef<[u8]>,
{
    for page in serials.chunks(ONBOARD_READ_BATCH_SIZE) {
        // Transaction::get starts network I/O immediately. Issue each group
        // before awaiting in input order, using one conflict-tracked snapshot.
        let reads: Vec<_> = page
            .iter()
            .map(|serial| start_read(onboard_record_key(serial)))
            .collect();
        for (&serial, read) in page.iter().zip(reads) {
            let Some(raw) = read.await? else {
                if start_read(library_key(serial)).await?.is_some() {
                    return Err(CatalogError::Corrupt(
                        "受管带库缺少当前纳管记录，无法确认首次上线",
                    ));
                }
                continue;
            };
            let record = decode_record_for_serial(serial, raw.as_ref())?;
            if record.phase != LibraryOnboardPhase::Online {
                return Ok(Some(record));
            }
        }
    }
    Ok(None)
}

async fn pending_registration_intents<Read, Bytes>(
    libraries: &[ManagedPhysicalLibrary],
    start_read: impl Fn(Vec<u8>) -> Read,
) -> Result<Vec<(crate::daemon::multilib::LibraryConfig, u64)>>
where
    Read: std::future::Future<Output = Result<Option<Bytes>>>,
    Bytes: AsRef<[u8]>,
{
    let receipts: Vec<_> = libraries
        .iter()
        .map(|library| start_read(onboard_raft_registration_key(library.namespace)))
        .collect();
    let mut checks = Vec::new();
    for (library, receipt) in libraries.iter().zip(receipts) {
        if !library.has_complete_models() {
            continue;
        }
        if receipt.await?.as_ref().map(AsRef::as_ref) == Some(library.namespace.as_bytes()) {
            continue;
        }
        let serial = &library.changer_serial;
        checks.push((
            library,
            start_read(onboard_fc_switch_key(serial)),
            start_read(onboard_record_key(serial)),
        ));
    }

    let mut decisions = Vec::new();
    for (library, switch, record) in checks {
        let serial = &library.changer_serial;
        let (revision, retry) = match decode_onboard_proof(switch.await?)? {
            Some(OnboardFcSwitch::AwaitingRaft(revision)) => (revision, None),
            None => {
                let raw = record.await?.ok_or(CatalogError::Corrupt(
                    "受管带库缺少当前纳管记录，无法确认首次上线",
                ))?;
                let record = decode_record_for_serial(serial, raw.as_ref())?;
                let retry = if record.phase == LibraryOnboardPhase::Blocked {
                    if !record.auto_resume {
                        continue;
                    }
                    Some(start_read(onboard_retry_key(serial, None)))
                } else {
                    None
                };
                (0, retry)
            }
            _ => continue,
        };
        decisions.push((library, revision, retry));
    }

    let mut pending = Vec::new();
    for (library, revision, retry) in decisions {
        if let Some(retry) = retry {
            let retry: Option<OnboardRetry> = decode_onboard_proof(retry.await?)?;
            if retry.is_some_and(|retry| retry.not_before_millis > now_millis()) {
                continue;
            }
        }
        pending.push((library.to_library_config(), revision));
    }
    Ok(pending)
}

fn decode_onboard_proof<T: serde::de::DeserializeOwned>(
    raw: Option<impl AsRef<[u8]>>,
) -> Result<Option<T>> {
    raw.map(|raw| {
        serde_json::from_slice(raw.as_ref())
            .map_err(|_| CatalogError::Corrupt("带库纳管就绪证明损坏"))
    })
    .transpose()
}

pub(super) async fn pending_onboard_at(
    tr: &Transaction,
    serial: &str,
) -> Result<Option<LibraryOnboardRecord>> {
    Ok(onboard_by_serial_at(tr, serial)
        .await?
        .filter(|record| record.phase != LibraryOnboardPhase::Online))
}

async fn onboard_scope_conflict<Point, Scan, Bytes>(
    input: &NormalizedOnboardInput,
    start_point: impl Fn(Vec<u8>) -> Point,
    start_scan: impl Fn(Vec<u8>) -> Scan,
) -> Result<Option<String>>
where
    Point: std::future::Future<Output = Result<Option<Bytes>>>,
    Scan: std::future::Future<Output = Result<bool>>,
    Bytes: AsRef<[u8]>,
{
    for devices in input.devices.chunks(ONBOARD_READ_BATCH_SIZE) {
        // FoundationDB starts the reads on creation, while awaiting in the
        // canonical device order keeps overlap diagnostics deterministic.
        let owners: Vec<_> = devices
            .iter()
            .map(|device| start_point(device_owner_key(device)))
            .collect();
        for (device, owner) in devices.iter().zip(owners) {
            if let Some(owner) = owner.await? {
                let owner = String::from_utf8_lossy(owner.as_ref());
                return Ok(Some(format!("设备 {device} 已归属物理带库 {owner}")));
            }
        }
    }

    if start_point(namespace_key(input.namespace)).await?.is_some() {
        return Ok(Some("目标 namespace 已被占用".into()));
    }
    for kinds in cleanup::NAMESPACE_ROWS.chunks(ONBOARD_READ_BATCH_SIZE) {
        let prefixes: Vec<_> = kinds
            .iter()
            .map(|&kind| {
                let mut prefix = key(kind);
                prefix.extend_from_slice(input.namespace.as_bytes());
                start_scan(prefix)
            })
            .collect();
        for first in prefixes {
            if first.await? {
                return Ok(Some("目标 namespace 存在未清除的目录记录".into()));
            }
        }
    }
    Ok(None)
}

async fn onboard_conflict_at(
    tr: &Transaction,
    input: &NormalizedOnboardInput,
) -> Result<Option<String>> {
    onboard_scope_conflict(
        input,
        |key| {
            let read = tr.get(&key, false);
            async move { Ok(read.await?) }
        },
        |prefix| requests::prefix_has_rows(tr, &prefix),
    )
    .await
}

fn validate_library_name(name: Option<&str>) -> Result<Option<String>> {
    let Some(name) = name else {
        return Ok(None);
    };
    crate::library::validate_onboard_name(name).map_err(CatalogError::Invalid)?;
    Ok(Some(name.to_owned()))
}

pub(crate) fn validate_onboard_serial(serial: &str) -> Result<()> {
    control::validate_physical_serial(serial)
}

pub(crate) fn validate_onboard_scope(changer: &str, drives: &[String]) -> Result<()> {
    crate::library::validate_onboard_scope(changer, drives).map_err(CatalogError::Invalid)
}

fn validate_onboard_input(input: LibraryOnboardInput) -> Result<NormalizedOnboardInput> {
    if input.namespace.is_nil() {
        return Err(CatalogError::Invalid("纳管 namespace UUID 不能为 nil"));
    }
    validate_onboard_scope(&input.changer_serial, &input.drive_serials)?;
    let name = validate_library_name(input.name.as_deref())?;
    let changer_target_port = input
        .changer_target_port
        .as_deref()
        .map(|port| {
            crate::scsi::inquiry::normalize_fc_target_port(port)
                .map_err(|_| CatalogError::Invalid("changer_target_port 必须是有效的 FC WWPN"))
        })
        .transpose()?;
    let requested_changer_target_port = input
        .requested_changer_target_port
        .as_deref()
        .map(|port| {
            crate::scsi::inquiry::normalize_fc_target_port(port)
                .map_err(|_| CatalogError::Invalid("changer_target_port 必须是有效的 FC WWPN"))
        })
        .transpose()?;
    let mut drive_serials = input.drive_serials;
    drive_serials.sort();
    let mut devices = drive_serials.clone();
    devices.push(input.changer_serial.clone());
    devices.sort();
    Ok(NormalizedOnboardInput {
        changer_serial: input.changer_serial,
        namespace: input.namespace,
        name,
        changer_target_port,
        requested_changer_target_port,
        auto_resume: input.auto_resume,
        drive_serials,
        devices,
    })
}

fn matches_record(input: &NormalizedOnboardInput, record: &LibraryOnboardRecord) -> bool {
    record.matches_options(
        input.name.as_deref(),
        input.requested_changer_target_port.as_deref(),
        input.auto_resume,
    )
}

impl LibraryOnboardRecord {
    pub(crate) fn matches_options(
        &self,
        name: Option<&str>,
        requested_port: Option<&str>,
        auto_resume: Option<bool>,
    ) -> bool {
        name.is_none_or(|name| self.name.as_deref() == Some(name))
            && requested_port
                .is_none_or(|port| self.requested_changer_target_port.as_deref() == Some(port))
            && auto_resume.is_none_or(|auto| self.auto_resume == auto)
    }
}

fn encode_library(library: &ManagedPhysicalLibrary) -> Vec<u8> {
    serde_json::to_vec(&StoredLibrary {
        version: SCHEMA_VERSION,
        library: library.clone(),
    })
    .expect("managed physical library encodes")
}

fn complete_models<'a>(
    devices: impl Iterator<Item = &'a String>,
    models: &BTreeMap<String, (String, String)>,
) -> bool {
    let mut count = 0;
    for serial in devices {
        if !models.get(serial).is_some_and(|(vendor, product)| {
            !vendor.trim().is_empty() && !product.trim().is_empty()
        }) {
            return false;
        }
        count += 1;
    }
    models.len() == count
}

pub(super) fn decode_library(bytes: &[u8]) -> Result<ManagedPhysicalLibrary> {
    let library = decode_library_scope(bytes)?;
    if !library.has_complete_models() {
        return Err(CatalogError::Incomplete);
    }
    Ok(library)
}

// An incomplete registration still owns its serials. It cannot run actors
// or register with Raft, and must not prevent other libraries from starting.
fn decode_library_scope(bytes: &[u8]) -> Result<ManagedPhysicalLibrary> {
    let stored: StoredLibrary =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("受管物理带库记录损坏"))?;
    if stored.version != SCHEMA_VERSION || stored.library.namespace.is_nil() {
        return Err(CatalogError::Corrupt("受管物理带库记录版本或内容无效"));
    }
    control::validate_physical_serial(&stored.library.changer_serial)
        .map_err(|_| CatalogError::Corrupt("受管物理带库序列号无效"))?;
    if stored.library.drive_serials.is_empty()
        || !stored
            .library
            .drive_serials
            .windows(2)
            .all(|pair| pair[0] < pair[1])
    {
        return Err(CatalogError::Corrupt("受管物理带库驱动器清单无效"));
    }
    Ok(stored.library)
}

fn encode_onboard_record(record: &LibraryOnboardRecord) -> Vec<u8> {
    serde_json::to_vec(&StoredOnboardRecord {
        version: SCHEMA_VERSION,
        record: record.clone(),
    })
    .expect("library onboard record encodes")
}

fn decode_onboard_record(bytes: &[u8]) -> Result<LibraryOnboardRecord> {
    let stored: StoredOnboardRecord =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("带库纳管记录损坏"))?;
    if stored.version != SCHEMA_VERSION || stored.record.namespace.is_nil() {
        return Err(CatalogError::Corrupt("带库纳管记录版本或身份无效"));
    }
    Ok(stored.record)
}

fn encode_onboard_certificate(
    namespace: Uuid,
    changer_serial: &str,
    devices: &[String],
) -> Vec<u8> {
    let value = json!({
        "version": SCHEMA_VERSION,
        "namespace": namespace.to_string(),
        "changer_serial": changer_serial,
        "devices": devices,
    });
    [b"O".as_slice(), value.to_string().as_bytes()].concat()
}

fn decode_onboard_certificate(bytes: &[u8]) -> Result<(Uuid, String, Vec<String>)> {
    if bytes.len() > CERT_LIMIT {
        return Err(CatalogError::Corrupt("在线纳管激活证明过大"));
    }
    let body = bytes
        .strip_prefix(b"O")
        .ok_or(CatalogError::Corrupt("在线纳管激活证明类型"))?;
    let value: Value =
        serde_json::from_slice(body).map_err(|_| CatalogError::Corrupt("在线纳管激活证明编码"))?;
    if value["version"] != SCHEMA_VERSION || value.to_string().as_bytes() != body {
        return Err(CatalogError::Corrupt("在线纳管激活证明格式"));
    }
    let namespace = value["namespace"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|id| !id.is_nil())
        .ok_or(CatalogError::Corrupt("在线纳管命名空间无效"))?;
    let serial = value["changer_serial"]
        .as_str()
        .ok_or(CatalogError::Corrupt("在线纳管带库序列号缺失"))?;
    control::validate_physical_serial(serial)
        .map_err(|_| CatalogError::Corrupt("在线纳管带库序列号无效"))?;
    let devices: Vec<String> = serde_json::from_value(value["devices"].clone())
        .map_err(|_| CatalogError::Corrupt("在线纳管设备范围无效"))?;
    if !(2..=65).contains(&devices.len())
        || !devices.windows(2).all(|pair| pair[0] < pair[1])
        || !devices.iter().any(|device| device == serial)
    {
        return Err(CatalogError::Corrupt("在线纳管设备范围不完整"));
    }
    for device in &devices {
        control::validate_physical_serial(device)
            .map_err(|_| CatalogError::Corrupt("在线纳管设备序列号无效"))?;
    }
    Ok((namespace, serial.to_owned(), devices))
}

pub(super) fn onboard_device_certificate(
    certificate: &[u8],
    ns: Uuid,
    serial: &str,
    devices: &[String],
) -> Result<()> {
    let (cert_ns, cert_serial, cert_devices) = decode_onboard_certificate(certificate)?;
    if cert_ns != ns || cert_serial != serial || cert_devices != devices {
        return Err(CatalogError::Corrupt("在线纳管逐驱激活设备与证明不符"));
    }
    Ok(())
}

pub(super) async fn has_managed_library_at(tr: &Transaction, serial: &str) -> Result<bool> {
    Ok(tr.get(&library_key(serial), false).await?.is_some())
}

/// Publish only for the changer's current check and its full, matching drive set.
async fn try_complete_onboarding_at(
    tr: &Transaction,
    serial: &str,
    check: OnboardCheck,
    deadline: std::time::Instant,
) -> Result<bool> {
    let Some(current) = pending_onboard_at(tr, serial).await? else {
        return Ok(true);
    };
    if !may_advance_onboard_at(tr, &current).await? {
        return Ok(false);
    }
    require_onboard_changer_round_at(tr, serial, check.changer).await?;
    if tr
        .get(&onboard_raft_registration_key(current.namespace), false)
        .await?
        .as_deref()
        != Some(current.namespace.as_bytes().as_slice())
    {
        return Ok(false);
    }
    if read_onboard_proof::<OnboardCheck>(tr, &onboard_check_key(serial)).await? != Some(check) {
        return Ok(false);
    }
    let ns = current.namespace;
    if drive_ownership::recall::inventory_changer_at(tr, ns, serial).await? != Some(check.changer) {
        return Ok(false);
    }
    let Some((observed_drives, observed_at)) =
        control::library_observations::changer_inventory_scope_at(tr, ns, serial, check.changer)
            .await?
    else {
        return Ok(false);
    };
    if !observed_drives.keys().eq(current.drive_serials.iter())
        || control::logical_libraries::inventory_mechanically_stale_at(tr, ns, serial, observed_at)
            .await?
        || control::library_observations::inventory_monitor_at(tr, ns, serial)
            .await?
            .as_ref()
            .is_some_and(|monitor| {
                control::library_observations::inventory_monitor_failed(
                    monitor,
                    check.changer.round,
                    observed_at,
                )
            })
    {
        return Ok(false);
    }

    // FoundationDB starts each point read when get() is called. Queue both
    // key sets before awaiting any result, using the same conflict-tracked transaction.
    let reads: Vec<_> = current
        .drive_serials
        .iter()
        .map(|drive| {
            (
                tr.get(&drive_ownership::owner_key(ns, serial, drive), false),
                tr.get(&onboard_drive_proof_key(serial, drive), false),
            )
        })
        .collect();
    for ((_, occupied), (owner, proof)) in observed_drives.into_iter().zip(reads) {
        let Some(record) = drive_ownership::decode_owner(owner.await?.as_deref())? else {
            return Ok(false);
        };
        let proof: Option<OnboardDriveProof> = proof
            .await?
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()
            .map_err(|_| CatalogError::Corrupt("带库纳管就绪证明损坏"))?;
        let ready = match record.phase {
            drive_ownership::Phase::Idle => !occupied,
            drive_ownership::Phase::UnassignedLoaded => occupied,
            drive_ownership::Phase::Reading { .. } => true,
            _ => false,
        };
        if !ready
            || proof
                != Some(OnboardDriveProof {
                    check: check.id,
                    claim: record.claim,
                })
        {
            return Ok(false);
        }
    }
    if deadline <= std::time::Instant::now() || !inventory_observation_is_fresh(observed_at) {
        return Ok(false);
    }
    let updated =
        transition_onboard_record(current, LibraryOnboardPhase::Online, None, now_millis())?;
    tr.clear(&drive_ownership::onboard_changer_pr_receipt_key(ns, serial));
    tr.set(
        &onboard_record_key(serial),
        &encode_onboard_record(&updated),
    );
    tr.clear(&onboard_check_key(serial));
    clear_onboard_retries(tr, serial);
    for drive in &updated.drive_serials {
        tr.clear(&onboard_drive_proof_key(serial, drive));
    }
    Ok(true)
}

pub(super) async fn active_context(
    tr: &Transaction,
    serial: &str,
    active: ActiveLibraryRoute,
    certificate: &[u8],
) -> Result<u64> {
    let (namespace, cert_serial, _) = decode_onboard_certificate(certificate)?;
    let invalid = || CatalogError::Corrupt("在线纳管激活证明或根记录不一致");
    if cert_serial != serial
        || active.route.namespace != namespace
        || active.route.revision != 1
        || active.frozen_index != ONBOARD_FROZEN_INDEX
        || active.initial_owner_epoch != ONBOARD_INITIAL_OWNER_EPOCH
        || Sha256::digest(certificate)[..] != active.certificate_sha256
    {
        return Err(invalid());
    }
    let route_key = routing::route_key(serial);
    let namespace_key = namespace_key(namespace);
    let managed_key = control::managed_key(namespace);
    let library_key_ns = control::library_key(namespace, serial);
    let root_key = node_key(namespace, Uuid::nil());
    let owner_key = owner_key(serial);
    let (route, state, managed, library, root, layout, epoch) = tokio::join!(
        tr.get(&route_key, false),
        tr.get(&namespace_key, false),
        tr.get(&managed_key, false),
        tr.get(&library_key_ns, false),
        tr.get(&root_key, false),
        control::require_managed_layout(tr, namespace),
        tr.get(&owner_key, false),
    );
    let root_bytes = encode_node(&Node {
        kind: NodeKind::Directory,
        directory_version: Some(1),
        parent: Uuid::nil(),
        name: vec![],
        attributes: None,
    });
    if route?.as_deref() != Some(routing::encode_route(active.route).as_slice())
        || state?.as_deref() != Some(&[NamespaceState::Active as u8])
        || managed?.as_deref() != Some(&[])
        || library?.as_deref() != Some(&[])
        || root?.as_deref() != Some(root_bytes.as_slice())
    {
        return Err(invalid());
    }
    layout?;
    let epoch = epoch?.ok_or(CatalogError::Incomplete)?;
    if epoch.len() != 8 {
        return Err(CatalogError::Corrupt("owner epoch 编码无效"));
    }
    let epoch = read_u64(&epoch);
    if epoch < active.initial_owner_epoch {
        return Err(invalid());
    }
    Ok(epoch)
}

#[derive(Clone, Copy)]
enum AbsenceAuthority<'a> {
    Device(&'a AtomicBool),
    FcProbe(Uuid),
}

fn next_onboard_update(current: &LibraryOnboardRecord, now: u64) -> u64 {
    // Distinguish resumed attempts even when their timestamps share a
    // millisecond or the HTTP request is served by a different node.
    now.max(current.updated_at_millis.saturating_add(1))
}

fn transition_onboard_record(
    mut current: LibraryOnboardRecord,
    target: LibraryOnboardPhase,
    reason: Option<String>,
    updated_at_millis: u64,
) -> Result<LibraryOnboardRecord> {
    let updated_at_millis = next_onboard_update(&current, updated_at_millis);
    match (current.phase, target) {
        (LibraryOnboardPhase::Online, LibraryOnboardPhase::Online) => Ok(current),
        (LibraryOnboardPhase::Online, _) => {
            Err(CatalogError::Invalid("已上线带库的纳管记录不得回退状态"))
        }
        (
            LibraryOnboardPhase::Onboarding | LibraryOnboardPhase::Blocked,
            LibraryOnboardPhase::Online,
        ) => {
            current.phase = LibraryOnboardPhase::Online;
            current.reason = None;
            current.updated_at_millis = updated_at_millis;
            Ok(current)
        }
        (LibraryOnboardPhase::Onboarding, LibraryOnboardPhase::Blocked)
        | (LibraryOnboardPhase::Blocked, LibraryOnboardPhase::Blocked) => {
            let reason = reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or(CatalogError::Invalid("blocked 状态必须记录阻塞原因"))?;
            let truncated: String = reason.chars().take(MAX_REASON_LEN).collect();
            current.phase = LibraryOnboardPhase::Blocked;
            current.reason = Some(truncated);
            current.updated_at_millis = updated_at_millis;
            Ok(current)
        }
        (LibraryOnboardPhase::Blocked, LibraryOnboardPhase::Onboarding) => {
            current.phase = LibraryOnboardPhase::Onboarding;
            current.reason = None;
            current.updated_at_millis = updated_at_millis;
            Ok(current)
        }
        (LibraryOnboardPhase::Onboarding, LibraryOnboardPhase::Onboarding) => Ok(current),
    }
}

impl ManagedCatalog {
    /// Freeze the original onboarding dispatch transactions before collecting
    /// PR read-back. All already authorized PR OUTs retain their journal rows.
    pub(crate) async fn start_onboard_fc_switch(
        &self,
        basis: &LibraryOnboardRecord,
        observation_active: Option<&AtomicBool>,
    ) -> Result<Uuid> {
        let serial = &basis.changer_serial;
        let token = Uuid::new_v4();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let current = pending_onboard_at(&tr, serial)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        if current != *basis
                            || current.changer_target_port.is_none()
                            || !may_advance_onboard_at(&tr, &current).await?
                        {
                            return Err(CatalogError::OnboardPaused);
                        }
                        if control::management::handoff::read_at(
                            &tr,
                            current.namespace,
                            serial,
                            None,
                        )
                        .await?
                        .is_some()
                        {
                            return Err(CatalogError::PoolBusy);
                        }
                        let key = onboard_fc_switch_key(serial);
                        let stage = onboard_fc_switch_at(&tr, serial).await?;
                        if observation_active.is_some_and(|active| !active.load(Ordering::Acquire))
                        {
                            return Err(CatalogError::OnboardPaused);
                        }
                        let (revision, previous_index) = match stage {
                            Some(OnboardFcSwitch::Preparing { token, .. }) => return Ok(token),
                            Some(OnboardFcSwitch::AwaitingRaft(_)) => {
                                return Err(CatalogError::OnboardPaused);
                            }
                            Some(OnboardFcSwitch::Active { revision, index }) => (
                                revision
                                    .checked_add(1)
                                    .ok_or(CatalogError::Corrupt("FC 切换代次溢出"))?,
                                Some(index),
                            ),
                            None => (1, None),
                        };
                        drive_ownership::require_drive_fences_settled_for_onboard_switch(
                            &tr,
                            current.namespace,
                            serial,
                            &current.drive_serials,
                        )
                        .await?;
                        if observation_active.is_some_and(|active| !active.load(Ordering::Acquire))
                        {
                            return Err(CatalogError::OnboardPaused);
                        }
                        tr.set(
                            &key,
                            &serde_json::to_vec(&OnboardFcSwitch::Preparing {
                                token,
                                revision,
                                previous_index,
                            })
                            .unwrap(),
                        );
                        tr.clear(&onboard_check_key(serial));
                        Ok(token)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn onboard_fc_switch_record(
        &self,
        serial: &str,
        token: Uuid,
    ) -> Result<Option<LibraryOnboardRecord>> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let Some(record) = pending_onboard_at(&tr, serial).await? else {
            return Ok(None);
        };
        if matches!(
            onboard_fc_switch_at(&tr, serial).await?,
            Some(OnboardFcSwitch::Preparing { token: saved, .. }) if saved == token
        ) && may_advance_onboard_at(&tr, &record).await?
        {
            Ok(Some(record))
        } else {
            Ok(None)
        }
    }

    pub(crate) async fn cancel_onboard_fc_switch(
        &self,
        basis: &LibraryOnboardRecord,
        token: Uuid,
        pr: &BTreeMap<String, crate::scsi::reservation::PrRegistrationEvidence>,
        original_pr: Option<&crate::scsi::reservation::PrRegistrationEvidence>,
    ) -> Result<()> {
        let serial = &basis.changer_serial;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(current) = pending_onboard_at(&tr, serial).await? else {
                            return Ok(());
                        };
                        if current.namespace != basis.namespace
                            || current.drive_serials != basis.drive_serials
                            || current.changer_target_port != basis.changer_target_port
                        {
                            return Ok(());
                        }
                        let Some(OnboardFcSwitch::Preparing {
                            token: saved,
                            revision,
                            previous_index,
                        }) = onboard_fc_switch_at(&tr, serial).await?
                        else {
                            return Ok(());
                        };
                        if saved != token {
                            return Ok(());
                        }
                        // Returning to the original path also releases the freeze.
                        // Check the entire immutable scope in this transaction.
                        if !may_advance_onboard_at(&tr, &current).await?
                            || pr.len() != current.drive_serials.len() + 1
                            || !pr.contains_key(serial)
                            || current.drive_serials.iter().any(|d| !pr.contains_key(d))
                        {
                            return Err(CatalogError::OnboardFenceUnconfirmed);
                        }
                        let target = current
                            .changer_target_port
                            .as_deref()
                            .and_then(|port| port.strip_prefix("0x"))
                            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                            .ok_or(CatalogError::Incomplete)?;
                        drive_ownership::settle_onboard_fc_switch_at(
                            &tr,
                            current.namespace,
                            serial,
                            pr,
                            original_pr,
                            target,
                        )
                        .await?;
                        let key = onboard_fc_switch_key(serial);
                        if let Some(index) = previous_index {
                            tr.set(
                                &key,
                                &serde_json::to_vec(&OnboardFcSwitch::Active {
                                    revision: revision - 1,
                                    index,
                                })
                                .unwrap(),
                            );
                        } else {
                            tr.clear(&key);
                        }
                        if current.phase == LibraryOnboardPhase::Blocked {
                            let resumed = transition_onboard_record(
                                current,
                                LibraryOnboardPhase::Onboarding,
                                None,
                                now_millis(),
                            )?;
                            clear_onboard_retries(&tr, serial);
                            tr.set(
                                &onboard_record_key(serial),
                                &encode_onboard_record(&resumed),
                            );
                        }
                        Ok(())
                    }
                    .await
                    .map_err(control::notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn commit_onboard_fc_switch(
        &self,
        basis: &LibraryOnboardRecord,
        token: Uuid,
        port: &str,
        pr: &BTreeMap<String, crate::scsi::reservation::PrRegistrationEvidence>,
        original_pr: Option<&crate::scsi::reservation::PrRegistrationEvidence>,
    ) -> Result<LibraryOnboardRecord> {
        let serial = &basis.changer_serial;
        if basis.changer_target_port.as_deref() == Some(port)
            || crate::scsi::inquiry::normalize_fc_target_port(port)
                .ok()
                .as_deref()
                != Some(port)
        {
            return Err(CatalogError::Invalid("替代控制端口 WWPN 无效"));
        }
        let alternate_target = port
            .strip_prefix("0x")
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .ok_or(CatalogError::Invalid("替代控制端口 WWPN 无效"))?;
        let ts = now_millis();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let mut current = pending_onboard_at(&tr, serial)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let switch = onboard_fc_switch_key(serial);
                        let stage = onboard_fc_switch_at(&tr, serial).await?;
                        if current.namespace == basis.namespace
                            && current.changer_target_port.as_deref() == Some(port)
                            && matches!(stage, Some(OnboardFcSwitch::AwaitingRaft(_)))
                        {
                            return Ok(current);
                        }
                        let Some(OnboardFcSwitch::Preparing {
                            token: saved,
                            revision,
                            ..
                        }) = stage
                        else {
                            return Err(CatalogError::OwnerFenced);
                        };
                        if saved != token
                            || current.namespace != basis.namespace
                            || current.changer_target_port != basis.changer_target_port
                            || current.drive_serials != basis.drive_serials
                            || !may_advance_onboard_at(&tr, &current).await?
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let library_key = library_key(serial);
                        let raw = tr
                            .get(&library_key, false)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let mut library = decode_library(&raw)?;
                        let devices = library.device_serials();
                        if pr.keys().ne(devices.iter()) {
                            return Err(CatalogError::Incomplete);
                        }
                        drive_ownership::settle_onboard_fc_switch_at(
                            &tr,
                            current.namespace,
                            serial,
                            pr,
                            original_pr,
                            alternate_target,
                        )
                        .await?;
                        library.changer_target_port = Some(port.to_owned());
                        current.changer_target_port = Some(port.to_owned());
                        current.phase = LibraryOnboardPhase::Onboarding;
                        current.reason = None;
                        current.updated_at_millis = next_onboard_update(&current, ts);
                        tr.set(&library_key, &encode_library(&library));
                        tr.set(
                            &onboard_record_key(serial),
                            &encode_onboard_record(&current),
                        );
                        tr.set(
                            &switch,
                            &serde_json::to_vec(&OnboardFcSwitch::AwaitingRaft(revision)).unwrap(),
                        );
                        tr.clear(&onboard_raft_registration_key(current.namespace));
                        tr.clear(&onboard_check_key(serial));
                        clear_onboard_retries(&tr, serial);
                        for drive in &current.drive_serials {
                            tr.clear(&onboard_drive_proof_key(serial, drive));
                        }
                        Ok(current)
                    }
                    .await
                    // An earlier device may already have staged its settlement.
                    .map_err(control::notifications::atomic_error),
                )
            })
            .await?
    }

    pub(crate) async fn onboard_changer_port(&self, serial: &str) -> Result<Option<String>> {
        let tr = self.db.create_trx()?;
        match onboard_fc_switch_at(&tr, serial).await? {
            Some(OnboardFcSwitch::Preparing { .. } | OnboardFcSwitch::AwaitingRaft(_)) => {
                return Err(CatalogError::OnboardPaused);
            }
            _ => {}
        }
        let raw = tr
            .get(&library_key(serial), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        Ok(decode_library(&raw)?.changer_target_port)
    }

    /// The authoritative managed-library rows are the durable Raft registration
    /// intents. A separate receipt permits recovery of older intents too.
    pub(crate) async fn pending_raft_registrations_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(
        Option<String>,
        Vec<(crate::daemon::multilib::LibraryConfig, u64)>,
    )> {
        let tr = self.db.create_trx()?;
        let after = after.map(library_key);
        let page = read_page(&tr, &library_prefix(), after.as_deref(), limit, false).await?;
        let libraries = page
            .items
            .into_iter()
            .map(|(_, value)| decode_library_scope(&value))
            .collect::<Result<Vec<_>>>()?;
        let next = page.next.and_then(|_| {
            libraries
                .last()
                .map(|library| library.changer_serial.clone())
        });
        let pending = pending_registration_intents(&libraries, |key| {
            let read = tr.get(&key, false);
            async move { Ok(read.await?) }
        })
        .await?;
        Ok((next, pending))
    }

    #[cfg(test)]
    pub(crate) async fn confirm_onboard_raft_registration(
        &self,
        config: &crate::daemon::multilib::LibraryConfig,
    ) -> Result<()> {
        self.confirm_onboard_raft_registration_at(config, 0, 0)
            .await
    }

    /// Called for the committed registration, with the applied Raft index.
    pub(crate) async fn confirm_onboard_raft_registration_at(
        &self,
        config: &crate::daemon::multilib::LibraryConfig,
        revision: u64,
        index: u64,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let raw = tr
                            .get(&library_key(&config.changer_serial), false)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let library = decode_library(&raw)?;
                        if library.to_library_config() != *config {
                            return Err(CatalogError::Invalid(
                                "Raft 已登记设备范围与 FDB 纳管意图不同",
                            ));
                        }
                        let key = onboard_fc_switch_key(&config.changer_serial);
                        match onboard_fc_switch_at(&tr, &config.changer_serial).await? {
                            Some(OnboardFcSwitch::AwaitingRaft(saved))
                                if revision == saved && index != 0 =>
                            {
                                tr.set(
                                    &key,
                                    &serde_json::to_vec(&OnboardFcSwitch::Active {
                                        revision,
                                        index,
                                    })
                                    .unwrap(),
                                );
                            }
                            Some(OnboardFcSwitch::Active {
                                revision: saved, ..
                            }) if revision == saved => {}
                            None if revision == 0 => {}
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        let receipt = onboard_raft_registration_key(library.namespace);
                        if tr.get(&receipt, false).await?.as_deref()
                            != Some(library.namespace.as_bytes().as_slice())
                        {
                            tr.set(&receipt, library.namespace.as_bytes());
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// List all managed physical libraries registered in FDB (empty when 0 libraries).
    pub async fn list_managed_libraries(&self) -> Result<Vec<ManagedPhysicalLibrary>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let prefix = library_prefix();
                        let mut out = Vec::new();
                        let mut after = None;
                        loop {
                            let page =
                                read_page(&tr, &prefix, after.as_deref(), 256, false).await?;
                            for (_, value) in page.items {
                                out.push(decode_library_scope(&value)?);
                            }
                            after = page.next;
                            if after.is_none() {
                                break;
                            }
                        }
                        out.sort_by(|a, b| a.changer_serial.cmp(&b.changer_serial));
                        Ok(out)
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Validate the scope of gateway operations that must consider every library.
    /// Use non-snapshot reads so onboarding a library conflicts with publication
    /// of a receipt prepared from a previous route set.
    pub(super) async fn require_complete_managed_routes_at(
        tr: &Transaction,
        routes: &std::collections::BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<()> {
        let prefix = library_prefix();
        let mut after = None;
        loop {
            let page = read_page(tr, &prefix, after.as_deref(), 64, false).await?;
            for (_, raw) in page.items {
                let library = decode_library(&raw)?;
                let Some(route) = routes.get(&library.changer_serial) else {
                    return Err(CatalogError::OwnerFenced);
                };
                if route.route.namespace != library.namespace {
                    return Err(CatalogError::OwnerFenced);
                }
            }
            after = page.next;
            if after.is_none() {
                return Ok(());
            }
        }
    }

    /// Bounded scan for reconciling local attachments against the FDB registry.
    pub(crate) async fn managed_library_serials_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let tr = self.db.create_trx()?;
        let after = after.map(library_key);
        let page = read_page(&tr, &library_prefix(), after.as_deref(), limit, false).await?;
        page.items
            .into_iter()
            .map(|(_, value)| Ok(decode_library_scope(&value)?.changer_serial))
            .collect()
    }

    pub async fn get_managed_library(
        &self,
        changer_serial: &str,
    ) -> Result<Option<ManagedPhysicalLibrary>> {
        control::validate_physical_serial(changer_serial)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let raw = tr.get(&library_key(changer_serial), false).await?;
                        raw.as_deref().map(decode_library).transpose()
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Metadata queries can identify a registered directory even if device models
    /// are still incomplete and the library cannot be attached to an executor.
    pub(crate) async fn registered_library_namespace(&self, serial: &str) -> Result<Option<Uuid>> {
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        tr.get(&library_key(serial), false)
            .await?
            .as_deref()
            .map(|raw| {
                let library = decode_library_scope(raw)?;
                if library.changer_serial != serial {
                    return Err(CatalogError::Corrupt("受管物理带库登记与序列号不符"));
                }
                Ok(library.namespace)
            })
            .transpose()
    }

    /// Load a single managed physical library together with its active FDB route
    /// in one consistent read transaction.
    pub async fn get_active_managed_library(
        &self,
        changer_serial: &str,
    ) -> Result<Option<(ManagedPhysicalLibrary, ActiveLibraryRoute)>> {
        control::validate_physical_serial(changer_serial)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(raw_lib) = tr.get(&library_key(changer_serial), false).await?
                        else {
                            return Ok(None);
                        };
                        let library = decode_library(&raw_lib)?;
                        let raw_route = tr
                            .get(&routing::active_key(changer_serial), false)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        let route = routing::decode_active(&raw_route)?;
                        Ok(Some((library, route)))
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Load all managed physical libraries together with their active FDB routes
    /// in one consistent read transaction.
    pub async fn list_active_managed_libraries(
        &self,
    ) -> Result<Vec<(ManagedPhysicalLibrary, ActiveLibraryRoute)>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let prefix = library_prefix();
                        let mut out = Vec::new();
                        let mut after = None;
                        loop {
                            let page = read_page(&tr, &prefix, after.as_deref(), 64, false).await?;
                            // Queue the page's point reads before awaiting, keeping reads in
                            // this transaction and at most one page of requests in flight.
                            let reads = page
                                .items
                                .into_iter()
                                .map(|(_, value)| {
                                    let library = decode_library_scope(&value)?;
                                    let route = tr
                                        .get(&routing::active_key(&library.changer_serial), false);
                                    Ok((library, route))
                                })
                                .collect::<Result<Vec<_>>>()?;
                            for (library, route) in reads {
                                if !library.has_complete_models() {
                                    log::warn!(
                                        "设备型号不完整，已隔离带库 {}",
                                        library.changer_serial
                                    );
                                    continue;
                                }
                                let raw_route = route.await?.ok_or(CatalogError::Incomplete)?;
                                out.push((library, routing::decode_active(&raw_route)?));
                            }
                            after = page.next;
                            if after.is_none() {
                                break;
                            }
                        }
                        out.sort_by(|(a, _), (b, _)| a.changer_serial.cmp(&b.changer_serial));
                        Ok(out)
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    pub(crate) async fn onboard_attachment_fc_revision(
        &self,
        config: &crate::daemon::multilib::LibraryConfig,
    ) -> Result<u64> {
        let serial = &config.changer_serial;
        let tr = self.db.create_trx()?;
        let raw = tr
            .get(&library_key(serial), false)
            .await?
            .ok_or(CatalogError::Incomplete)?;
        if decode_library(&raw)?.to_library_config() != *config {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(match onboard_fc_switch_at(&tr, serial).await? {
            Some(
                OnboardFcSwitch::Active { revision, .. } | OnboardFcSwitch::AwaitingRaft(revision),
            ) => revision,
            Some(OnboardFcSwitch::Preparing {
                revision,
                previous_index: Some(_),
                ..
            }) => revision - 1,
            _ => 0,
        })
    }

    /// Attach an execution context for known unresolved PR attempts, even
    /// when the current policy allows only read-back of those attempts.
    pub(crate) async fn may_attach_library_onboard(&self, serial: &str) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let Some(record) = pending_onboard_at(&tr, serial).await? else {
            return Ok(true);
        };
        if may_advance_onboard_at(&tr, &record).await? {
            return Ok(true);
        }
        drive_ownership::library_has_unresolved_initial_pr_at(&tr, record.namespace, serial).await
    }

    pub(crate) async fn may_advance_library_onboard(&self, serial: &str) -> Result<bool> {
        let tr = self.db.create_trx()?;
        match require_onboard_advance_at(&tr, serial).await {
            Ok(()) => Ok(true),
            Err(CatalogError::OnboardPaused) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn may_advance_onboard_device(
        &self,
        serial: &str,
        device: &str,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        match require_device_onboard_advance_at(&tr, serial, device).await {
            Ok(()) => Ok(true),
            Err(CatalogError::OnboardPaused) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub async fn get_library_onboard_by_serial(
        &self,
        changer_serial: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        control::validate_physical_serial(changer_serial)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(onboard_by_serial_at(&tr, changer_serial).await)
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Read the PUT replay and registration proof at the same FDB version.
    pub(crate) async fn read_library_onboard_for_put(
        &self,
        serial: &str,
    ) -> Result<Option<(LibraryOnboardRecord, bool)>> {
        control::validate_physical_serial(serial)?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(record) = onboard_by_serial_at(&tr, serial).await? else {
                            return Ok(None);
                        };
                        let needs_registration = record.phase == LibraryOnboardPhase::Onboarding
                            && tr.get(&onboard_raft_registration_key(record.namespace), false)
                                .await?.as_deref() != Some(record.namespace.as_bytes())
                            // A binding awaiting Raft must use OnboardFcBinding.
                            && onboard_fc_switch_at(&tr, serial).await?.is_none();
                        Ok(Some((record, needs_registration)))
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Report the first pending onboarding receipt within the mounted probe scope.
    pub(crate) async fn first_pending_library_onboard(
        &self,
        serials: &[&str],
    ) -> Result<Option<LibraryOnboardRecord>> {
        if serials.is_empty() {
            return Ok(None);
        }
        let tr = self.db.create_trx()?;
        first_pending_onboard_in_snapshot(serials, |key| {
            let value = tr.get(&key, false);
            async move { Ok(value.await?) }
        })
        .await
    }

    /// Atomically admit a new physical library onboarding intent, initialize its
    /// FDB drive-HA namespace/route with native logical-library support, and
    /// persist both the authoritative library record and onboarding receipt.
    #[cfg(any(test, feature = "onboarding-test-fixtures"))]
    pub async fn admit_library_onboard(
        &self,
        input: LibraryOnboardInput,
    ) -> Result<LibraryOnboardOutcome> {
        let basis = self
            .get_library_onboard_by_serial(&input.changer_serial)
            .await?;
        let mut models = BTreeMap::from([(
            input.changer_serial.clone(),
            ("SIM".into(), "TAPE-RS CHANGER".into()),
        )]);
        for drive in &input.drive_serials {
            models.insert(drive.clone(), ("SIM".into(), "TAPE-RS DRIVE".into()));
        }
        self.admit_library_onboard_at(input, basis.as_ref(), models)
            .await
    }

    pub(crate) async fn prepared_library_acquire_target(
        &self,
        serial: &str,
    ) -> Result<crate::library_acquire::AcquireTarget> {
        use crate::library_acquire::AcquireTarget;
        use control::management::handoff::read_at;
        control::validate_physical_serial(serial)?;
        let tr = self.db.create_trx()?;
        let onboard = onboard_by_serial_at(&tr, serial).await?;
        let route = tr.get(&routing::active_key(serial), false).await?;
        let Some(route) = route.as_deref() else {
            if onboard.is_some()
                || tr.get(&routing::route_key(serial), false).await?.is_some()
                || tr
                    .get(&routing::certificate_key(serial), false)
                    .await?
                    .is_some()
            {
                return Err(CatalogError::Incomplete);
            }
            return Ok(AcquireTarget::Initial {
                previous: library_generation_at(&tr, serial).await?,
            });
        };
        let route = routing::decode_active(route)?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        if let Some(onboard) = onboard {
            if onboard.namespace != namespace {
                return Err(CatalogError::Corrupt("纳管记录与活动目录不符"));
            }
            if onboard.phase != LibraryOnboardPhase::Online {
                return Ok(AcquireTarget::Onboarding { namespace });
            }
        }
        match read_at(&tr, namespace, serial, None).await? {
            None => Ok(AcquireTarget::Online {
                namespace,
                operation: None,
            }),
            Some(row) => match row.phase {
                crate::managed_catalog::LibraryHandoffPhase::Released => {
                    Ok(AcquireTarget::Released {
                        namespace,
                        release: row.operation,
                    })
                }
                crate::managed_catalog::LibraryHandoffPhase::Acquiring
                | crate::managed_catalog::LibraryHandoffPhase::Blocked => {
                    Ok(AcquireTarget::Loading {
                        namespace,
                        release: row.release.ok_or(CatalogError::Incomplete)?,
                        operation: row.operation,
                    })
                }
                crate::managed_catalog::LibraryHandoffPhase::Online => Ok(AcquireTarget::Online {
                    namespace,
                    operation: Some(row.operation),
                }),
                _ => Ok(AcquireTarget::Busy {
                    namespace,
                    operation: row.operation,
                }),
            },
        }
    }

    /// A retry may resume only the blocked revision read before this PUT
    /// started scanning. Keep this snapshot across FDB transaction retries.
    pub(crate) async fn admit_library_onboard_at(
        &self,
        input: LibraryOnboardInput,
        basis: Option<&LibraryOnboardRecord>,
        device_models: BTreeMap<String, (String, String)>,
    ) -> Result<LibraryOnboardOutcome> {
        self.admit_library_onboard_with_binding(input, basis, device_models, false, None)
            .await
    }

    pub(crate) async fn admit_library_onboard_with_binding(
        &self,
        input: LibraryOnboardInput,
        basis: Option<&LibraryOnboardRecord>,
        device_models: BTreeMap<String, (String, String)>,
        bind_namespace: bool,
        expected_generation: Option<Option<Uuid>>,
    ) -> Result<LibraryOnboardOutcome> {
        let input = validate_onboard_input(input)?;
        let ts = now_millis();
        let resumed_probe_token = Uuid::new_v4();
        self.db
            .run(|tr, _| {
                let device_models = &device_models;
                let input = &input;
                async move {
                    requests::retry_result(
                        async {
                            let serial = &input.changer_serial;
                            if let Some(existing) = onboard_by_serial_at(&tr, serial).await? {
                                if (bind_namespace && input.namespace != existing.namespace)
                                    || !matches_record(input, &existing)
                                {
                                    return Ok(LibraryOnboardOutcome::Conflict(
                                        "该机械手序列号的纳管参数与原请求不一致".into(),
                                    ));
                                }
                                let lib_raw = tr
                                    .get(&library_key(&existing.changer_serial), false)
                                    .await?
                                    .ok_or(CatalogError::Incomplete)?;
                                let library = decode_library(&lib_raw)?;
                                let route_raw = tr
                                    .get(&routing::active_key(&existing.changer_serial), false)
                                    .await?
                                    .ok_or(CatalogError::Incomplete)?;
                                let route = routing::decode_active(&route_raw)?;
                                if existing.phase == LibraryOnboardPhase::Blocked
                                    && basis == Some(&existing)
                                {
                                    // Replace the old read-only scan's token while
                                    // keeping the original device dispatch frozen.
                                    if let Some(OnboardFcSwitch::Preparing {
                                        revision,
                                        previous_index,
                                        ..
                                    }) = onboard_fc_switch_at(&tr, serial).await?
                                    {
                                        tr.set(
                                            &onboard_fc_switch_key(serial),
                                            &serde_json::to_vec(&OnboardFcSwitch::Preparing {
                                                token: resumed_probe_token,
                                                revision,
                                                previous_index,
                                            })
                                            .unwrap(),
                                        );
                                    }
                                    let resumed = transition_onboard_record(
                                        existing,
                                        LibraryOnboardPhase::Onboarding,
                                        None,
                                        ts,
                                    )?;
                                    tr.clear(&onboard_check_key(serial));
                                    clear_onboard_retries(&tr, serial);
                                    tr.set(
                                        &onboard_record_key(serial),
                                        &encode_onboard_record(&resumed),
                                    );
                                    return Ok(LibraryOnboardOutcome::Resumed {
                                        library,
                                        route,
                                        record: resumed,
                                    });
                                }
                                return Ok(LibraryOnboardOutcome::Existing {
                                    library,
                                    route,
                                    record: existing,
                                });
                            }

                            if !complete_models(input.devices.iter(), device_models) {
                                return Err(CatalogError::Invalid("首次登记缺少完整设备型号证据"));
                            }
                            if basis.is_some() || (bind_namespace && expected_generation.is_none())
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            let generation = library_generation_at(&tr, serial).await?;
                            if expected_generation.is_some_and(|expected| generation != expected)
                                || generation == Some(input.namespace)
                            {
                                return Ok(LibraryOnboardOutcome::Conflict(
                                    "带库登记代次已改变，请重新准备取得请求".into(),
                                ));
                            }
                            if tr.get(&library_key(serial), false).await?.is_some()
                                || tr.get(&routing::active_key(serial), false).await?.is_some()
                                || tr.get(&routing::route_key(serial), false).await?.is_some()
                                || tr
                                    .get(&routing::certificate_key(serial), false)
                                    .await?
                                    .is_some()
                            {
                                return Ok(LibraryOnboardOutcome::Conflict(format!(
                                    "物理带库 {serial} 已纳管或正在纳管中"
                                )));
                            }

                            if tr
                                .get(&namespace_key(input.namespace), false)
                                .await?
                                .is_some()
                            {
                                return Ok(LibraryOnboardOutcome::Conflict(
                                    "目录 UUID 已被使用".into(),
                                ));
                            }
                            if let Some(reason) = onboard_conflict_at(&tr, input).await? {
                                return Ok(LibraryOnboardOutcome::Conflict(reason));
                            }

                            let certificate =
                                encode_onboard_certificate(input.namespace, serial, &input.devices);
                            let route = ActiveLibraryRoute {
                                route: PreparedLibraryRoute {
                                    namespace: input.namespace,
                                    revision: 1,
                                },
                                frozen_index: ONBOARD_FROZEN_INDEX,
                                certificate_sha256: Sha256::digest(&certificate).into(),
                                initial_owner_epoch: ONBOARD_INITIAL_OWNER_EPOCH,
                            };

                            let root_bytes = encode_node(&Node {
                                kind: NodeKind::Directory,
                                directory_version: Some(1),
                                parent: Uuid::nil(),
                                name: vec![],
                                attributes: None,
                            });
                            tr.set(&node_key(input.namespace, Uuid::nil()), &root_bytes);
                            tr.set(
                                &namespace_key(input.namespace),
                                &[NamespaceState::Active as u8],
                            );
                            tr.set(&control::managed_key(input.namespace), b"");
                            control::initialize_managed_layout(&tr, input.namespace);
                            control::s3_buckets::initialize_complete_index(&tr, input.namespace);
                            tr.set(&control::library_key(input.namespace, serial), b"");
                            control::management::initialize(&tr, input.namespace);
                            tr.set(&source_revision_key(input.namespace), &0u64.to_be_bytes());
                            tr.set(
                                &requests::window_key(input.namespace),
                                &requests::encode_window(RequestWindow {
                                    first_retained: 1,
                                    accepting: 1,
                                }),
                            );
                            maintenance::initialize(&tr, input.namespace);
                            tr.set(&owner_key(serial), &route.initial_owner_epoch.to_be_bytes());
                            tr.set(
                                &routing::route_key(serial),
                                &routing::encode_route(route.route),
                            );
                            tr.set(&routing::certificate_key(serial), &certificate);
                            control::management::handoff::drive::publish_native_activation_at(
                                &tr,
                                input.namespace,
                                serial,
                                &input.devices,
                            )
                            .map_err(control::notifications::atomic_error)?;
                            let mut raw_active = routing::encode_active(route);
                            raw_active[0] = routing::DRIVE_ROUTE_VERSION;
                            tr.set(&routing::active_key(serial), &raw_active);

                            let library = ManagedPhysicalLibrary {
                                device_models: device_models.clone(),
                                changer_serial: serial.clone(),
                                name: input.name.clone(),
                                changer_target_port: input.changer_target_port.clone(),
                                drive_serials: input.drive_serials.clone(),
                                namespace: input.namespace,
                                created_at_millis: ts,
                            };
                            let record = LibraryOnboardRecord {
                                changer_serial: serial.clone(),
                                namespace: input.namespace,
                                name: input.name.clone(),
                                changer_target_port: input.changer_target_port.clone(),
                                requested_changer_target_port: input
                                    .requested_changer_target_port
                                    .clone(),
                                drive_serials: input.drive_serials.clone(),
                                phase: LibraryOnboardPhase::Onboarding,
                                auto_resume: input.auto_resume.unwrap_or(false),
                                reason: None,
                                updated_at_millis: ts,
                            };

                            tr.set(&library_key(serial), &encode_library(&library));
                            tr.set(&library_generation_key(serial), input.namespace.as_bytes());
                            for device in &input.devices {
                                tr.set(&device_owner_key(device), serial.as_bytes());
                            }
                            tr.set(&onboard_record_key(serial), &encode_onboard_record(&record));

                            Ok(LibraryOnboardOutcome::Admitted {
                                library,
                                route,
                                record,
                            })
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Atomically transition an `onboarding` record to `blocked` with `reason`.
    /// If the record is already `online`, leaves it `online` and returns it (caller maps to `200 OK`).
    /// If already `blocked`, preserves the original `blocked` reason and returns it (`202 Accepted`).
    pub async fn mark_library_onboard_blocked_if_onboarding(
        &self,
        original: &LibraryOnboardRecord,
        reason: &str,
    ) -> Result<LibraryOnboardRecord> {
        let serial = &original.changer_serial;
        let reason = reason.to_owned();
        let ts = now_millis();
        self.db
            .run(|tr, _| {
                let reason = &reason;
                async move {
                    requests::retry_result(
                        async {
                            let current = onboard_by_serial_at(&tr, serial)
                                .await?
                                .ok_or(CatalogError::Incomplete)?;
                            if current != *original
                                || tr
                                    .get(&onboard_raft_registration_key(current.namespace), false)
                                    .await?
                                    .as_deref()
                                    == Some(current.namespace.as_bytes())
                            {
                                return Ok(current);
                            }
                            match current.phase {
                                LibraryOnboardPhase::Online | LibraryOnboardPhase::Blocked => {
                                    Ok(current)
                                }
                                LibraryOnboardPhase::Onboarding => {
                                    let updated = transition_onboard_record(
                                        current,
                                        LibraryOnboardPhase::Blocked,
                                        Some(reason.clone()),
                                        ts,
                                    )?;
                                    if updated.auto_resume {
                                        defer_onboard_retry_at(&tr, serial, None, ts).await?;
                                    }
                                    tr.clear(&onboard_check_key(serial));
                                    tr.set(
                                        &onboard_record_key(serial),
                                        &encode_onboard_record(&updated),
                                    );
                                    Ok(updated)
                                }
                            }
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)?
    }

    pub(crate) async fn start_onboard_check(
        &self,
        serial: &str,
        check: OnboardCheck,
    ) -> Result<OnboardCheckStart> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(record) = pending_onboard_at(&tr, serial).await? else {
                            return Ok(OnboardCheckStart::AlreadyOnline);
                        };
                        if !may_advance_onboard_device_at(&tr, &record, serial).await? {
                            return Ok(OnboardCheckStart::WaitingToResume);
                        }
                        if tr
                            .get(&onboard_raft_registration_key(record.namespace), false)
                            .await?
                            .as_deref()
                            != Some(record.namespace.as_bytes().as_slice())
                        {
                            return Err(CatalogError::Incomplete);
                        }
                        require_onboard_changer_round_at(&tr, serial, check.changer).await?;
                        if drive_ownership::recall::inventory_changer_at(
                            &tr,
                            record.namespace,
                            serial,
                        )
                        .await?
                            != Some(check.changer)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        tr.set(
                            &onboard_check_key(serial),
                            &serde_json::to_vec(&check).unwrap(),
                        );
                        Ok(OnboardCheckStart::Started)
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    pub(crate) async fn current_onboard_check(
        &self,
        serial: &str,
    ) -> Result<(bool, Option<OnboardCheck>)> {
        let tr = self.db.create_trx()?;
        let Some(record) = pending_onboard_at(&tr, serial).await? else {
            return Ok((false, None));
        };
        let check = if !may_advance_onboard_at(&tr, &record).await? {
            None
        } else {
            read_onboard_proof(&tr, &onboard_check_key(serial)).await?
        };
        Ok((true, check))
    }

    pub(crate) async fn publish_onboard_drive_proof(
        &self,
        serial: &str,
        drive: &str,
        claim: DeviceClaim,
        check: OnboardCheck,
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let Some(record) = pending_onboard_at(&tr, serial).await? else {
                            return Ok(false);
                        };
                        match require_device_onboard_advance_at(&tr, serial, drive).await {
                            Ok(()) => {}
                            Err(CatalogError::OnboardPaused) => return Ok(false),
                            Err(error) => return Err(error),
                        }
                        if read_onboard_proof::<OnboardCheck>(&tr, &onboard_check_key(serial))
                            .await?
                            != Some(check)
                        {
                            return Ok(false);
                        }
                        let owner = drive_ownership::current(
                            &tr,
                            &drive_ownership::owner_key(record.namespace, serial, drive),
                        )
                        .await?;
                        if !owner.is_some_and(|owner| {
                            owner.claim == claim
                                && matches!(
                                    owner.phase,
                                    drive_ownership::Phase::Idle
                                        | drive_ownership::Phase::UnassignedLoaded
                                        | drive_ownership::Phase::Reading { .. }
                                )
                        }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let proof = OnboardDriveProof {
                            check: check.id,
                            claim,
                        };
                        tr.set(
                            &onboard_drive_proof_key(serial, drive),
                            &serde_json::to_vec(&proof).unwrap(),
                        );
                        Ok(true)
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    pub(crate) async fn finish_onboard_check(
        &self,
        serial: &str,
        check: OnboardCheck,
        deadline: std::time::Instant,
    ) -> Result<bool> {
        let tr = self.db.create_trx()?;
        let budget = deadline.saturating_duration_since(std::time::Instant::now());
        let timeout_ms = budget.as_millis().min(i32::MAX as u128) as i32;
        if timeout_ms == 0 {
            return Ok(false);
        }
        tr.set_option(foundationdb::options::TransactionOption::Timeout(
            timeout_ms,
        ))?;
        const FDB_TRANSACTION_TIMED_OUT: i32 = 1031;
        let online = match try_complete_onboarding_at(&tr, serial, check, deadline).await {
            Ok(online) => online,
            // The read transaction uses the current proof window as its budget.
            // A timeout leaves this check incomplete; no commit was attempted.
            Err(CatalogError::Client(error)) if error.code() == FDB_TRANSACTION_TIMED_OUT => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if online {
            tr.commit().await.map_err(foundationdb::FdbError::from)?;
        }
        Ok(online)
    }

    pub(crate) async fn clear_onboard_proof(
        &self,
        serial: &str,
        device: &str,
        claim: DeviceClaim,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        if device == serial {
                            let key = onboard_check_key(serial);
                            if read_onboard_proof::<OnboardCheck>(&tr, &key)
                                .await?
                                .is_some_and(|check| check.changer == claim)
                            {
                                tr.clear(&key);
                            }
                        } else {
                            let key = onboard_drive_proof_key(serial, device);
                            if read_onboard_proof::<OnboardDriveProof>(&tr, &key)
                                .await?
                                .is_some_and(|proof| proof.claim == claim)
                            {
                                tr.clear(&key);
                            }
                        }
                        Ok(())
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }

    /// Transition an in-progress `onboarding` record for `changer_serial` to `blocked`
    /// with a structured reason, preserving all FDB library and route records.
    /// No-op (`Ok(None)`) if the library has no onboarding record or is already `online`;
    /// Preserve an existing block reason, except when a concrete failure
    /// supersedes the generic proof timeout.
    pub async fn mark_library_onboard_blocked_by_serial(
        &self,
        changer_serial: &str,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        self.update_library_onboard_blocked_by_serial(changer_serial, reason, None, None, false)
            .await
    }

    pub(crate) async fn mark_initial_attachment_blocked(
        &self,
        serial: &str,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        // Local locks, thread creation and node-local route lookups do not
        // establish cluster-wide absence. Only a catalog contradiction
        // warrants a shared failure here. The leader handles absence.
        if !reason.starts_with("catalog_mismatch:") {
            return Ok(None);
        }
        self.update_library_onboard_blocked_by_serial(serial, reason, None, None, true)
            .await
    }

    pub(crate) async fn mark_onboard_device_absent(
        &self,
        basis: &LibraryOnboardRecord,
        observation_active: &AtomicBool,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        self.update_library_onboard_blocked_by_serial(
            &basis.changer_serial,
            reason,
            None,
            Some((basis, AbsenceAuthority::Device(observation_active))),
            false,
        )
        .await
    }

    pub(crate) async fn mark_onboard_fc_probe_failed(
        &self,
        basis: &LibraryOnboardRecord,
        token: Uuid,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        self.update_library_onboard_blocked_by_serial(
            &basis.changer_serial,
            reason,
            None,
            Some((basis, AbsenceAuthority::FcProbe(token))),
            false,
        )
        .await
    }

    pub(crate) async fn mark_device_onboard_blocked(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        self.update_library_onboard_blocked_by_serial(
            serial,
            reason,
            Some((route, device, claim, false)),
            None,
            false,
        )
        .await
    }

    /// Reconcile a lost failure receipt only for the same active changer.
    pub(crate) async fn changer_onboard_after_timeout(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
    ) -> Result<Option<LibraryOnboardRecord>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        require_onboard_changer_round_at(&tr, serial, claim).await?;
        if drive_ownership::recall::inventory_changer_at(&tr, ns, serial).await? != Some(claim) {
            return Ok(None);
        }
        onboard_by_serial_at(&tr, serial).await
    }

    pub(crate) async fn mark_changer_onboard_blocked(
        &self,
        changer_serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        reason: &str,
    ) -> Result<Option<LibraryOnboardRecord>> {
        let result = self
            .update_library_onboard_blocked_by_serial(
                changer_serial,
                reason,
                Some((route, changer_serial, claim, true)),
                None,
                false,
            )
            .await;
        #[cfg(feature = "onboarding-test-fixtures")]
        if crate::scsi::onboarding_test_fixture::DELAY_INVENTORY_RECEIPT
            .get()
            .is_some_and(|s| s == changer_serial)
        {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        result
    }

    async fn update_library_onboard_blocked_by_serial(
        &self,
        changer_serial: &str,
        reason: &str,
        authority: Option<(ActiveLibraryRoute, &str, DeviceClaim, bool)>,
        absence: Option<(&LibraryOnboardRecord, AbsenceAuthority<'_>)>,
        initial_attachment_only: bool,
    ) -> Result<Option<LibraryOnboardRecord>> {
        control::validate_physical_serial(changer_serial)?;
        let reason = reason.to_owned();
        let ts = now_millis();
        self.db
            .run(|tr, _| {
                let reason = &reason;
                async move {
                    requests::retry_result(
                        async {
                            let Some(current) = onboard_by_serial_at(&tr, changer_serial).await?
                            else {
                                return Ok(None);
                            };
                            // An FC replay can attach a follower after other
                            // nodes have already begun using the new binding.
                            // This local failure must not pause their work.
                            if initial_attachment_only
                                && onboard_fc_switch_at(&tr, changer_serial).await?.is_some()
                            {
                                return Ok(Some(current));
                            }
                            if let Some((basis, authority)) = absence {
                                if current != *basis
                                    || (current.reason.as_deref() != Some(ONBOARD_PROOF_TIMEOUT)
                                        && !may_advance_onboard_at(&tr, &current).await?)
                                {
                                    return Ok(Some(current));
                                }
                                let stage = onboard_fc_switch_at(&tr, changer_serial).await?;
                                let valid = match authority {
                                    AbsenceAuthority::Device(active) => {
                                        !matches!(stage, Some(OnboardFcSwitch::AwaitingRaft(_)))
                                            && active.load(Ordering::Acquire)
                                    }
                                    // Preparing quiesces the original actor, which can
                                    // invalidate the local observation. The freeze token
                                    // and unchanged attempt govern the probe's result.
                                    AbsenceAuthority::FcProbe(token) => matches!(
                                        stage,
                                        Some(OnboardFcSwitch::Preparing { token: saved, .. })
                                        if saved == token
                                    ),
                                };
                                if !valid {
                                    return Ok(Some(current));
                                }
                            }
                            if let Some((route, device, claim, serving_changer)) = authority {
                                let ns = routing::require_expected_active_namespace(
                                    &tr,
                                    changer_serial,
                                    Some(route),
                                )
                                .await?;
                                if ns != current.namespace {
                                    return Ok(None);
                                }
                                if device == changer_serial {
                                    match require_onboard_changer_round_at(
                                        &tr,
                                        changer_serial,
                                        claim,
                                    )
                                    .await
                                    {
                                        Ok(()) => {}
                                        Err(CatalogError::OwnerFenced) => return Ok(Some(current)),
                                        Err(error) => return Err(error),
                                    }
                                } else if matches!(
                                    onboard_fc_switch_at(&tr, changer_serial).await?,
                                    Some(
                                        OnboardFcSwitch::Preparing { .. }
                                            | OnboardFcSwitch::AwaitingRaft(_)
                                    )
                                ) {
                                    return Ok(Some(current));
                                }
                                let owns_failure = if serving_changer {
                                    drive_ownership::recall::inventory_changer_at(
                                        &tr,
                                        ns,
                                        changer_serial,
                                    )
                                    .await?
                                        == Some(claim)
                                } else {
                                    drive_ownership::latest_fence_claim_at(
                                        &tr,
                                        ns,
                                        changer_serial,
                                        device,
                                    )
                                    .await?
                                    .is_none_or(|latest| {
                                        latest == claim || latest.round < claim.round
                                    })
                                };
                                if !owns_failure {
                                    return Ok(None);
                                }
                            }
                            if current.auto_resume && current.phase != LibraryOnboardPhase::Online {
                                defer_onboard_retry_at(
                                    &tr,
                                    changer_serial,
                                    authority.map(|(_, device, _, _)| device),
                                    ts,
                                )
                                .await?;
                                tr.clear(&onboard_check_key(changer_serial));
                            }
                            match current.phase {
                                LibraryOnboardPhase::Online => Ok(None),
                                LibraryOnboardPhase::Blocked
                                    if current.reason.as_deref() != Some(ONBOARD_PROOF_TIMEOUT)
                                        || reason == ONBOARD_PROOF_TIMEOUT =>
                                {
                                    Ok(Some(current))
                                }
                                LibraryOnboardPhase::Onboarding | LibraryOnboardPhase::Blocked => {
                                    let updated = transition_onboard_record(
                                        current,
                                        LibraryOnboardPhase::Blocked,
                                        Some(reason.clone()),
                                        ts,
                                    )?;
                                    tr.clear(&onboard_check_key(changer_serial));
                                    tr.set(
                                        &onboard_record_key(changer_serial),
                                        &encode_onboard_record(&updated),
                                    );
                                    Ok(Some(updated))
                                }
                            }
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)?
    }

    #[cfg(test)]
    pub(crate) async fn mark_library_onboard_online(
        &self,
        changer_serial: &str,
    ) -> Result<LibraryOnboardRecord> {
        let ts = now_millis();
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let raw = tr
                            .get(&onboard_record_key(changer_serial), false)
                            .await?
                            .ok_or(CatalogError::Invalid("纳管操作记录不存在"))?;
                        let current = decode_onboard_record(&raw)?;
                        let updated = transition_onboard_record(
                            current,
                            LibraryOnboardPhase::Online,
                            None,
                            ts,
                        )?;
                        tr.set(
                            &onboard_record_key(changer_serial),
                            &encode_onboard_record(&updated),
                        );
                        Ok(updated)
                    }
                    .await,
                )
            })
            .await
            .map_err(CatalogError::from)?
    }
    #[cfg(test)]
    pub(crate) async fn onboard_test_library(
        &self,
        serial: &str,
        namespace: Uuid,
    ) -> Result<ActiveLibraryRoute> {
        let drive = format!("DRV-{namespace}");
        self.onboard_test_library_with_drives(serial, namespace, &[drive.as_str()])
            .await
    }

    #[cfg(test)]
    pub(crate) async fn onboard_test_library_with_drives(
        &self,
        serial: &str,
        namespace: Uuid,
        drive_serials: &[&str],
    ) -> Result<ActiveLibraryRoute> {
        let outcome = self
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.to_owned(),
                namespace,
                name: None,
                changer_target_port: None,
                requested_changer_target_port: None,
                auto_resume: None,
                drive_serials: drive_serials.iter().map(|s| (*s).to_owned()).collect(),
            })
            .await?;
        let route = match outcome {
            LibraryOnboardOutcome::Admitted { route, .. }
            | LibraryOnboardOutcome::Existing { route, .. }
            | LibraryOnboardOutcome::Resumed { route, .. } => route,
            LibraryOnboardOutcome::Conflict(reason) => {
                return Err(CatalogError::Invalid(Box::leak(reason.into_boxed_str())));
            }
        };
        self.mark_library_onboard_online(serial).await?;
        Ok(route)
    }

    /// Test-only fixture for legacy whole-library owner-epoch unit tests
    /// (`claim_active_owner_epoch`, pre-logical-activation pool scope) without
    /// depending on the deprecated 3-node native-barrier / `fdb init` flow.
    #[cfg(test)]
    pub(crate) async fn init_test_whole_library_route(
        &self,
        serial: &str,
        namespace: Uuid,
    ) -> Result<ActiveLibraryRoute> {
        self.init_test_whole_library_route_with_drives(
            serial,
            namespace,
            &[format!("DRV-{namespace}")],
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn init_test_whole_library_route_with_drives(
        &self,
        serial: &str,
        namespace: Uuid,
        drives: &[String],
    ) -> Result<ActiveLibraryRoute> {
        self.init_test_route_with_drives(serial, namespace, drives, false)
            .await
    }

    #[cfg(test)]
    pub(crate) async fn init_test_physical_drive_route(
        &self,
        serial: &str,
        namespace: Uuid,
        drive: &str,
    ) -> Result<ActiveLibraryRoute> {
        self.init_test_route_with_drives(serial, namespace, &[drive.to_owned()], true)
            .await
    }

    #[cfg(test)]
    async fn init_test_route_with_drives(
        &self,
        serial: &str,
        namespace: Uuid,
        drives: &[String],
        drive_mode: bool,
    ) -> Result<ActiveLibraryRoute> {
        if namespace.is_nil() {
            return Err(CatalogError::Invalid("namespace 不能为 nil"));
        }
        validate_onboard_scope(serial, drives)?;
        let serial = serial.to_owned();
        let mut devices = drives.to_vec();
        devices.push(serial.clone());
        devices.sort_unstable();
        let certificate = encode_onboard_certificate(namespace, &serial, &devices);
        let route = ActiveLibraryRoute {
            route: PreparedLibraryRoute {
                namespace,
                revision: 1,
            },
            frozen_index: ONBOARD_FROZEN_INDEX,
            certificate_sha256: Sha256::digest(&certificate).into(),
            initial_owner_epoch: ONBOARD_INITIAL_OWNER_EPOCH,
        };
        self.db
            .run(|tr, _| {
                let serial = &serial;
                let certificate = &certificate;
                let devices = &devices;
                async move {
                    requests::retry_result(
                        async {
                            if let Some(raw) = tr.get(&routing::active_key(serial), false).await? {
                                let existing = routing::decode_active(&raw)?;
                                routing::active_context(&tr, serial, existing).await?;
                                if existing.route.namespace != namespace {
                                    return Err(CatalogError::Invalid(
                                        "带库已由不同初始化请求激活",
                                    ));
                                }
                                return Ok(existing);
                            }
                            if tr.get(&routing::route_key(serial), false).await?.is_some()
                                || tr
                                    .get(&routing::certificate_key(serial), false)
                                    .await?
                                    .is_some()
                            {
                                return Err(CatalogError::Invalid(
                                    "带库已有准备路由或激活证明，拒绝覆盖",
                                ));
                            }
                            if tr.get(&namespace_key(namespace), false).await?.is_some() {
                                return Err(CatalogError::Invalid("初始化要求未使用的 namespace"));
                            }
                            for &kind in cleanup::NAMESPACE_ROWS {
                                let mut prefix = key(kind);
                                prefix.extend_from_slice(namespace.as_bytes());
                                if requests::prefix_has_rows(&tr, &prefix).await? {
                                    return Err(CatalogError::Invalid(
                                        "namespace 存在未清除的目录记录",
                                    ));
                                }
                            }
                            let root_bytes = encode_node(&Node {
                                kind: NodeKind::Directory,
                                directory_version: Some(1),
                                parent: Uuid::nil(),
                                name: vec![],
                                attributes: None,
                            });
                            tr.set(&node_key(namespace, Uuid::nil()), &root_bytes);
                            tr.set(&namespace_key(namespace), &[NamespaceState::Active as u8]);
                            tr.set(&control::managed_key(namespace), b"");
                            control::initialize_managed_layout(&tr, namespace);
                            tr.set(&control::library_key(namespace, serial), b"");
                            control::management::initialize(&tr, namespace);
                            tr.set(&source_revision_key(namespace), &0u64.to_be_bytes());
                            tr.set(
                                &requests::window_key(namespace),
                                &requests::encode_window(RequestWindow {
                                    first_retained: 1,
                                    accepting: 1,
                                }),
                            );
                            maintenance::initialize(&tr, namespace);
                            tr.set(&owner_key(serial), &route.initial_owner_epoch.to_be_bytes());
                            tr.set(
                                &routing::route_key(serial),
                                &routing::encode_route(route.route),
                            );
                            tr.set(&routing::certificate_key(serial), certificate);
                            let mut active = routing::encode_active(route);
                            if drive_mode {
                                control::management::handoff::drive::publish_native_activation_at(
                                    &tr, namespace, serial, devices,
                                )?;
                                active[0] = routing::DRIVE_ROUTE_VERSION;
                            }
                            tr.set(&routing::active_key(serial), &active);
                            Ok(route)
                        }
                        .await,
                    )
                }
            })
            .await
            .map_err(CatalogError::from)?
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；固定点查延迟夹具"]
    async fn registration_page_fits_budget_and_reaches_waiting_fc_binding() {
        use std::time::Duration;
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let prefix = format!("PAGE-{}", Uuid::new_v4());
        let mut serials = Vec::new();
        for index in 0..17 {
            let serial = format!("{prefix}-{index:02}");
            let _ = catalog
                .admit_library_onboard(LibraryOnboardInput {
                    changer_serial: serial.clone(),
                    namespace: Uuid::new_v4(),
                    name: None,
                    changer_target_port: Some("0x5000a00000000002".into()),
                    requested_changer_target_port: None,
                    auto_resume: None,
                    drive_serials: vec![format!("D-{serial}")],
                })
                .await
                .unwrap();
            serials.push(serial);
        }
        let last = serials.last().unwrap();
        let tr = catalog.db.create_trx().unwrap();
        tr.set(
            &onboard_fc_switch_key(last),
            &serde_json::to_vec(&OnboardFcSwitch::AwaitingRaft(2)).unwrap(),
        );
        tr.commit().await.unwrap();

        let tr = catalog.db.create_trx().unwrap();
        let page = read_page(&tr, &library_prefix(), None, 16, false)
            .await
            .unwrap();
        assert!(page.next.is_some());
        let libraries: Vec<_> = page
            .items
            .iter()
            .map(|(_, raw)| decode_library(raw).unwrap())
            .collect();
        let results = tokio::time::timeout(
            Duration::from_millis(500),
            pending_registration_intents(&libraries, |key| {
                let read = tr.get(&key, false);
                let delay = tokio::time::sleep(Duration::from_millis(22));
                async move {
                    delay.await;
                    Ok(read.await?)
                }
            }),
        )
        .await
        .expect("满页待登记应在 500 ms 内推进")
        .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|(library, revision)| (&library.changer_serial, *revision))
                .collect::<Vec<_>>(),
            serials[..16]
                .iter()
                .map(|serial| (serial, 0))
                .collect::<Vec<_>>()
        );
        let (next, waiting) = catalog
            .pending_raft_registrations_page(Some(&serials[15]), 16)
            .await
            .unwrap();
        assert!(next.is_none());
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].0.changer_serial, *last);
        assert_eq!(waiting[0].1, 2);
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手和驱动器"]
    async fn fc_rebind_waits_for_inflight_ordinary_drive_fence() {
        use crate::scsi::{
            cdb::opcode,
            onboarding_test_fixture::{Fault, FaultAction, SimLibrary},
            reservation::{self, FenceOutcome},
        };

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        for (ordinary_issued, delayed, interrupted) in [
            (None, false, false),
            (Some(false), false, false),
            (Some(true), false, false),
            (Some(true), true, false),
            (Some(true), true, true),
        ] {
            let namespace = Uuid::new_v4();
            let serial = format!("FC-DRAIN-{namespace}");
            let drive = format!("D-{namespace}");
            let original = "0x5000a00000000001";
            let alternate = "0x5000a00000000002";
            let LibraryOnboardOutcome::Admitted {
                library,
                route,
                record,
            } = catalog
                .admit_library_onboard(LibraryOnboardInput {
                    namespace,
                    changer_serial: serial.clone(),
                    drive_serials: vec![drive.clone()],
                    name: None,
                    changer_target_port: Some(original.into()),
                    requested_changer_target_port: Some(original.into()),
                    auto_resume: Some(false),
                })
                .await
                .unwrap()
            else {
                panic!("首次纳管未受理");
            };
            catalog
                .confirm_onboard_raft_registration(&library.to_library_config())
                .await
                .unwrap();

            let sim = SimLibrary::with_serials(&serial, vec![drive.clone()], 2, 1);
            sim.enable_changer_pr();
            sim.set_changer_pr_nexus(2, 0x5000000000000002, 2);
            let original_path = sim.changer_as(1);
            original_path.inject(Fault {
                opcode: opcode::PERSISTENT_RESERVE_IN,
                action: FaultAction::HostError(1),
                after: 0,
                remaining: 0,
            });
            assert!(reservation::read_handoff_status(&original_path).is_err());
            let alternate_path = sim.changer_as(2);

            let a = DeviceClaim { node: 1, round: 10 };
            let b = DeviceClaim { node: 2, round: 20 };
            let drive_a = sim.drive_as(0, 1);
            let drive_b = sim.drive_as(0, 2);
            let initial = reservation::read_handoff_status(&drive_a).unwrap();
            let nexus = reservation::FcPrNexus::read(&drive_a).unwrap();
            assert!(matches!(
                catalog
                    .begin_drive_read_fence_on_target(
                        &serial,
                        route,
                        &drive,
                        a,
                        &initial,
                        Some(nexus)
                    )
                    .await
                    .unwrap(),
                DeviceFencePlan::Initial { .. }
            ));
            let issue = Uuid::new_v4();
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &drive,
                    a,
                    issue,
                    InitialRegistrationUpdate::IssueFrom(nexus),
                )
                .await
                .unwrap();
            assert!(matches!(
                reservation::fence_expected(&drive_a, a.reservation(), None).unwrap(),
                FenceOutcome::Fenced { .. }
            ));
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &drive,
                    a,
                    issue,
                    InitialRegistrationUpdate::Confirm,
                )
                .await
                .unwrap();
            let read_proof = || {
                BTreeMap::from([
                    (
                        serial.clone(),
                        reservation::read_fc_registration_evidence(&alternate_path).unwrap(),
                    ),
                    (
                        drive.clone(),
                        reservation::read_fc_registration_evidence(&drive_b).unwrap(),
                    ),
                ])
            };
            let Some(register_issued) = ordinary_issued else {
                // Worker A passed its outer admission, then the switch froze progress.
                assert!(
                    catalog
                        .may_advance_onboard_device(&serial, &drive)
                        .await
                        .unwrap()
                );
                let token = catalog
                    .start_onboard_fc_switch(&record, None)
                    .await
                    .unwrap();
                assert!(
                    !catalog
                        .may_advance_onboard_device(&serial, &drive)
                        .await
                        .unwrap()
                );
                assert!(
                    matches!(
                        catalog
                            .begin_drive_read_recovery(&serial, route, &drive, a)
                            .await,
                        Err(CatalogError::OnboardPaused)
                    ),
                    "冻结后旧恢复仍能清除首次围栏日志"
                );
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &read_proof(), None)
                    .await
                    .unwrap();
                let authority = catalog
                    .get_active_managed_library(&serial)
                    .await
                    .unwrap()
                    .unwrap()
                    .0;
                catalog
                    .confirm_onboard_raft_registration_at(&authority.to_library_config(), 1, 15)
                    .await
                    .unwrap();
                let observed = reservation::read_handoff_status(&drive_b).unwrap();
                assert!(matches!(
                    catalog
                        .begin_drive_read_fence_on_target(
                            &serial,
                            route,
                            &drive,
                            b,
                            &observed,
                            reservation::FcPrNexus::read(&drive_b)
                        )
                        .await
                        .unwrap(),
                    DeviceFencePlan::Initial { .. }
                ));
                let issue = Uuid::new_v4();
                catalog
                    .update_initial_registration(
                        &serial,
                        route,
                        &drive,
                        b,
                        issue,
                        InitialRegistrationUpdate::IssueFrom(
                            reservation::FcPrNexus::read(&drive_b).unwrap(),
                        ),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    reservation::fence_initial_registrations(
                        &drive_b,
                        &observed.keys,
                        None,
                        b.reservation()
                    )
                    .unwrap(),
                    FenceOutcome::Fenced { .. }
                ));
                catalog
                    .update_initial_registration(
                        &serial,
                        route,
                        &drive,
                        b,
                        issue,
                        InitialRegistrationUpdate::Confirm,
                    )
                    .await
                    .unwrap();
                catalog
                    .begin_drive_read_recovery(&serial, route, &drive, b)
                    .await
                    .unwrap();
                catalog
                    .confirm_idle_read_drive(&serial, route, &drive, b, (0, 0))
                    .await
                    .unwrap();
                continue;
            };
            catalog
                .begin_drive_read_recovery(&serial, route, &drive, a)
                .await
                .unwrap();
            // In the opposite order the journal is gone, so wait for Idle.
            assert!(matches!(
                catalog.start_onboard_fc_switch(&record, None).await,
                Err(CatalogError::OnboardPaused)
            ));
            catalog
                .confirm_idle_read_drive(&serial, route, &drive, a, (0, 0))
                .await
                .unwrap();

            let rekey = DeviceClaim { node: 1, round: 15 };
            if delayed {
                catalog
                    .record_quiesced_device(&serial, route, &drive, a)
                    .await
                    .unwrap();
                let before = reservation::read_handoff_status(&drive_a).unwrap();
                catalog
                    .begin_drive_read_fence(&serial, route, &drive, rekey, &before)
                    .await
                    .unwrap();
                catalog
                    .update_quiesced_rekey_target(
                        &serial,
                        route,
                        &drive,
                        a,
                        rekey,
                        Uuid::new_v4(),
                        true,
                        Some(nexus),
                    )
                    .await
                    .unwrap();
            }
            let observed = reservation::read_handoff_status(&drive_b).unwrap();
            assert!(matches!(
                catalog.begin_drive_read_fence_on_target(&serial, route, &drive, b, &observed, None).await.unwrap(),
                DeviceFencePlan::Existing(Some(prior)) if prior == a
            ));
            let issue = Uuid::new_v4();
            let dispatch = async || {
                catalog
                    .update_ordinary_device_fence(
                        &serial,
                        route,
                        &drive,
                        b,
                        issue,
                        true,
                        reservation::FcPrNexus::read(&drive_b),
                    )
                    .await?;
                assert!(matches!(
                    reservation::fence_expected(&drive_b, b.reservation(), Some(a.reservation()))
                        .unwrap(),
                    FenceOutcome::Fenced { .. }
                ));
                Ok::<_, CatalogError>(())
            };
            if register_issued {
                dispatch().await.unwrap();
            }

            let start = catalog.start_onboard_fc_switch(&record, None).await;
            if let Ok(token) = start {
                let issue = catalog
                    .update_ordinary_device_fence(
                        &serial,
                        route,
                        &drive,
                        b,
                        issue,
                        true,
                        reservation::FcPrNexus::read(&drive_b),
                    )
                    .await;
                let switch = catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &read_proof(), None)
                    .await;
                panic!("未完成接管被提前冻结，发令结果 {issue:?}，换绑结果 {switch:?}");
            }
            assert!(
                matches!(start, Err(CatalogError::OnboardPaused)),
                "{start:?}"
            );
            assert!(
                onboard_fc_switch_at(&catalog.db.create_trx().unwrap(), &serial)
                    .await
                    .unwrap()
                    .is_none()
            );
            if register_issued {
                assert!(
                    catalog
                        .update_ordinary_device_fence(
                            &serial,
                            route,
                            &drive,
                            b,
                            Uuid::new_v4(),
                            true,
                            None
                        )
                        .await
                        .is_err()
                );
            } else {
                dispatch().await.unwrap();
            }
            let b = if interrupted {
                // B preempted the stopped key, then exited before recording recovery.
                let successor = DeviceClaim { node: 3, round: 25 };
                let next = sim.drive_as(0, 3);
                let before = reservation::read_handoff_status(&next).unwrap();
                assert!(
                    matches!(catalog.begin_drive_read_fence(&serial,route,&drive,successor,&before).await.unwrap(),DeviceFencePlan::Existing(Some(prior)) if prior==b)
                );
                catalog
                    .update_ordinary_device_fence(
                        &serial,
                        route,
                        &drive,
                        successor,
                        Uuid::new_v4(),
                        true,
                        reservation::FcPrNexus::read(&next),
                    )
                    .await
                    .unwrap();
                assert!(matches!(
                    reservation::fence_expected(
                        &next,
                        successor.reservation(),
                        Some(b.reservation())
                    )
                    .unwrap(),
                    FenceOutcome::Fenced { .. }
                ));
                successor
            } else {
                b
            };
            catalog
                .begin_drive_read_recovery(&serial, route, &drive, b)
                .await
                .unwrap();
            assert!(matches!(
                catalog.start_onboard_fc_switch(&record, None).await,
                Err(CatalogError::OnboardPaused)
            ));
            catalog
                .confirm_idle_read_drive(&serial, route, &drive, b, (0, 0))
                .await
                .unwrap();

            let token = catalog
                .start_onboard_fc_switch(&record, None)
                .await
                .unwrap();
            let c = DeviceClaim { node: 3, round: 30 };
            let observed = reservation::read_handoff_status(&drive_b).unwrap();
            assert!(matches!(
                catalog
                    .begin_drive_read_fence_on_target(&serial, route, &drive, c, &observed, None)
                    .await,
                Err(CatalogError::OnboardPaused)
            ));
            let foreign = SimLibrary::new(1, 1, 1);
            let impostor = foreign.drive_as(0, 99);
            reservation::fence(&impostor, b.reservation()).unwrap();
            let mut wrong = read_proof();
            wrong.insert(
                drive.clone(),
                reservation::read_fc_registration_evidence(&impostor).unwrap(),
            );
            let result = catalog
                .commit_onboard_fc_switch(&record, token, alternate, &wrong, None)
                .await;
            assert!(
                matches!(&result,Err(e) if matches!(e.domain(),CatalogError::OnboardFenceUnconfirmed)),
                "{result:?}"
            );
            let rebound = catalog
                .commit_onboard_fc_switch(&record, token, alternate, &read_proof(), None)
                .await
                .unwrap();
            if delayed {
                use crate::scsi::transport::ScsiTransport;
                // Drain PREEMPTED UA so the delayed conditional REGISTER is evaluated.
                assert_eq!(
                    reservation::read_handoff_status(&drive_a).unwrap().keys,
                    [b.reservation().0]
                );
                let cdb = crate::scsi::cdb::persistent_reserve_out(0, 0, 24);
                let mut params = [0; 24];
                params[..8].copy_from_slice(&a.reservation().0.to_be_bytes());
                params[8..16].copy_from_slice(&rekey.reservation().0.to_be_bytes());
                assert!(matches!(
                    drive_a.execute_write(&cdb, &params, 1000),
                    Err(crate::error::TapeError::ReservationConflict { .. })
                ));
                assert_eq!(
                    reservation::read_handoff_status(&drive_b).unwrap().keys,
                    [b.reservation().0]
                );
            }
            assert_eq!(rebound.namespace, namespace);
            assert_eq!(rebound.changer_target_port.as_deref(), Some(alternate));
            assert!(matches!(
                onboard_fc_switch_at(&catalog.db.create_trx().unwrap(), &serial)
                    .await
                    .unwrap(),
                Some(OnboardFcSwitch::AwaitingRaft(1))
            ));
            assert!(reservation::read_handoff_status(&original_path).is_err());
        }
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用模拟机械手"]
    async fn fc_rebind_can_return_to_the_original_nexus_before_alternate_dispatch() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        for takeover_issued in [None, Some(true), Some(false)] {
            check_changer_rebind(&catalog, takeover_issued, false, false, false).await;
        }
        for issued in [true, false] {
            check_changer_rebind(&catalog, Some(issued), true, false, false).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 和模拟 FC"]
    async fn fc_rebind_after_takeover_receipt_before_ready() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        check_changer_rebind(&catalog, Some(true), false, true, false).await;
        check_changer_rebind(&catalog, Some(true), true, true, false).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB 与模拟 FC"]
    async fn fc_rebind_after_initial_local_rekey() {
        let _network = unsafe { foundationdb::boot() };
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        check_changer_rebind(&catalog, None, true, false, false).await;
    }

    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn fc_rebind_before_takeover_receipt() {
        let _net = unsafe { foundationdb::boot() };
        let catalog =
            ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap();
        for same in [false, true] {
            check_changer_rebind(&catalog, Some(true), same, true, true).await;
        }
    }

    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn attachment_failure_keeps_cluster_progress() {
        pending_non_fc(true).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn non_fc_release_waits_for_online() {
        pending_non_fc(false).await;
    }
    #[tokio::test]
    #[ignore = "隔离 FDB"]
    async fn admission_requires_model_evidence() {
        let _net = unsafe { foundationdb::boot() };
        let catalog =
            ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap();
        let prefix = Uuid::new_v4().simple().to_string();
        let serial = format!("{prefix}-CH");
        let bad = format!("{prefix}-OLD");
        let good = format!("{prefix}-GOOD");
        let input = LibraryOnboardInput {
            namespace: Uuid::new_v4(),
            changer_serial: serial.clone(),
            drive_serials: vec![format!("D-{serial}")],
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            auto_resume: None,
        };
        assert!(
            catalog
                .admit_library_onboard_at(input, None, Default::default())
                .await
                .is_err()
        );
        assert!(
            catalog
                .get_managed_library(&serial)
                .await
                .unwrap()
                .is_none()
        );
        for serial in [&bad, &good] {
            catalog
                .admit_library_onboard(LibraryOnboardInput {
                    namespace: Uuid::new_v4(),
                    changer_serial: serial.clone(),
                    drive_serials: vec![format!("D-{serial}")],
                    name: None,
                    changer_target_port: None,
                    requested_changer_target_port: None,
                    auto_resume: None,
                })
                .await
                .unwrap();
        }
        let mut old = catalog.get_managed_library(&bad).await.unwrap().unwrap();
        old.device_models.clear();
        let tr = catalog.db.create_trx().unwrap();
        tr.set(&library_key(&bad), &encode_library(&old));
        tr.commit().await.unwrap();
        assert!(catalog.get_managed_library(&bad).await.is_err());
        let managed = catalog.list_managed_libraries().await.unwrap();
        for s in [&bad, &good] {
            assert!(managed.iter().any(|l| l.changer_serial == *s));
        }
        let active = catalog.list_active_managed_libraries().await.unwrap();
        assert!(!active.iter().any(|(l, _)| l.changer_serial == bad));
        assert!(active.iter().any(|(l, _)| l.changer_serial == good));
        let (_, pending) = catalog
            .pending_raft_registrations_page(Some(&prefix), 64)
            .await
            .unwrap();
        assert!(!pending.iter().any(|(l, _)| l.changer_serial == bad));
        assert!(pending.iter().any(|(l, _)| l.changer_serial == good));
    }

    async fn pending_non_fc(attachment: bool) {
        let _net = unsafe { foundationdb::boot() };
        let catalog =
            ManagedCatalog::open(Some(&std::env::var("FDB_TEST_CLUSTER").unwrap())).unwrap();
        let serial = &format!("NFC-{}", Uuid::new_v4());
        let LibraryOnboardOutcome::Admitted {
            route,
            record,
            library,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace: Uuid::new_v4(),
                changer_serial: serial.clone(),
                drive_serials: vec![format!("D-{serial}")],
                name: None,
                changer_target_port: None,
                requested_changer_target_port: None,
                auto_resume: Some(true),
            })
            .await
            .unwrap()
        else {
            panic!()
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        if attachment {
            for reason in [
                "device_lock_failed: busy",
                "actor_attach_failed: no local directory",
                "fc_binding_unavailable: timeout",
            ] {
                catalog
                    .mark_initial_attachment_blocked(serial, reason)
                    .await
                    .unwrap();
                assert_eq!(
                    catalog
                        .get_library_onboard_by_serial(serial)
                        .await
                        .unwrap()
                        .as_ref(),
                    Some(&record)
                );
            }
            let blocked = catalog
                .mark_initial_attachment_blocked(serial, "catalog_mismatch: invalid namespace")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        } else {
            assert!(matches!(
                catalog
                    .begin_drive_ha_release(serial, route, Uuid::new_v4())
                    .await,
                Err(CatalogError::OnboardPaused)
            ));
        }
    }
    async fn check_changer_rebind(
        catalog: &ManagedCatalog,
        takeover_issued: Option<bool>,
        same_node: bool,
        after_receipt: bool,
        lost: bool,
    ) {
        use crate::scsi::{onboarding_test_fixture::SimLibrary, reservation};
        let namespace = Uuid::new_v4();
        let serial = format!("FC-BACK-{namespace}");
        let drive = format!("D-{namespace}");
        let original = "0x5000a00000000001";
        let alternate = "0x5000a00000000002";
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                changer_serial: serial.clone(),
                namespace,
                name: None,
                changer_target_port: Some(original.into()),
                requested_changer_target_port: Some(original.into()),
                auto_resume: Some(false),
                drive_serials: vec![drive.clone()],
            })
            .await
            .unwrap()
        else {
            panic!("首次纳管未受理")
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        let device = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
        device.enable_changer_pr();
        device.set_changer_pr_nexus(2, 0x5000000000000001, 2);
        let a = device.changer_as(1);
        let b = device.changer_as(2);
        let original_claim = DeviceClaim { node: 1, round: 10 };
        let original_nexus = reservation::FcPrNexus::read(&a).unwrap();
        let empty = reservation::read_handoff_status(&a).unwrap();
        catalog
            .begin_recall_changer_on_target(
                &serial,
                route,
                original_claim,
                &empty,
                Some(original_nexus),
            )
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        catalog
            .update_initial_registration(
                &serial,
                route,
                &serial,
                original_claim,
                issue,
                InitialRegistrationUpdate::IssueFrom(original_nexus),
            )
            .await
            .unwrap();
        reservation::fence(&a, original_claim.reservation()).unwrap();
        catalog
            .update_initial_registration(
                &serial,
                route,
                &serial,
                original_claim,
                issue,
                InitialRegistrationUpdate::Confirm,
            )
            .await
            .unwrap();
        if same_node && takeover_issued.is_none() {
            let next = DeviceClaim { node: 1, round: 11 };
            let observed = reservation::read_handoff_status(&a).unwrap();
            let plan = catalog
                .begin_recall_changer_on_target(
                    &serial,
                    route,
                    next,
                    &observed,
                    Some(original_nexus),
                )
                .await
                .unwrap();
            let DeviceFencePlan::Initial {
                local: Some((key, _)),
                ..
            } = plan
            else {
                panic!()
            };
            let id = Uuid::new_v4();
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &serial,
                    next,
                    id,
                    InitialRegistrationUpdate::IssueFrom(original_nexus),
                )
                .await
                .unwrap();
            reservation::fence_initial_registrations(
                &a,
                &observed.keys,
                Some(key),
                next.reservation(),
            )
            .unwrap();
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &serial,
                    next,
                    id,
                    InitialRegistrationUpdate::Confirm,
                )
                .await
                .unwrap();
            let token = catalog
                .start_onboard_fc_switch(&record, None)
                .await
                .unwrap();
            let proof = reservation::read_fc_registration_evidence(&b).unwrap();
            assert_eq!(proof.status.keys, [next.reservation().0]);
            let devices = BTreeMap::from([
                (serial.clone(), proof.clone()),
                (drive, reservation::PrRegistrationEvidence::empty_for_test()),
            ]);
            catalog
                .commit_onboard_fc_switch(&record, token, alternate, &devices, None)
                .await
                .unwrap();
            let authority = catalog
                .get_active_managed_library(&serial)
                .await
                .unwrap()
                .unwrap()
                .0;
            catalog
                .confirm_onboard_raft_registration_at(&authority.to_library_config(), 1, 20)
                .await
                .unwrap();
            let plan = catalog
                .begin_recall_changer_on_target(
                    &serial,
                    route,
                    DeviceClaim { node: 2, round: 21 },
                    &proof.status,
                    reservation::FcPrNexus::read(&b),
                )
                .await
                .unwrap();
            assert!(matches!(plan,DeviceFencePlan::Initial{prior:Some(holder),..} if holder==next));
            return;
        }
        catalog
            .confirm_recall_changer(&serial, route, original_claim)
            .await
            .unwrap();
        let candidate = DeviceClaim {
            node: if same_node { 1 } else { 2 },
            round: 15,
        };
        let dispatch_id = Uuid::new_v4();
        if same_node || after_receipt {
            catalog
                .record_quiesced_device(&serial, route, &serial, original_claim)
                .await
                .unwrap();
        }
        if after_receipt {
            let pending = DeviceClaim {
                node: original_claim.node,
                round: 12,
            };
            let observed = reservation::read_handoff_status(&a).unwrap();
            catalog
                .begin_recall_changer_on_target(
                    &serial,
                    route,
                    pending,
                    &observed,
                    Some(original_nexus),
                )
                .await
                .unwrap();
            catalog
                .update_quiesced_rekey_target(
                    &serial,
                    route,
                    &serial,
                    original_claim,
                    pending,
                    Uuid::new_v4(),
                    true,
                    None,
                )
                .await
                .unwrap();
        }
        device.set_changer_pr_nexus(3, 0x5000000000000003, 1);
        let next_path =
            reservation::FcPrNexus::read(&device.changer_as(if same_node { 1 } else { 3 }));
        let dispatch = async || {
            if same_node {
                catalog
                    .update_quiesced_rekey_target(
                        &serial,
                        route,
                        &serial,
                        original_claim,
                        candidate,
                        dispatch_id,
                        true,
                        next_path,
                    )
                    .await
            } else {
                catalog
                    .update_ordinary_device_fence(
                        &serial,
                        route,
                        &serial,
                        candidate,
                        dispatch_id,
                        true,
                        next_path,
                    )
                    .await
            }
        };
        if let Some(issued) = takeover_issued {
            let observed = reservation::read_handoff_status(&a).unwrap();
            assert!(
                matches!(catalog.begin_recall_changer_on_target(&serial, route, candidate, &observed, Some(original_nexus)).await.unwrap(), DeviceFencePlan::Existing(Some(holder)) if holder == original_claim)
            );
            if issued {
                dispatch().await.unwrap();
            }
        }
        if lost && same_node {
            // A new claim observes A0 before the delayed conditional A1 REGISTER takes effect.
            let observed = reservation::read_handoff_status(&a).unwrap();
            catalog
                .begin_recall_changer_on_target(
                    &serial,
                    route,
                    DeviceClaim { node: 1, round: 16 },
                    &observed,
                    Some(original_nexus),
                )
                .await
                .unwrap();
        }
        let stale = reservation::read_fc_registration_evidence(&b).unwrap();
        if after_receipt {
            device.set_changer_pr_nexus(3, 0x5000000000000003, 1);
            let next = device.changer_as(if same_node { 1 } else { 3 });
            assert!(matches!(
                if same_node {
                    reservation::rekey_quiesced(
                        &next,
                        original_claim.reservation(),
                        candidate.reservation(),
                    )
                } else {
                    reservation::fence_expected(
                        &next,
                        candidate.reservation(),
                        Some(original_claim.reservation()),
                    )
                }
                .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            if !lost {
                catalog
                    .remember_onboard_changer_pr(
                        &serial,
                        route,
                        candidate,
                        reservation::FcPrNexus::read(&next).unwrap(),
                    )
                    .await
                    .unwrap();
            }
            if lost && !same_node {
                let observed = reservation::read_handoff_status(&next).unwrap();
                catalog
                    .begin_recall_changer_on_target(
                        &serial,
                        route,
                        DeviceClaim { node: 3, round: 16 },
                        &observed,
                        Some(original_nexus),
                    )
                    .await
                    .unwrap();
            }
        }
        let proof = |transport: &dyn crate::scsi::transport::ScsiTransport| {
            BTreeMap::from([
                (
                    serial.clone(),
                    reservation::read_fc_registration_evidence(transport).unwrap(),
                ),
                (
                    drive.clone(),
                    reservation::PrRegistrationEvidence::empty_for_test(),
                ),
            ])
        };
        let token = catalog
            .start_onboard_fc_switch(&record, None)
            .await
            .unwrap();
        if takeover_issued.is_some() {
            assert!(dispatch().await.is_err());
        }
        if after_receipt {
            let mut old = proof(&b);
            old.insert(serial.clone(), stale);
            assert!(matches!(
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &old, None)
                    .await
                    .unwrap_err()
                    .domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
        }
        if takeover_issued.is_some() {
            let mut missing = proof(&b);
            missing.insert(
                serial.clone(),
                reservation::PrRegistrationEvidence::empty_for_test(),
            );
            assert!(matches!(
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &missing, None)
                    .await
                    .unwrap_err()
                    .domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
        }
        if takeover_issued == Some(false) {
            // The right key at a different initiator is not the original holder.
            let foreign = SimLibrary::with_serials(serial.clone(), vec![drive.clone()], 2, 1);
            foreign.enable_changer_pr();
            foreign.set_changer_pr_nexus(1, 0x5000000000000099, 1);
            foreign.set_changer_pr_nexus(2, 0x5000000000000001, 2);
            reservation::fence(&foreign.changer_as(1), original_claim.reservation()).unwrap();
            let mismatch = proof(&foreign.changer_as(2));
            assert!(matches!(
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &mismatch, None)
                    .await
                    .unwrap_err()
                    .domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
        }
        let original_read = reservation::read_fc_registration_evidence(&a).unwrap();
        if lost {
            assert!(
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &proof(&b), None)
                    .await
                    .is_err()
            );
        }
        let result = catalog
            .commit_onboard_fc_switch(
                &record,
                token,
                alternate,
                &proof(&b),
                lost.then_some(&original_read),
            )
            .await;
        if takeover_issued == Some(true) && !after_receipt {
            assert!(matches!(
                result.unwrap_err().domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
            return;
        }
        let rebound = result.expect("已结清的接管应允许换绑");
        let authority = catalog
            .get_active_managed_library(&serial)
            .await
            .unwrap()
            .unwrap()
            .0;
        catalog
            .confirm_onboard_raft_registration_at(&authority.to_library_config(), 1, 20)
            .await
            .unwrap();
        if takeover_issued.is_some() {
            assert!(matches!(dispatch().await, Err(CatalogError::OwnerFenced)));
            let original_claim = if after_receipt {
                candidate
            } else {
                original_claim
            };
            let successor = DeviceClaim { node: 2, round: 21 };
            let observed = reservation::read_handoff_status(&b).unwrap();
            assert!(
                matches!(catalog.begin_recall_changer_on_target(&serial, route, successor, &observed, reservation::FcPrNexus::read(&b)).await.unwrap(), DeviceFencePlan::Initial { prior: Some(holder), .. } if holder == original_claim)
            );
            let issue = Uuid::new_v4();
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &serial,
                    successor,
                    issue,
                    InitialRegistrationUpdate::IssueFrom(reservation::FcPrNexus::read(&b).unwrap()),
                )
                .await
                .unwrap();
            assert!(matches!(
                reservation::fence_initial_registrations(
                    &b,
                    &observed.keys,
                    None,
                    successor.reservation()
                )
                .unwrap(),
                reservation::FenceOutcome::Fenced { .. }
            ));
            catalog
                .update_initial_registration(
                    &serial,
                    route,
                    &serial,
                    successor,
                    issue,
                    InitialRegistrationUpdate::Confirm,
                )
                .await
                .unwrap();
            catalog
                .confirm_recall_changer(&serial, route, successor)
                .await
                .unwrap();
            catalog
                .check_recall_changer(&serial, route, successor)
                .await
                .unwrap();
            return;
        }
        let token = catalog
            .start_onboard_fc_switch(&rebound, None)
            .await
            .unwrap();
        catalog
            .commit_onboard_fc_switch(&rebound, token, original, &proof(&a), None)
            .await
            .unwrap();
        catalog
            .confirm_onboard_raft_registration_at(&library.to_library_config(), 2, 30)
            .await
            .unwrap();
        let claim = DeviceClaim { node: 1, round: 31 };
        let observed = reservation::read_handoff_status(&a).unwrap();
        assert!(matches!(
            catalog.begin_recall_changer_on_target(&serial, route, claim, &observed, Some(original_nexus)).await.unwrap(),
            DeviceFencePlan::Initial { local: Some((key, _)), .. } if key == original_claim.reservation()
        ));
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟 64 驱动器和固定 FDB 点查延迟"]
    async fn fc_rebind_full_library_fits_transaction_budget() {
        check_full_library_fc_switch(false).await;
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；模拟 64 驱动器"]
    async fn fc_rebind_full_library_rolls_back_bad_evidence() {
        check_full_library_fc_switch(true).await;
    }

    async fn check_full_library_fc_switch(verify_rollback: bool) {
        use crate::scsi::{
            onboarding_test_fixture::SimLibrary,
            reservation::{self, FenceOutcome, PrRegistrationEvidence},
        };
        use drive_ownership::{FC_SWITCH_POINT_READ_DELAY, Phase, Record};
        use std::time::Duration;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        boot_fdb();
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let namespace = Uuid::new_v4();
        // Sort the changer before the drives so its journal has been staged
        // before the commit encounters the last drive's mismatched evidence.
        let serial = format!("C-FC-BUDGET-{namespace}");
        let drives: Vec<_> = (0..64).map(|i| format!("D-{namespace}-{i:02}")).collect();
        let original = "0x5000a00000000001";
        let alternate = "0x5000a00000000002";
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace,
                changer_serial: serial.clone(),
                drive_serials: drives.clone(),
                name: None,
                changer_target_port: Some(original.into()),
                requested_changer_target_port: Some(original.into()),
                auto_resume: Some(false),
            })
            .await
            .unwrap()
        else {
            panic!("首次纳管未受理");
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        let sim = SimLibrary::with_serials(&serial, drives.clone(), 2, 1);
        sim.enable_changer_pr();
        sim.set_changer_pr_nexus(2, 0x5000000000000002, 2);
        let original_path = sim.changer_as(1);
        let alternate_path = sim.changer_as(2);
        let claim = DeviceClaim { node: 1, round: 10 };
        let empty = reservation::read_handoff_status(&original_path).unwrap();
        let nexus = reservation::FcPrNexus::read(&original_path).unwrap();
        catalog
            .begin_recall_changer_on_target(&serial, route, claim, &empty, Some(nexus))
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        catalog
            .update_initial_registration(
                &serial,
                route,
                &serial,
                claim,
                issue,
                InitialRegistrationUpdate::IssueFrom(nexus),
            )
            .await
            .unwrap();
        assert!(matches!(
            reservation::fence_expected(&original_path, claim.reservation(), None).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        catalog
            .update_initial_registration(
                &serial,
                route,
                &serial,
                claim,
                issue,
                InitialRegistrationUpdate::Confirm,
            )
            .await
            .unwrap();
        catalog
            .confirm_recall_changer(&serial, route, claim)
            .await
            .unwrap();

        let mut proof = BTreeMap::from([(
            serial.clone(),
            reservation::read_fc_registration_evidence(&alternate_path).unwrap(),
        )]);
        let idle = Record {
            claim,
            phase: Phase::Idle,
            densities: 0,
            write_densities: 0,
            write_after_unix_ms: None,
            recall_mount: None,
            identity_wait: false,
        };
        let tr = catalog.db.create_trx().unwrap();
        for (i, drive) in drives.iter().enumerate() {
            let lun = sim.drive_as(i, 1);
            tr.set(
                &drive_ownership::predecessor_path_key(namespace, &serial, drive),
                &serde_json::to_vec(&(claim, reservation::FcPrNexus::read(&lun).unwrap())).unwrap(),
            );
            assert!(matches!(
                reservation::fence_expected(&lun, claim.reservation(), None).unwrap(),
                FenceOutcome::Fenced { .. }
            ));
            proof.insert(
                drive.clone(),
                reservation::read_fc_registration_evidence(&lun).unwrap(),
            );
            drive_ownership::store(
                &tr,
                &drive_ownership::owner_key(namespace, &serial, drive),
                idle,
            )
            .unwrap();
        }
        tr.commit().await.unwrap();

        let token = catalog
            .start_onboard_fc_switch(&record, None)
            .await
            .unwrap();
        if verify_rollback {
            let last = drives.last().unwrap();
            let valid = proof
                .insert(last.clone(), PrRegistrationEvidence::empty_for_test())
                .unwrap();
            assert!(matches!(
                catalog
                    .commit_onboard_fc_switch(&record, token, alternate, &proof, None)
                    .await
                    .unwrap_err()
                    .domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
            assert!(matches!(
                catalog
                    .cancel_onboard_fc_switch(&record, token, &proof, None)
                    .await
                    .unwrap_err()
                    .domain(),
                CatalogError::OnboardFenceUnconfirmed
            ));
            proof.insert(last.clone(), valid);
            let tr = catalog.db.create_trx().unwrap();
            assert_eq!(
                onboard_by_serial_at(&tr, &serial).await.unwrap(),
                Some(record.clone())
            );
            assert!(matches!(
                onboard_fc_switch_at(&tr, &serial).await.unwrap(),
                Some(OnboardFcSwitch::Preparing { token: saved, .. }) if saved == token
            ));
            assert_eq!(
                drive_ownership::recall::ready_changer_at(&tr, namespace, &serial)
                    .await
                    .unwrap(),
                Some(claim)
            );
            assert_eq!(
                catalog
                    .initial_pr_journal_state(&serial, route, &serial)
                    .await
                    .unwrap(),
                None
            );

            // The last drive's sampled owner must still participate in the commit.
            let validation = catalog.db.create_trx().unwrap();
            drive_ownership::settle_onboard_fc_switch_at(
                &validation,
                namespace,
                &serial,
                &proof,
                None,
                0x5000_a000_0000_0002,
            )
            .await
            .unwrap();
            let concurrent = catalog.db.create_trx().unwrap();
            drive_ownership::store(
                &concurrent,
                &drive_ownership::owner_key(namespace, &serial, last),
                Record {
                    write_densities: 1,
                    ..idle
                },
            )
            .unwrap();
            concurrent.commit().await.unwrap();
            assert_eq!(validation.commit().await.unwrap_err().code(), 1020);
        }

        let started = std::time::Instant::now();
        let rebound = tokio::time::timeout(
            Duration::from_secs(7),
            FC_SWITCH_POINT_READ_DELAY.scope(
                Duration::from_millis(20),
                catalog.commit_onboard_fc_switch(&record, token, alternate, &proof, None),
            ),
        )
        .await
        .expect("满配 FC 换绑未在测试截止前返回")
        .expect("满配 FC 换绑应在 FDB 事务预算内提交");
        let elapsed = started.elapsed();
        eprintln!("64 驱动器 FC 换绑提交耗时 {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(rebound.changer_target_port.as_deref(), Some(alternate));
        let tr = catalog.db.create_trx().unwrap();
        assert!(matches!(
            onboard_fc_switch_at(&tr, &serial).await.unwrap(),
            Some(OnboardFcSwitch::AwaitingRaft(1))
        ));
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
    async fn fc_rebind_revokes_old_round_and_waits_for_raft() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let namespace = Uuid::new_v4();
        let serial = format!("FC-{namespace}");
        let drive = format!("D-{namespace}");
        let original = "0x500507630f001111";
        let alternate = "0x500507630f002222";
        let input = LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace,
            name: Some("FC 库".into()),
            changer_target_port: Some(original.into()),
            requested_changer_target_port: Some(original.into()),
            auto_resume: Some(false),
            drive_serials: vec![drive.clone()],
        };
        let LibraryOnboardOutcome::Admitted {
            library,
            route,
            record,
        } = catalog.admit_library_onboard(input.clone()).await.unwrap()
        else {
            panic!("首次纳管未受理")
        };
        catalog
            .confirm_onboard_raft_registration(&library.to_library_config())
            .await
            .unwrap();
        let empty = || crate::scsi::reservation::PrRegistrationEvidence::empty_for_test();
        let token = catalog
            .start_onboard_fc_switch(&record, None)
            .await
            .unwrap();
        assert!(
            !catalog
                .may_advance_onboard_device(&serial, &serial)
                .await
                .unwrap()
        );
        let proof = BTreeMap::from([(serial.clone(), empty()), (drive, empty())]);
        use crate::scsi::{onboarding_test_fixture::SimLibrary, reservation};
        let foreign = SimLibrary::with_serials(serial.clone(), record.drive_serials.clone(), 2, 1);
        foreign.enable_changer_pr();
        let path = foreign.changer_as(1);
        reservation::fence(&path, DeviceClaim { node: 9, round: 77 }.reservation()).unwrap();
        let registered = reservation::read_fc_registration_evidence(&path).unwrap();
        let raft = async || {
            catalog
                .db
                .create_trx()
                .unwrap()
                .get(&onboard_raft_registration_key(namespace), false)
                .await
                .unwrap()
                .map(|v| v.to_vec())
        };
        let before = raft().await.unwrap();
        assert!(matches!(
            catalog
                .commit_onboard_fc_switch(&record, token, alternate, &proof, Some(&registered))
                .await
                .unwrap_err()
                .domain(),
            CatalogError::OnboardFenceUnconfirmed
        ));
        assert_eq!(raft().await, Some(before));
        assert_eq!(
            catalog
                .onboard_fc_switch_record(&serial, token)
                .await
                .unwrap()
                .unwrap()
                .changer_target_port
                .as_deref(),
            Some(original)
        );
        let updated = catalog
            .commit_onboard_fc_switch(&record, token, alternate, &proof, None)
            .await
            .unwrap();
        assert_eq!(updated.namespace, namespace);
        assert_eq!(
            updated.requested_changer_target_port.as_deref(),
            Some(original)
        );
        assert_eq!(updated.changer_target_port.as_deref(), Some(alternate));
        assert!(matches!(
            catalog.admit_library_onboard(input).await.unwrap(),
            LibraryOnboardOutcome::Existing { .. }
        ));
        assert!(
            catalog
                .confirm_onboard_raft_registration(&library.to_library_config())
                .await
                .is_err()
        );
        let rebound = catalog
            .get_active_managed_library(&serial)
            .await
            .unwrap()
            .unwrap()
            .0;
        let claim = DeviceClaim { node: 1, round: 12 };
        assert!(
            catalog
                .begin_recall_changer(&serial, route, claim, &proof[&serial].status)
                .await
                .is_err()
        );
        catalog
            .confirm_onboard_raft_registration_at(&rebound.to_library_config(), 1, 20)
            .await
            .unwrap();
        assert!(
            catalog
                .begin_recall_changer(&serial, route, claim, &proof[&serial].status)
                .await
                .is_err()
        );
        let fresh = DeviceClaim { node: 1, round: 21 };
        catalog
            .begin_recall_changer(&serial, route, fresh, &proof[&serial].status)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
    async fn max_drive_onboard_batches_latency_and_preserves_conflict_reads() {
        use super::*;
        use std::time::Duration;

        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let input = || {
            let namespace = Uuid::new_v4();
            LibraryOnboardInput {
                changer_serial: format!("CH-BATCH-{namespace}"),
                namespace,
                name: None,
                changer_target_port: None,
                auto_resume: None,
                requested_changer_target_port: None,
                drive_serials: (0..64).map(|i| format!("D-{namespace}-{i:02}")).collect(),
            }
        };
        let delayed_input = input();
        let normalized = validate_onboard_input(delayed_input.clone()).unwrap();
        let tr = catalog.db.create_trx().unwrap();
        let conflict = tokio::time::timeout(
            Duration::from_secs(2),
            onboard_scope_conflict(
                &normalized,
                |key| {
                    let read = tr.get(&key, false);
                    let delayed = tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok(read.await?)
                    });
                    async move { delayed.await.unwrap() }
                },
                |prefix| {
                    let read = requests::prefix_has_rows(&tr, &prefix);
                    let delayed = tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        read.await
                    });
                    async move { delayed.await.unwrap() }
                },
            ),
        )
        .await
        .expect("满配设备与 namespace 检查应能在事务预算内完成")
        .unwrap();
        assert_eq!(conflict, None);
        assert!(
            matches!(catalog.admit_library_onboard(delayed_input).await.unwrap(),
            LibraryOnboardOutcome::Admitted { library, .. } if library.drive_serials.len() == 64)
        );

        for device_race in [true, false] {
            let request = input();
            let normalized = validate_onboard_input(request.clone()).unwrap();
            let validation = catalog.db.create_trx().unwrap();
            assert_eq!(
                onboard_conflict_at(&validation, &normalized).await.unwrap(),
                None
            );
            let contender = catalog.db.create_trx().unwrap();
            let expected = if device_race {
                contender.set(
                    &device_owner_key(normalized.devices.last().unwrap()),
                    b"OTHER-LIB",
                );
                "OTHER-LIB"
            } else {
                let kind = *cleanup::NAMESPACE_ROWS.last().unwrap();
                let mut row = key(kind);
                row.extend_from_slice(request.namespace.as_bytes());
                row.push(1);
                contender.set(&row, b"occupied");
                "目标 namespace 存在未清除的目录记录"
            };
            contender.commit().await.unwrap();
            validation.set(
                &onboard_record_key(&request.changer_serial),
                b"must not commit",
            );
            assert_eq!(validation.commit().await.unwrap_err().code(), 1020);
            assert!(
                matches!(catalog.admit_library_onboard(request.clone()).await.unwrap(),
                LibraryOnboardOutcome::Conflict(reason) if reason.contains(expected))
            );
            assert!(
                catalog
                    .get_library_onboard_by_serial(&request.changer_serial)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn readiness_onboard_receipts_are_pipelined_in_scope_order() {
        use super::*;
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::time::Duration;

        let serials: Vec<_> = (0..ONBOARD_READ_BATCH_SIZE * 2 + 2)
            .map(|i| format!("LIB-{i:04}"))
            .collect();
        let scope: Vec<_> = serials.iter().map(String::as_str).collect();
        for blocked_at_tail in [false, true] {
            let mut rows = BTreeMap::new();
            for (i, serial) in scope.iter().enumerate() {
                let phase = if blocked_at_tail && i >= ONBOARD_READ_BATCH_SIZE * 2 {
                    LibraryOnboardPhase::Blocked
                } else {
                    LibraryOnboardPhase::Online
                };
                let record = LibraryOnboardRecord {
                    changer_serial: (*serial).to_owned(),
                    namespace: Uuid::new_v4(),
                    name: None,
                    changer_target_port: None,
                    auto_resume: false,
                    requested_changer_target_port: None,
                    drive_serials: vec!["DRIVE".into()],
                    phase,
                    reason: None,
                    updated_at_millis: 1,
                };
                rows.insert(onboard_record_key(serial), encode_onboard_record(&record));
            }
            let rows = Arc::new(rows);
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                first_pending_onboard_in_snapshot(&scope, |key| {
                    let rows = rows.clone();
                    // Match FoundationDB's eager reads and inject independent network delays.
                    let task = tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        rows.get(&key).cloned()
                    });
                    async move { Ok(task.await.unwrap()) }
                }),
            )
            .await
            .expect("批量检查应在探针事务预算内完成")
            .unwrap();
            assert_eq!(
                result.as_ref().map(|record| record.changer_serial.as_str()),
                blocked_at_tail.then(|| scope[ONBOARD_READ_BATCH_SIZE * 2])
            );
        }
    }

    use super::*;

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER"]
    async fn active_library_listing_preserves_every_route_across_pages() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let prefix = format!("PAGED-{}", Uuid::new_v4().simple());
        let mut expected = Vec::new();
        for i in (0..145).rev() {
            let serial = format!("{prefix}-{i:03}");
            let namespace = Uuid::new_v4();
            let LibraryOnboardOutcome::Admitted { route, .. } = catalog
                .admit_library_onboard(LibraryOnboardInput {
                    namespace,
                    changer_serial: serial.clone(),
                    name: None,
                    changer_target_port: None,
                    auto_resume: None,
                    requested_changer_target_port: None,
                    drive_serials: vec![format!("DRV-{serial}")],
                })
                .await
                .unwrap()
            else {
                panic!("新带库必须成功登记");
            };
            expected.push((serial, route));
        }
        expected.reverse();
        let listed: Vec<_> = catalog
            .list_active_managed_libraries()
            .await
            .unwrap()
            .into_iter()
            .filter(|(library, _)| library.changer_serial.starts_with(&prefix))
            .map(|(library, route)| (library.changer_serial, route))
            .collect();
        assert_eq!(listed, expected);
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER；使用合成设备证明"]
    async fn onboard_check_requires_all_64_current_proofs_before_deadline() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let namespace = Uuid::new_v4();
        let serial = format!("CHK-{namespace}");
        let drives: Vec<_> = (0..64).map(|i| format!("{namespace}-{i:02}")).collect();

        let LibraryOnboardOutcome::Admitted { route, .. } = catalog
            .admit_library_onboard(LibraryOnboardInput {
                namespace,
                changer_serial: serial.clone(),
                drive_serials: drives.clone(),
                name: None,
                changer_target_port: None,
                auto_resume: None,
                requested_changer_target_port: None,
            })
            .await
            .unwrap()
        else {
            panic!("新带库应完成准入");
        };
        let claim = DeviceClaim { node: 1, round: 1 };
        let empty = crate::scsi::reservation::PrStatus {
            generation: 0,
            keys: vec![],
            holder: None,
        };
        catalog
            .begin_recall_changer(&serial, route, claim, &empty)
            .await
            .unwrap();
        let issue = Uuid::new_v4();
        for update in [
            crate::managed_catalog::InitialRegistrationUpdate::Issue,
            crate::managed_catalog::InitialRegistrationUpdate::Confirm,
        ] {
            catalog
                .update_initial_registration(&serial, route, &serial, claim, issue, update)
                .await
                .unwrap();
        }
        catalog
            .confirm_recall_changer(&serial, route, claim)
            .await
            .unwrap();
        let mut inventory = serde_json::json!({
            "num_of_slots": 8, "num_of_ieslots": 1,
            "scsi_vendor_id": "SIM", "scsi_product_id": "TAPE-RS CHANGER",
            "scsi_firmware_revision": "0001", "library_serial": serial,
            "owner": 1, "round": 1, "observed_at": (chrono::Utc::now() - chrono::TimeDelta::seconds(91)).to_rfc3339(),
            "slot_layout": {"storage_start": 1001, "ie_start": 501},
            "volumes": [],
            "drives": drives.iter().enumerate().map(|(i, drive)| serde_json::json!({
                "serial": drive, "address": 256+i, "barcode": null,
            })).collect::<Vec<_>>(),
        });
        catalog
            .record_changer_inventory(&serial, route, claim, &inventory)
            .await
            .unwrap();
        let check = OnboardCheck {
            id: Uuid::new_v4(),
            changer: claim,
        };
        assert!(matches!(
            catalog
                .start_onboard_check(&serial, check)
                .await
                .unwrap_err()
                .domain(),
            CatalogError::Incomplete
        ));
        catalog
            .confirm_onboard_raft_registration(&crate::daemon::multilib::LibraryConfig {
                changer_serial: serial.clone(),
                changer_target_port: None,
                drive_serials: drives.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            catalog.start_onboard_check(&serial, check).await.unwrap(),
            OnboardCheckStart::Started
        );
        let tr = catalog.db.create_trx().unwrap();
        for (i, drive) in drives.iter().enumerate() {
            drive_ownership::store(
                &tr,
                &drive_ownership::owner_key(namespace, &serial, drive),
                drive_ownership::Record {
                    identity_wait: false,
                    recall_mount: None,
                    claim,
                    phase: drive_ownership::Phase::Idle,
                    densities: 0,
                    write_densities: 0,
                    write_after_unix_ms: None,
                },
            )
            .unwrap();
            let proof = OnboardDriveProof {
                check: if i == 63 { Uuid::new_v4() } else { check.id },
                claim,
            };
            tr.set(
                &onboard_drive_proof_key(&serial, drive),
                &serde_json::to_vec(&proof).unwrap(),
            );
        }
        tr.commit().await.unwrap();
        let deadline = || std::time::Instant::now() + ONBOARD_CHECK_WINDOW;
        assert!(
            !catalog
                .finish_onboard_check(&serial, check, deadline())
                .await
                .unwrap()
        );
        assert!(
            catalog
                .publish_onboard_drive_proof(&serial, &drives[63], claim, check)
                .await
                .unwrap()
        );
        assert!(
            !catalog
                .finish_onboard_check(&serial, check, deadline())
                .await
                .unwrap(),
            "完备设备证明不能用超过 90 秒的库存发布首次上线"
        );
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryOnboardPhase::Onboarding
        );
        assert!(
            catalog
                .changer_inventory_was_recorded(&serial, route, claim, &inventory)
                .await
                .unwrap()
        );
        let expired = inventory.clone();
        inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        catalog
            .record_changer_inventory(&serial, route, claim, &inventory)
            .await
            .unwrap();
        assert!(
            !catalog
                .changer_inventory_was_recorded(&serial, route, claim, &expired)
                .await
                .unwrap()
        );
        let tr = catalog.db.create_trx().unwrap();
        control::logical_libraries::note_mechanical_observation_stale(&tr, namespace, &serial);
        tr.commit().await.unwrap();
        assert!(
            !catalog
                .finish_onboard_check(&serial, check, deadline())
                .await
                .unwrap(),
            "采集后的机械动作会使库存失效，即便仍在 90 秒内"
        );
        inventory["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
        catalog
            .record_changer_inventory(&serial, route, claim, &inventory)
            .await
            .unwrap();
        let check = OnboardCheck {
            id: Uuid::new_v4(),
            changer: claim,
        };
        assert_eq!(
            catalog.start_onboard_check(&serial, check).await.unwrap(),
            OnboardCheckStart::Started
        );
        for drive in &drives {
            assert!(
                catalog
                    .publish_onboard_drive_proof(&serial, drive, claim, check)
                    .await
                    .unwrap()
            );
        }
        let drive = &drives[63];
        let successor = DeviceClaim { node: 2, round: 2 };
        let tr = catalog.db.create_trx().unwrap();
        let owner_key = drive_ownership::owner_key(namespace, &serial, drive);
        let mut owner = drive_ownership::current(&tr, &owner_key)
            .await
            .unwrap()
            .unwrap();
        owner.claim = successor;
        drive_ownership::store(&tr, &owner_key, owner).unwrap();
        tr.commit().await.unwrap();
        assert!(matches!(
            catalog
                .publish_onboard_drive_proof(&serial, drive, claim, check)
                .await
                .unwrap_err()
                .domain(),
            CatalogError::OwnerFenced
        ));
        assert!(
            !catalog
                .finish_onboard_check(&serial, check, deadline())
                .await
                .unwrap(),
            "旧轮次的证明必须阻止整库上线"
        );
        assert!(
            catalog
                .publish_onboard_drive_proof(&serial, drive, successor, check)
                .await
                .unwrap()
        );
        // Exercise the final deadline check even when every point read succeeds.
        let tr = catalog.db.create_trx().unwrap();
        assert!(
            !try_complete_onboarding_at(&tr, &serial, check, std::time::Instant::now())
                .await
                .unwrap()
        );
        assert!(
            catalog
                .finish_onboard_check(&serial, check, deadline())
                .await
                .unwrap()
        );
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryOnboardPhase::Online
        );
    }

    fn sample_input() -> LibraryOnboardInput {
        LibraryOnboardInput {
            changer_serial: "LIB-01".into(),
            namespace: Uuid::new_v4(),
            name: Some("primary-lib".into()),
            changer_target_port: Some("500507630F000102".into()),
            auto_resume: None,
            requested_changer_target_port: Some("500507630F000102".into()),
            drive_serials: vec!["DRV-02".into(), "DRV-01".into()],
        }
    }

    #[test]
    fn validate_onboard_input_normalizes_drives_and_fc_port() {
        let normalized = validate_onboard_input(sample_input()).unwrap();
        assert_eq!(normalized.drive_serials, vec!["DRV-01", "DRV-02"]);
        assert_eq!(normalized.devices, vec!["DRV-01", "DRV-02", "LIB-01"]);
        assert_eq!(
            normalized.changer_target_port.as_deref(),
            Some("0x500507630f000102")
        );
    }

    #[test]
    fn validate_onboard_input_rejects_invalid_boundaries() {
        let mut nil_ns = sample_input();
        nil_ns.namespace = Uuid::nil();
        assert!(validate_onboard_input(nil_ns).is_err());

        let mut no_drives = sample_input();
        no_drives.drive_serials.clear();
        assert!(validate_onboard_input(no_drives).is_err());

        let mut dup_drives = sample_input();
        dup_drives.drive_serials = vec!["DRV-01".into(), "DRV-01".into()];
        assert!(validate_onboard_input(dup_drives).is_err());

        let mut same_as_changer = sample_input();
        same_as_changer.drive_serials = vec!["LIB-01".into()];
        assert!(validate_onboard_input(same_as_changer).is_err());

        let mut bad_port = sample_input();
        bad_port.changer_target_port = Some("not-a-wwpn".into());
        assert!(validate_onboard_input(bad_port).is_err());
    }

    #[test]
    fn onboard_certificate_round_trips_and_rejects_tampering() {
        let ns = Uuid::new_v4();

        let devices = vec!["DRV-01".to_owned(), "LIB-01".to_owned()];
        let cert = encode_onboard_certificate(ns, "LIB-01", &devices);
        assert!(onboard_device_certificate(&cert, ns, "LIB-01", &devices).is_ok());
        assert!(onboard_device_certificate(&cert, Uuid::new_v4(), "LIB-01", &devices).is_err());
        assert!(onboard_device_certificate(&cert, ns, "LIB-02", &devices).is_err());
        assert!(onboard_device_certificate(&cert, ns, "LIB-01", &["LIB-01".to_owned()]).is_err());
        assert!(decode_onboard_certificate(b"N{}").is_err());
    }

    #[test]
    fn onboard_phase_transitions_enforce_state_machine_invariants() {
        let base = LibraryOnboardRecord {
            changer_serial: "LIB-01".into(),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            auto_resume: false,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-01".into()],
            phase: LibraryOnboardPhase::Onboarding,
            reason: None,
            updated_at_millis: 100,
        };
        // onboarding -> blocked requires non-empty reason
        assert!(
            transition_onboard_record(base.clone(), LibraryOnboardPhase::Blocked, None, 200)
                .is_err()
        );
        let blocked = transition_onboard_record(
            base.clone(),
            LibraryOnboardPhase::Blocked,
            Some("inventory timeout".into()),
            200,
        )
        .unwrap();
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        assert_eq!(blocked.reason.as_deref(), Some("inventory timeout"));

        // blocked -> online auto-resumes and clears reason (e.g. after node restart / takeover)
        let auto_online =
            transition_onboard_record(blocked.clone(), LibraryOnboardPhase::Online, None, 250)
                .unwrap();
        assert_eq!(auto_online.phase, LibraryOnboardPhase::Online);
        assert_eq!(auto_online.reason, None);

        // blocked -> onboarding clears reason
        let resumed =
            transition_onboard_record(blocked, LibraryOnboardPhase::Onboarding, None, 300).unwrap();
        assert_eq!(resumed.phase, LibraryOnboardPhase::Onboarding);
        assert_eq!(resumed.reason, None);

        // onboarding -> online
        let online =
            transition_onboard_record(resumed, LibraryOnboardPhase::Online, None, 400).unwrap();
        assert_eq!(online.phase, LibraryOnboardPhase::Online);

        // online is terminal (idempotent online ok, downgrade rejected)
        assert_eq!(
            transition_onboard_record(online.clone(), LibraryOnboardPhase::Online, None, 500)
                .unwrap()
                .phase,
            LibraryOnboardPhase::Online
        );
        assert!(
            transition_onboard_record(
                online.clone(),
                LibraryOnboardPhase::Blocked,
                Some("late err".into()),
                500
            )
            .is_err()
        );
        assert!(
            transition_onboard_record(online, LibraryOnboardPhase::Onboarding, None, 500).is_err()
        );
    }

    #[test]
    fn matches_record_checks_canonical_user_request_only() {
        let ns = Uuid::new_v4();
        let first_record = LibraryOnboardRecord {
            changer_serial: "LIB-IDEMP".into(),
            namespace: ns,
            name: Some("lab".into()),
            changer_target_port: Some("0x500507630f001111".into()),
            auto_resume: false,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-A".into(), "DRV-B".into()],
            phase: LibraryOnboardPhase::Onboarding,
            reason: None,
            updated_at_millis: 100,
        };

        // Concurrent identical PUT omitting changer_target_port that auto-discovered a different port
        // (and even a different transient drive list) must match on canonical user request!
        let second_input = validate_onboard_input(LibraryOnboardInput {
            changer_serial: "LIB-IDEMP".into(),
            namespace: ns,
            name: Some("lab".into()),
            changer_target_port: Some("0x500507630f002222".into()),
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-A".into()],
        })
        .unwrap();
        assert!(matches_record(&second_input, &first_record));

        // Changing any canonical user request field must NOT match (returns Conflict).
        let diff_port = validate_onboard_input(LibraryOnboardInput {
            changer_serial: "LIB-IDEMP".into(),
            namespace: ns,
            name: Some("lab".into()),
            changer_target_port: Some("0x500507630f001111".into()),
            auto_resume: None,
            requested_changer_target_port: Some("0x500507630f001111".into()),
            drive_serials: vec!["DRV-A".into(), "DRV-B".into()],
        })
        .unwrap();
        assert!(!matches_record(&diff_port, &first_record));

        let diff_name = validate_onboard_input(LibraryOnboardInput {
            changer_serial: "LIB-IDEMP".into(),
            namespace: ns,
            name: Some("other".into()),
            changer_target_port: Some("0x500507630f001111".into()),
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec!["DRV-A".into(), "DRV-B".into()],
        })
        .unwrap();
        assert!(!matches_record(&diff_name, &first_record));
    }

    fn boot_fdb() {
        static BOOT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        BOOT.get_or_init(|| {
            let net = unsafe { foundationdb::boot() };
            std::mem::forget(net);
        });
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fdb_registry_admit_idempotency_transitions_and_logical_enablement() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        boot_fdb();
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();

        let op = Uuid::new_v4();
        let ns = Uuid::new_v4();
        let serial = format!("ONB-{}", &op.simple().to_string()[..8]);
        let drive_a = format!("DRV-A-{}", &op.simple().to_string()[..8]);
        let drive_b = format!("DRV-B-{}", &op.simple().to_string()[..8]);

        let input = LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace: ns,
            name: Some("lab-lib".into()),
            changer_target_port: Some("0x500507630f000102".into()),
            auto_resume: None,
            requested_changer_target_port: Some("0x500507630f000102".into()),
            drive_serials: vec![drive_b.clone(), drive_a.clone()],
        };

        let admitted = catalog.admit_library_onboard(input.clone()).await.unwrap();
        let (library, route, record) = match admitted {
            LibraryOnboardOutcome::Admitted {
                library,
                route,
                record,
            } => (library, route, record),
            other => panic!("expected Admitted, got {other:?}"),
        };
        assert_eq!(library.changer_serial, serial);
        assert_eq!(
            library.drive_serials,
            vec![drive_a.clone(), drive_b.clone()]
        );
        assert_eq!(record.phase, LibraryOnboardPhase::Onboarding);

        // Listed in authoritative FDB registry + active routes
        let listed = catalog.list_active_managed_libraries().await.unwrap();
        assert!(
            listed
                .iter()
                .any(|(lib, active)| lib.changer_serial == serial && *active == route)
        );
        // Recognized as drive-HA devices
        let mut expected_devices = vec![drive_a.clone(), drive_b.clone(), serial.clone()];
        expected_devices.sort();
        assert_eq!(
            catalog.drive_ha_devices(&serial, route).await.unwrap(),
            Some(expected_devices)
        );

        // Idempotent replay with same operation & payload returns Existing
        assert!(matches!(
            catalog.admit_library_onboard(input.clone()).await.unwrap(),
            LibraryOnboardOutcome::Existing { .. }
        ));

        // Same operation with mismatched payload returns Conflict
        let mut mutated = input.clone();
        mutated.name = Some("other-name".into());
        assert!(matches!(
            catalog.admit_library_onboard(mutated).await.unwrap(),
            LibraryOnboardOutcome::Conflict(_)
        ));

        // A concurrent or repeated submission converges on the first directory UUID.
        let mut dup_serial = input.clone();
        dup_serial.namespace = Uuid::new_v4();
        assert!(matches!(
            catalog.admit_library_onboard(dup_serial).await.unwrap(),
            LibraryOnboardOutcome::Existing { record, .. } if record.namespace == ns
        ));

        let dup_drive = LibraryOnboardInput {
            changer_serial: format!("ONB2-{}", &op.simple().to_string()[..8]),
            namespace: Uuid::new_v4(),
            name: None,
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drive_a.clone()],
        };
        assert!(matches!(
            catalog.admit_library_onboard(dup_drive).await.unwrap(),
            LibraryOnboardOutcome::Conflict(_)
        ));

        // onboarding -> blocked -> resumed -> online
        let blocked = catalog
            .mark_library_onboard_blocked_if_onboarding(&record, "changer fence failed")
            .await
            .unwrap();
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        assert_eq!(blocked.reason.as_deref(), Some("changer fence failed"));

        let resumed = catalog.admit_library_onboard(input).await.unwrap();
        assert!(matches!(
            resumed,
            LibraryOnboardOutcome::Resumed { ref record, .. }
                if record.phase == LibraryOnboardPhase::Onboarding && record.reason.is_none()
        ));

        let online = catalog.mark_library_onboard_online(&serial).await.unwrap();
        assert_eq!(online.phase, LibraryOnboardPhase::Online);
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryOnboardPhase::Online
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fdb_delayed_absence_cannot_block_a_new_manual_attempt() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        boot_fdb();
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let id = Uuid::new_v4();
        let serial = format!("ABS-{id}");
        let input = LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace: id,
            name: None,
            changer_target_port: Some("0x5000a00000000001".into()),
            requested_changer_target_port: None,
            auto_resume: None,
            drive_serials: vec![format!("DRV-{id}")],
        };
        let LibraryOnboardOutcome::Admitted { record: first, .. } =
            catalog.admit_library_onboard(input.clone()).await.unwrap()
        else {
            panic!("首次纳管未受理");
        };
        let active = AtomicBool::new(true);
        let old_token = catalog
            .start_onboard_fc_switch(&first, Some(&active))
            .await
            .unwrap();
        let blocked = catalog
            .mark_onboard_fc_probe_failed(&first, old_token, "changer_fc_switch_blocked")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);

        let LibraryOnboardOutcome::Resumed {
            record: resumed, ..
        } = catalog.admit_library_onboard(input).await.unwrap()
        else {
            panic!("默认模式未响应重提");
        };
        assert_eq!(resumed.namespace, first.namespace);
        assert!(resumed.updated_at_millis > first.updated_at_millis);
        assert!(
            catalog
                .onboard_fc_switch_record(&serial, old_token)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !catalog
                .may_advance_onboard_device(&serial, &serial)
                .await
                .unwrap()
        );
        let fresh_token = catalog
            .start_onboard_fc_switch(&resumed, Some(&active))
            .await
            .unwrap();
        assert_ne!(fresh_token, old_token);
        assert_eq!(
            catalog
                .onboard_fc_switch_record(&serial, fresh_token)
                .await
                .unwrap(),
            Some(resumed.clone())
        );
        let unchanged = catalog
            .mark_onboard_fc_probe_failed(&resumed, old_token, "stale probe")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, resumed);
        let alternate = "0x5000a00000000002";
        assert!(matches!(
            catalog
                .commit_onboard_fc_switch(&first, old_token, alternate, &BTreeMap::new(), None)
                .await
                .unwrap_err()
                .domain(),
            CatalogError::OwnerFenced
        ));
        let unchanged = catalog
            .mark_onboard_device_absent(&first, &active, "stale")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, resumed);
        assert!(matches!(
            catalog
                .start_onboard_fc_switch(&first, Some(&active))
                .await
                .unwrap_err()
                .domain(),
            CatalogError::OnboardPaused
        ));

        active.store(false, Ordering::Release);
        let unchanged = catalog
            .mark_onboard_device_absent(&resumed, &active, "expired")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, resumed);
        assert!(matches!(
            catalog
                .start_onboard_fc_switch(&resumed, Some(&active))
                .await
                .unwrap_err()
                .domain(),
            CatalogError::OnboardPaused
        ));

        active.store(true, Ordering::Release);
        let blocked = catalog
            .mark_onboard_device_absent(&resumed, &active, "persistent")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        assert_eq!(blocked.namespace, resumed.namespace);
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，不打开设备"]
    async fn fdb_mark_blocked_by_serial_preserves_library_and_never_downgrades_online() {
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        boot_fdb();
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();

        let op = Uuid::new_v4();
        let ns = Uuid::new_v4();
        let serial = format!("BLK-{}", &op.simple().to_string()[..8]);
        let drive = format!("DRV-BLK-{}", &op.simple().to_string()[..8]);

        // Unknown serial is a clean no-op.
        assert!(
            catalog
                .mark_library_onboard_blocked_by_serial(&serial, "device_lock_failed: busy")
                .await
                .unwrap()
                .is_none()
        );

        let input = LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace: ns,
            name: Some("blocked-lib".into()),
            changer_target_port: None,
            auto_resume: None,
            requested_changer_target_port: None,
            drive_serials: vec![drive],
        };
        catalog.admit_library_onboard(input.clone()).await.unwrap();

        // Transition onboarding -> blocked by serial; FDB library record must remain intact.
        let blocked = catalog
            .mark_library_onboard_blocked_by_serial(&serial, "device_lock_failed: lock held")
            .await
            .unwrap()
            .expect("onboarding record transitions to blocked");
        assert_eq!(blocked.phase, LibraryOnboardPhase::Blocked);
        assert_eq!(
            blocked.reason.as_deref(),
            Some("device_lock_failed: lock held")
        );
        assert!(
            catalog
                .get_managed_library(&serial)
                .await
                .unwrap()
                .is_some(),
            "blocked transition must never roll back or delete FDB library record"
        );
        assert!(
            catalog
                .get_active_managed_library(&serial)
                .await
                .unwrap()
                .is_some(),
            "blocked transition must preserve active route in FDB"
        );

        assert_eq!(
            catalog
                .start_onboard_check(
                    &serial,
                    OnboardCheck {
                        id: Uuid::new_v4(),
                        changer: DeviceClaim { node: 1, round: 1 },
                    }
                )
                .await
                .unwrap(),
            OnboardCheckStart::WaitingToResume
        );

        // Second block call while already blocked preserves original reason.
        let still_blocked = catalog
            .mark_library_onboard_blocked_by_serial(&serial, "late_error: ignored")
            .await
            .unwrap()
            .expect("returns existing blocked record");
        assert_eq!(still_blocked.phase, LibraryOnboardPhase::Blocked);
        assert_eq!(
            still_blocked.reason.as_deref(),
            Some("device_lock_failed: lock held")
        );

        // Resume blocked -> onboarding -> online.
        catalog.admit_library_onboard(input).await.unwrap();
        catalog.mark_library_onboard_online(&serial).await.unwrap();

        // Once online, mark_library_onboard_blocked_by_serial is a no-op and never downgrades.
        assert!(
            catalog
                .mark_library_onboard_blocked_by_serial(&serial, "transient_fault")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .unwrap()
                .phase,
            LibraryOnboardPhase::Online
        );
    }

    #[tokio::test]
    #[ignore = "需要隔离 FDB_TEST_CLUSTER，仅使用合成目录记录"]
    async fn stale_initial_acquire_cannot_register_after_serial_returns_to_empty() {
        use crate::library_acquire::AcquireTarget;
        let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
        let _network = unsafe { foundationdb::boot() };
        let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
        let serial = format!("GEN-{}", Uuid::new_v4().simple());
        let drive = format!("DRV-{serial}");
        let operation = Uuid::new_v4();
        assert_eq!(
            catalog
                .prepared_library_acquire_target(&serial)
                .await
                .unwrap(),
            AcquireTarget::Initial { previous: None }
        );

        // Model a completed intervening registration and removal: no live catalog
        // remains, but the lifecycle generation must survive the removal.
        let retired = Uuid::new_v4();
        let tr = catalog.db.create_trx().unwrap();
        tr.set(&library_generation_key(&serial), retired.as_bytes());
        tr.commit().await.unwrap();
        let input = LibraryOnboardInput {
            changer_serial: serial.clone(),
            namespace: operation,
            name: None,
            changer_target_port: None,
            requested_changer_target_port: None,
            auto_resume: None,
            drive_serials: vec![drive.clone()],
        };
        let models = BTreeMap::from([
            (serial.clone(), ("SIM".into(), "CHANGER".into())),
            (drive, ("SIM".into(), "DRIVE".into())),
        ]);
        let stale = catalog
            .admit_library_onboard_with_binding(
                input.clone(),
                None,
                models.clone(),
                true,
                Some(None),
            )
            .await
            .unwrap();
        assert!(matches!(stale, LibraryOnboardOutcome::Conflict(_)));
        assert!(
            catalog
                .get_library_onboard_by_serial(&serial)
                .await
                .unwrap()
                .is_none()
        );

        let current = catalog
            .admit_library_onboard_with_binding(input, None, models, true, Some(Some(retired)))
            .await
            .unwrap();
        assert!(
            matches!(current, LibraryOnboardOutcome::Admitted { record, .. } if record.namespace == operation)
        );
    }
}
