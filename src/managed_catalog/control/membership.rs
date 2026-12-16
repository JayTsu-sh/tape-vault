//! Physical-library management is independent of Raft membership and device ownership.
//! Previously configured routes have no record and remain managed by default.
use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const STATE: &[u8] = b"tape-rs/catalog/22/membership/v1/state/";
const RECEIPT: &[u8] = b"tape-rs/catalog/22/membership/v1/operation/";
const FC: &[u8] = b"tape-rs/catalog/22/membership/v1/fc/";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Device {
    pub scsi_vendor_id: String,
    pub model: String,
    pub ports: BTreeSet<String>,
}

pub(crate) type Devices = BTreeMap<String, Device>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Change {
    pub operation: Uuid,
    pub library_serial: String,
    pub namespace: Option<Uuid>,
    pub revision: Uuid,
    pub managed: bool,
    pub name: Option<String>,
    pub device: Option<Device>,
}

fn decode<T: serde::de::DeserializeOwned>(raw: &[u8]) -> Result<T> {
    serde_json::from_slice(raw).map_err(|_| CatalogError::Corrupt("带库纳管记录无效"))
}

fn state_key(serial: &str) -> Vec<u8> {
    [STATE, serial.as_bytes()].concat()
}

pub(super) async fn require_managed(tr: &Transaction, serial: &str) -> Result<Option<Change>> {
    if let Some(raw) = tr.get(&state_key(serial), false).await? {
        let row = decode::<Change>(&raw)?;
        if row.library_serial != serial || !row.managed {
            return Err(CatalogError::Invalid("物理带库未纳管"));
        }
        return Ok(Some(row));
    }
    Ok(None)
}

async fn observed(tr: &Transaction, nodes: &[u64]) -> Result<Devices> {
    let now = chrono::Utc::now().timestamp();
    let mut devices = Devices::new();
    for id in nodes {
        let Some(raw) = tr.get(&[FC, &id.to_be_bytes()].concat(), false).await? else {
            continue;
        };
        let (time, rows): (i64, Devices) = decode(&raw)?;
        if !(0..=90).contains(&now.saturating_sub(time)) {
            continue;
        }
        for (serial, device) in rows {
            validate_physical_serial(&serial)?;
            let row = devices.entry(serial).or_insert_with(|| device.clone());
            if row.model != device.model || row.scsi_vendor_id != device.scsi_vendor_id {
                return Err(CatalogError::Invalid(
                    "同一带库序列号对应不同厂商或型号，请检查设备",
                ));
            }
            row.ports.extend(device.ports);
        }
    }
    Ok(devices)
}

async fn idle(tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
    for prefix in [pool_prefix(ns), logical_libraries::at(ns, serial, b'l')] {
        if !read_page(tr, &prefix, None, 1, false)
            .await?
            .items
            .is_empty()
        {
            return Err(CatalogError::PoolBusy);
        }
    }
    if management::handoff::read_at(tr, ns, serial, None)
        .await?
        .is_some_and(|r| {
            !matches!(
                r.phase,
                LibraryHandoffPhase::Online | LibraryHandoffPhase::Released
            )
        })
    {
        return Err(CatalogError::PoolBusy);
    }
    management::handoff::require_drained_at(tr, ns, serial).await
}

impl ManagedCatalog {
    pub(crate) async fn report_fc(&self, node: u64, devices: &Devices) -> Result<()> {
        let raw = serde_json::to_vec(&(chrono::Utc::now().timestamp(), devices)).unwrap();
        if raw.len() > 90_000 {
            return Err(CatalogError::Invalid("FC 设备清单过大"));
        }
        let tr = self.db.create_trx()?;
        tr.set(&[FC, &node.to_be_bytes()].concat(), &raw);
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(())
    }

    pub(crate) async fn memberships(
        &self,
        nodes: &[u64],
    ) -> Result<(BTreeMap<String, Change>, Devices)> {
        let tr = self.db.create_trx()?;
        let rows = read_page(&tr, STATE, None, 1024, false).await?;
        if rows.next.is_some() {
            return Err(CatalogError::Invalid("带库清单超过查询上限"));
        }
        let mut states = BTreeMap::new();
        for (key, raw) in rows.items {
            let row: Change = decode(&raw)?;
            if key != state_key(&row.library_serial) || row.operation.is_nil() {
                return Err(CatalogError::Corrupt("带库纳管记录身份无效"));
            }
            states.insert(row.library_serial.clone(), row);
        }
        Ok((states, observed(&tr, nodes).await?))
    }

    pub(crate) async fn managed_library_serials(
        &self,
        routes: &BTreeMap<String, ActiveLibraryRoute>,
    ) -> Result<Vec<String>> {
        let tr = self.db.create_trx()?;
        let mut names = Vec::new();
        for (serial, route) in routes {
            if let Some(raw) = tr.get(&state_key(serial), false).await? {
                let row: Change = decode(&raw)?;
                if row.library_serial != *serial || row.operation.is_nil() {
                    return Err(CatalogError::Corrupt("带库纳管记录身份无效"));
                }
                if !row.managed {
                    continue;
                }
                if row.namespace.is_some_and(|ns| ns != route.route.namespace) {
                    return Err(CatalogError::Invalid("带库目录已变更，请核对纳管记录"));
                }
            }
            names.push(serial.clone());
        }
        Ok(names)
    }

    pub(crate) async fn require_managed_library(&self, serial: &str) -> Result<Option<Change>> {
        require_managed(&self.db.create_trx()?, serial).await
    }

    pub(crate) async fn change_membership(
        &self,
        change: &Change,
        route: Option<ActiveLibraryRoute>,
        nodes: &[u64],
    ) -> Result<()> {
        let serial = change.library_serial.as_str();
        validate_physical_serial(serial)?;
        if change.operation.is_nil()
            || change.name.as_ref().is_some_and(|s| {
                s.is_empty()
                    || s.trim() != s
                    || s.chars().count() > 64
                    || s.chars().any(char::is_control)
            })
            || (!change.managed && (change.name.is_some() || change.device.is_some()))
        {
            return Err(CatalogError::Invalid("操作标识或带库名称无效"));
        }
        let receipt = [RECEIPT, change.operation.as_bytes()].concat();
        let raw = serde_json::to_vec(change).unwrap();
        self.db
            .run(|tr, _| {
                let receipt = &receipt;
                let raw = &raw;
                async move {
                    requests::retry_result(
                        async {
                            if let Some(previous) = tr.get(receipt, false).await? {
                                return if previous.as_ref() == raw.as_slice() {
                                    Ok(())
                                } else {
                                    Err(CatalogError::IdempotencyMismatch)
                                };
                            }
                            let key = state_key(serial);
                            let old = tr
                                .get(&key, false)
                                .await?
                                .map(|v| decode::<Change>(&v))
                                .transpose()?;
                            if old.as_ref().map_or(Uuid::nil(), |s| s.operation) != change.revision
                                || old.as_ref().map_or(route.is_some(), |s| s.managed)
                                    == change.managed
                                || old.as_ref().is_some_and(|s| {
                                    s.library_serial != serial
                                        || (s.namespace.is_some()
                                            && s.namespace != change.namespace)
                                })
                                || route.map(|r| r.route.namespace) != change.namespace
                            {
                                return Err(CatalogError::IdempotencyMismatch);
                            }
                            if old.is_none()
                                && read_page(&tr, STATE, None, 1024, false).await?.items.len()
                                    >= 1024
                            {
                                return Err(CatalogError::Invalid("带库清单已达上限"));
                            }
                            if let Some(route) = route {
                                let ns = routing::require_expected_active_namespace(
                                    &tr,
                                    serial,
                                    Some(route),
                                )
                                .await?;
                                if change.device.is_some() {
                                    return Err(CatalogError::Invalid(
                                        "已配置的带库不接受外部设备参数",
                                    ));
                                }
                                if !change.managed {
                                    idle(&tr, ns, serial).await?;
                                }
                            } else {
                                if tr.get(&routing::active_key(serial), false).await?.is_some() {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                                if change.managed
                                    && (change.device.is_none()
                                        || observed(&tr, nodes).await?.get(serial)
                                            != change.device.as_ref())
                                {
                                    return Err(CatalogError::IdempotencyMismatch);
                                }
                            }
                            tr.set(&key, raw);
                            tr.set(receipt, raw);
                            Ok(())
                        }
                        .await,
                    )
                }
            })
            .await?
    }
}
