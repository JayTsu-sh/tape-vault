//! Authorized site operations over the deployment gateway.
use super::*;
use serde_json::json;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedIntake {
    pub physical_library: String,
    pub logical_library: Option<Uuid>,
    pub management_domain: Uuid,
    pub request_id: Uuid,
    pub barcode: String,
    pub deposit_generation: Uuid,
    pub source: u16,
    pub source_proofs: std::collections::BTreeMap<String, Uuid>,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IntakeCheckpoint {
    pub deposit_generation: Uuid,
    pub domain: Uuid,
    pub serial: String,
    pub logical: Option<Uuid>,
    pub request: Uuid,
    pub barcode: String,
}

/// Original single-tape handoff, shared by submit, replay and cancellation.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReturnCheckpoint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<Uuid>,
    pub domain: Uuid,
    pub serial: String,
    pub logical: Option<Uuid>,
    pub request: Uuid,
    pub generation: Uuid,
    pub barcode: String,
}

fn matches_inbound(
    receipt: &Value,
    request: Uuid,
    serial: &str,
    logical: Option<Uuid>,
    barcode: &str,
    generation: Uuid,
    pool: Option<Uuid>,
) -> bool {
    // Waiting claims echo the requested pool. Execution receipts from
    // existing gateways carry a target but may omit the pool.
    if (receipt["target"].is_null() || receipt.get("pool").is_some())
        && receipt["pool"] != json!(pool)
    {
        return false;
    }

    let address = |value: &Value| value.as_u64().is_some_and(|a| u16::try_from(a).is_ok());
    receipt["operation"] == json!(request)
        && receipt["physical_library"] == serial
        && receipt.get("logical_library") == Some(&json!(logical))
        && receipt["barcode"] == barcode
        && receipt["deposit_generation"] == json!(generation)
        && address(&receipt["source"])
        && match receipt["execution"]["phase"].as_str() {
            Some("waiting_resource" | "expired" | "claim_ended" | "cancelled") => {
                receipt.get("target") == Some(&Value::Null)
            }
            Some("locking" | "moving" | "unlocking" | "succeeded" | "refused") => {
                address(&receipt["target"]) && receipt["source"] != receipt["target"]
            }
            _ => false,
        }
}

impl PreparedIntake {
    fn valid_binding(&self) -> bool {
        valid_serial(&self.physical_library)
            && valid_management_barcode(&self.barcode)
            && !self.management_domain.is_nil()
            && !self.request_id.is_nil()
            && !self.deposit_generation.is_nil()
            && self.logical_library.is_none_or(|id| !id.is_nil())
            && self.source_proofs.len() == 1
            && self
                .source_proofs
                .get(&self.barcode)
                .is_some_and(|id| !id.is_nil())
    }
}

impl ReturnCheckpoint {
    fn matches_return(&self, receipt: &Value) -> bool {
        matches_inbound(
            receipt,
            self.request,
            &self.serial,
            self.logical,
            &self.barcode,
            self.generation,
            self.pool,
        )
    }

    fn validate(&self) -> Result<()> {
        if !valid_serial(&self.serial)
            || self.domain.is_nil()
            || self.request.is_nil()
            || !valid_management_barcode(&self.barcode)
            || self.logical.is_some_and(|id| id.is_nil())
            || self.pool.is_some_and(|id| id.is_nil())
            || self.generation.is_nil()
        {
            return Err(invalid("共享收回的条码、逻辑库或原交接代次无效"));
        }
        Ok(())
    }
}

fn valid_serial(serial: &str) -> bool {
    !serial.is_empty()
        && serial.len() <= 64
        && serial
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl FdbClient {
    /// Read the physical layout, reservations and current inventory evidence.
    pub fn shared_ie_status(&self, domain: Uuid, serial: &str) -> Result<Value> {
        if domain.is_nil() || !valid_serial(serial) {
            return Err(invalid("共享 I/E 管理域或带库序列号无效"));
        }
        let route = format!("/libraries/{serial}/admin/shared-ie?management_domain={domain}");
        let reply = self.retry_request("GET", &route, None, &[])?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        let view = reply.json();
        if view["version"] != 1
            || view["management_domain"] != json!(domain)
            || view["library_serial"] != serial
            || !view["slots"].is_array()
        {
            return Err(ClientError::Verification(
                "共享 I/E 查询回执与原请求不符".into(),
            ));
        }
        Ok(view)
    }

    pub fn request_pickup(
        &self,
        domain: Uuid,
        serial: &str,
        request: Uuid,
        export: Uuid,
        handoff_generation: Uuid,
    ) -> Result<Value> {
        if request.is_nil() || export.is_nil() || export == request || handoff_generation != export
        {
            return Err(invalid("共享取带原交接身份无效"));
        }
        self.ie_door_request(
            domain,
            serial,
            "ie-pickups",
            request,
            "pickup",
            json!({"request_id":request,"export":export,"handoff_generation":handoff_generation}),
        )
    }

    pub fn request_deposit(&self, domain: Uuid, serial: &str, request: Uuid) -> Result<Value> {
        self.ie_door_request(
            domain,
            serial,
            "ie-deposits",
            request,
            "deposit",
            json!({"request_id":request}),
        )
    }

    pub fn get_ie_door_operation(
        &self,
        domain: Uuid,
        serial: &str,
        request: Uuid,
    ) -> Result<Value> {
        self.shared_ie_request(
            domain,
            serial,
            &format!("ie-door-operations/{request}"),
            request,
            None,
            "door_id",
        )
    }

    pub fn request_inspection_removal(
        &self,
        domain: Uuid,
        serial: &str,
        case: Uuid,
        request: Uuid,
    ) -> Result<Value> {
        if case.is_nil() {
            return Err(invalid("缺少共享 I/E 原核对 ID"));
        }
        self.ie_door_request(
            domain,
            serial,
            &format!("ie-reconciliations/{case}/removals"),
            request,
            "inspect_remove",
            json!({"request_id":request}),
        )
    }

    pub fn prepare_intake(
        &self,
        domain: Uuid,
        library: &str,
        barcode: &str,
        request: Uuid,
    ) -> Result<PreparedIntake> {
        self.intake_proof(domain, library, barcode, request, false)
    }

    pub fn recover_intake(
        &self,
        domain: Uuid,
        library: &str,
        barcode: &str,
        request: Uuid,
    ) -> Result<PreparedIntake> {
        self.intake_proof(domain, library, barcode, request, true)
    }

    fn intake_proof(
        &self,
        domain: Uuid,
        library: &str,
        barcode: &str,
        request: Uuid,
        recover: bool,
    ) -> Result<PreparedIntake> {
        if domain.is_nil()
            || request.is_nil()
            || !valid_management_barcode(barcode)
            || library.is_empty()
            || library.len() > 64
        {
            return Err(invalid("入库准备参数无效"));
        }
        let body=json!({"management_domain":domain,"library":library,"request_id":request,"barcode":barcode}).to_string();
        let reply = self.shared_ie_proof("/admin/ie-intakes", recover, body.as_bytes())?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        let receipt = reply.json();
        let mismatch = || ClientError::Verification("入库准备回执与目标不符".into());
        if receipt.get("logical_library").is_none() {
            return Err(mismatch());
        }
        let prepared: PreparedIntake = serde_json::from_value(receipt).map_err(|_| mismatch())?;
        if !prepared.valid_binding()
            || prepared.request_id != request
            || prepared.management_domain != domain
            || prepared.barcode != barcode
            || prepared.logical_library.map_or_else(
                || prepared.physical_library != library,
                |id| id.to_string() != library,
            )
        {
            return Err(mismatch());
        }
        Ok(prepared)
    }

    pub fn submit_intake(&self, prepared: &PreparedIntake) -> Result<Value> {
        let serial = &prepared.physical_library;
        if !prepared.valid_binding() {
            return Err(invalid("入库原请求身份、代次或介质证明无效"));
        }
        let encoded = crate::client::encode_query(&prepared.barcode);
        let mut body = json!({"version":2,"operation":prepared.request_id,"management_domain":prepared.management_domain,
            "deposit_generation":prepared.deposit_generation,"source_proofs":prepared.source_proofs});
        if let Some(id) = prepared.logical_library {
            body["logical_library"] = json!(id);
        } else {
            body["physical_library"] = json!(serial);
        }
        let receipt = self.shared_ie_request(
            prepared.management_domain,
            serial,
            &format!("tapes/{encoded}/intake"),
            prepared.request_id,
            Some(body),
            "operation",
        )?;
        if !matches_inbound(
            &receipt,
            prepared.request_id,
            serial,
            prepared.logical_library,
            &prepared.barcode,
            prepared.deposit_generation,
            None,
        ) || receipt["source"] != prepared.source
        {
            return Err(ClientError::Indeterminate(format!(
                "入库执行回执与原准备 {} 不符，请查询原操作",
                prepared.request_id
            )));
        }
        Ok(receipt)
    }

    pub fn request_intake(
        &self,
        domain: Uuid,
        serial: &str,
        barcode: &str,
        logical: impl Into<Option<Uuid>>,
        request: Uuid,
        generation: Uuid,
    ) -> Result<Value> {
        let logical = logical.into();
        if !valid_management_barcode(barcode)
            || logical.is_some_and(|id| id.is_nil())
            || generation.is_nil()
        {
            return Err(invalid("共享入库条码、逻辑库或放入代次无效"));
        }
        let encoded = crate::client::encode_query(barcode);
        let receipt = self.shared_ie_request(
            domain,
            serial,
            &format!("tapes/{encoded}/intake"),
            request,
            Some(match logical {
                Some(id)=>json!({"request_id":request,"logical_library":id,"deposit_generation":generation}),
                None=>json!({"request_id":request,"physical_library":serial,"deposit_generation":generation}),
            }),
            "operation",
        )?;
        if !matches_inbound(
            &receipt, request, serial, logical, barcode, generation, None,
        ) {
            return Err(ClientError::Indeterminate(format!(
                "入库回执与原请求 {request} 不符，请查询原操作"
            )));
        }
        Ok(receipt)
    }

    pub fn return_shared_move_home(
        &self,
        domain: Uuid,
        serial: &str,
        barcode: &str,
        logical: impl Into<Option<Uuid>>,
        request: Uuid,
        generation: Uuid,
    ) -> Result<Value> {
        self.return_shared_move_home_in_pool(
            domain,
            serial,
            barcode,
            logical.into(),
            request,
            generation,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn return_shared_move_home_in_pool(
        &self,
        domain: Uuid,
        serial: &str,
        barcode: &str,
        logical: Option<Uuid>,
        request: Uuid,
        generation: Uuid,
        pool: Option<Uuid>,
    ) -> Result<Value> {
        self.submit_shared_return(&ReturnCheckpoint {
            domain,
            serial: serial.to_owned(),
            barcode: barcode.to_owned(),
            logical,
            request,
            generation,
            pool,
        })
    }

    /// Supply the prepared source slot unless replaying a legacy file without it.
    pub fn cancel_intake_checkpoint(
        &self,
        saved: &IntakeCheckpoint,
        source: Option<u16>,
    ) -> Result<Value> {
        if !valid_management_barcode(&saved.barcode)
            || saved.logical.is_some_and(|id| id.is_nil())
            || saved.deposit_generation.is_nil()
        {
            return Err(invalid("共享入库条码、逻辑库或放入代次无效"));
        }
        self.cancel_waiting_claim(
            saved.domain,
            &saved.serial,
            saved.request,
            "入库",
            |receipt| {
                matches_inbound(
                    receipt,
                    saved.request,
                    &saved.serial,
                    saved.logical,
                    &saved.barcode,
                    saved.deposit_generation,
                    None,
                ) && source.is_none_or(|slot| receipt["source"] == slot)
            },
        )
    }

    pub fn cancel_shared_return(&self, saved: &ReturnCheckpoint) -> Result<Value> {
        saved.validate()?;
        self.cancel_waiting_claim(
            saved.domain,
            &saved.serial,
            saved.request,
            "收回",
            |receipt| saved.matches_return(receipt),
        )
    }

    fn cancel_waiting_claim(
        &self,
        domain: Uuid,
        serial: &str,
        request: Uuid,
        action: &str,
        matches: impl Fn(&Value) -> bool,
    ) -> Result<Value> {
        let claim = self.get_ie_intake(domain, serial, request)?;
        if !matches(&claim) || !claim["target"].is_null() {
            return Err(ClientError::Verification(format!(
                "原{action}请求与等待认领不符，未发送取消"
            )));
        }
        let terminal = |receipt: &Value| {
            matches!(
                receipt["execution"]["phase"].as_str(),
                Some("cancelled" | "expired" | "claim_ended")
            )
        };
        if terminal(&claim) {
            return Ok(claim);
        }
        if claim["execution"]["phase"] != "waiting_resource" {
            return Err(invalid(&format!("原{action}未在等槽，未发送取消")));
        }
        let result = self.cancel_ie_intake(domain, serial, request)?;
        if !matches(&result) || !terminal(&result) || result["source"] != claim["source"] {
            return Err(ClientError::Indeterminate(format!(
                "{action}取消回执与原请求 {request} 不符，请查询原操作"
            )));
        }
        Ok(result)
    }

    pub fn submit_shared_return(&self, saved: &ReturnCheckpoint) -> Result<Value> {
        saved.validate()?;
        let barcode = crate::client::encode_query(&saved.barcode);
        let mut body = json!({"request_id":saved.request,"handoff_generation":saved.generation});
        if let Some(id) = saved.logical {
            body["logical_library"] = json!(id);
        } else {
            body["physical_library"] = json!(saved.serial);
        }
        if let Some(pool) = saved.pool {
            body["pool"] = json!(pool);
        }
        let receipt = self.shared_ie_request(
            saved.domain,
            &saved.serial,
            &format!("tapes/{barcode}/return"),
            saved.request,
            Some(body),
            "operation",
        )?;
        if !saved.matches_return(&receipt) {
            return Err(ClientError::Indeterminate(format!(
                "共享收回回执与原请求 {} 不符，请查询原操作",
                saved.request
            )));
        }
        Ok(receipt)
    }

    pub fn poll_shared_return(&self, saved: &ReturnCheckpoint, previous: &Value) -> Result<Value> {
        saved.validate()?;
        let receipt = self.get_ie_intake(saved.domain, &saved.serial, saved.request)?;
        if !saved.matches_return(&receipt)
            || previous["source"] != receipt["source"]
            || (!previous["target"].is_null() && previous["target"] != receipt["target"])
        {
            return Err(ClientError::Verification(format!(
                "共享收回回执与原请求 {} 不符",
                saved.request
            )));
        }
        Ok(receipt)
    }

    /// Cancel a claim that is still waiting for storage, using the original operation ID.
    pub fn cancel_ie_intake(&self, domain: Uuid, serial: &str, operation: Uuid) -> Result<Value> {
        self.shared_ie_request(
            domain,
            serial,
            &format!("ie-intakes/{operation}/cancel"),
            operation,
            Some(json!({})),
            "operation",
        )
    }

    pub fn get_ie_intake(&self, domain: Uuid, serial: &str, operation: Uuid) -> Result<Value> {
        self.shared_ie_request(
            domain,
            serial,
            &format!("ie-intakes/{operation}"),
            operation,
            None,
            "operation",
        )
    }

    fn ie_door_request(
        &self,
        domain: Uuid,
        serial: &str,
        path: &str,
        operation: Uuid,
        action: &str,
        request: Value,
    ) -> Result<Value> {
        let export = request["export"].clone();
        let receipt =
            self.shared_ie_request(domain, serial, path, operation, Some(request), "door_id")?;
        if receipt["action"] != action || receipt.get("export") != Some(&export) {
            return Err(ClientError::Indeterminate(format!(
                "共享 I/E 站门动作或出库身份与原请求 {operation} 不符，请查询原操作"
            )));
        }
        Ok(receipt)
    }

    fn shared_ie_request(
        &self,
        domain: Uuid,
        serial: &str,
        path: &str,
        operation: Uuid,
        request: Option<Value>,
        receipt_key: &str,
    ) -> Result<Value> {
        if domain.is_nil() || operation.is_nil() || !valid_serial(serial) {
            return Err(invalid("共享 I/E 站门原请求身份无效"));
        }
        let route = format!("/libraries/{serial}/admin/{path}?management_domain={domain}");
        let body = request.map(|value| value.to_string());
        let expected = if body.is_some() && !path.ends_with("/cancel") {
            202
        } else {
            200
        };
        let reply = match &body {
            Some(data) => self.shared_ie_mutation(
                &route,
                Some(data.as_bytes()),
                expected,
                &format!("共享 I/E 原请求 {operation}"),
            )?,
            None => self.retry_request("GET", &route, None, &[])?,
        };
        if reply.status != expected {
            return if reply.status == 404 {
                Err(ClientError::NotFound)
            } else {
                Err(rejected(reply))
            };
        }
        let receipt = reply.json();
        if receipt[receipt_key] != json!(operation) {
            if body.is_some() {
                return Err(ClientError::Indeterminate(format!(
                    "共享 I/E 回执与原请求 {operation} 不符，请查询原操作"
                )));
            }
            return Err(ClientError::Verification(
                "共享 I/E 原门周期回执不符".into(),
            ));
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::fdb::tests::{response, server};

    #[test]
    fn intake_preparation_checks_scope_before_returning_a_generation() {
        let domain = Uuid::new_v4();
        let request = Uuid::new_v4();
        let logical = Uuid::new_v4();
        let generation = Uuid::new_v4();
        for id in [logical, Uuid::new_v4()] {
            let receipt = json!({"source":101,"source_proofs":{"T001L8":Uuid::new_v4()},"management_domain":domain,"request_id":request,"barcode":"T001L8","physical_library":"SERIAL","logical_library":id,"deposit_generation":generation});
            let (endpoint, listener) = server(response(200, &receipt.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint]).unwrap().prepare_intake(
                domain,
                &logical.to_string(),
                "T001L8",
                request,
            );
            let wire = String::from_utf8(listener.join().unwrap()).unwrap();
            assert!(wire.starts_with("POST /admin/ie-intakes/prepare "));
            if id == logical {
                assert_eq!(result.unwrap().deposit_generation, generation)
            } else {
                assert!(matches!(result, Err(ClientError::Verification(_))))
            }
        }
    }

    #[test]
    fn intake_retries_pin_the_deposit_and_verify_the_receipt() {
        let domain = Uuid::new_v4();
        let request = Uuid::new_v4();
        let logical = Uuid::new_v4();
        let generation = Uuid::new_v4();
        for returned in [Uuid::new_v4(), generation] {
            let receipt = json!({"operation":request,"deposit_generation":returned,
                "physical_library":"SERIAL","logical_library":logical,"barcode":"T001L8",
                "source":101,"target":1001,"execution":{"phase":"succeeded"}});
            let (endpoint, listener) = server(response(202, &receipt.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .request_intake(domain, "SERIAL", "T001L8", logical, request, generation);
            let wire = String::from_utf8(listener.join().unwrap()).unwrap();
            let (_, body) = wire.split_once("\r\n\r\n").unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap(),
                json!({"logical_library":logical,"request_id":request,"deposit_generation":generation})
            );
            if returned == generation {
                assert_eq!(result.unwrap(), receipt);
            } else {
                assert!(matches!(result, Err(ClientError::Indeterminate(_))));
            }
        }
    }

    #[test]
    fn intake_submission_verifies_identity_source_and_phase() {
        let prepared = PreparedIntake {
            management_domain: Uuid::new_v4(),
            physical_library: "SERIAL".into(),
            logical_library: None,
            barcode: "T001".into(),
            request_id: Uuid::new_v4(),
            deposit_generation: Uuid::new_v4(),
            source: 101,
            source_proofs: [("T001".into(), Uuid::new_v4())].into(),
        };
        let success = json!({"operation":prepared.request_id,"deposit_generation":prepared.deposit_generation,
            "physical_library":"SERIAL","logical_library":null,"barcode":"T001",
            "source":101,"target":1001,"execution":{"phase":"succeeded"}});
        for logical in [None, Some(Uuid::new_v4())] {
            let mut original = prepared.clone();
            original.logical_library = logical;
            let mut receipt = success.clone();
            receipt["logical_library"] = json!(logical);
            let (endpoint, listener) = server(response(202, &receipt.to_string()), Duration::ZERO);
            FdbClient::new([endpoint])
                .unwrap()
                .submit_intake(&original)
                .unwrap();
            let wire = String::from_utf8(listener.join().unwrap()).unwrap();
            let body: Value = serde_json::from_str(wire.split_once("\r\n\r\n").unwrap().1).unwrap();
            if let Some(id) = logical {
                assert_eq!(body["logical_library"], json!(id));
                assert!(body.get("physical_library").is_none());
            } else {
                assert_eq!(body["physical_library"], "SERIAL");
                assert!(body.get("logical_library").is_none());
            }
        }
        for legacy in [true, false] {
            for (patch, valid) in [
                (json!({}), true),
                (
                    json!({"execution":{"phase":"waiting_resource"},"target":null}),
                    true,
                ),
                (json!({"physical_library":"OTHER"}), false),
                (json!({"barcode":"T999"}), false),
                (json!({"logical_library":Uuid::new_v4()}), false),
                (json!({"source":102}), legacy),
                (json!({"source":65536}), false),
                (json!({"target":101}), false),
                (json!({"target":null}), false),
                (json!({"execution":{"phase":"waiting_resource"}}), false),
                (json!({"execution":{"phase":"unknown"}}), false),
            ] {
                let mut receipt = success.clone();
                receipt
                    .as_object_mut()
                    .unwrap()
                    .extend(patch.as_object().unwrap().clone());
                let (endpoint, listener) =
                    server(response(202, &receipt.to_string()), Duration::ZERO);
                let client = FdbClient::new([endpoint]).unwrap();
                let result = if legacy {
                    client.request_intake(
                        prepared.management_domain,
                        "SERIAL",
                        "T001",
                        None,
                        prepared.request_id,
                        prepared.deposit_generation,
                    )
                } else {
                    client.submit_intake(&prepared)
                };
                listener.join().unwrap();
                if valid {
                    assert_eq!(result.unwrap(), receipt);
                } else {
                    assert!(
                        matches!(result, Err(ClientError::Indeterminate(_))),
                        "{result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sdk_return_pins_pool_while_waiting_and_allows_legacy_execution_receipts() {
        let saved = ReturnCheckpoint {
            pool: Some(Uuid::new_v4()),
            domain: Uuid::new_v4(),
            serial: "LIB".into(),
            logical: None,
            request: Uuid::new_v4(),
            generation: Uuid::new_v4(),
            barcode: "T001".into(),
        };
        let mut receipt = json!({"operation":saved.request,"physical_library":"LIB","logical_library":null,
            "barcode":"T001","source":101,"target":null,"deposit_generation":saved.generation,
            "execution":{"phase":"waiting_resource"}});
        for pool in [None, Some(Uuid::new_v4())] {
            if let Some(id) = pool {
                receipt["pool"] = json!(id);
            }
            let (endpoint, listener) = server(response(202, &receipt.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .submit_shared_return(&saved);
            listener.join().unwrap();
            assert!(matches!(result, Err(ClientError::Indeterminate(_))));
            let (endpoint, listener) = server(response(200, &receipt.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .poll_shared_return(&saved, &receipt);
            listener.join().unwrap();
            assert!(matches!(result, Err(ClientError::Verification(_))));
        }
        receipt["pool"] = json!(saved.pool);
        assert!(saved.matches_return(&receipt));
        receipt.as_object_mut().unwrap().remove("pool");
        receipt["target"] = json!(1001);
        receipt["execution"]["phase"] = json!("succeeded");
        assert!(saved.matches_return(&receipt));
    }

    #[test]
    fn sdk_intake_rechecks_loaded_proofs_before_submission() {
        let mut saved = PreparedIntake {
            physical_library: "LIB".into(),
            logical_library: None,
            management_domain: Uuid::new_v4(),
            request_id: Uuid::new_v4(),
            barcode: "T001".into(),
            deposit_generation: Uuid::new_v4(),
            source: 101,
            source_proofs: [("T002".into(), Uuid::new_v4())].into(),
        };
        let client = FdbClient::new(["127.0.0.1:0"])
            .unwrap()
            .with_timeouts(Duration::ZERO, Duration::from_millis(50));
        let check = |request: &PreparedIntake| {
            assert!(
                matches!(client.submit_intake(request),Err(ClientError::Io(e)) if e.kind()==std::io::ErrorKind::InvalidInput)
            )
        };
        check(&saved);
        saved.source_proofs.insert("T001".into(), Uuid::new_v4());
        check(&saved);
        saved.source_proofs.remove("T002");
        saved.deposit_generation = Uuid::nil();
        check(&saved);
    }

    #[test]
    fn shared_return_rejects_success_for_another_handoff() {
        let saved = ReturnCheckpoint {
            pool: None,
            domain: Uuid::new_v4(),
            serial: "SERIAL".into(),
            logical: None,
            request: Uuid::new_v4(),
            generation: Uuid::new_v4(),
            barcode: "T001L8".into(),
        };
        let receipt = json!({"operation":saved.request,"physical_library":"SERIAL","logical_library":null,"barcode":"T001L8","source":101,"target":1001,"deposit_generation":Uuid::new_v4(),"execution":{"phase":"succeeded"}});
        let (endpoint, listener) = server(response(202, &receipt.to_string()), Duration::ZERO);
        let result = FdbClient::new([endpoint])
            .unwrap()
            .submit_shared_return(&saved);
        listener.join().unwrap();
        assert!(matches!(result, Err(ClientError::Indeterminate(_))));
    }

    #[test]
    fn pickup_requires_the_original_action_and_export() {
        let request = Uuid::new_v4();
        let export = Uuid::new_v4();
        for (action, returned, valid) in [
            ("deposit", Some(export), false),
            ("pickup", None, false),
            ("pickup", Some(Uuid::new_v4()), false),
            ("pickup", Some(export), true),
        ] {
            let receipt = json!({"door_id":request,"action":action,"export":returned});
            let (endpoint, listener) = server(response(202, &receipt.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint]).unwrap().request_pickup(
                Uuid::new_v4(),
                "SERIAL",
                request,
                export,
                export,
            );
            listener.join().unwrap();
            if valid {
                assert_eq!(result.unwrap(), receipt);
            } else {
                assert!(
                    matches!(result, Err(ClientError::Indeterminate(_))),
                    "{result:?}"
                );
            }
        }
    }

    #[test]
    fn door_mutations_distinguish_lost_receipts_from_explicit_refusals() {
        let domain = Uuid::new_v4();
        let request = Uuid::new_v4();
        for status in [409, 502, 202] {
            let (endpoint, listener) = server(response(status, "{}"), Duration::ZERO);
            let err = FdbClient::new([endpoint])
                .unwrap()
                .request_deposit(domain, "SERIAL", request)
                .unwrap_err();
            listener.join().unwrap();
            if status == 409 {
                assert!(matches!(err, ClientError::Rejected { status: 409, .. }));
            } else {
                assert!(
                    matches!(err,ClientError::Indeterminate(ref text) if text.contains(&request.to_string())),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn ambiguous_mutation_cannot_be_overruled_by_a_second_gateway() {
        let (gateway, sent) = server(response(504, "{}"), Duration::ZERO);
        let (second, refused) = server(response(403, "{}"), Duration::ZERO);
        let client = FdbClient::new([gateway, second.clone()]).unwrap();
        let err = client
            .request_deposit(Uuid::new_v4(), "SERIAL", Uuid::new_v4())
            .unwrap_err();
        sent.join().unwrap();
        // Drain the unused endpoint without issuing another mutation.
        if matches!(err, ClientError::Indeterminate(_)) {
            let _ = FdbClient::new([second])
                .unwrap()
                .shared_ie_status(Uuid::new_v4(), "SERIAL");
        }
        assert!(
            String::from_utf8(refused.join().unwrap())
                .unwrap()
                .starts_with("GET ")
        );
        assert!(matches!(err, ClientError::Indeterminate(_)));
    }

    #[test]
    fn cancellation_checks_the_original_handoff_before_posting() {
        let saved = ReturnCheckpoint {
            domain: Uuid::new_v4(),
            serial: "SERIAL".into(),
            logical: None,
            barcode: "T001".into(),
            pool: None,
            request: Uuid::new_v4(),
            generation: Uuid::new_v4(),
        };
        let other = json!({"operation":saved.request,"physical_library":saved.serial,"logical_library":null,"barcode":saved.barcode,
          "deposit_generation":Uuid::new_v4(),"target":null,"execution":{"phase":"waiting_resource"}});
        let (endpoint, sent) = server(response(200, &other.to_string()), Duration::ZERO);
        let result = FdbClient::new([endpoint])
            .unwrap()
            .cancel_shared_return(&saved);
        assert!(
            String::from_utf8(sent.join().unwrap())
                .unwrap()
                .starts_with("GET ")
        );
        assert!(matches!(result, Err(ClientError::Verification(_))));
    }

    #[test]
    fn intake_checkpoint_cancellation_rejects_reused_ids_before_posting() {
        let saved = IntakeCheckpoint {
            domain: Uuid::new_v4(),
            serial: "SERIAL".into(),
            logical: None,
            barcode: "T001".into(),
            request: Uuid::new_v4(),
            deposit_generation: Uuid::new_v4(),
        };
        let claim = json!({"operation":saved.request,"physical_library":saved.serial,"logical_library":null,
            "barcode":saved.barcode,"deposit_generation":saved.deposit_generation,"source":101,
            "target":null,"execution":{"phase":"waiting_resource"}});
        for (source, key, wrong) in [
            (None, "deposit_generation", json!(Uuid::new_v4())),
            (Some(101), "source", json!(102)),
            (Some(101), "barcode", json!("OTHER")),
            (None, "logical_library", json!(Uuid::new_v4())),
            (None, "target", json!(201)),
            (None, "pool", json!(Uuid::new_v4())),
        ] {
            let mut other = claim.clone();
            other[key] = wrong;
            let (endpoint, sent) = server(response(200, &other.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .cancel_intake_checkpoint(&saved, source);
            assert!(sent.join().unwrap().starts_with(b"GET "));
            assert!(matches!(result, Err(ClientError::Verification(_))));
        }
    }

    #[test]
    fn legacy_intake_and_return_cancellation_pin_the_queried_source_until_terminal_receipt() {
        use std::io::{BufRead, BufReader, Read, Write};
        let saved = IntakeCheckpoint {
            domain: Uuid::new_v4(),
            serial: "SERIAL".into(),
            logical: None,
            barcode: "T001".into(),
            request: Uuid::new_v4(),
            deposit_generation: Uuid::new_v4(),
        };
        let claim = json!({"operation":saved.request,"physical_library":saved.serial,"logical_library":null,
            "barcode":saved.barcode,"deposit_generation":saved.deposit_generation,"source":101,
            "target":null,"execution":{"phase":"waiting_resource"}});
        let handoff = ReturnCheckpoint {
            domain: saved.domain,
            serial: saved.serial.clone(),
            logical: saved.logical,
            barcode: saved.barcode.clone(),
            pool: None,
            request: saved.request,
            generation: saved.deposit_generation,
        };
        let pooled = ReturnCheckpoint {
            pool: Some(Uuid::new_v4()),
            serial: handoff.serial.clone(),
            barcode: handoff.barcode.clone(),
            ..handoff
        };
        for (saved_return, original) in [
            (&pooled, Some(json!(Uuid::new_v4()))),
            (&pooled, Some(Value::Null)),
            (&pooled, None),
            (&handoff, Some(json!(Uuid::new_v4()))),
        ] {
            let mut mismatched = claim.clone();
            if let Some(pool) = original {
                mismatched["pool"] = pool;
            }
            let (endpoint, sent) = server(response(200, &mismatched.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .cancel_shared_return(saved_return);
            assert!(sent.join().unwrap().starts_with(b"GET "));
            assert!(
                matches!(result, Err(ClientError::Verification(_))),
                "{result:?}"
            );
        }
        for source in [json!(null), json!(65536)] {
            let mut invalid = claim.clone();
            invalid["source"] = source;
            let (endpoint, sent) = server(response(200, &invalid.to_string()), Duration::ZERO);
            let result = FdbClient::new([endpoint])
                .unwrap()
                .cancel_shared_return(&handoff);
            assert!(sent.join().unwrap().starts_with(b"GET "));
            assert!(matches!(result, Err(ClientError::Verification(_))));
        }
        for returning in [Some(&pooled), Some(&handoff), None] {
            for (slot, phase, changed_pool) in [
                (101, "cancelled", false),
                (102, "cancelled", false),
                (101, "waiting_resource", false),
                (101, "cancelled", true),
            ] {
                let mut claim = claim.clone();
                if let Some(pool) = returning.and_then(|saved| saved.pool) {
                    claim["pool"] = json!(pool);
                }
                let mut terminal = claim.clone();
                terminal["source"] = json!(slot);
                if changed_pool {
                    terminal["pool"] = json!(Uuid::new_v4());
                }
                terminal["execution"]["phase"] = json!(phase);
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let client = FdbClient::new([listener.local_addr().unwrap().to_string()]).unwrap();
                let replies = [("GET ", claim.clone()), ("POST ", terminal)];
                let gateway = std::thread::spawn(move || {
                    for (method, body) in replies {
                        let (mut stream, _) = listener.accept().unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut reader = BufReader::new(&mut stream);
                        let mut header = String::new();
                        while !header.ends_with("\r\n\r\n") {
                            assert!(reader.read_line(&mut header).unwrap() > 0);
                        }
                        assert!(header.starts_with(method));
                        if method == "POST " {
                            reader.read_exact(&mut [0; 2]).unwrap();
                        }
                        stream.write_all(&response(200, &body.to_string())).unwrap();
                    }
                });
                let result = if let Some(checkpoint) = returning {
                    client.cancel_shared_return(checkpoint)
                } else {
                    client.cancel_intake_checkpoint(&saved, None)
                };
                if slot == 101 && phase == "cancelled" && !changed_pool {
                    assert_eq!(result.unwrap()["execution"]["phase"], "cancelled");
                } else {
                    assert!(matches!(result, Err(ClientError::Indeterminate(_))));
                }
                gateway.join().unwrap();
            }
        }
    }
}
