//! A durable node S4 observation is separate from both the Writing header and
//! logical publication. Historical reads must survive later task retirement.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeMutationObservation {
    attempt: NodeMutationAttempt,
    current: ActiveIndexIdentity,
    file_count: u64,
    observed_owner: u64,
    observed_at_millis: u64,
}
impl NodeMutationObservation {
    pub fn attempt(&self) -> &NodeMutationAttempt {
        &self.attempt
    }
    pub fn current(&self) -> ActiveIndexIdentity {
        self.current
    }
    pub fn file_count(&self) -> u64 {
        self.file_count
    }
    pub fn observed_owner(&self) -> u64 {
        self.observed_owner
    }
    pub(super) fn observed_at_millis(&self) -> u64 {
        self.observed_at_millis
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    attempt: String,
    current: String,
    file_count: u64,
    observed_owner: u64,
    observed_at_millis: u64,
}
fn key(namespace: Uuid, volume: Uuid, generation: u64) -> Vec<u8> {
    let mut key = management::prefix(namespace, b'Q');
    key.push(b's');
    key.extend_from_slice(volume.as_bytes());
    key.extend_from_slice(&generation.to_be_bytes());
    key
}
fn encode(value: &NodeMutationObservation) -> Result<Vec<u8>> {
    let before = value.attempt.previous;
    if value.current.volume_uuid != before.volume_uuid
        || before.generation.checked_add(1) != Some(value.current.generation)
        || value.current.location.partition != 'b'
        || value.current.location.start_block <= before.location.start_block
        || value.observed_owner < value.attempt.owner
        || !(value.attempt.created_at_millis..=253_402_300_799_999)
            .contains(&value.observed_at_millis)
    {
        return Err(CatalogError::Corrupt("节点 S4 观察身份、位置或时间不符"));
    }
    let mut current = Vec::new();
    active_volume::encode_index(&mut current, value.current);
    active_volume::decode_index(before.volume_uuid, &current)?;
    let bytes = node_mutation::canonical(&Wire {
        version: 1,
        attempt: URL_SAFE_NO_PAD.encode(super::encode(&value.attempt)?),
        current: URL_SAFE_NO_PAD.encode(current),
        file_count: value.file_count,
        observed_owner: value.observed_owner,
        observed_at_millis: value.observed_at_millis,
    })?;
    if bytes.len() > 2 * MAX_RECORD {
        return Err(CatalogError::Corrupt("节点 S4 观察记录过长"));
    }
    Ok(bytes)
}
fn decode(bytes: &[u8]) -> Result<NodeMutationObservation> {
    if bytes.len() > 2 * MAX_RECORD {
        return Err(CatalogError::Corrupt("节点 S4 观察记录过长"));
    }
    let wire: Wire =
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("节点 S4 观察编码"))?;
    let attempt = super::decode(
        &URL_SAFE_NO_PAD
            .decode(&wire.attempt)
            .map_err(|_| CatalogError::Corrupt("节点 S4 尝试引用编码"))?,
    )?;
    let current = active_volume::decode_index(
        attempt.previous.volume_uuid,
        &URL_SAFE_NO_PAD
            .decode(&wire.current)
            .map_err(|_| CatalogError::Corrupt("节点 S4 索引编码"))?,
    )?;
    let value = NodeMutationObservation {
        attempt,
        current,
        file_count: wire.file_count,
        observed_owner: wire.observed_owner,
        observed_at_millis: wire.observed_at_millis,
    };
    if wire.version != 1 || encode(&value)? != bytes {
        return Err(CatalogError::Corrupt("节点 S4 观察必须为规范版本1"));
    }
    Ok(value)
}
pub(super) async fn at(
    tr: &Transaction,
    attempt: &NodeMutationAttempt,
) -> Result<Option<NodeMutationObservation>> {
    let raw = tr
        .get(
            &key(
                attempt.namespace,
                attempt.previous.volume_uuid,
                attempt.previous.generation + 1,
            ),
            false,
        )
        .await?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let value = decode(&raw)?;
    if value.attempt != *attempt {
        return Err(CatalogError::Corrupt("节点 S4 观察与原尝试不符"));
    }
    Ok(Some(value))
}

/// The observation contains the immutable original header. It deliberately
/// does not require an active task or retained plan chunks for historical I/O.
pub(in crate::managed_catalog) async fn require_observation_at(
    tr: &Transaction,
    serial: &str,
    id: Uuid,
    index: ActiveIndexIdentity,
) -> Result<()> {
    let placement = verified_placement(tr, index.volume_uuid)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    let raw = tr
        .get(
            &key(placement.namespace, index.volume_uuid, index.generation),
            false,
        )
        .await?
        .ok_or(CatalogError::Corrupt("节点历史索引缺少 S4 观察"))?;
    let value = decode(&raw)?;
    let attempt = &value.attempt;
    if value.current != index
        || attempt.id != id
        || attempt.library != serial
        || attempt.library != placement.library_serial
        || attempt.namespace != placement.namespace
        || attempt.pool != placement.pool_id
        || require_volume_ready(tr, index.volume_uuid, None).await?.id != attempt.scan
        || active_volume::stored_file_count_at(tr, index).await? != Some(value.file_count)
    {
        return Err(CatalogError::Corrupt("节点历史索引与 S4 观察或文件数不符"));
    }
    Ok(())
}

impl ManagedCatalog {
    /// Record a real, PR-checked node S4. No file receipt/batch is synthesized,
    /// and no logical node, version, task state or pending hold is published.
    pub async fn observe_node_mutation_attempt(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        attempt: &NodeMutationAttempt,
        plan: &NodeMutationPlan,
        evidence: &NodeMutationEvidence,
    ) -> Result<NodeMutationObservation> {
        if !attempt.matches_plan(plan)
            || evidence.fingerprint() != attempt.object.digest()
            || evidence.context() != plan.context()
        {
            return Err(CatalogError::Invalid("节点 S4 证明与原物理尝试不符"));
        }
        let now = management::now().max(attempt.created_at_millis);
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        tr.set_option(foundationdb::options::TransactionOption::SizeLimit(
                            256_000,
                        ))?;
                        let task = current_task_at(&tr, route, owner, plan).await?;
                        if require_task_at(&tr, &task).await? != *attempt {
                            return Err(CatalogError::Invalid("节点物理尝试已改变"));
                        }
                        let placement = verified_placement(&tr, attempt.previous.volume_uuid)
                            .await?
                            .ok_or(CatalogError::Incomplete)?;
                        if placement.namespace != attempt.namespace
                            || placement.pool_id != attempt.pool
                            || placement.library_serial != attempt.library
                        {
                            return Err(CatalogError::Corrupt("节点 S4 卷归属已改变"));
                        }
                        let (scan, current) = active_volume::observed_at(
                            &tr,
                            &attempt.library,
                            attempt.previous.volume_uuid,
                        )
                        .await?;
                        if scan.id != attempt.scan {
                            return Err(CatalogError::Corrupt("节点 S4 原扫描已改变"));
                        }
                        if let Some(saved) = at(&tr, attempt).await? {
                            if saved.current != evidence.current()
                                || saved.file_count != evidence.file_count()
                                || current != saved.current
                                || active_volume::history_at(
                                    &tr,
                                    &attempt.library,
                                    current.volume_uuid,
                                    current.generation,
                                )
                                .await?
                                .0 != active_volume::IndexKind::NodeMutation(attempt.id)
                            {
                                return Err(CatalogError::Corrupt("节点 S4 重试与已观察结果不符"));
                            }
                            return Ok(saved);
                        }
                        if current != attempt.previous {
                            return Err(CatalogError::Invalid("节点 S4 前代与当前游标不符"));
                        }
                        let current = evidence.current();
                        let count = active_volume::file_count_at(
                            &tr,
                            &attempt.library,
                            current.volume_uuid,
                        )
                        .await?;
                        let expected_count = match plan.mutation() {
                            NodeMutation::CreateSymlink { .. } => count.checked_add(1),
                            NodeMutation::Unlink => count.checked_sub(1),
                            _ => Some(count),
                        }
                        .ok_or(CatalogError::Corrupt("节点 S4 文件数变化溢出"))?;
                        if expected_count != evidence.file_count() {
                            return Err(CatalogError::Corrupt("节点 S4 实际文件数与变更不符"));
                        }
                        if active_volume::recovery_active(&tr, current.volume_uuid).await?
                            || tr
                                .get(
                                    &active_batch::batch_key(
                                        current.volume_uuid,
                                        current.generation,
                                    ),
                                    false,
                                )
                                .await?
                                .is_some()
                            || tr
                                .get(
                                    &active_volume::generation_key(
                                        current.volume_uuid,
                                        current.generation,
                                    ),
                                    false,
                                )
                                .await?
                                .is_some()
                            || active_volume::stored_file_count_at(&tr, current)
                                .await?
                                .is_some()
                        {
                            return Err(CatalogError::Corrupt("节点 S4 目标代数与其他记录冲突"));
                        }
                        let value = NodeMutationObservation {
                            attempt: attempt.clone(),
                            current,
                            file_count: evidence.file_count(),
                            observed_owner: owner,
                            observed_at_millis: now,
                        };
                        let encoded = encode(&value)?;
                        let target =
                            key(attempt.namespace, current.volume_uuid, current.generation);
                        // All fallible work precedes this single atomic observation.
                        active_volume::set_node_observation_at(
                            &tr,
                            attempt.previous,
                            current,
                            attempt.id,
                            value.file_count,
                        );
                        tr.set(&target, &encoded);
                        Ok(value)
                    }
                    .await,
                )
            })
            .await?
    }

    /// Discover an already observed result before any replay. The active
    /// ownership check is current; the saved observation owner/time stay fixed.
    pub async fn node_mutation_observation(
        &self,
        route: ActiveLibraryRoute,
        owner: u64,
        attempt: &NodeMutationAttempt,
    ) -> Result<Option<NodeMutationObservation>> {
        let tr = self.db.create_trx()?;
        let namespace = media_namespace(
            &tr,
            &attempt.library,
            route,
            owner,
            attempt.previous.volume_uuid,
        )
        .await?;
        if namespace != attempt.namespace {
            return Err(CatalogError::Invalid("节点观察与活动命名空间不符"));
        }
        fs_node_tasks::retained(&tr, namespace, attempt.epoch).await?;
        if let Some(closed) = closure::at(&tr, attempt).await? {
            closure::require_correlation_at(&tr, &closed).await?;
            return Ok(None);
        }
        let value = at(&tr, attempt).await?;
        let generation = attempt.previous.generation + 1;
        if tr
            .get(
                &active_volume::generation_key(attempt.previous.volume_uuid, generation),
                false,
            )
            .await?
            .is_some()
        {
            let (kind, index) = active_volume::history_at(
                &tr,
                &attempt.library,
                attempt.previous.volume_uuid,
                generation,
            )
            .await?;
            if let Some(value) = &value {
                if kind != active_volume::IndexKind::NodeMutation(attempt.id)
                    || index != value.current
                {
                    return Err(CatalogError::Corrupt("节点 S4 观察缺少对应历史身份"));
                }
                let (_, current) =
                    active_volume::observed_at(&tr, &attempt.library, index.volume_uuid).await?;
                if current.generation < index.generation {
                    return Err(CatalogError::Corrupt("节点 S4 观察尚未关联当前游标"));
                }
            }
        } else if value.is_some() {
            return Err(CatalogError::Corrupt("节点 S4 观察缺少历史记录"));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    #[test]
    fn observation_codec_is_canonical_scoped_and_keeps_the_original_attempt() {
        let namespace = Uuid::new_v4();
        let previous = ActiveIndexIdentity {
            volume_uuid: Uuid::new_v4(),
            generation: 2,
            location: crate::ltfs::index::IndexLocation {
                partition: 'b',
                start_block: 11,
            },
            sha256: [7; 32],
            incremental: false,
        };
        // Metadata codec fixture only; it is never a device commit proof.
        let value = NodeMutationObservation {
            attempt: NodeMutationAttempt {
                id: Uuid::new_v4(),
                library: "OBSERVATION-CODEC".into(),
                namespace,
                pool: Uuid::new_v4(),
                epoch: 1,
                operation: Uuid::new_v4(),
                logical_fingerprint: [5; 32],
                owner: 100,
                created_at_millis: 1_798_000_000_000,
                object: NodePlanObject::for_bytes("OBSERVATION-CODEC", namespace, b"inert", 100)
                    .unwrap(),
                scan: Uuid::new_v4(),
                previous,
                pool_revision: 1,
                assignment_revision: 2,
                source_copy: None,
            },
            current: ActiveIndexIdentity {
                generation: 3,
                location: crate::ltfs::index::IndexLocation {
                    partition: 'b',
                    start_block: 15,
                },
                sha256: [8; 32],
                ..previous
            },
            file_count: u64::MAX,
            observed_owner: 101,
            observed_at_millis: 1_798_000_000_001,
        };
        let bytes = encode(&value).unwrap();
        assert_eq!(decode(&bytes).unwrap(), value);
        for end in 0..bytes.len() {
            assert!(decode(&bytes[..end]).is_err());
        }
        let wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        for field in wire.as_object().unwrap().keys() {
            let mut bad = wire.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(
                decode(bad.to_string().as_bytes()).is_err(),
                "missing {field}"
            );
        }
        for (field, bad) in [
            ("version", json!(0)),
            ("version", json!(2)),
            ("legacy", json!(true)),
            ("attempt", json!("!")),
            ("current", json!("!")),
            ("observed_owner", json!(99)),
            ("observed_at_millis", json!(1_797_999_999_999_u64)),
            ("observed_at_millis", json!(253_402_300_800_000_u64)),
        ] {
            let mut bad_wire = wire.clone();
            bad_wire[field] = bad;
            assert!(decode(bad_wire.to_string().as_bytes()).is_err(), "{field}");
        }
        let mut noncanonical = bytes.clone();
        noncanonical.push(b' ');
        assert!(decode(&noncanonical).is_err());
        assert!(decode(&vec![b' '; 2 * MAX_RECORD + 1]).is_err());
        for current in [
            ActiveIndexIdentity {
                volume_uuid: Uuid::new_v4(),
                ..value.current
            },
            ActiveIndexIdentity {
                generation: 4,
                ..value.current
            },
            ActiveIndexIdentity {
                location: previous.location,
                ..value.current
            },
        ] {
            assert!(
                encode(&NodeMutationObservation {
                    current,
                    ..value.clone()
                })
                .is_err()
            );
        }
    }
}
