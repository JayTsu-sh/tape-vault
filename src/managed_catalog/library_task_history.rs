//! Lifecycle task keys are outside the directory namespace retired by release.
use super::*;
use crate::library_task_id::LibraryTaskId;
use control::management::handoff::decode_historical_handoff;

pub(crate) enum LibraryTaskReceipt {
    Onboard(LibraryOnboardRecord),
    Handoff(LibraryHandoff),
}

fn serials_prefix() -> Vec<u8> {
    [key(b'!').as_slice(), b"library-task/serial/"].concat()
}

fn serial_key(serial: &str) -> Vec<u8> {
    let mut key = serials_prefix();
    append_component(&mut key, serial.as_bytes());
    key
}

fn receipt_prefix(serial: &str, namespace: Option<Uuid>) -> Vec<u8> {
    let mut key = [key(b'!').as_slice(), b"library-task/receipt/"].concat();
    append_component(&mut key, serial.as_bytes());
    if let Some(namespace) = namespace {
        key.extend_from_slice(namespace.as_bytes());
    }
    key
}

pub(super) fn record_serial(tr: &Transaction, serial: &str) {
    tr.set(&serial_key(serial), serial.as_bytes());
}

pub(super) fn receipt_key(serial: &str, namespace: Uuid, operation: Option<Uuid>) -> Vec<u8> {
    let mut key = receipt_prefix(serial, Some(namespace));
    match operation {
        None => key.push(0),
        Some(operation) => {
            key.push(1);
            key.extend_from_slice(operation.as_bytes());
        }
    }
    key
}

fn decode_receipt(id: &LibraryTaskId, value: &[u8]) -> Result<LibraryTaskReceipt> {
    match id.operation {
        Some(operation) => decode_historical_handoff(value, id.namespace, &id.serial, operation)
            .map(LibraryTaskReceipt::Handoff),
        None => {
            let record = library_registry::decode_record_for_serial(&id.serial, value)?;
            if record.namespace != id.namespace {
                return Err(CatalogError::Corrupt("纳管回执与原目录不符"));
            }
            Ok(LibraryTaskReceipt::Onboard(record))
        }
    }
}

fn decode_task_key(serial: &str, raw: &[u8]) -> Option<LibraryTaskId> {
    let prefix = receipt_prefix(serial, None);
    let suffix = raw.strip_prefix(prefix.as_slice())?;
    let namespace = Uuid::from_slice(suffix.get(..16)?).ok()?;
    let operation = match &suffix[16..] {
        [0] => None,
        [1, operation @ ..] => Some(Uuid::from_slice(operation).ok()?),
        _ => return None,
    };
    if namespace.is_nil() || operation.is_some_and(|op| op.is_nil()) {
        return None;
    }
    Some(LibraryTaskId {
        serial: serial.to_owned(),
        namespace,
        operation,
    })
}

impl ManagedCatalog {
    pub(crate) async fn lifecycle_serials_page(
        &self,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>> {
        let tr = self.db.create_trx()?;
        let after = after.map(serial_key);
        read_page(&tr, &serials_prefix(), after.as_deref(), limit, false)
            .await?
            .items
            .into_iter()
            .map(|(key, value)| {
                let serial = String::from_utf8(value)
                    .map_err(|_| CatalogError::Corrupt("生命周期回执带库序列号无效"))?;
                if control::validate_physical_serial(&serial).is_err() || serial_key(&serial) != key
                {
                    return Err(CatalogError::Corrupt("生命周期索引与带库序列号不符"));
                }
                Ok(serial)
            })
            .collect()
    }

    pub(crate) async fn lifecycle_task(
        &self,
        id: &LibraryTaskId,
    ) -> Result<Option<LibraryTaskReceipt>> {
        if let Some(operation) = id.operation {
            return self
                .library_handoff_receipt(&id.serial, id.namespace, operation)
                .await
                .map(|receipt| receipt.map(LibraryTaskReceipt::Handoff));
        }
        let tr = self.db.create_trx()?;
        let raw = tr
            .get(&receipt_key(&id.serial, id.namespace, None), false)
            .await?;
        raw.as_deref()
            .map(|raw| decode_receipt(id, raw))
            .transpose()
    }

    pub(crate) async fn lifecycle_task_page(
        &self,
        serial: &str,
        scoped_namespace: Option<Uuid>,
        after: Option<&[u8]>,
    ) -> Result<Option<(Page<LibraryTaskReceipt>, Option<Uuid>)>> {
        control::validate_physical_serial(serial)?;
        let prefix = receipt_prefix(serial, scoped_namespace);
        if after
            .is_some_and(|key| !key.starts_with(&prefix) || decode_task_key(serial, key).is_none())
        {
            return Err(CatalogError::Invalid("任务游标与带库或目录不符"));
        }
        let tr = self.db.create_trx()?;
        let route = tr.get(&routing::active_key(serial), false).await?;
        let active_namespace = if let Some(raw) = route {
            let route = routing::decode_active(&raw)?;
            match routing::active_context(&tr, serial, route).await {
                Ok(_) if scoped_namespace.is_none_or(|ns| ns == route.route.namespace) => {
                    Some(route.route.namespace)
                }
                Ok(_) | Err(CatalogError::Incomplete) => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let page = read_page(&tr, &prefix, after, 4, false).await?;
        if page.items.is_empty()
            && after.is_none()
            && active_namespace.is_none()
            && tr.get(&serial_key(serial), false).await?.is_none()
        {
            return Ok(None);
        }
        let items = page
            .items
            .into_iter()
            .map(|(key, raw)| {
                let id = decode_task_key(serial, &key)
                    .ok_or(CatalogError::Corrupt("生命周期回执键无效"))?;
                decode_receipt(&id, &raw)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some((
            Page {
                items,
                next: page.next,
            },
            active_namespace,
        )))
    }
}
