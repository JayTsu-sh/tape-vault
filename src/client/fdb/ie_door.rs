//! Authorized site operations over the deployment gateway.
use super::*;
use serde_json::json;

impl FdbClient {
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
        let barcode = crate::client::encode_query(barcode);
        self.shared_ie_request(domain,serial,&format!("tapes/{barcode}/return"),request,
            Some(match logical {
                Some(id)=>json!({"request_id":request,"logical_library":id,"handoff_generation":generation}),
                None=>json!({"request_id":request,"physical_library":serial,"handoff_generation":generation}),
            }),"operation")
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
        if domain.is_nil()
            || operation.is_nil()
            || serial.is_empty()
            || serial.len() > 64
            || !serial
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        {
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
