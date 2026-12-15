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
            domain, serial, "ie-pickups", request,
            Some(json!({"request_id":request,"export":export,"handoff_generation":handoff_generation})),
        )
    }

    pub fn request_deposit(&self, domain: Uuid, serial: &str, request: Uuid) -> Result<Value> {
        self.ie_door_request(
            domain,
            serial,
            "ie-deposits",
            request,
            Some(json!({"request_id":request})),
        )
    }

    pub fn get_ie_door_operation(
        &self,
        domain: Uuid,
        serial: &str,
        request: Uuid,
    ) -> Result<Value> {
        self.ie_door_request(
            domain,
            serial,
            &format!("ie-door-operations/{request}"),
            request,
            None,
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
            Some(json!({"request_id":request})),
        )
    }

    pub fn prepare_intake(
        &self,
        domain: Uuid,
        library: &str,
        barcode: &str,
        request: Uuid,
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
        let reply = self.retry_request(
            "POST",
            "/admin/ie-intakes/prepare",
            Some(body.as_bytes()),
            &[("content-type", "application/json")],
        )?;
        if reply.status != 200 {
            return Err(rejected(reply));
        }
        let receipt = reply.json();
        let mismatch = || ClientError::Verification("入库准备回执与目标不符".into());
        let serial = receipt["physical_library"].as_str().ok_or_else(mismatch)?;
        let logical: Option<Uuid> =
            serde_json::from_value(receipt.get("logical_library").ok_or_else(mismatch)?.clone())
                .map_err(|_| mismatch())?;
        let generation: Uuid = serde_json::from_value(receipt["deposit_generation"].clone())
            .map_err(|_| mismatch())?;
        if receipt["request_id"] != json!(request)
            || receipt["management_domain"] != json!(domain)
            || receipt["barcode"] != barcode
            || generation.is_nil()
            || logical.map_or_else(
                || serial != library,
                |id| id.is_nil() || id.to_string() != library,
            )
            || serial.is_empty()
            || serial.len() > 64
            || !serial
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(mismatch());
        }
        let prepared: PreparedIntake = serde_json::from_value(receipt).map_err(|_| mismatch())?;
        if prepared.source_proofs.len() != 1
            || !prepared
                .source_proofs
                .get(barcode)
                .is_some_and(|id| !id.is_nil())
        {
            return Err(mismatch());
        }
        Ok(prepared)
    }

    pub fn submit_intake(&self, prepared: &PreparedIntake) -> Result<Value> {
        let serial = &prepared.physical_library;
        if !valid_management_barcode(&prepared.barcode) {
            return Err(invalid("入库条码无效"));
        }
        let barcode = crate::client::encode_query(&prepared.barcode);
        let body = json!({"version":2,"operation":prepared.request_id,"management_domain":prepared.management_domain,
            "logical_library":prepared.logical_library,"physical_library":prepared.logical_library.is_none().then_some(serial),
            "deposit_generation":prepared.deposit_generation,"source_proofs":prepared.source_proofs});
        let receipt = self.shared_ie_request(
            prepared.management_domain,
            serial,
            &format!("tapes/{barcode}/intake"),
            prepared.request_id,
            Some(body),
            "operation",
        )?;
        if receipt["deposit_generation"] != json!(prepared.deposit_generation)
            || receipt["barcode"] != prepared.barcode
            || receipt["source"] != prepared.source
            || receipt["physical_library"] != *serial
            || receipt["logical_library"] != json!(prepared.logical_library)
        {
            return Err(ClientError::Verification("入库执行回执与原准备不符".into()));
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
        let barcode = crate::client::encode_query(barcode);
        let receipt = self.shared_ie_request(
            domain,
            serial,
            &format!("tapes/{barcode}/intake"),
            request,
            Some(match logical {
                Some(id)=>json!({"request_id":request,"logical_library":id,"deposit_generation":generation}),
                None=>json!({"request_id":request,"physical_library":serial,"deposit_generation":generation}),
            }),
            "operation",
        )?;
        if receipt["deposit_generation"] != json!(generation) {
            return Err(ClientError::Verification("入库回执与原放入代次不符".into()));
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
        let logical = logical.into();
        if !valid_management_barcode(barcode)
            || logical.is_some_and(|id| id.is_nil())
            || generation.is_nil()
        {
            return Err(invalid("共享收回的条码、逻辑库或原交接代次无效"));
        }
        let encoded = crate::client::encode_query(barcode);
        let receipt=self.shared_ie_request(domain,serial,&format!("tapes/{encoded}/return"),request,
            Some(match logical {
                Some(id)=>json!({"request_id":request,"logical_library":id,"handoff_generation":generation}),
                None=>json!({"request_id":request,"physical_library":serial,"handoff_generation":generation}),
            }),"operation")?;
        Self::verify_initial_return_receipt(
            &receipt, serial, barcode, logical, request, generation,
        )?;
        Ok(receipt)
    }

    /// A physical-only submission or cancellation can resolve the handoff owner.
    pub fn verify_initial_return_receipt(
        receipt: &Value,
        serial: &str,
        barcode: &str,
        logical: Option<Uuid>,
        request: Uuid,
        generation: Uuid,
    ) -> Result<()> {
        // Explicit logical assertions must match even on the first response.
        let resolved = logical.or_else(|| {
            receipt["logical_library"]
                .as_str()
                .and_then(|id| id.parse().ok())
        });
        Self::verify_return_receipt(receipt, serial, barcode, resolved, request, generation)
    }

    /// Returns use the original handoff as the inbound deposit generation.
    pub fn verify_return_receipt(
        receipt: &Value,
        serial: &str,
        barcode: &str,
        logical: Option<Uuid>,
        request: Uuid,
        generation: Uuid,
    ) -> Result<()> {
        if request.is_nil()
            || generation.is_nil()
            || !valid_management_barcode(barcode)
            || receipt["operation"] != json!(request)
            || receipt["physical_library"] != serial
            || logical.is_some_and(|id| id.is_nil())
            || receipt.get("logical_library") != Some(&json!(logical))
            || receipt["barcode"] != barcode
            || receipt["deposit_generation"] != json!(generation)
            || receipt
                .get("handoff_generation")
                .is_some_and(|v| *v != json!(generation))
        {
            return Err(ClientError::Indeterminate(format!(
                "共享 I/E {request} 回执与原库、条码或交接代次不符，请保留请求文件"
            )));
        }
        Ok(())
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
        request: Option<Value>,
    ) -> Result<Value> {
        self.shared_ie_request(domain, serial, path, operation, request, "door_id")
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
        let method = if body.is_some() { "POST" } else { "GET" };
        let reply = self
            .retry_request(
                method,
                &route,
                body.as_deref().map(str::as_bytes),
                &[("content-type", "application/json")],
            )
            .map_err(|error| match error {
                ClientError::NoLeader(_) if body.is_some() => {
                    ClientError::Indeterminate(format!("共享 I/E 站门原请求 {operation}：{error}"))
                }
                _ => error,
            })?;
        let expected = if body.is_some() && !path.ends_with("/cancel") {
            202
        } else {
            200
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
            let receipt = json!({"operation":request,"deposit_generation":returned});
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
                assert!(matches!(result, Err(ClientError::Verification(_))));
            }
        }
    }
}
