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

impl MoveBatchRequest {
    pub(crate) fn normalize(&mut self) -> std::result::Result<(), &'static str> {
        if self.request_id.is_nil()
            || self.management_domain.is_nil()
            || self.pool.is_some_and(|pool| pool.is_nil())
            || self.barcodes.is_empty()
            || self.barcodes.len() > MAX_ITEMS
            || !matches!(self.location.as_str(), "ieslot" | "homeslot")
            || self.library.as_ref().is_some_and(|scope| {
                scope.is_empty()
                    || scope.len() > 64
                    || !scope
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
#[serde(deny_unknown_fields)]
pub struct PreparedMoveBatch {
    request: MoveBatchRequest,
    receipt: Value,
}

fn batch_uuid(batch: &str) -> Option<Uuid> {
    let text = batch.strip_prefix("batch-")?;
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

pub(crate) fn move_batch_status(items: &[Value]) -> Option<&'static str> {
    let mut running = false;
    for item in items {
        match item["state"].as_str()? {
            "waiting_resource" | "dispatching" | "outcome_unconfirmed" | "unlocking" => {
                running = true
            }
            "succeeded" | "cancelled" | "rejected" => {}
            _ => return None,
        }
    }
    Some(if running {
        "in_progress"
    } else if items.iter().all(|i| i["state"] == "succeeded") {
        "succeeded"
    } else if items.iter().all(|i| i["state"] == "cancelled") {
        "cancelled"
    } else if items.iter().all(|i| i["state"] == "rejected") {
        "failed"
    } else {
        "mixed"
    })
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
            let id = item["item_id"]
                .as_str()
                .and_then(|text| Uuid::parse_str(text).ok())
                .filter(|id| !id.is_nil())
                .ok_or_else(rejected)?;
            if item["barcode"] != *barcode
                || !ids.insert(id)
                || !proofs.get(barcode).is_some_and(|id| !id.is_nil())
            {
                return Err(rejected());
            }
        }
        Ok(())
    }

    /// Check both submission and polling against the original, ordered manifest.
    pub fn verify_receipt(&self, receipt: &Value) -> Result<()> {
        let mismatch = || {
            ClientError::Indeterminate(format!(
                "MOVE 原请求 {} 的批次回执无法核验，请保留请求文件",
                self.request.request_id
            ))
        };
        let items = receipt["items"].as_array().ok_or_else(mismatch)?;
        let original = self.receipt["items"].as_array().ok_or_else(mismatch)?;
        if receipt["request_id"] != json!(self.request.request_id)
            || receipt["batch_id"] != self.receipt["batch_id"]
            || items.is_empty()
            || items.len() != original.len()
            || !items.iter().zip(original).all(|(item, old)| {
                item["item_id"] == old["item_id"] && item["barcode"] == old["barcode"]
            })
            || receipt["status"] != move_batch_status(items).ok_or_else(mismatch)?
        {
            return Err(mismatch());
        }
        Ok(())
    }

    /// Persist the original mapping and opaque proofs before any execution RPC.
    pub fn save_new(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let body = serde_json::to_vec(self).map_err(|_| invalid("MOVE 原回执无法编码"))?;
        if body.len() as u64 > MAX_CHECKPOINT {
            return Err(invalid("MOVE 原回执超过大小上限"));
        }
        let temp = path.with_file_name(format!(".move-{}.tmp", Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&temp)?;
        let published = file
            .write_all(&body)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::hard_link(&temp, path));
        let _ = std::fs::remove_file(&temp);
        published?;
        File::open(
            path.parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?
        .sync_all()?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        let mut body = Vec::new();
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(path)?
            .take(MAX_CHECKPOINT + 1)
            .read_to_end(&mut body)?;
        if body.len() as u64 > MAX_CHECKPOINT {
            return Err(invalid("MOVE 原回执超过大小上限"));
        }
        let saved: Self =
            serde_json::from_slice(&body).map_err(|_| invalid("MOVE 原回执无法读取"))?;
        saved.validate()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::File::open(parent)?.sync_all()?;
        Ok(saved)
    }
}

impl FdbClient {
    /// Use endpoints served by the authenticated deployment gateway for these calls.
    pub fn prepare_move_batch(&self, mut request: MoveBatchRequest) -> Result<PreparedMoveBatch> {
        request.normalize().map_err(invalid)?;
        let body = serde_json::to_vec(&request).map_err(|_| invalid("MOVE 准备请求无法编码"))?;
        let reply = self.retry_request(
            "POST",
            "/admin/move-batches/prepare",
            Some(&body),
            &[("content-type", "application/json")],
        )?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        let prepared = PreparedMoveBatch {
            request,
            receipt: reply.json(),
        };
        prepared.validate()?;
        Ok(prepared)
    }

    /// Supply the exact original request, with its source proofs saved locally.
    pub fn submit_move_batch(&self, original: &PreparedMoveBatch) -> Result<Value> {
        original.validate()?;
        let mut request = serde_json::to_value(&original.request)
            .map_err(|_| invalid("MOVE 提交请求无法编码"))?;
        request["source_proofs"] = original.receipt["source_proofs"].clone();
        let reply = self
            .retry_request(
                "POST",
                "/admin/move-batches",
                Some(request.to_string().as_bytes()),
                &[("content-type", "application/json")],
            )
            .map_err(|error| match error {
                ClientError::NoLeader(_) => ClientError::Indeterminate(format!(
                    "MOVE 批次 {}，原请求 {}：{error}",
                    original.batch_id(),
                    original.request.request_id
                )),
                _ => error,
            })?;
        if reply.status != 202 {
            return Err(rejected(reply));
        }
        let receipt = reply.json();
        original.verify_receipt(&receipt)?;
        Ok(receipt)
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
        let reply = self.retry_request(if cancel { "POST" } else { "GET" }, &route, None, &[])?;
        match reply.status {
            200 => {
                let receipt = reply.json();
                let valid = item.map_or_else(
                    || receipt["batch_id"] == batch,
                    |item| receipt["item_id"] == json!(item),
                );
                if !valid {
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
    fn polling_requires_the_complete_original_manifest() {
        let id = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let mut receipt = json!({"request_id":id,"batch_id":batch,"status":"succeeded",
            "items":[{"barcode":"A001L8","item_id":Uuid::new_v4(),"state":"succeeded"},
                     {"barcode":"B001L8","item_id":Uuid::new_v4(),"state":"succeeded"}],
            "source_proofs":{"A001L8":Uuid::new_v4(),"B001L8":Uuid::new_v4()}});
        let prepared = PreparedMoveBatch {
            request: MoveBatchRequest {
                management_domain: Uuid::new_v4(),
                request_id: id,
                barcodes: vec!["A001L8".into(), "B001L8".into()],
                location: "ieslot".into(),
                library: None,
                pool: None,
            },
            receipt: receipt.clone(),
        };
        prepared.validate().unwrap();
        prepared.verify_receipt(&receipt).unwrap();
        receipt["items"].as_array_mut().unwrap().reverse();
        assert!(prepared.verify_receipt(&receipt).is_err());
        receipt = prepared.receipt.clone();
        receipt["batch_id"] = json!(format!("batch-{}", Uuid::new_v4()));
        assert!(prepared.verify_receipt(&receipt).is_err());
        receipt = prepared.receipt.clone();
        receipt["items"][1]["state"] = json!("rejected");
        assert!(prepared.verify_receipt(&receipt).is_err());
    }

    #[test]
    fn saved_move_batch_submits_the_same_source_proofs_after_reconnect() {
        let domain = Uuid::new_v4();
        let request_id = Uuid::new_v4();
        let batch = format!("batch-{}", Uuid::new_v4());
        let item = Uuid::new_v4();
        let proof = Uuid::new_v4();
        let prepared = json!({"request_id":request_id,"batch_id":batch,
            "items":[{"item_id":item,"barcode":"T001L8","state":"prepared"}],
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
        let accepted = json!({"request_id":request_id,"batch_id":batch,
            "status":"in_progress","items":[{"item_id":item,"barcode":"T001L8","state":"waiting_resource"}]});
        let (endpoint, listener) = server(response(202, &accepted.to_string()), Duration::ZERO);
        let recovered = PreparedMoveBatch::load(&path).unwrap();
        let mut success = accepted.clone();
        success["status"] = json!("succeeded");
        success["items"][0]["state"] = json!("succeeded");
        for field in [
            "request_id",
            "items",
            "barcode",
            "item_id",
            "state",
            "status",
        ] {
            let mut invalid = success.clone();
            match field {
                "items" => invalid[field] = json!([]),
                "request_id" => invalid[field] = json!(Uuid::new_v4()),
                "status" => invalid[field] = json!("in_progress"),
                _ => invalid["items"][0][field] = json!("rejected"),
            }
            let (endpoint, server) = server(response(202, &invalid.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .submit_move_batch(&recovered);
            server.join().unwrap();
            assert!(result.is_err(), "{invalid}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            FdbClient::new([endpoint])
                .unwrap()
                .submit_move_batch(&recovered)
                .unwrap(),
            accepted
        );
        let wire = String::from_utf8(listener.join().unwrap()).unwrap();
        assert!(wire.starts_with("POST /admin/move-batches HTTP/1.1\r\n"));
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["request_id"], json!(request_id));
        assert_eq!(body["source_proofs"], json!({"T001L8":proof}));
    }
}
