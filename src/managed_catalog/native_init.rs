//! Empty-library initialization from a frozen Raft control barrier, without
//! importing a file catalog. This never grants a device execution permit.
use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const LIMIT: usize = 16_384;
const MAX_EPOCH: u64 = 0xFFFF_FFFF_FFFF;

#[derive(Clone, Debug)]
struct VerifiedNativeBarrier {
    serial: String,
    challenge: Uuid,
    frozen: u64,
    replies: Vec<Value>,
    devices: Option<Vec<String>>,
}

/// Replies must come directly from the three configured management endpoints.
/// Each reply must identify the target library in `library_serial`.
/// As with the management APIs, endpoint authentication is a deployment concern.
fn verify_native_barriers(
    serial: &str,
    challenge: Uuid,
    replies: &[Value],
) -> Result<VerifiedNativeBarrier> {
    control::validate_physical_serial(serial)?;
    if challenge.is_nil() || replies.len() != 3 {
        return Err(CatalogError::Invalid("原生初始化需要三节点冻结屏障"));
    }
    let mut replies = replies.to_vec();
    replies.sort_by_key(|value| value["node_id"].as_u64().unwrap_or(0));
    let first = &replies[0];
    let frozen = first["frozen_index"]
        .as_u64()
        .filter(|n| *n > 0 && *n < MAX_EPOCH)
        .ok_or(CatalogError::Invalid("冻结水位超出 owner 轮次范围"))?;
    let quiesce = first["quiesce_index"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= frozen)
        .ok_or(CatalogError::Invalid("目录暂停水位无效"))?;
    let term = first["term"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(CatalogError::Invalid("Raft term 无效"))?;
    let leader = first["leader"]
        .as_u64()
        .filter(|n| (1..=255).contains(n))
        .ok_or(CatalogError::Invalid("Raft leader 无效"))?;
    let members: BTreeMap<u64, String> = serde_json::from_value(first["members"].clone())
        .map_err(|_| CatalogError::Invalid("集群客户端成员配置无效"))?;
    if members.len() != 3
        || first["members"] != serde_json::to_value(&members).expect("member map encodes")
        || !members.contains_key(&leader)
        || members.keys().any(|n| !(1..=255).contains(n))
        || members.values().any(|address| {
            address.is_empty()
                || address.len() > 256
                || !address.is_ascii()
                || address.chars().any(char::is_whitespace)
                || address.contains('/')
        })
        || members.values().collect::<BTreeSet<_>>().len() != 3
    {
        return Err(CatalogError::Invalid("原生初始化要求三个不同的已配置节点"));
    }
    let devices = first
        .get("devices")
        .map(|value| {
            let devices: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| CatalogError::Invalid("原生逐驱初始化设备配置无效"))?;
            if !(2..=65).contains(&devices.len())
                || !devices.windows(2).all(|pair| pair[0] < pair[1])
                || !devices.iter().any(|device| device == serial)
            {
                return Err(CatalogError::Invalid(
                    "原生逐驱初始化必须绑定换带器与已配置驱动器",
                ));
            }
            for device in &devices {
                control::validate_physical_serial(device)?;
            }
            Ok(devices)
        })
        .transpose()?;
    let mut observed = BTreeSet::new();
    for reply in &replies {
        let id = reply["node_id"]
            .as_u64()
            .ok_or(CatalogError::Invalid("屏障来源节点无效"))?;
        if !observed.insert(id)
            || !members.contains_key(&id)
            || reply["version"] != 1
            || reply["library_serial"].as_str() != Some(serial)
            || reply["challenge"] != challenge.to_string()
            || reply["frozen_index"].as_u64() != Some(frozen)
            || reply["quiesce_index"].as_u64() != Some(quiesce)
            || reply["term"].as_u64() != Some(term)
            || reply["leader"].as_u64() != Some(leader)
            || reply["applied_index"].as_u64().is_none_or(|n| n < frozen)
            || reply["executor_absent"] != true
            || reply["catalog_pending"] != false
            || reply["shutting_down"] != false
            || reply["catalog_empty"] != true
            || reply["role"].as_str() != Some(if id == leader { "Leader" } else { "Follower" })
            || reply["members"] != first["members"]
            || reply.get("devices") != first.get("devices")
        {
            return Err(CatalogError::Invalid(
                "三节点冻结屏障、成员配置或来源不一致",
            ));
        }
    }
    let proof = VerifiedNativeBarrier {
        serial: serial.into(),
        challenge,
        frozen,
        replies,
        devices,
    };
    if proof.value().to_string().len() > LIMIT - 128 {
        return Err(CatalogError::Invalid("原生初始化屏障过大"));
    }
    Ok(proof)
}

impl VerifiedNativeBarrier {
    fn value(&self) -> Value {
        json!({"serial":self.serial,"challenge":self.challenge.to_string(),"replies":self.replies})
    }
    fn certificate(&self, namespace: Uuid) -> Vec<u8> {
        let value = json!({"version":1,"namespace":namespace.to_string(),"barrier":self.value()});
        [b"N".as_slice(), value.to_string().as_bytes()].concat()
    }
}

fn decode(bytes: &[u8]) -> Result<(Uuid, VerifiedNativeBarrier)> {
    if bytes.len() > LIMIT {
        return Err(CatalogError::Corrupt("原生激活证明过大"));
    }
    let bytes = bytes
        .strip_prefix(b"N")
        .ok_or(CatalogError::Corrupt("原生激活证明类型"))?;
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("原生激活证明编码"))?;
    if value["version"] != 1 || value.to_string().as_bytes() != bytes {
        return Err(CatalogError::Corrupt("原生激活证明格式"));
    }
    let namespace = value["namespace"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .filter(|n| !n.is_nil())
        .ok_or(CatalogError::Corrupt("原生命名空间无效"))?;
    let barrier = &value["barrier"];
    let serial = barrier["serial"]
        .as_str()
        .ok_or(CatalogError::Corrupt("原生带库序列号缺失"))?;
    let challenge = barrier["challenge"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or(CatalogError::Corrupt("原生屏障请求身份缺失"))?;
    let replies = barrier["replies"]
        .as_array()
        .ok_or(CatalogError::Corrupt("原生屏障来源缺失"))?;
    let proof = verify_native_barriers(serial, challenge, replies)
        .map_err(|_| CatalogError::Corrupt("原生屏障校验失败"))?;
    if proof.certificate(namespace)[1..] != *bytes {
        return Err(CatalogError::Corrupt("原生激活证明非规范编码"));
    }
    Ok((namespace, proof))
}

pub(super) fn native_device_certificate(
    certificate: &[u8],
    ns: Uuid,
    serial: &str,
    devices: &[String],
) -> Result<()> {
    let (actual_ns, proof) = decode(certificate)?;
    if actual_ns != ns || proof.serial != serial || proof.devices.as_deref() != Some(devices) {
        return Err(CatalogError::Corrupt("原生逐驱激活设备与原冻结屏障不符"));
    }
    Ok(())
}

fn root_value() -> Vec<u8> {
    encode_node(&Node {
        kind: NodeKind::Directory,
        directory_version: Some(1),
        parent: Uuid::nil(),
        name: vec![],
        attributes: None,
    })
}

pub(crate) struct ArchivedNativeExpectation<'a> {
    pub serial: &'a str,
    pub namespace: Uuid,
    pub operation_epoch: u64,
    pub operation: Uuid,
    pub owner: u64,
    pub frozen: u64,
    pub quiesce: u64,
    pub members: &'a [u64],
}

/// 只解码归档中的 app22 键值，不构建 FoundationDB 事务。
pub(crate) fn verify_archived_native_source(
    rows: &BTreeMap<&[u8], &[u8]>,
    expected: ArchivedNativeExpectation<'_>,
) -> Result<(ActiveLibraryRoute, String)> {
    let ArchivedNativeExpectation {
        serial,
        namespace,
        operation_epoch,
        operation,
        owner,
        frozen,
        quiesce,
        members,
    } = expected;
    let get = |key: Vec<u8>| rows.get(key.as_slice()).copied();
    let active =
        routing::decode_active(get(routing::active_key(serial)).ok_or(CatalogError::Incomplete)?)?;
    let certificate = get(routing::certificate_key(serial)).ok_or(CatalogError::Incomplete)?;
    let (cert_namespace, proof) = decode(certificate)?;
    if cert_namespace != namespace
        || active.route.namespace != namespace
        || active.route.revision != 1
        || active.frozen_index != frozen
        || proof.frozen != frozen
        || proof.replies[0]["quiesce_index"].as_u64() != Some(quiesce)
        || proof.serial != serial
        || proof
            .replies
            .iter()
            .map(|r| r["node_id"].as_u64())
            .ne(members.iter().copied().map(Some))
        || active.initial_owner_epoch != frozen + 1
        || Sha256::digest(certificate)[..] != active.certificate_sha256
        || get(routing::route_key(serial)) != Some(routing::encode_route(active.route).as_slice())
        || get(namespace_key(namespace)) != Some(&[NamespaceState::Active as u8])
        || get(control::managed_key(namespace)) != Some(&[])
        || get(control::library_key(namespace, serial)) != Some(&[])
        || get(node_key(namespace, Uuid::nil())) != Some(root_value().as_slice())
    {
        return Err(CatalogError::Corrupt(
            "归档原生 N1 证明、活动路由或根记录不符",
        ));
    }
    control::validate_managed_layout(get(control::managed_layout_key(namespace)))?;
    let epoch = get(owner_key(serial)).ok_or(CatalogError::Incomplete)?;
    if owner < active.initial_owner_epoch || owner > MAX_EPOCH || epoch != owner.to_be_bytes() {
        return Err(CatalogError::Corrupt("归档 O owner 与原 B 库执行轮次不符"));
    }
    let task_sha256 = control::management::read_archived_reclaim_task(
        rows,
        serial,
        namespace,
        operation_epoch,
        operation,
        owner,
    )?;
    Ok((active, task_sha256))
}

#[cfg(test)]
pub(crate) fn archived_reclaim_fixture_rows(
    request: &control::ManagementRequest,
    frozen: u64,
    quiesce: u64,
    owner: u64,
) -> BTreeMap<&'static str, (Vec<u8>, Vec<u8>)> {
    let serial = request.value()["library"].as_str().unwrap();
    let namespace = request.namespace();
    let challenge = Uuid::from_u128(6);
    let replies: Vec<_> = (1..=3).map(|node| json!({
        "version":1, "library_serial":serial, "challenge":challenge.to_string(), "node_id":node,
        "term":1, "leader":1, "role":if node==1 {"Leader"} else {"Follower"},
        "members":{"1":"127.0.0.1:7001", "2":"127.0.0.1:7002", "3":"127.0.0.1:7003"},
        "quiesce_index":quiesce, "frozen_index":frozen, "applied_index":frozen,
        "executor_absent":true, "catalog_pending":false, "shutting_down":false, "catalog_empty":true
    })).collect();
    let certificate = verify_native_barriers(serial, challenge, &replies)
        .unwrap()
        .certificate(namespace);
    let route = PreparedLibraryRoute {
        namespace,
        revision: 1,
    };
    let active = ActiveLibraryRoute {
        route,
        frozen_index: frozen,
        certificate_sha256: Sha256::digest(&certificate).into(),
        initial_owner_epoch: frozen + 1,
    };
    BTreeMap::from([
        (
            "active",
            (
                routing::active_key(serial),
                routing::encode_active(active).to_vec(),
            ),
        ),
        (
            "route",
            (
                routing::route_key(serial),
                routing::encode_route(route).to_vec(),
            ),
        ),
        (
            "certificate",
            (routing::certificate_key(serial), certificate),
        ),
        (
            "namespace",
            (namespace_key(namespace), vec![NamespaceState::Active as u8]),
        ),
        ("marker", (control::managed_key(namespace), vec![])),
        ("library", (control::library_key(namespace, serial), vec![])),
        (
            "layout",
            (
                control::managed_layout_key(namespace),
                vec![control::MANAGED_LAYOUT_VERSION],
            ),
        ),
        ("root", (node_key(namespace, Uuid::nil()), root_value())),
        ("owner", (owner_key(serial), owner.to_be_bytes().to_vec())),
        (
            "task",
            control::management::encode_archived_reclaim_fixture(request, owner),
        ),
    ])
}

pub(super) async fn active_context(
    tr: &Transaction,
    serial: &str,
    active: ActiveLibraryRoute,
    floor: Option<authority_floor::ReaderFloor>,
    certificate: &[u8],
) -> Result<u64> {
    let (namespace, proof) = decode(certificate)?;
    let invalid = || CatalogError::Corrupt("原生目录激活证明或根记录不一致");
    if proof.serial != serial
        || active.route.namespace != namespace
        || active.route.revision != 1
        || active.frozen_index != proof.frozen
        || active.initial_owner_epoch != proof.frozen + 1
        || Sha256::digest(certificate)[..] != active.certificate_sha256
    {
        return Err(invalid());
    }
    let route_key = routing::route_key(serial);
    let namespace_key = namespace_key(namespace);
    let managed_key = control::managed_key(namespace);
    let library_key = control::library_key(namespace, serial);
    let root_key = node_key(namespace, Uuid::nil());
    let owner_key = owner_key(serial);
    let (route, state, managed, library, root, layout, epoch) = tokio::join!(
        tr.get(&route_key, false),
        tr.get(&namespace_key, false),
        tr.get(&managed_key, false),
        tr.get(&library_key, false),
        tr.get(&root_key, false),
        control::require_managed_layout(tr, namespace),
        tr.get(&owner_key, false),
    );
    if route?.as_deref() != Some(routing::encode_route(active.route).as_slice())
        || !authority_floor::matches_active_state(state?.as_deref(), floor)?
        || managed?.as_deref() != Some(&[])
        || library?.as_deref() != Some(&[])
        || root?.as_deref() != Some(root_value().as_slice())
    {
        return Err(invalid());
    }
    layout?;
    let epoch = epoch?.ok_or(CatalogError::Incomplete)?;
    if epoch.len() != 8 || read_u64(&epoch) < active.initial_owner_epoch {
        return Err(CatalogError::Corrupt("原生目录 owner epoch 无效"));
    }
    Ok(read_u64(&epoch))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replies(serial: &str, challenge: Uuid) -> Vec<Value> {
        (1..=3).map(|id| json!({
            "version":1,"library_serial":serial,"challenge":challenge.to_string(),"node_id":id,
            "term":7,"leader":2,"role":if id == 2 {"Leader"} else {"Follower"},
            "members":{"1":"127.0.0.1:8001","2":"127.0.0.1:8002","3":"127.0.0.1:8003"},
            "quiesce_index":89,"frozen_index":90,"applied_index":92,
            "executor_absent":true,"catalog_pending":false,"shutting_down":false,"catalog_empty":true
        })).collect()
    }

    #[test]
    fn barriers_require_three_distinct_frozen_members() {
        let challenge = Uuid::new_v4();
        let good = replies("SIM-NATIVE", challenge);
        assert!(verify_native_barriers("SIM-NATIVE", challenge, &good).is_ok());
        assert!(verify_native_barriers("SIM-NATIVE", Uuid::nil(), &good).is_err());
        assert!(verify_native_barriers("SIM-NATIVE", challenge, &good[..2]).is_err());
        for (field, bad) in [
            ("node_id", json!(2)),
            ("challenge", json!(Uuid::new_v4().to_string())),
            ("version", json!(2)),
            ("frozen_index", json!(91)),
            ("quiesce_index", json!(0)),
            ("applied_index", json!(89)),
            ("term", json!(8)),
            ("leader", json!(3)),
            ("role", json!("Candidate")),
            ("executor_absent", json!(false)),
            ("catalog_pending", json!(true)),
            ("shutting_down", json!(true)),
            ("catalog_empty", json!(false)),
            ("members", json!({"1":"a:1","2":"a:1","3":"a:3"})),
        ] {
            let mut bad_replies = good.clone();
            bad_replies[0][field] = bad;
            assert!(
                verify_native_barriers("SIM-NATIVE", challenge, &bad_replies).is_err(),
                "{field}"
            );
        }
        for frozen in [0, MAX_EPOCH] {
            let mut bad = good.clone();
            for reply in &mut bad {
                reply["frozen_index"] = json!(frozen);
            }
            assert!(verify_native_barriers("SIM-NATIVE", challenge, &bad).is_err());
        }
    }

    #[test]
    fn barriers_cannot_be_reused_across_libraries() {
        let challenge = Uuid::new_v4();
        let good = replies("SIM-A", challenge);
        assert!(verify_native_barriers("SIM-A", challenge, &good).is_ok());
        assert!(verify_native_barriers("SIM-B", challenge, &good).is_err());
        let mut mixed = good.clone();
        mixed[1]["library_serial"] = json!("SIM-B");
        assert!(verify_native_barriers("SIM-A", challenge, &mixed).is_err());
        let mut missing = good;
        missing[0].as_object_mut().unwrap().remove("library_serial");
        assert!(verify_native_barriers("SIM-A", challenge, &missing).is_err());
    }

    #[test]
    fn direct_drive_barrier_pins_the_same_ordered_devices_on_every_member() {
        let serial = "NATIVE-CHANGER";
        let challenge = Uuid::new_v4();
        let mut observations = replies(serial, challenge);
        for observation in &mut observations {
            observation["devices"] = json!(["DRIVE-A", "DRIVE-B", serial]);
        }
        let proof = verify_native_barriers(serial, challenge, &observations).unwrap();
        let ns = Uuid::new_v4();
        let certificate = proof.certificate(ns);
        native_device_certificate(&certificate, ns, serial, proof.devices.as_ref().unwrap())
            .unwrap();
        assert!(native_device_certificate(
            &certificate, ns, serial, &["DRIVE-C".into(), serial.into()],
        ).is_err());
        observations[1]["devices"] = json!(["DRIVE-C", serial]);
        assert!(verify_native_barriers(serial, challenge, &observations).is_err());
        observations[1].as_object_mut().unwrap().remove("devices");
        assert!(verify_native_barriers(serial, challenge, &observations).is_err());
        for observation in &mut observations {
            observation["devices"] = json!(["DRIVE-A", "DRIVE-A", serial]);
        }
        assert!(verify_native_barriers(serial, challenge, &observations).is_err());
    }

    #[test]
    fn native_certificate_is_canonical_and_has_explicit_provenance() {
        let challenge = Uuid::new_v4();
        let mut values = replies("SIM-NATIVE", challenge);
        let proof = verify_native_barriers("SIM-NATIVE", challenge, &values).unwrap();
        values.reverse();
        let reversed = verify_native_barriers("SIM-NATIVE", challenge, &values).unwrap();
        let namespace = Uuid::new_v4();
        let encoded = proof.certificate(namespace);
        assert_eq!(reversed.certificate(namespace), encoded);
        let (decoded, saved) = decode(&encoded).unwrap();
        assert_eq!(decoded, namespace);
        assert_eq!(saved.certificate(namespace), encoded);
        assert!(decode(&encoded[1..]).is_err());
        let mut bad = encoded.clone();
        bad.push(b' ');
        assert!(decode(&bad).is_err());
        assert!(decode(&proof.certificate(Uuid::nil())).is_err());
        assert!(decode(&vec![b'N'; LIMIT + 1]).is_err());
    }
}
