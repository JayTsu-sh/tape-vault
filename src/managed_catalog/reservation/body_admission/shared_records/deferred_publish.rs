//! Isolated shared proof publication. All logical rows and original receipts
//! are committed together; existing deferred read binding remains generic.
use super::*;
use deferred_debt::PreparedMember;

fn corrupt() -> CatalogError {
    CatalogError::Corrupt("延迟共享原组发布证明不同")
}

pub(super) fn source_key(namespace: Uuid, volume: Uuid, epoch: u64, operation: Uuid) -> Vec<u8> {
    [
        PREFIX,
        b"shared-deferred-source/1/",
        namespace.as_bytes(),
        volume.as_bytes(),
        &epoch.to_be_bytes(),
        operation.as_bytes(),
    ]
    .concat()
}

fn member_key(receipt: &CommitReceipt) -> Vec<u8> {
    source_key(
        receipt.namespace,
        receipt.volume_id,
        receipt.request_epoch,
        receipt.operation_id,
    )
}

fn member_value(pending: &DeferredSharedReservation, member: &PreparedMember) -> Vec<u8> {
    [
        b"SDS1".as_slice(),
        pending.plan().group().as_bytes(),
        &member.source.proof,
    ]
    .concat()
}

fn terminal(member: &PreparedMember) -> (Vec<u8>, Vec<u8>) {
    let receipt = &member.source.receipt;
    let key = op_key(
        receipt.namespace,
        receipt.request_epoch,
        receipt.operation_id,
    );
    let mut value = requests::terminal_value(&receipt_fingerprint(receipt), Some(1));
    value[0] = 2;
    value.extend_from_slice(&cancellation_fingerprint(&member.intent));
    (key, value)
}

pub(super) fn logical_rows(member: &PreparedMember) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let receipt = &member.source.receipt;
    let namespace = receipt.namespace;
    let copy = member.source.copy()?;
    let head = FileHead {
        version: copy.version,
        size: receipt.size,
        copy_id: receipt.copy_id,
    };
    let node = Node {
        kind: NodeKind::File,
        directory_version: None,
        parent: receipt.parent,
        name: receipt.name.clone(),
        attributes: Some(member.attributes.clone()),
    };
    let reverse = crate::managed_catalog::volume_key(
        receipt.volume_id,
        receipt.volume_scan_id,
        namespace,
        receipt.file_id,
        receipt.copy_id,
    );
    let mut reverse_value = copy.version.to_be_bytes().to_vec();
    reverse_value.extend_from_slice(&receipt_fingerprint(receipt));
    Ok(vec![
        (
            child_key(namespace, receipt.parent, &receipt.name),
            receipt.file_id.as_bytes().to_vec(),
        ),
        (node_key(namespace, receipt.file_id), encode_node(&node)),
        (head_key(namespace, receipt.file_id), encode_head(&head)),
        (
            copy_key(namespace, receipt.file_id, receipt.copy_id),
            copy_records::encode_physical_copy(&copy)?,
        ),
        (reverse, reverse_value),
    ])
}

pub(in crate::managed_catalog::reservation::body_admission) struct Group {
    pub(in crate::managed_catalog::reservation::body_admission) pending: DeferredSharedReservation,
    pub(in crate::managed_catalog::reservation::body_admission) proof: DeferredSharedBodyProof,
    pub(in crate::managed_catalog::reservation::body_admission) members: Vec<PreparedMember>,
    pub(in crate::managed_catalog::reservation::body_admission) settled: bool,
    pub(super) after_view: [u8; 32],
    pub(super) paged_summary: Option<SharedGroupSummary>,
}

impl Group {
    pub(super) async fn load_at(
        tr: &Transaction,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
    ) -> Result<Self> {
        Self::load_for_lookup_at(tr, namespace, volume, group, None).await
    }

    async fn load_for_lookup_at(
        tr: &Transaction,
        namespace: Uuid,
        volume: Uuid,
        group: Uuid,
        receipt: Option<&CommitReceipt>,
    ) -> Result<Self> {
        let mut key = volume_prefix_for(namespace, volume);
        key.extend_from_slice(group.as_bytes());
        let live = tr.get(&key, false).await?;
        let saved = tr
            .get(
                &shared_phase_key(namespace, volume, group, b"settled-original/"),
                false,
            )
            .await?;
        let (raw, settled) = match (live, saved) {
            (Some(raw), None) => (raw, false),
            (None, Some(raw)) => (raw, true),
            _ => return Err(corrupt()),
        };
        let pending = DeferredSharedReservation::decode(&raw)?;
        if pending.0.key() != key
            || pending.plan().group() != group
            || pending.plan().index().volume_uuid != volume
            || pending.plan().members()[0].intent().namespace != namespace
        {
            return Err(corrupt());
        }
        // SDI3 cannot coexist with a cancellation, legacy execution or any
        // mixed original. A live standalone group also excludes all other
        // active frontiers and settlement evidence.
        if tr.get(&pending.0.execution_key(), false).await?.is_some() {
            return Err(corrupt());
        }
        for phase in [
            b"cancelled/".as_slice(),
            b"mixed-envelope/",
            b"mixed-original/",
            b"mixed-settled/",
            b"mixed-plan/",
            b"mixed-issued/",
        ] {
            if tr.get(&pending.phase_key(phase), false).await?.is_some() {
                return Err(corrupt());
            }
        }
        let paged =
            durable::debt::frontier::paged::require_shared_membership_at(tr, &pending, !settled)
                .await?;
        if !paged {
            pending.require_multiple_members()?;
            mixed::require_no_target_history_at(tr, &pending).await?;
        }
        standalone::require_no_suffix_at(tr, &pending).await?;
        if !settled {
            if tr
                .get(&pending.phase_key(b"settled/"), false)
                .await?
                .is_some()
            {
                return Err(corrupt());
            }
            if !paged {
                let rows =
                    read_page(tr, &volume_prefix_for(namespace, volume), None, 2, false).await?;
                if rows.next.is_some()
                    || !matches!(rows.items.as_slice(), [(saved_key, value)] if *saved_key == key && value.as_slice() == raw.as_ref())
                {
                    return Err(corrupt());
                }
                require_no_live_frontier_at(tr, namespace, volume).await?;
                pending.0.require_original_claims(tr).await?;
            }
        }
        let issue = tr
            .get(&pending.phase_key(b"issued/"), false)
            .await?
            .ok_or_else(corrupt)?;
        let body = tr
            .get(&pending.phase_key(b"body/"), false)
            .await?
            .ok_or_else(corrupt)?;
        let time = standalone::issue_time(&pending, &issue)?;
        let proof = DeferredSharedBodyProof::decode(&pending, &issue, &body)?;
        let debt = deferred_debt::Debt::load_at(tr, &pending, &proof).await?;
        let metadata = SharedMetadata::load_at(tr, &pending).await?;
        debt.require_metadata(time, &metadata.attributes(pending.plan())?)?;
        let members = debt.prepared_members(&pending, &proof)?;
        let paged_summary = if paged {
            Some(paged_shared::shared_summary(&proof, &debt)?)
        } else {
            None
        };
        let group = Self {
            pending,
            proof,
            members,
            settled,
            after_view: debt.after_view()?,
            paged_summary,
        };
        if settled {
            if paged {
                // Only the original receipt lookup can use retired-volume
                // history. A normal body read always requires an active cursor.
                let archived = if let Some(receipt) = receipt
                    && tr.get(&ready_volume_key(volume), false).await?.is_none()
                {
                    let member = group
                        .members
                        .iter()
                        .find(|m| m.source.receipt == *receipt)
                        .ok_or_else(corrupt)?;
                    if control::verified_placement(tr, volume).await?.is_some() {
                        return Err(corrupt());
                    }
                    require_reclaimed_member_at(tr, member).await?;
                    true
                } else {
                    false
                };
                if !durable::require_shared_retired_at(
                    tr,
                    group.pending.plan().members()[0].intent(),
                    group.pending.plan().group(),
                    archived,
                )
                .await?
                {
                    return Err(corrupt());
                }
            } else {
                deferred_checkpoint::require_settled_at(tr, &group).await?;
            }
            for member in &group.members {
                require_retired_member_at(tr, &member.intent).await?;
            }
        }
        Ok(group)
    }

    pub(super) fn publication(&self) -> Vec<u8> {
        [
            b"SDP1".as_slice(),
            &self.pending.fingerprint(),
            Sha256::digest(self.proof.encode()).as_slice(),
        ]
        .concat()
    }

    pub(super) async fn require_published(&self, tr: &Transaction) -> Result<()> {
        if tr
            .get(&self.pending.phase_key(b"published/"), false)
            .await?
            .as_deref()
            != Some(self.publication().as_slice())
        {
            return Err(corrupt());
        }
        if let Some(summary) = self.paged_summary {
            durable::debt::frontier::paged::require_shared_published_body_at(
                tr,
                &self.pending,
                summary,
                &self.publication(),
            )
            .await?;
        }
        for member in &self.members {
            let source = &member.source;
            let receipt = &source.receipt;
            if tr.get(&member_key(receipt), false).await?.as_deref()
                != Some(member_value(&self.pending, member).as_slice())
            {
                return Err(corrupt());
            }
            source.require_publication_at(tr).await?;
            if !self.settled {
                for (key, value) in logical_rows(member)? {
                    if tr.get(&key, false).await?.as_deref() != Some(value.as_slice()) {
                        return Err(corrupt());
                    }
                }
            }
            let binding = if self.settled {
                body_layouts::CopyLayoutBinding::from_deferred(source)?.0
            } else {
                body_layouts::deferred_layout_at(
                    tr,
                    source,
                    body_layouts::DeferredLayoutAction::Require,
                )
                .await?
            };
            if body_layouts::load_deferred_digests_at(tr, &binding).await? != member.digests {
                return Err(corrupt());
            }
            if !self.settled {
                self.require_retained_member_at(tr, member).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn replay_at(&self, tr: &Transaction) -> Result<Vec<PublishOutcome>> {
        self.require_published(tr).await?;
        if self.settled {
            for member in &self.members {
                self.require_retained_member_at(tr, member).await?;
            }
        }
        Ok(vec![PublishOutcome::AlreadyApplied(1); self.members.len()])
    }

    async fn require_retained_member_at(
        &self,
        tr: &Transaction,
        member: &PreparedMember,
    ) -> Result<()> {
        let receipt = &member.source.receipt;
        let (key, value) = terminal(member);
        if tr.get(&key, false).await?.as_deref() != Some(value.as_slice()) {
            return Err(corrupt());
        }
        let len = member.attributes.bytes().ok_or_else(corrupt)?.len();
        let manifest = AttributeManifest {
            digest: member.attributes.digest(),
            len: len as u32,
            chunks: len.div_ceil(CHUNK_SIZE) as u16,
        };
        if let Some(placement) = control::verified_placement(tr, receipt.volume_id).await? {
            if placement.namespace != receipt.namespace
                || placement.library_serial != receipt.library_serial
                || Some(placement.pool_id) != receipt.pool_id
            {
                return Err(corrupt());
            }
            return upload_receipts::require_at(tr, receipt, &placement.barcode, manifest).await;
        }
        if !self.settled {
            return Err(corrupt());
        }
        // Reclaim replaces the volume UUID and removes its placement. A retained
        // S4 result identifies the original cartridge, never its current contents.
        require_reclaimed_member_at(tr, member).await?;
        let barcode = upload_receipts::require_historical_at(
            tr,
            receipt,
            member.intent.barcode_constraint.as_deref(),
            manifest,
        )
        .await?;
        // The original cartridge may be unassigned or bound to a new UUID.
        // A dangling reverse key or assignment to this UUID is inconsistent.
        if ManagedCatalog::verified_assignment(tr, &receipt.library_serial, &barcode)
            .await?
            .is_some_and(|a| a.volume_id == Some(receipt.volume_id))
        {
            return Err(corrupt());
        }
        Ok(())
    }
}

// Evidence for historical receipt replay only. This never authorizes a body read.
async fn require_reclaimed_member_at(tr: &Transaction, member: &PreparedMember) -> Result<()> {
    let r = &member.source.receipt;
    let volume = r.volume_id;
    let scan = tr
        .get(&scan_key(volume, r.volume_scan_id), false)
        .await?
        .ok_or_else(corrupt)?;
    let (scan, serial, state) = decode_scan_manifest(&scan)?;
    if state != ScanState::Retired
        || scan.id != r.volume_scan_id
        || serial != r.library_serial
        || scan.generation > member.source.baseline.generation
        || tr.get(&ready_volume_key(volume), false).await?.is_some()
    {
        return Err(corrupt());
    }
    let imported = index_evidence::require_identity(tr, volume, scan).await?;
    // An older import identifies the scan, not the group's later write baseline.
    if scan.generation == member.source.baseline.generation
        && ActiveIndexIdentity::from(imported.head()) != member.source.baseline
    {
        return Err(corrupt());
    }
    let original = member.source.copy()?;
    let marker = copy_records::encode_reclaimed_copy(original.version, original.origin);
    let key = crate::managed_catalog::copy_key(r.namespace, r.file_id, r.copy_id);
    let reverse =
        crate::managed_catalog::volume_key(volume, scan.id, r.namespace, r.file_id, r.copy_id);
    if tr.get(&key, false).await?.as_deref() != Some(marker.as_slice())
        || tr.get(&reverse, false).await?.is_some()
    {
        return Err(corrupt());
    }
    Ok(())
}

async fn source_group_at(
    tr: &Transaction,
    namespace: Uuid,
    volume: Uuid,
    epoch: u64,
    operation: Uuid,
    receipt: Option<&CommitReceipt>,
) -> Result<Option<Group>> {
    let Some(raw) = tr
        .get(&source_key(namespace, volume, epoch, operation), false)
        .await?
    else {
        return Ok(None);
    };
    if raw.len() != 52 || !raw.starts_with(b"SDS1") {
        return Err(corrupt());
    }
    let group = uuid_from(&raw[4..20])?;
    let loaded = if let Some(mixed) = mixed::load_group_at(tr, namespace, volume, group).await? {
        mixed
    } else {
        Group::load_for_lookup_at(tr, namespace, volume, group, receipt).await?
    };
    loaded.require_published(tr).await?;
    Ok(Some(loaded))
}

#[cfg(test)]
impl ManagedCatalog {
    pub(crate) async fn fixture_paged_shared_body_leaf_mismatch(
        &self,
        request: &ActiveFileRequest,
        volume: Uuid,
    ) {
        let tr = self.db.create_trx().unwrap();
        let group = source_group_at(
            &tr,
            request.namespace,
            volume,
            request.request_epoch,
            request.operation_id,
            None,
        )
        .await
        .unwrap()
        .unwrap();
        let member = group
            .members
            .iter()
            .find(|member| member.intent.request() == *request)
            .unwrap();
        if group.settled {
            Box::pin(self.assert_retired_shared_receipt(&member.intent)).await;
        }
        let receipt = &member.source.receipt;
        let copy = member.source.copy().unwrap();
        assert!(
            shared_source_at(
                &tr,
                request.namespace,
                receipt.file_id,
                receipt.copy_id,
                &copy
            )
            .await
            .unwrap()
            .is_some()
        );
        durable::debt::frontier::paged::fixture_damage_shared_body_leaf(&tr, &member.intent).await;
        // The local reservation, shared body/debt, receipts, and MMR head
        // are unchanged. Both actual read and receipt replay must reject
        // a mismatched archived group body summary in this transaction.
        assert!(
            shared_source_at(
                &tr,
                request.namespace,
                receipt.file_id,
                receipt.copy_id,
                &copy
            )
            .await
            .is_err()
        );
        assert!(
            confirmed_shared_receipt_at(&tr, request, receipt, None)
                .await
                .is_err()
        );
        // Transaction is intentionally dropped, so no damaged state is visible.
    }
}

pub(in crate::managed_catalog) async fn shared_source_at(
    tr: &Transaction,
    namespace: Uuid,
    file: Uuid,
    copy_id: Uuid,
    copy: &PhysicalCopy,
) -> Result<Option<DeferredBodySource>> {
    let CopyOrigin::DeferredBody {
        request_epoch,
        operation,
        ..
    } = copy.origin
    else {
        return Ok(None);
    };
    let Some(group) = source_group_at(
        tr,
        namespace,
        copy.volume_id,
        request_epoch,
        operation,
        None,
    )
    .await?
    else {
        return Ok(None);
    };
    let mut member = group
        .members
        .into_iter()
        .find(|member| {
            member.intent.request_epoch == request_epoch && member.intent.operation_id == operation
        })
        .ok_or_else(corrupt)?;
    let original = member.source.copy()?;
    let mut expected = original.clone();
    expected.version = copy.version;
    if member.source.receipt.file_id != file || expected != *copy || copy.version < original.version
    {
        return Err(corrupt());
    }
    if copy_id != member.source.receipt.copy_id {
        if !group.settled || copy.version <= original.version {
            return Err(corrupt());
        }
        body_layouts::require_deferred_inheritance_at(tr, &member.source, copy_id, copy.version)
            .await?;
        member.source.inherited_copy = Some((copy_id, copy.version));
    } else if copy.version != original.version {
        return Err(corrupt());
    }
    Ok(Some(member.source))
}

pub(in crate::managed_catalog) async fn confirmed_shared_receipt_at(
    tr: &Transaction,
    request: &ActiveFileRequest,
    receipt: &CommitReceipt,
    attempt: Option<&ActiveFileIntent>,
) -> Result<bool> {
    let Some(group) = source_group_at(
        tr,
        receipt.namespace,
        receipt.volume_id,
        receipt.request_epoch,
        receipt.operation_id,
        Some(receipt),
    )
    .await?
    else {
        return Ok(false);
    };
    let member = group
        .members
        .iter()
        .find(|member| member.intent.request() == *request)
        .ok_or_else(corrupt)?;
    if receipt_fingerprint(&member.source.receipt) != receipt_fingerprint(receipt)
        || if group.settled {
            attempt.is_some()
        } else {
            attempt != Some(&member.intent)
        }
    {
        return Err(corrupt());
    }
    group.require_retained_member_at(tr, member).await?;
    Ok(true)
}

impl ManagedCatalog {
    #[cfg(test)]
    pub(crate) async fn publish_deferred_shared_group(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<Vec<PublishOutcome>> {
        self.publish_shared_group_protocol(
            DeferredSharedReservation::new(packed)?,
            false,
            None,
            None,
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn publish_mixed_shared_group(
        &self,
        packed: &PackedSharedRecords,
    ) -> Result<Vec<PublishOutcome>> {
        self.publish_shared_group_protocol(
            DeferredSharedReservation::new(packed)?,
            true,
            None,
            None,
        )
        .await
    }

    pub(super) async fn publish_recovered_mixed_shared_group(
        &self,
        requested: DeferredSharedReservation,
        witness: &mixed::RecoveredMixedPublication<'_, '_>,
    ) -> Result<Vec<PublishOutcome>> {
        self.publish_shared_group_protocol(requested, true, Some(witness), None)
            .await
    }

    pub(super) async fn publish_verified_standalone_shared_group(
        &self,
        requested: DeferredSharedReservation,
        witness: &standalone::PublicationWitness<'_, '_>,
    ) -> Result<Vec<PublishOutcome>> {
        self.publish_shared_group_protocol(requested, false, None, Some(witness))
            .await
    }

    async fn publish_shared_group_protocol(
        &self,
        requested: DeferredSharedReservation,
        mixed: bool,
        recovered: Option<&mixed::RecoveredMixedPublication<'_, '_>>,
        standalone: Option<&standalone::PublicationWitness<'_, '_>>,
    ) -> Result<Vec<PublishOutcome>> {
        let first = requested.plan().members()[0].intent();
        let tr = self.db.create_trx()?;
        let group = if mixed {
            mixed::load_group_at(
                &tr,
                first.namespace,
                first.volume_id,
                requested.plan().group(),
            )
            .await?
            .ok_or_else(corrupt)?
        } else {
            Group::load_at(
                &tr,
                first.namespace,
                first.volume_id,
                requested.plan().group(),
            )
            .await?
        };
        if group.pending.fingerprint() != requested.fingerprint() {
            return Err(corrupt());
        }
        drop(tr);
        for member in &group.members {
            self.upload_attributes(first.namespace, &member.attributes)
                .await?;
        }
        let tr = self.db.create_trx()?;
        let group = if mixed {
            mixed::load_group_at(
                &tr,
                first.namespace,
                first.volume_id,
                requested.plan().group(),
            )
            .await?
            .ok_or_else(corrupt)?
        } else {
            Group::load_at(
                &tr,
                first.namespace,
                first.volume_id,
                requested.plan().group(),
            )
            .await?
        };
        if group.pending.fingerprint() != requested.fingerprint() {
            return Err(corrupt());
        }
        let key = requested.phase_key(b"published/");
        if tr.get(&key, false).await?.is_some() {
            return group.replay_at(&tr).await;
        }
        if let Some(witness) = standalone {
            witness.require_at(&tr, &requested, &group.proof).await?;
        } else {
            if let Some(witness) = recovered {
                witness.require_at(&tr, &requested).await?;
            } else {
                #[cfg(not(test))]
                return Err(corrupt());
                #[cfg(test)]
                if mixed {
                    mixed::require_publication_writer_at(&tr, &requested).await?;
                } else {
                    Self::require_deferred_shared_attempt_at(&tr, &requested).await?;
                }
            }
        }
        let placement = control::verified_placement(&tr, first.volume_id)
            .await?
            .ok_or_else(corrupt)?;
        if placement.namespace != first.namespace
            || placement.library_serial != first.library_serial
            || Some(placement.pool_id) != first.pool_id
        {
            return Err(corrupt());
        }
        control::tape_import::require_app_pool_readable(&tr, first.namespace, placement.pool_id)
            .await?;
        // Validate all original target conditions and preparation rows before
        // staging any logical mutation. A conflicting sibling aborts the group.
        for member in &group.members {
            let source = &member.source;
            let receipt = &source.receipt;
            let intent = &member.intent;
            let (saved, _) = matching_at(&tr, receipt).await?.ok_or_else(corrupt)?;
            if saved != *intent
                || !parent_matches_at(&tr, intent).await?
                || !active_batch::target_matches_baseline(&tr, receipt).await?
                || control::replicated_pools::archive::authorize_deferred_member(&tr, intent, false)
                    .await?
                || control::reclaim::require_intent_in(
                    &tr,
                    intent,
                    control::reclaim::ReclaimProtocolContext::Single,
                )
                .await?
                .is_some()
                || s3_upload::parents::for_receipt(&tr, receipt)
                    .await?
                    .is_some()
            {
                return Err(CatalogError::PoolBusy);
            }
            let (op, _) = terminal(member);
            for key in [
                op,
                member_key(receipt),
                active_batch::path_claim_key_for(receipt.namespace, receipt.parent, &receipt.name),
                active_batch::file_claim_key_for(receipt.namespace, receipt.file_id),
            ] {
                if tr.get(&key, false).await?.is_some() {
                    return Err(CatalogError::PoolBusy);
                }
            }
            for (key, _) in logical_rows(member)? {
                if tr.get(&key, false).await?.is_some() {
                    return Err(CatalogError::PoolBusy);
                }
            }
            attribute_objects::require_attributes(&tr, receipt.namespace, Some(&member.attributes))
                .await?;
        }
        for member in &group.members {
            let source = &member.source;
            let receipt = &source.receipt;
            let (_, permit) = matching_at(&tr, receipt).await?.ok_or_else(corrupt)?;
            let original = upload_receipts::prepare_at(
                &tr,
                receipt,
                permit,
                &placement.barcode,
                &member.attributes,
                false,
            )
            .await?
            .ok_or_else(corrupt)?;
            let binding = body_layouts::deferred_layout_at(
                &tr,
                source,
                body_layouts::DeferredLayoutAction::Stage,
            )
            .await?;
            for (key, value) in body_layouts::prepare_deferred_digest_registration_at(
                &tr,
                &binding,
                &member.digests,
                false,
            )
            .await?
            {
                tr.set(&key, &value);
            }
            source.register_publication_at(&tr).await?;
            tr.set(&member_key(receipt), &member_value(&requested, member));
            original.apply(&tr);
            for (key, value) in logical_rows(member)? {
                tr.set(&key, &value);
            }
            let (key, value) = terminal(member);
            tr.set(&key, &value);
        }
        if !mixed
            && durable::debt::frontier::paged::require_current_shared_at(&tr, &requested).await?
        {
            let current =
                PagedSharedGroup::load_at(&tr, first, requested.plan().group(), false).await?;
            for (key, value) in
                durable::debt::frontier::paged::prepare_shared_publication_at(&tr, &current).await?
            {
                tr.set(&key, &value);
            }
        }
        tr.set(&key, &group.publication());
        namespace_visibility::publish(&tr, first.namespace);
        // Read-your-writes verifies the entire visible group, exact proof and
        // original receipts before the one atomic FDB commit.
        group.require_published(&tr).await?;
        if let Some(witness) = recovered {
            witness.check()?;
        }
        if let Some(witness) = standalone {
            witness.check()?;
        }
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(vec![PublishOutcome::Applied(1); group.members.len()])
    }
}
