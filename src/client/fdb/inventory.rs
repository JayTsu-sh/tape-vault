//! Library and pool scoped operational inventory reads.
use super::*;

#[cfg(test)]
#[test]
fn discovery_reports_unavailable_when_no_endpoint_exposes_the_route() {
    let (metadata, first) = super::tests::server(super::tests::response(404, "{}"), Duration::ZERO);
    let (other, second) = super::tests::server(super::tests::response(404, "{}"), Duration::ZERO);
    let error = FdbClient::new([metadata, other])
        .unwrap()
        .with_timeouts(Duration::ZERO, Duration::from_secs(3))
        .discover_libraries()
        .unwrap_err();
    assert!(
        matches!(error, ClientError::NoLeader(detail) if detail.contains("未提供带库发现接口"))
    );
    assert!(
        first
            .join()
            .unwrap()
            .starts_with(b"GET /admin/libraries/discover ")
    );
    assert!(
        second
            .join()
            .unwrap()
            .starts_with(b"GET /admin/libraries/discover ")
    );
}

impl FdbClient {
    /// 核验指定物理带库在 owner 入口至少有一台可服务的驱动器。
    pub fn require_library_owner_ready(&self, library: &str) -> Result<()> {
        super::library_onboard::validate_changer_serial(library)?;
        let response =
            self.retry_request("GET", &format!("/readyz?library={library}"), None, &[])?;
        if response.status != 200 {
            return Err(rejected(response));
        }
        let value = response.json();
        if value["ready"] == true
            && matches!(
                value["mode"].as_str(),
                Some("fdb-owner-readonly" | "fdb-owner-writable")
            )
        {
            Ok(())
        } else {
            Err(ClientError::Verification(
                "目标带库 owner 就绪状态未确认".into(),
            ))
        }
    }

    fn inventory_get(&self, library: &str, resource: &str) -> Result<Value> {
        Client::new(Vec::<String>::new()).with_library(library)?;
        let context = self.management_context(library)?;
        let namespace = context["namespace"]
            .as_str()
            .ok_or_else(|| invalid("库存上下文缺少命名空间"))?;
        let response = self.retry_request(
            "GET",
            &format!("{}{resource}", management::base(library)?),
            None,
            &[("x-tapers-catalog-namespace", namespace)],
        )?;
        if response.status != 200 {
            return Err(rejected(response));
        }
        let value = response.json();
        if value["library_serial"] != library || value["namespace"] != namespace {
            return Err(ClientError::Verification(
                "库存响应的带库或命名空间不符".into(),
            ));
        }
        Ok(value)
    }
    pub fn library_inventory(&self, library: &str) -> Result<Value> {
        self.inventory_get(library, "/library")
    }
    /// 跨节点只读发现尚未纳管的候选物理带库。
    pub fn discover_libraries(&self) -> Result<Value> {
        let response = self.retry_request_tracking(
            "GET",
            "/admin/libraries/discover",
            None,
            &[],
            |response| response.status != 404,
            |response| response.status == 503 && response.json()["error"] == "discovery_busy",
            || Ok(()),
        )?;
        if response.status == 404 {
            return Err(ClientError::NoLeader("已配置节点未提供带库发现接口".into()));
        }
        if response.status != 200 {
            return Err(rejected(response));
        }
        let value = response.json();
        if !value["candidates"].is_array() || !value["node_errors"].is_array() {
            return Err(ClientError::Verification(
                "带库发现响应缺少 candidates 或 node_errors 数组".into(),
            ));
        }
        Ok(value)
    }
    /// 当前库的驱动器或参与节点；与 HTTP 管理查询共用 namespace 核验。
    pub fn operational_inventory(
        &self,
        library: &str,
        resource: &str,
        target: Option<&str>,
    ) -> Result<Value> {
        if !matches!(resource, "drives" | "nodes")
            || target.is_some_and(|id| {
                id.is_empty()
                    || id.len() > 128
                    || id.contains('/')
                    || id.chars().any(char::is_control)
            })
        {
            return Err(invalid("驱动器或节点查询目标无效"));
        }
        let value = self.inventory_get(
            library,
            &format!(
                "/{resource}{}",
                target
                    .map(|id| format!("/{}", encode_query(id)))
                    .unwrap_or_default()
            ),
        )?;
        if target.is_some() && !value["item"].is_object()
            || target.is_none() && !value["items"].is_array()
        {
            return Err(ClientError::Verification("驱动器或节点响应缺少结果".into()));
        }
        Ok(value)
    }
    pub fn tape_inventory_page(
        &self,
        library: &str,
        pool: Option<Uuid>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<Value> {
        if !(1..=100).contains(&limit)
            || pool.is_some_and(|id| id.is_nil())
            || after.is_some_and(|s| {
                s.len() > 16384
                    || !s
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            })
        {
            return Err(invalid("磁带库存分页或池身份无效"));
        }
        let base = pool.map_or_else(|| "/tapes".into(), |id| format!("/pools/{id}/tapes"));
        self.inventory_get(
            library,
            &format!(
                "{base}?limit={limit}{}",
                after.map(|s| format!("&after={s}")).unwrap_or_default()
            ),
        )
    }
    pub fn tape_inventory_entry(
        &self,
        library: &str,
        pool: Option<Uuid>,
        barcode: &str,
    ) -> Result<Value> {
        if !valid_management_barcode(barcode) || pool.is_some_and(|id| id.is_nil()) {
            return Err(invalid("条码或池身份无效"));
        }
        let base = pool.map_or_else(|| "/tapes".into(), |id| format!("/pools/{id}/tapes"));
        self.inventory_get(library, &format!("{base}/{}", encode_query(barcode)))
    }
}
