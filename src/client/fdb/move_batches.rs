//! Authenticated MOVE through the deployment's trusted gateway.

use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

const MAX_ITEMS: usize = 32;
const MAX_CHECKPOINT: u64 = 32 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MoveBatchRequest {
    pub management_domain: Uuid,
    pub request_id: Uuid,
    pub barcodes: Vec<String>,
    pub location: String,
    pub library: Option<String>,
    pub pool: Option<Uuid>,
}

fn pending_item(item: &Value) -> bool {
    matches!(
        item["state"].as_str(),
        Some("waiting_resource" | "dispatching" | "outcome_unconfirmed" | "unlocking")
    )
}

impl MoveBatchRequest {
    // Each printable barcode byte can escape to two bytes. The remaining JSON
    // uses at most 403 bytes including separators, three UUIDs and SERIAL/UUID.
    pub const MAX_DRAFT_BYTES: usize = MAX_ITEMS * 64 * 2 + 512;

    /// Normalize and exclusively persist the request before preparing the batch.
    pub fn save_new_draft(mut self, path: &Path) -> Result<Self> {
        self.normalize().map_err(invalid)?;
        let body = serde_json::to_vec(&self).map_err(|_| invalid("MOVE 草稿无法编码"))?;
        if body.len() > Self::MAX_DRAFT_BYTES {
            return Err(invalid("MOVE 草稿超过大小上限"));
        }
        publish_checkpoint(path, &body)?;
        Ok(self)
    }

    pub(crate) fn aggregate_status(items: &[Value]) -> &'static str {
        if items.iter().any(pending_item) {
            "in_progress"
        } else if items.iter().all(|item| item["state"] == "succeeded") {
            "succeeded"
        } else if items.iter().all(|item| item["state"] == "cancelled") {
            "cancelled"
        } else if items.iter().all(|item| item["state"] == "rejected") {
            "failed"
        } else {
            "mixed"
        }
    }

    pub(crate) fn normalize(&mut self) -> std::result::Result<(), &'static str> {
        if self.request_id.is_nil()
            || self.management_domain.is_nil()
            || self.pool.is_some_and(|pool| pool.is_nil())
            || self.barcodes.is_empty()
            || self.barcodes.len() > MAX_ITEMS
            || !matches!(self.location.as_str(), "ieslot" | "homeslot")
            || self.library.as_ref().is_some_and(|scope| {
                let serial = match scope.split_once('/') {
                    Some((parent, child))
                        if Uuid::parse_str(child)
                            .is_ok_and(|id| !id.is_nil() && id.to_string() == child) =>
                    {
                        parent
                    }
                    Some(_) => return true,
                    None => scope,
                };
                serial.is_empty()
                    || serial.len() > 64
                    || !serial
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return Err("共享出库准备参数无效");
        }
        let mut seen = BTreeSet::new();
        for barcode in &mut self.barcodes {
            *barcode = barcode.trim().to_owned();
            if !valid_management_barcode(barcode) {
                return Err("磁带条码为空、过长或包含非法字符");
            }
            if !seen.insert(barcode.as_str()) {
                return Err("同一 MOVE 批次内存在重复条码");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(try_from = "UncheckedMoveBatch")]
pub struct PreparedMoveBatch {
    request: MoveBatchRequest,
    receipt: Value,
}

#[derive(Deserialize)]
#[serde(rename = "PreparedMoveBatch", deny_unknown_fields)]
struct UncheckedMoveBatch {
    request: MoveBatchRequest,
    receipt: Value,
}

impl TryFrom<UncheckedMoveBatch> for PreparedMoveBatch {
    type Error = ClientError;

    fn try_from(raw: UncheckedMoveBatch) -> Result<Self> {
        let prepared = Self {
            request: raw.request,
            receipt: raw.receipt,
        };
        prepared.validate()?;
        Ok(prepared)
    }
}

fn batch_uuid(batch: &str) -> Option<Uuid> {
    let text = batch.strip_prefix("batch-")?;
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

fn element_address(value: &Value) -> bool {
    value.as_u64().is_some_and(|a| u16::try_from(a).is_ok())
}

fn valid_scope(item: &Value, request: &MoveBatchRequest) -> bool {
    let Some(serial) = item["scope"]["library_serial"]
        .as_str()
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let logical = &item["scope"]["logical_library"];
    let scope_matches =
        request
            .library
            .as_deref()
            .is_none_or(|library| match library.split_once('/') {
                Some((parent, child)) => serial == parent && logical == child,
                None => serial == library || logical == library,
            });
    scope_matches
        && element_address(&item["source"])
        && request.pool.is_none_or(|pool| item["pool"] == json!(pool))
        && item.get("target").is_none_or(element_address)
        && item.get("handoff_generation").is_none_or(|v| {
            v.as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|id| !id.is_nil())
        })
}

fn valid_success(item: &Value) -> bool {
    let already_there = matches!(
        item["reason"].as_str(),
        Some("already_home" | "already_at_ie")
    );
    element_address(&item["source"])
        && element_address(&item["target"])
        && (item["source"] == item["target"]) == already_there
}

fn item_uuid(item: &Value) -> Option<Uuid> {
    item["item_id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
}

fn valid_item(item: &Value) -> bool {
    item["barcode"]
        .as_str()
        .is_some_and(valid_management_barcode)
        && match item["state"].as_str() {
            Some("succeeded") => valid_success(item),
            Some("rejected" | "cancelled") => true,
            _ => pending_item(item),
        }
}

fn valid_batch(receipt: &Value, batch: &str) -> bool {
    let Some(items) = receipt["items"].as_array() else {
        return false;
    };
    let mut ids = BTreeSet::new();
    let mut labels = BTreeSet::new();
    receipt["batch_id"] == batch
        && receipt["request_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_some_and(|id| !id.is_nil())
        && (1..=MAX_ITEMS).contains(&items.len())
        && items.iter().all(|item| {
            valid_item(item)
                && item_uuid(item).is_some_and(|id| ids.insert(id))
                && labels.insert(item["barcode"].as_str())
        })
        && receipt["status"] == MoveBatchRequest::aggregate_status(items)
}

impl PreparedMoveBatch {
    pub fn request(&self) -> &MoveBatchRequest {
        &self.request
    }

    pub fn receipt(&self) -> &Value {
        &self.receipt
    }

    pub fn batch_id(&self) -> &str {
        self.receipt["batch_id"]
            .as_str()
            .expect("validated batch ID")
    }

    fn validate(&self) -> Result<()> {
        let rejected = || ClientError::Verification("MOVE 原准备回执身份或顺序无效".into());
        let mut request = self.request.clone();
        request.normalize().map_err(invalid)?;
        if request != self.request
            || self.receipt["request_id"] != json!(request.request_id)
            || self.receipt["batch_id"]
                .as_str()
                .and_then(batch_uuid)
                .is_none()
        {
            return Err(rejected());
        }
        let proofs =
            serde_json::from_value::<BTreeMap<String, Uuid>>(self.receipt["source_proofs"].clone())
                .map_err(|_| rejected())?;
        let items = self.receipt["items"].as_array().ok_or_else(rejected)?;
        if proofs.len() != request.barcodes.len() || items.len() != request.barcodes.len() {
            return Err(rejected());
        }
        let mut ids = BTreeSet::new();
        for (barcode, item) in request.barcodes.iter().zip(items) {
            let id = item_uuid(item).ok_or_else(rejected)?;
            if !match item["state"].as_str() {
                Some("prepared") => valid_scope(item, &request),
                Some("rejected") => item["reason"].is_string(),
                _ => false,
            } || item["barcode"] != *barcode
                || !ids.insert(id)
                || !proofs.get(barcode).is_some_and(|id| !id.is_nil())
            {
                return Err(rejected());
            }
        }
        Ok(())
    }

    fn matches_receipt(&self, receipt: &Value, previous: &Value) -> bool {
        if !valid_batch(receipt, self.batch_id())
            || receipt["request_id"] != json!(self.request.request_id)
        {
            return false;
        }
        let items = receipt["items"].as_array().expect("validated batch");
        items.len() == self.request.barcodes.len()
            && items.iter().enumerate().all(|(i, item)| {
                let prepared = &self.receipt["items"][i];
                let last = &previous["items"][i];
                if ["item_id", "barcode", "scope", "source", "pool"]
                    .iter()
                    .any(|&field| item[field] != prepared[field])
                    || (!prepared["handoff_generation"].is_null()
                        && item["handoff_generation"] != prepared["handoff_generation"])
                    || (matches!(
                        last["state"].as_str(),
                        Some("succeeded" | "rejected" | "cancelled")
                    ) && last["state"] != item["state"])
                {
                    return false;
                }
                if matches!(item["state"].as_str(), Some("rejected" | "cancelled")) {
                    return true;
                }
                if [prepared, last]
                    .iter()
                    .any(|old| !old["target"].is_null() && old["target"] != item["target"])
                {
                    return false;
                }
                if item["state"] != "succeeded" {
                    return true;
                }
                let inbound = !prepared["handoff_generation"].is_null();
                match self.request.location.as_str() {
                    "ieslot" if inbound => item["reason"] == "already_at_ie",
                    "ieslot" => {
                        item["target"] != item["source"]
                            && item["handoff_generation"] == item["item_id"]
                    }
                    "homeslot" if !inbound && prepared["target"].is_null() => {
                        item["reason"] == "already_home"
                    }
                    "homeslot" => item["target"] != item["source"],
                    _ => false,
                }
            })
    }

    /// Persist the original mapping and opaque proofs before any execution RPC.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = serde_json::to_vec(self).map_err(|_| invalid("MOVE 原回执无法编码"))?;
        if body.len() as u64 > MAX_CHECKPOINT {
            return Err(invalid("MOVE 原回执超过大小上限"));
        }
        publish_checkpoint(path, &body)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut body = Vec::new();
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("MOVE 原回执必须为普通文件"));
        }
        file.take(MAX_CHECKPOINT + 1).read_to_end(&mut body)?;
        if body.len() as u64 > MAX_CHECKPOINT {
            return Err(invalid("MOVE 原回执超过大小上限"));
        }
        let saved: UncheckedMoveBatch =
            serde_json::from_slice(&body).map_err(|_| invalid("MOVE 原回执无法读取"))?;
        saved.try_into()
    }
}

impl FdbClient {
    /// Use endpoints served by the authenticated deployment gateway for these calls.
    pub fn prepare_move_batch(&self, request: MoveBatchRequest) -> Result<PreparedMoveBatch> {
        self.move_proof(request, false)
    }

    pub fn recover_move_batch(&self, request: MoveBatchRequest) -> Result<PreparedMoveBatch> {
        self.move_proof(request, true)
    }

    fn move_proof(
        &self,
        mut request: MoveBatchRequest,
        recover: bool,
    ) -> Result<PreparedMoveBatch> {
        request.normalize().map_err(invalid)?;
        let body = serde_json::to_vec(&request).map_err(|_| invalid("MOVE 准备请求无法编码"))?;
        let reply = self.shared_ie_proof("/admin/move-batches", recover, &body)?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        UncheckedMoveBatch {
            request,
            receipt: reply.json(),
        }
        .try_into()
    }

    /// Supply the exact original request, with its source proofs saved locally.
    pub fn submit_move_batch(&self, original: &PreparedMoveBatch) -> Result<Value> {
        original.validate()?;
        let mut request = serde_json::to_value(&original.request)
            .map_err(|_| invalid("MOVE 提交请求无法编码"))?;
        request["source_proofs"] = original.receipt["source_proofs"].clone();
        let identity = format!(
            "MOVE 批次 {}，原请求 {}",
            original.batch_id(),
            original.request.request_id
        );
        let reply = self.shared_ie_mutation(
            "/admin/move-batches",
            Some(request.to_string().as_bytes()),
            202,
            &identity,
        )?;
        if reply.status == 403 && reply.json()["error"] == "move_receipt_unavailable" {
            return Err(ClientError::Indeterminate(format!(
                "{identity} 已受理，当前无权查询结果，请保留原请求"
            )));
        }
        if reply.status != 202 {
            return Err(rejected(reply));
        }
        let receipt = reply.json();
        if !original.matches_receipt(&receipt, &original.receipt) {
            return Err(ClientError::Indeterminate(format!(
                "{identity} 的回执无法校验，请查询原操作"
            )));
        }
        Ok(receipt)
    }

    /// Verify the full prepared manifest and any destination already assigned while waiting.
    pub fn poll_move_batch(&self, original: &PreparedMoveBatch, previous: &Value) -> Result<Value> {
        original.validate()?;
        let current =
            self.get_move_batch(original.request.management_domain, original.batch_id())?;
        if !original.matches_receipt(&current, previous) {
            return Err(ClientError::Verification(format!(
                "MOVE 批次 {} 回执与原请求不符",
                original.batch_id()
            )));
        }
        Ok(current)
    }

    pub fn get_move_batch(&self, domain: Uuid, batch: &str) -> Result<Value> {
        self.move_batch_status(domain, batch, None, false)
    }

    pub fn get_move_item(&self, domain: Uuid, batch: &str, item: Uuid) -> Result<Value> {
        self.move_batch_status(domain, batch, Some(item), false)
    }

    pub fn cancel_move_batch(&self, domain: Uuid, batch: &str) -> Result<Value> {
        self.move_batch_status(domain, batch, None, true)
    }

    pub fn cancel_move_item(&self, domain: Uuid, batch: &str, item: Uuid) -> Result<Value> {
        self.move_batch_status(domain, batch, Some(item), true)
    }

    fn move_batch_status(
        &self,
        domain: Uuid,
        batch: &str,
        item: Option<Uuid>,
        cancel: bool,
    ) -> Result<Value> {
        if domain.is_nil() || batch_uuid(batch).is_none() || item.is_some_and(|id| id.is_nil()) {
            return Err(invalid("MOVE 批次 ID、批次项 ID 或管理域无效"));
        }
        let mut route = format!("/admin/move-batches/{batch}");
        if let Some(item) = item {
            route.push_str(&format!("/items/{item}"));
        }
        if cancel {
            route.push_str("/cancel");
        }
        route.push_str(&format!("?management_domain={domain}"));
        let reply = if cancel {
            self.shared_ie_mutation(&route, None, 200, &route)?
        } else {
            self.retry_request("GET", &route, None, &[])?
        };
        match reply.status {
            200 => {
                let receipt = reply.json();
                let valid = item.map_or_else(
                    || valid_batch(&receipt, batch),
                    |item| valid_item(&receipt) && receipt["item_id"] == json!(item),
                );
                if !valid {
                    if cancel {
                        return Err(ClientError::Indeterminate(format!(
                            "MOVE 取消回执与 {route} 不符，请查询原操作"
                        )));
                    }
                    return Err(ClientError::Verification(
                        "MOVE 查询返回的原任务身份不符".into(),
                    ));
                }
                Ok(receipt)
            }
            404 => Err(ClientError::NotFound),
            _ => Err(rejected(reply)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::fdb::tests::{response, server};

    #[test]
    fn sdk_checkpoint_requires_a_regular_file() {
        let dir = std::env::temp_dir();
        assert!(
            matches!(PreparedMoveBatch::load(&dir), Err(ClientError::Io(e)) if e.kind()==std::io::ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn sdk_batch_rejects_duplicate_uuid_encodings() {
        let id = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let receipt = json!({"batch_id":batch,"request_id":Uuid::new_v4(),"status":"failed","items":[
            {"item_id":id,"barcode":"T001","state":"rejected"},
            {"item_id":id.simple().to_string(),"barcode":"T002","state":"rejected"}]});
        assert!(!valid_batch(&receipt, &batch));
    }

    #[test]
    fn prepared_move_batch_deserialization_requires_a_verified_receipt() {
        let id = Uuid::new_v4();
        let mut saved = json!({
            "request": {"management_domain":Uuid::new_v4(),"request_id":id,
                        "barcodes":["T001"],"location":"ieslot"},
            "receipt": {}
        });
        assert!(serde_json::from_value::<PreparedMoveBatch>(saved.clone()).is_err());
        let batch = format!("batch-{}", Uuid::new_v4());
        saved["receipt"] = json!({
            "request_id":id,"batch_id":batch,"source_proofs":{"T001":Uuid::new_v4()},
            "items":[{"item_id":Uuid::new_v4(),"barcode":"T001","state":"prepared",
                      "scope":{"library_serial":"SERIAL"},"source":1001}]
        });
        let decoded = serde_json::from_value::<PreparedMoveBatch>(saved.clone()).unwrap();
        assert_eq!(decoded.batch_id(), batch);
        saved["receipt"]["items"][0]["barcode"] = json!("T002");
        assert!(serde_json::from_value::<PreparedMoveBatch>(saved).is_err());
    }

    #[test]
    fn saved_move_batch_submits_the_same_source_proofs_after_reconnect() {
        let domain = Uuid::new_v4();
        let request_id = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let item = Uuid::new_v4();
        let proof = Uuid::new_v4();
        let prepared = json!({"request_id":request_id,"batch_id":batch,
            "items":[{"item_id":item,"barcode":"T001L8","state":"prepared","scope":{"library_serial":"SERIAL"},"source":1001}],
            "source_proofs":{"T001L8":proof}});
        let (endpoint, listener) = server(response(200, &prepared.to_string()), Duration::ZERO);
        let checkpoint = FdbClient::new([endpoint])
            .unwrap()
            .prepare_move_batch(MoveBatchRequest {
                management_domain: domain,
                request_id,
                barcodes: vec!["T001L8".into()],
                location: "ieslot".into(),
                library: Some("SERIAL".into()),
                pool: None,
            })
            .unwrap();
        let wire = String::from_utf8(listener.join().unwrap()).unwrap();
        assert!(wire.starts_with("POST /admin/move-batches/prepare HTTP/1.1\r\n"));
        let path = std::env::temp_dir().join(format!("move-test-{}.json", Uuid::new_v4()));
        checkpoint.save_new(&path).unwrap();
        assert!(checkpoint.save_new(&path).is_err());
        let accepted = json!({"request_id":request_id,"batch_id":batch,
            "status":"in_progress","items":[{"item_id":item,"barcode":"T001L8","state":"waiting_resource","scope":{"library_serial":"SERIAL"},"source":1001}]});
        let (endpoint, listener) = server(response(202, &accepted.to_string()), Duration::ZERO);
        let recovered = PreparedMoveBatch::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let (denied, sent) = server(
            response(403, r#"{"error":"move_receipt_unavailable"}"#),
            Duration::ZERO,
        );
        let result = FdbClient::new([denied])
            .unwrap()
            .submit_move_batch(&recovered);
        sent.join().unwrap();
        assert!(matches!(result, Err(ClientError::Indeterminate(_))));
        let (proxy, lost) = server(response(502, "{}"), Duration::ZERO);
        let err = FdbClient::new([proxy])
            .unwrap()
            .submit_move_batch(&recovered)
            .unwrap_err();
        lost.join().unwrap();
        assert!(
            matches!(err, ClientError::Indeterminate(ref text) if text.contains(&batch) && text.contains(&request_id.to_string())),
            "{err}"
        );
        assert_eq!(
            FdbClient::new([endpoint])
                .unwrap()
                .submit_move_batch(&recovered)
                .unwrap(),
            accepted
        );
        let mut success = accepted.clone();
        success["status"] = json!("succeeded");
        success["items"][0]["state"] = json!("succeeded");
        success["items"][0]["handoff_generation"] = json!(item);
        success["items"][0]["target"] = json!(101);
        for (previous, target, ok) in [
            ("waiting_resource", 101, true),
            ("rejected", 101, false),
            ("waiting_resource", 1001, false),
        ] {
            let mut prior = accepted.clone();
            prior["items"][0]["state"] = json!(previous);
            success["items"][0]["target"] = json!(target);
            let (endpoint, sent) = server(response(200, &success.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .poll_move_batch(&recovered, &prior);
            sent.join().unwrap();
            assert_eq!(result.is_ok(), ok, "{result:?}");
        }
        let wire = String::from_utf8(listener.join().unwrap()).unwrap();
        assert!(wire.starts_with("POST /admin/move-batches HTTP/1.1\r\n"));
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["request_id"], json!(request_id));
        assert_eq!(body["source_proofs"], json!({"T001L8":proof}));
    }

    #[test]
    fn batch_poll_rejects_incomplete_or_contradictory_success() {
        let domain = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let request = Uuid::new_v4();
        let item =
            json!({"item_id":Uuid::new_v4(),"barcode":"T001L8","state":"succeeded","target":101});
        for items in [
            json!([]),
            json!([{"item_id":Uuid::new_v4(),"barcode":"T001L8","state":"rejected"}]),
            json!([item, item]),
        ] {
            let bad =
                json!({"batch_id":batch,"request_id":request,"status":"succeeded","items":items});
            let (endpoint, listener) = server(response(200, &bad.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .get_move_batch(domain, &batch);
            listener.join().unwrap();
            assert!(
                matches!(result, Err(ClientError::Verification(_))),
                "{result:?}"
            );
        }
    }

    #[test]
    fn next_poll_starts_on_the_other_gateway() {
        let domain = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let receipt = json!({"batch_id":batch,"request_id":Uuid::new_v4(),"status":"failed","items":[{"item_id":Uuid::new_v4(),"barcode":"T001","state":"rejected"}]});
        let (first, sent) = server(response(403, "{}"), Duration::ZERO);
        let (second, other) = server(response(200, &receipt.to_string()), Duration::ZERO);
        let client = FdbClient::new([first, second]).unwrap();
        assert_eq!(
            client
                .polling_round(1, Duration::from_secs(1))
                .get_move_batch(domain, &batch)
                .unwrap(),
            receipt
        );
        other.join().unwrap();
        assert!(
            client
                .polling_round(0, Duration::from_secs(1))
                .get_move_batch(domain, &batch)
                .is_err()
        );
        sent.join().unwrap();
    }

    #[test]
    fn cancellation_retains_original_ids_on_unverified_replies() {
        let domain = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let item = Uuid::new_v4();
        for status in [500, 502, 503, 200] {
            let (endpoint, listener) = server(response(status, "{}"), Duration::ZERO);
            let client = FdbClient::new([endpoint])
                .unwrap()
                .with_timeouts(Duration::ZERO, Duration::from_secs(2));
            let err = client.cancel_move_item(domain, &batch, item).unwrap_err();
            listener.join().unwrap();
            assert!(
                matches!(err, ClientError::Indeterminate(ref text) if text.contains(&batch) && text.contains(&item.to_string())),
                "{err}"
            );
        }
    }
}
