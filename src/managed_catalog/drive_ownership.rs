//! Durable per-drive ownership and read authority. Pending fencing excludes every successor
//! until that exact attempt has a confirmed device result.

use super::*;
use crate::scsi::reservation::{
    FcPrNexus, PR_TYPE_EXCLUSIVE_ACCESS, PrRegistrationEvidence, PrStatus, ReservationKey,
};

pub(super) mod recall;

fn confirmed_interrupted_holder(
    successor: DeviceClaim,
    interrupted: DeviceClaim,
    observed: &PrStatus,
) -> Result<DeviceClaim> {
    let key = interrupted.reservation().0;
    if interrupted.node != successor.node
        && observed.holder == Some((key, PR_TYPE_EXCLUSIVE_ACCESS))
        && observed.keys.as_slice() == [key]
    {
        Ok(interrupted)
    } else {
        Err(CatalogError::OwnerFenced)
    }
}

fn quiesced_device_key(ns: Uuid, serial: &str, device: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"Q/");
    out.extend_from_slice(ns.as_bytes());
    append_component(&mut out, serial.as_bytes());
    append_component(&mut out, device.as_bytes());
    out
}

#[derive(serde::Serialize, serde::Deserialize)]
struct QuiescedDevice {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    target_paths: Vec<(Uuid, FcPrNexus)>,
    prior: DeviceClaim,
    // Every conditional REGISTER still capable of changing the prior key.
    targets: Vec<DeviceClaim>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    target_issues: Vec<(DeviceClaim, Uuid)>,
}

async fn load_quiesced_device(tr: &Transaction, key: &[u8]) -> Result<Option<QuiescedDevice>> {
    decode_quiesced_device(tr.get(key, false).await?.as_deref())
}

fn decode_quiesced_device(raw: Option<&[u8]>) -> Result<Option<QuiescedDevice>> {
    raw.map(|bytes| {
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("设备停机证明损坏"))
    })
    .transpose()
}

impl QuiescedDevice {
    fn pending(&self) -> bool {
        !self.targets.is_empty() || !self.target_issues.is_empty()
    }

    fn superseded_by(&self, prior: DeviceClaim, claim: DeviceClaim) -> bool {
        self.prior == prior
            && prior.round < claim.round
            && self.targets.iter().all(|target| {
                target.node == prior.node
                    && target.round > prior.round
                    && target.round < claim.round
            })
            && self
                .target_issues
                .iter()
                .all(|(target, _)| self.targets.contains(target))
    }

    fn confirmed_holder(&self, observed: &PrStatus) -> Result<DeviceClaim> {
        let (holder, PR_TYPE_EXCLUSIVE_ACCESS) =
            observed.holder.ok_or(CatalogError::OwnerFenced)?
        else {
            return Err(CatalogError::OwnerFenced);
        };
        if observed.keys.as_slice() != [holder] {
            return Err(CatalogError::OwnerFenced);
        }
        std::iter::once(&self.prior)
            .chain(&self.targets)
            .copied()
            .find(|claim| claim.node == self.prior.node && claim.reservation().0 == holder)
            .ok_or(CatalogError::OwnerFenced)
    }

    fn advance_holder(&mut self, tr: &Transaction, key: &[u8], holder: DeviceClaim) {
        if holder != self.prior {
            // All remaining conditional REGISTER attempts used the old key.
            self.prior = holder;
            self.targets.clear();
            self.target_issues.clear();
            self.target_paths.clear();
            tr.set(key, &serde_json::to_vec(self).unwrap());
        }
    }
}

async fn admit_quiesced_rekey(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    prior: DeviceClaim,
    successor: DeviceClaim,
    observed: &PrStatus,
) -> Result<DeviceClaim> {
    let key = quiesced_device_key(ns, serial, device);
    let mut saved = load_quiesced_device(tr, &key)
        .await?
        .ok_or(CatalogError::OwnerFenced)?;
    if saved.prior != prior || prior.node != successor.node {
        return Err(CatalogError::OwnerFenced);
    }
    let holder = saved.confirmed_holder(observed)?;
    preserve_rekey_path(tr, ns, serial, device, &saved, holder);
    saved.advance_holder(tr, &key, holder);
    Ok(holder)
}

async fn advance_quiesced_holder(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    prior: DeviceClaim,
    observed: &PrStatus,
) -> Result<Option<DeviceClaim>> {
    let key = quiesced_device_key(ns, serial, device);
    if let Some(mut saved) = load_quiesced_device(tr, &key)
        .await?
        .filter(|saved| saved.prior == prior)
        && let Ok(holder) = saved.confirmed_holder(observed)
    {
        preserve_rekey_path(tr, ns, serial, device, &saved, holder);
        saved.advance_holder(tr, &key, holder);
        return Ok(Some(holder));
    }
    Ok(None)
}

fn initial_fence_prefix(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"I/");
    out.extend_from_slice(ns.as_bytes());
    append_component(&mut out, serial.as_bytes());
    out
}

fn initial_fence_key(ns: Uuid, serial: &str, device: &str) -> Vec<u8> {
    let mut out = initial_fence_prefix(ns, serial);
    append_component(&mut out, device.as_bytes());
    out
}

fn ordinary_fence_key(ns: Uuid, serial: &str, device: &str) -> Vec<u8> {
    let mut out = key(LIBRARY_ONBOARD_KIND);
    out.extend_from_slice(b"F/");
    out.extend_from_slice(ns.as_bytes());
    append_component(&mut out, serial.as_bytes());
    append_component(&mut out, device.as_bytes());
    out
}

#[derive(serde::Serialize, serde::Deserialize)]
struct OrdinaryFence {
    // Only a completed REGISTER with no outstanding follow-up may be
    // conditionally replaced. Legacy issues are ambiguous.
    #[serde(default)]
    registered: bool,
    #[serde(default)]
    replacing: Option<(DeviceClaim, Option<FcPrNexus>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<FcPrNexus>,
    claim: DeviceClaim,
    issue: Option<Uuid>,
}

async fn ordinary_fence_at(tr: &Transaction, key: &[u8]) -> Result<Option<OrdinaryFence>> {
    decode_ordinary_fence(tr.get(key, false).await?.as_deref())
}

fn decode_ordinary_fence(raw: Option<&[u8]>) -> Result<Option<OrdinaryFence>> {
    raw.map(|bytes| {
        serde_json::from_slice(bytes).map_err(|_| CatalogError::Corrupt("普通设备隔离意图损坏"))
    })
    .transpose()
}

fn track_ordinary_fence(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
    plan: &DeviceFencePlan,
) {
    let key = ordinary_fence_key(ns, serial, device);
    if matches!(plan, DeviceFencePlan::Existing(prior) if prior.is_none_or(|p| p.node != claim.node))
        || matches!(plan, DeviceFencePlan::ResumeRegistration { .. })
    {
        tr.set(
            &key,
            &serde_json::to_vec(&OrdinaryFence {
                registered: false,
                replacing: match plan {
                    DeviceFencePlan::ResumeRegistration { local, path, .. } => {
                        Some((*local, *path))
                    }
                    _ => None,
                },
                claim,
                issue: None,
                path: None,
            })
            .unwrap(),
        );
    } else {
        tr.clear(&key);
    }
}

/// Commands issued after the initial REGISTER. Keep the exact mutation
/// until the original reply or a read-back proves its effect.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum InitialPrMutation {
    Reserve,
    Preempt {
        victim: u64,
        generation: u32,
        expected_holder: Option<(u64, u8)>,
    },
}

impl InitialPrMutation {
    fn confirmed(self, own: u64, observed: &PrStatus) -> bool {
        if !observed.keys.contains(&own) {
            return false;
        }
        match self {
            Self::Reserve => {
                observed.keys.as_slice() == [own]
                    && observed.holder == Some((own, PR_TYPE_EXCLUSIVE_ACCESS))
            }
            Self::Preempt {
                victim,
                generation,
                expected_holder,
            } => {
                observed.generation != generation
                    && !observed.keys.contains(&victim)
                    && observed.holder == expected_holder
            }
        }
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct InitialFenceAttempt {
    claim: DeviceClaim,
    registered: bool,
    // Legacy false receipts may already have dispatched their REGISTER.
    #[serde(default)]
    not_issued: bool,
    #[serde(default)]
    issue: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mutation: Option<(Uuid, InitialPrMutation)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nexus: Option<FcPrNexus>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    previous_target: bool,
    // Missing FC metadata alone never authorizes key-only recovery.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    non_fc: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    retired: bool,
}

impl InitialFenceAttempt {
    fn new(claim: DeviceClaim) -> Self {
        Self {
            claim,
            registered: false,
            not_issued: true,
            issue: None,
            mutation: None,
            nexus: None,
            previous_target: false,
            non_fc: false,
            retired: false,
        }
    }

    fn confirmed_non_fc(&self) -> bool {
        self.non_fc
            && self.nexus.is_none()
            && !self.previous_target
            && !self.retired
            && self.registered
            && !self.not_issued
            && self.issue.is_some()
    }

    fn unresolved(&self) -> bool {
        !self.retired && (self.mutation.is_some() || !self.registered && !self.not_issued)
    }
}

fn retire_preempted_registration(
    attempts: &mut [InitialFenceAttempt],
    mutation: InitialPrMutation,
) {
    if let InitialPrMutation::Preempt { victim, .. } = mutation
        && let Some(preempted) = attempts
            .iter_mut()
            .find(|attempt| attempt.claim.reservation().0 == victim)
    {
        preempted.registered = false;
        preempted.retired = true;
    }
}

pub(crate) enum DeviceFencePlan {
    Initial {
        registrations: Vec<(u64, Option<FcPrNexus>, bool)>,
        local: Option<(ReservationKey, Option<FcPrNexus>)>,
        prior: Option<DeviceClaim>,
        required_scope: Option<FcPrNexus>,
    },
    ResumeRegistration {
        prior: DeviceClaim,
        local: DeviceClaim,
        path: Option<FcPrNexus>,
    },
    Existing(Option<DeviceClaim>),
}

#[derive(Clone, Copy)]
pub(crate) enum InitialRegistrationUpdate {
    Issue,
    IssueFrom(FcPrNexus),
    Confirm,
    Reject,
}

pub(super) fn onboard_changer_pr_receipt_key(ns: Uuid, serial: &str) -> Vec<u8> {
    let mut key = key(LIBRARY_ONBOARD_KIND);
    key.extend_from_slice(b"P/");
    key.extend_from_slice(ns.as_bytes());
    append_component(&mut key, serial.as_bytes());
    key
}

// One predecessor per device. This is dispatch evidence, never a holder
// receipt: only a positive FULL STATUS from the original port can settle it.
pub(super) fn predecessor_path_key(ns: Uuid, serial: &str, device: &str) -> Vec<u8> {
    let mut key = onboard_changer_pr_receipt_key(ns, serial);
    key.extend_from_slice(b"/predecessor");
    append_component(&mut key, device.as_bytes());
    key
}
fn preserve_rekey_path(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    saved: &QuiescedDevice,
    holder: DeviceClaim,
) {
    if holder != saved.prior
        && let Some((_, issue)) = saved
            .target_issues
            .iter()
            .find(|(target, _)| *target == holder)
        && let Some((_, path)) = saved.target_paths.iter().find(|(id, _)| id == issue)
    {
        tr.set(
            &predecessor_path_key(ns, serial, device),
            &serde_json::to_vec(&(holder, path)).unwrap(),
        );
    }
}

async fn can_retire_rekey(
    tr: &Transaction,
    stopped_key: &[u8],
    prior: Option<DeviceClaim>,
    claim: DeviceClaim,
) -> Result<bool> {
    // Called only after the new exclusive holder has been confirmed. A
    // delayed conditional REGISTER needs the exact old nexus key. Once
    // preempted, that key cannot authorize any of its pending targets.
    let retire = if let Some(prior) = prior {
        prior.node == claim.node
            || load_quiesced_device(tr, stopped_key)
                .await?
                .is_some_and(|saved| saved.superseded_by(prior, claim))
    } else {
        false
    };
    Ok(retire)
}

async fn finish_device_fence(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
    prior: Option<DeviceClaim>,
) -> Result<()> {
    let stopped_key = quiesced_device_key(ns, serial, device);
    let retire = can_retire_rekey(tr, &stopped_key, prior, claim).await?;
    let key = initial_fence_key(ns, serial, device);
    if let Some(raw) = tr.get(&key, false).await? {
        let attempts = decode_initial_attempts(&raw)?;
        if !attempts
            .last()
            .is_some_and(|attempt| attempt.claim == claim && attempt.registered)
            || attempts.iter().any(InitialFenceAttempt::unresolved)
        {
            return Err(CatalogError::OwnerFenced);
        }
        if let Some(nexus) = attempts.last().and_then(|attempt| attempt.nexus) {
            tr.set(
                &predecessor_path_key(ns, serial, device),
                &serde_json::to_vec(&(claim, nexus)).unwrap(),
            );
        }
        if serial == device
            && library_registry::pending_onboard_at(tr, serial)
                .await?
                .is_some_and(|record| record.changer_target_port.is_some())
        {
            let receipt = onboard_changer_pr_receipt_key(ns, serial);
            if let Some(nexus) = attempts.last().and_then(|attempt| attempt.nexus) {
                tr.set(&receipt, &serde_json::to_vec(&(claim, nexus)).unwrap());
            }
        }
        tr.clear(&key);
    } else if let Some(prior) = prior.filter(|p| p.node == claim.node) {
        if let Some(saved) = load_quiesced_device(tr, &stopped_key)
            .await?
            .filter(|s| s.prior == prior)
        {
            preserve_rekey_path(tr, ns, serial, device, &saved, claim);
        }
    } else if let Some(path) = ordinary_fence_at(tr, &ordinary_fence_key(ns, serial, device))
        .await?
        .filter(|o| o.claim == claim && o.issue.is_some())
        .and_then(|o| o.path)
    {
        tr.set(
            &predecessor_path_key(ns, serial, device),
            &serde_json::to_vec(&(claim, path)).unwrap(),
        );
    }
    if retire {
        tr.clear(&stopped_key);
    }
    tr.clear(&ordinary_fence_key(ns, serial, device));
    Ok(())
}

impl DeviceFencePlan {
    fn prior(&self) -> Option<DeviceClaim> {
        match self {
            Self::Initial { prior, .. } | Self::Existing(prior) => *prior,
            Self::ResumeRegistration { prior, .. } => Some(*prior),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InitialFenceJournal {
    version: u8,
    attempts: Vec<InitialFenceAttempt>,
}

fn encode_initial_attempts(attempts: Vec<InitialFenceAttempt>) -> Vec<u8> {
    serde_json::to_vec(&InitialFenceJournal {
        version: 3,
        attempts,
    })
    .unwrap()
}

fn decode_initial_attempts(raw: &[u8]) -> Result<Vec<InitialFenceAttempt>> {
    let journal: InitialFenceJournal = serde_json::from_slice(raw)
        .map_err(|_| CatalogError::Corrupt("首次设备隔离意图格式不支持"))?;
    if !matches!(journal.version, 2 | 3)
        || journal.attempts.is_empty()
        || journal.attempts.iter().any(|attempt| {
            attempt.non_fc
                && (journal.version != 3 || attempt.nexus.is_some() || attempt.previous_target)
                || attempt
                    .nexus
                    .is_some_and(|nexus| journal.version != 3 || !nexus.valid())
        })
    {
        return Err(CatalogError::Corrupt("首次设备隔离意图版本或范围无效"));
    }
    Ok(journal.attempts)
}

pub(super) async fn latest_fence_claim_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
) -> Result<Option<DeviceClaim>> {
    if serial == device {
        return recall::latest_changer_claim_at(tr, ns, serial).await;
    }
    Ok(current(tr, &owner_key(ns, serial, device))
        .await?
        .map(|record| record.claim))
}

pub(super) async fn library_has_unresolved_initial_pr_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
) -> Result<bool> {
    let prefix = initial_fence_prefix(ns, serial);
    let page = read_page(tr, &prefix, None, 65, false).await?;
    if page.next.is_some() {
        return Err(CatalogError::Corrupt("首次设备隔离意图超出登记范围"));
    }
    for (_, raw) in page.items {
        if decode_initial_attempts(&raw)?
            .iter()
            .any(InitialFenceAttempt::unresolved)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Freeze and drive takeover conflict on the same non-snapshot reads. Initial
/// fencing keeps its own journal and can be reconciled by the FC switch.
pub(super) async fn require_drive_fences_settled_for_onboard_switch(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drives: &[String],
) -> Result<()> {
    let reads: Vec<_> = drives
        .iter()
        .map(|drive| {
            (
                tr.get(&ordinary_fence_key(ns, serial, drive), false),
                tr.get(&owner_key(ns, serial, drive), false),
                tr.get(&initial_fence_key(ns, serial, drive), false),
            )
        })
        .collect();
    for (ordinary, owner, initial) in reads {
        if ordinary.await?.is_some()
            || (decode_owner(owner.await?.as_deref())?
                .is_some_and(|record| matches!(record.phase, Phase::Fencing { .. }))
                && initial.await?.is_none())
        {
            return Err(CatalogError::OnboardPaused);
        }
    }
    Ok(())
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static FC_SWITCH_POINT_READ_DELAY: std::time::Duration;
}

fn read_fc_switch_point(
    tr: &Transaction,
    key: &[u8],
) -> impl std::future::Future<Output = Result<Option<foundationdb::future::FdbSlice>>> + use<> {
    let read = tr.get(key, false);
    #[cfg(test)]
    let available = FC_SWITCH_POINT_READ_DELAY
        .try_with(|delay| tokio::time::Instant::now() + *delay)
        .ok();
    async move {
        #[cfg(test)]
        if let Some(available) = available {
            tokio::time::sleep_until(available).await;
        }
        Ok(read.await?)
    }
}

/// The frozen dispatch gate and the conflict-tracked reads below exclude new
/// writes racing this transaction. A missing key never settles a possibly
/// dispatched command. Every accepted key has a corresponding original owner.
pub(super) async fn settle_onboard_fc_switch_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    observations: &std::collections::BTreeMap<String, PrRegistrationEvidence>,
    original_pr: Option<&PrRegistrationEvidence>,
    alternate_target: u64,
) -> Result<()> {
    // Even before the first intent, a positive original read rules out
    // switching to a different PR domain. The per-device checks below
    // still require every registration to belong to a recorded attempt.
    if let Some(original) = original_pr
        && (!original.status.keys.is_empty() || original.status.holder.is_some())
        && !observations.get(serial).is_some_and(|alternate| {
            // Cross-check the two maps, without borrowing evidence from
            // the old port to satisfy the new port's nexus check.
            PrRegistrationEvidence::combine([original.clone(), alternate.clone()].into_iter())
                .is_ok()
        })
    {
        return Err(CatalogError::OnboardFenceUnconfirmed);
    }
    // Construct every device future before waiting on any result. Transaction
    // get() starts the non-snapshot reads immediately, on this transaction.
    let checks: Vec<_> = observations
        .iter()
        .map(|(device, observed)| {
            settle_onboard_fc_switch_device_at(
                tr,
                ns,
                serial,
                device,
                observed,
                original_pr,
                alternate_target,
            )
        })
        .collect();
    for check in checks {
        check.await?;
    }
    Ok(())
}

fn settle_onboard_fc_switch_device_at<'a>(
    tr: &'a Transaction,
    ns: Uuid,
    serial: &'a str,
    device: &'a str,
    observed: &'a PrRegistrationEvidence,
    original_pr: Option<&'a PrRegistrationEvidence>,
    alternate_target: u64,
) -> impl std::future::Future<Output = Result<()>> + use<'a> {
    let predecessor = read_fc_switch_point(tr, &predecessor_path_key(ns, serial, device));
    let ordinary = read_fc_switch_point(tr, &ordinary_fence_key(ns, serial, device));
    let quiesced = quiesced_device_key(ns, serial, device);
    let quiesced_read = read_fc_switch_point(tr, &quiesced);
    let key = initial_fence_key(ns, serial, device);
    let initial = read_fc_switch_point(tr, &key);
    let owner =
        (device != serial).then(|| read_fc_switch_point(tr, &owner_key(ns, serial, device)));
    async move {
        let ordinary = decode_ordinary_fence(ordinary.await?.as_deref())?;
        if device != serial && ordinary.is_some() {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }
        let stopped = decode_quiesced_device(quiesced_read.await?.as_deref())?;
        let pending_rekey = stopped.as_ref().is_some_and(QuiescedDevice::pending);
        if device != serial && pending_rekey {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }

        if let Some(raw) = initial.await? {
            if ordinary.is_some() || pending_rekey {
                return Err(CatalogError::OnboardFenceUnconfirmed);
            }
            let mut attempts = decode_initial_attempts(&raw)?;
            let mut settled_mutation = None;
            for attempt in &mut attempts {
                let own = attempt.claim.reservation().0;
                if attempt.unresolved() {
                    // A different port can expose another PR domain for the
                    // same serial and LU. Settle an unknown changer dispatch
                    // only with positive read-back from the original binding.
                    if device != serial
                        || !original_pr.is_some_and(|original| {
                            original.status == observed.status
                                && original.confirms(own, attempt.nexus)
                        })
                        || !observed.observes_registration(own, attempt.nexus)
                    {
                        return Err(CatalogError::OnboardFenceUnconfirmed);
                    }
                    if let Some((_, mutation)) = attempt.mutation {
                        if !mutation.confirmed(own, &observed.status) {
                            return Err(CatalogError::OnboardFenceUnconfirmed);
                        }
                        attempt.mutation = None;
                        settled_mutation = Some(mutation);
                    } else if attempt.issue.is_some() {
                        attempt.registered = true;
                    } else {
                        return Err(CatalogError::OnboardFenceUnconfirmed);
                    }
                }
                if device == serial {
                    attempt.previous_target = attempt
                        .nexus
                        .is_none_or(|nexus| nexus.target != alternate_target);
                }
            }
            if let Some(mutation) = settled_mutation {
                retire_preempted_registration(&mut attempts, mutation);
            }
            let mut confirmed = false;
            for attempt in &attempts {
                let own = attempt.claim.reservation().0;
                if observed.status.keys.contains(&own) {
                    if !attempt.registered || !observed.observes_registration(own, attempt.nexus) {
                        return Err(CatalogError::OnboardFenceUnconfirmed);
                    }
                    confirmed = true;
                }
            }
            if !confirmed && attempts.iter().any(|attempt| attempt.registered) {
                return Err(CatalogError::OnboardFenceUnconfirmed);
            }
            initial_fence_predecessor(&attempts, &observed.status)?;
            // REGISTER can replace a key on the same I_T nexus before
            // ready. Only a later confirmed key on that exact nexus, proven
            // above by FULL STATUS, can retire the missing predecessor.
            if device == serial {
                for index in 0..attempts.len() {
                    let (older, later) = attempts.split_at_mut(index + 1);
                    let old = &mut older[index];
                    if old.registered
                        && !old.unresolved()
                        && old.nexus.is_some()
                        && !observed.status.keys.contains(&old.claim.reservation().0)
                        && later.iter().any(|new| {
                            new.registered
                                && !new.unresolved()
                                && new.claim.node == old.claim.node
                                && new.nexus == old.nexus
                                && observed.status.keys.contains(&new.claim.reservation().0)
                        })
                    {
                        old.registered = false;
                        old.retired = true;
                    }
                }
            }
            tr.set(&key, &encode_initial_attempts(attempts));
            return Ok(());
        }

        let changer = if device == serial {
            recall::fc_switch_changer_at(
                tr,
                ns,
                serial,
                ordinary.as_ref(),
                stopped.as_ref(),
                original_pr,
            )
            .await?
        } else {
            None
        };
        let claim = if let Some(owner) = owner {
            match decode_owner(owner.await?.as_deref())? {
                None => None,
                Some(record) if matches!(record.phase, Phase::Idle) => Some(record.claim),
                Some(_) => return Err(CatalogError::OnboardFenceUnconfirmed),
            }
        } else {
            changer.map(|saved| saved.claim)
        };
        match claim {
            None if observed.status.keys.is_empty() && observed.status.holder.is_none() => Ok(()),
            Some(claim) => {
                let own = claim.reservation().0;
                if observed.status.keys != [own]
                    || observed.status.holder != Some((own, PR_TYPE_EXCLUSIVE_ACCESS))
                {
                    return Err(CatalogError::OnboardFenceUnconfirmed);
                }
                let retained = predecessor
                    .await?
                    .map(|raw| {
                        serde_json::from_slice::<(DeviceClaim, FcPrNexus)>(&raw)
                            .map_err(|_| CatalogError::Corrupt("设备前一轮发令路径损坏"))
                    })
                    .transpose()?;
                if changer.is_none()
                    && !retained.is_some_and(|(owner, path)| {
                        owner == claim && observed.observes_registration(own, Some(path))
                    })
                {
                    return Err(CatalogError::OnboardFenceUnconfirmed);
                }
                if let Some(saved) = changer {
                    let receipt = onboard_changer_pr_receipt_key(ns, serial);
                    let raw = tr
                        .get(&receipt, false)
                        .await?
                        .ok_or(CatalogError::OnboardFenceUnconfirmed)?;
                    let (prior, nexus): (DeviceClaim, FcPrNexus) = serde_json::from_slice(&raw)
                        .map_err(|_| CatalogError::Corrupt("机械手原 FC 预留回执损坏"))?;
                    // If the device changed keys before the receipt committed,
                    // require the exact dispatched nexus and a positive, sole
                    // exclusive holder read on the original control port.
                    let nexus = if prior == claim {
                        nexus
                    } else {
                        let issued = ordinary
                            .as_ref()
                            .filter(|o| o.claim == claim && o.issue.is_some())
                            .and_then(|o| o.path)
                            .or_else(|| {
                                let q = stopped.as_ref()?;
                                let (_, issue) =
                                    q.target_issues.iter().find(|(c, _)| *c == claim)?;
                                q.target_paths
                                    .iter()
                                    .find(|(id, _)| id == issue)
                                    .map(|(_, p)| *p)
                            })
                            .or_else(|| retained.filter(|(c, _)| *c == claim).map(|(_, n)| n))
                            .ok_or(CatalogError::OnboardFenceUnconfirmed)?;
                        if issued.target != nexus.target
                            || !original_pr.is_some_and(|proof| {
                                proof.status.keys == [own]
                                    && proof.status.holder == Some((own, PR_TYPE_EXCLUSIVE_ACCESS))
                                    && proof.confirms(own, Some(issued))
                            })
                        {
                            return Err(CatalogError::OnboardFenceUnconfirmed);
                        }
                        issued
                    };
                    if !observed.observes_registration(own, Some(nexus)) {
                        return Err(CatalogError::OnboardFenceUnconfirmed);
                    }
                    // The non-snapshot intent read conflicts with late dispatch.
                    // Keep the confirmed physical holder as the journal predecessor.
                    recall::fence_changer_for_fc_switch_at(tr, ns, serial, saved)?;
                    tr.clear(&ordinary_fence_key(ns, serial, device));
                    tr.clear(&receipt);
                    tr.clear(&predecessor_path_key(ns, serial, device));
                    tr.set(
                        &key,
                        &encode_initial_attempts(vec![InitialFenceAttempt {
                            registered: true,
                            not_issued: false,
                            nexus: Some(nexus),
                            previous_target: nexus.target != alternate_target,
                            ..InitialFenceAttempt::new(claim)
                        }]),
                    );
                    tr.clear(&quiesced);
                }
                Ok(())
            }
            _ => Err(CatalogError::OnboardFenceUnconfirmed),
        }
    }
}

async fn admit_initial_fence(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
    observed: &PrStatus,
) -> Result<DeviceFencePlan> {
    if observed.holder.is_some() || !observed.keys.is_empty() {
        return Err(CatalogError::Invalid("首次设备隔离要求 PR 注册和预留为空"));
    }
    let key = initial_fence_key(ns, serial, device);
    if tr.get(&key, false).await?.is_some() {
        return Err(CatalogError::OwnerFenced);
    }
    tr.set(
        &key,
        &encode_initial_attempts(vec![InitialFenceAttempt::new(claim)]),
    );
    Ok(DeviceFencePlan::Initial {
        registrations: Vec::new(),
        local: None,
        prior: None,
        required_scope: None,
    })
}

fn initial_fence_predecessor(
    attempts: &[InitialFenceAttempt],
    observed: &PrStatus,
) -> Result<Option<DeviceClaim>> {
    let mut known = Vec::with_capacity(observed.keys.len());
    for key in &observed.keys {
        let claim = attempts
            .iter()
            .filter(|attempt| attempt.registered)
            .map(|attempt| attempt.claim)
            .find(|claim| claim.reservation().0 == *key)
            .ok_or(CatalogError::OwnerFenced)?;
        if known.contains(&claim) {
            return Err(CatalogError::OwnerFenced);
        }
        known.push(claim);
    }
    if let Some((holder, kind)) = observed.holder {
        return known
            .into_iter()
            .find(|claim| claim.reservation().0 == holder && kind == PR_TYPE_EXCLUSIVE_ACCESS)
            .map(Some)
            .ok_or(CatalogError::OwnerFenced);
    }
    Ok(known.first().copied())
}

fn require_initial_target_scope(
    attempts: &[InitialFenceAttempt],
    scope: Option<FcPrNexus>,
    observed: &PrStatus,
) -> Result<()> {
    if attempts.iter().any(|attempt| {
        attempt.registered
            && if attempt.confirmed_non_fc() {
                scope.is_some() || !observed.keys.contains(&attempt.claim.reservation().0)
            } else if attempt.previous_target {
                scope.is_none() || !observed.keys.contains(&attempt.claim.reservation().0)
            } else {
                !attempt
                    .nexus
                    .is_some_and(|nexus| scope.is_some_and(|scope| scope.same_target(nexus)))
            }
    }) {
        return Err(CatalogError::OnboardFenceUnconfirmed);
    }
    Ok(())
}

fn initial_fence_plan(
    attempts: &[InitialFenceAttempt],
    claim: DeviceClaim,
    observed: &PrStatus,
    scope: Option<FcPrNexus>,
) -> Result<DeviceFencePlan> {
    require_initial_target_scope(attempts, scope, observed)?;
    let prior = initial_fence_predecessor(attempts, observed)?;
    let mut local = attempts.iter().filter(|attempt| {
        attempt.registered
            && !attempt.previous_target
            && attempt.claim.node == claim.node
            && observed.keys.contains(&attempt.claim.reservation().0)
    });
    let local_key = local.next().map(|a| (a.claim.reservation(), a.nexus));
    if local.next().is_some() {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(DeviceFencePlan::Initial {
        registrations: attempts
            .iter()
            .filter(|a| a.registered && observed.keys.contains(&a.claim.reservation().0))
            .map(|a| (a.claim.reservation().0, a.nexus, a.previous_target))
            .collect(),
        local: local_key,
        prior,
        required_scope: scope,
    })
}

fn resume_registration(
    saved: &OrdinaryFence,
    prior: Option<DeviceClaim>,
    successor: DeviceClaim,
    observed: &PrStatus,
) -> Result<Option<DeviceFencePlan>> {
    let (local, path) = match (saved.issue, saved.registered, saved.replacing) {
        (Some(_), true, _) => (saved.claim, saved.path),
        (None, false, Some(old)) => old,
        _ => return Ok(None),
    };
    let prior = prior.ok_or(CatalogError::OwnerFenced)?;
    if successor.node != local.node
        || prior.node == local.node
        || successor.round <= local.round
        || observed.holder != Some((prior.reservation().0, PR_TYPE_EXCLUSIVE_ACCESS))
        || observed.keys.len() != 2
        || !observed.keys.contains(&prior.reservation().0)
        || !observed.keys.contains(&local.reservation().0)
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(Some(DeviceFencePlan::ResumeRegistration {
        prior,
        local,
        path,
    }))
}

async fn existing_fence_plan(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    claim: DeviceClaim,
    prior: Option<DeviceClaim>,
    observed: &PrStatus,
    scope: Option<FcPrNexus>,
) -> Result<DeviceFencePlan> {
    let Some(raw) = tr
        .get(&initial_fence_key(ns, serial, device), false)
        .await?
    else {
        if let Some(saved) = ordinary_fence_at(tr, &ordinary_fence_key(ns, serial, device)).await?
            && saved.claim == claim
            && saved.issue.is_none()
            && let Some(plan) = resume_registration(&saved, prior, claim, observed)?
        {
            return Ok(plan);
        }
        return Ok(DeviceFencePlan::Existing(prior));
    };
    let attempts = decode_initial_attempts(&raw)?;
    if !attempts
        .last()
        .is_some_and(|attempt| attempt.claim == claim && attempt.not_issued)
        || attempts.iter().any(InitialFenceAttempt::unresolved)
    {
        return Err(CatalogError::OwnerFenced);
    }
    initial_fence_plan(&attempts, claim, observed, scope)
}

async fn resume_interrupted_fence(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    device: &str,
    successor: DeviceClaim,
    interrupted: DeviceClaim,
    prior: Option<DeviceClaim>,
    observed: &PrStatus,
    scope: Option<FcPrNexus>,
) -> Result<DeviceFencePlan> {
    let initial_key = initial_fence_key(ns, serial, device);
    if let Some(raw) = tr.get(&initial_key, false).await? {
        let mut attempts = decode_initial_attempts(&raw)?;
        if attempts.last().map(|attempt| attempt.claim) != Some(interrupted) {
            return Err(CatalogError::OwnerFenced);
        }
        if attempts.iter().any(InitialFenceAttempt::unresolved) {
            return Err(CatalogError::OnboardFenceUnconfirmed);
        }
        let plan = initial_fence_plan(&attempts, successor, observed, scope)?;
        // Confirmed registrations cannot execute again. Keep only live keys.
        attempts.retain(|attempt| {
            attempt.registered && observed.keys.contains(&attempt.claim.reservation().0)
        });
        if attempts.len() >= 64 {
            return Err(CatalogError::OwnerFenced);
        }
        attempts.push(InitialFenceAttempt::new(successor));
        tr.set(&initial_key, &encode_initial_attempts(attempts));
        return Ok(plan);
    }
    if let Some(saved) = ordinary_fence_at(tr, &ordinary_fence_key(ns, serial, device)).await? {
        if saved.claim != interrupted {
            return Err(CatalogError::OwnerFenced);
        }
        if let Some(plan) = resume_registration(&saved, prior, successor, observed)? {
            return Ok(plan);
        }
        if saved.issue.is_some() {
            // A prior-holder-only read cannot exclude a still pending REGISTER.
            let holder = confirmed_interrupted_holder(successor, interrupted, observed)?;
            if let Some(path) = saved.path {
                tr.set(
                    &predecessor_path_key(ns, serial, device),
                    &serde_json::to_vec(&(holder, path)).unwrap(),
                );
            }
            // The confirmed holder may have crashed before recording recovery.
            // Settle its predecessor before the next claim overwrites prior.
            let stopped = quiesced_device_key(ns, serial, device);
            if can_retire_rekey(tr, &stopped, prior, holder).await? {
                tr.clear(&stopped);
            }
            return Ok(DeviceFencePlan::Existing(Some(holder)));
        }
        if let Some(prior) = prior {
            // The new transaction invalidates the interrupted claim before
            // its first PR OUT could obtain durable dispatch authorization.
            if prior.node == successor.node {
                return admit_quiesced_rekey(tr, ns, serial, device, prior, successor, observed)
                    .await
                    .map(|holder| DeviceFencePlan::Existing(Some(holder)));
            }
            let key = prior.reservation().0;
            if observed.holder == Some((key, PR_TYPE_EXCLUSIVE_ACCESS))
                && observed.keys.as_slice() == [key]
            {
                return Ok(DeviceFencePlan::Existing(Some(prior)));
            }
            // Before the interrupted claim dispatched, an already issued
            // same-nexus REGISTER may have replaced the quiesced prior.
            return advance_quiesced_holder(tr, ns, serial, device, prior, observed)
                .await?
                .map(|holder| DeviceFencePlan::Existing(Some(holder)))
                .ok_or(CatalogError::OwnerFenced);
        }
    }
    if interrupted.node == successor.node {
        let prior = prior.ok_or(CatalogError::OwnerFenced)?;
        return admit_quiesced_rekey(tr, ns, serial, device, prior, successor, observed)
            .await
            .map(|holder| DeviceFencePlan::Existing(Some(holder)));
    }
    // Old Fencing records have no ordinary marker. The original holder alone
    // cannot prove that the interrupted claim did not dispatch its REGISTER.
    // When taking over a stopped nexus's rekey, advance its proof in the same
    // transaction as the successor's prior, even if the interrupted key won.
    if let Some(prior) = prior.filter(|prior| prior.node == interrupted.node)
        && let Some(holder) =
            advance_quiesced_holder(tr, ns, serial, device, prior, observed).await?
    {
        return Ok(DeviceFencePlan::Existing(Some(holder)));
    }
    confirmed_interrupted_holder(successor, interrupted, observed)
        .map(|holder| DeviceFencePlan::Existing(Some(holder)))
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn initial_fence_retains_an_issued_registration_until_its_receipt() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let namespace = Uuid::new_v4();
    let serial = format!("INITIAL-{namespace}");
    let drive = format!("DRV-{namespace}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &[&drive])
        .await
        .unwrap();
    let empty = PrStatus {
        generation: 0,
        keys: vec![],
        holder: None,
    };
    let original = DeviceClaim { node: 1, round: 10 };
    let issued = DeviceClaim { node: 2, round: 20 };
    let successor = DeviceClaim { node: 3, round: 30 };
    let after_rejection = DeviceClaim { node: 1, round: 40 };
    let nexus = FcPrNexus {
        initiator: 0x5000_0000_0000_0002,
        target: 0x5000_0000_0000_005d,
        relative_target: 2,
    };
    for device in [&serial, &drive] {
        let begin = async |claim, observed: &PrStatus| {
            if device == &serial {
                catalog
                    .begin_recall_changer_on_target(&serial, route, claim, observed, Some(nexus))
                    .await
            } else {
                catalog
                    .begin_drive_read_fence_on_target(
                        &serial,
                        route,
                        device,
                        claim,
                        observed,
                        Some(nexus),
                    )
                    .await
            }
        };
        let update = async |claim, issue, update| {
            catalog
                .update_initial_registration(&serial, route, device, claim, issue, update)
                .await
        };

        assert!(matches!(
            begin(original, &empty).await.unwrap(),
            DeviceFencePlan::Initial { .. }
        ));
        assert!(matches!(
            begin(issued, &empty).await.unwrap(),
            DeviceFencePlan::Initial { .. }
        ));
        assert!(
            update(original, Uuid::new_v4(), InitialRegistrationUpdate::Issue)
                .await
                .is_err()
        );
        let issue = Uuid::new_v4();
        update(issued, issue, InitialRegistrationUpdate::IssueFrom(nexus))
            .await
            .unwrap();
        update(issued, issue, InitialRegistrationUpdate::IssueFrom(nexus))
            .await
            .unwrap();
        assert!(
            update(issued, Uuid::new_v4(), InitialRegistrationUpdate::Issue)
                .await
                .is_err()
        );
        assert!(begin(successor, &empty).await.is_err());
        let recovery = if device == &serial {
            catalog.confirm_recall_changer(&serial, route, issued).await
        } else {
            catalog
                .begin_drive_read_recovery(&serial, route, device, issued)
                .await
                .map(|_| ())
        };
        assert!(recovery.is_err());

        update(issued, issue, InitialRegistrationUpdate::Confirm)
            .await
            .unwrap();
        let registered = PrStatus {
            generation: 1,
            keys: vec![issued.reservation().0],
            holder: None,
        };
        assert!(matches!(
            begin(successor, &registered).await.unwrap(),
            DeviceFencePlan::Initial { prior: Some(prior), .. } if prior == issued
        ));
        let rejected_issue = Uuid::new_v4();
        update(successor, rejected_issue, InitialRegistrationUpdate::Issue)
            .await
            .unwrap();
        update(successor, rejected_issue, InitialRegistrationUpdate::Reject)
            .await
            .unwrap();
        assert!(matches!(
            begin(after_rejection, &registered).await.unwrap(),
            DeviceFencePlan::Initial { prior: Some(prior), .. } if prior == issued
        ));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DriveReadOwner {
    pub(crate) drive: String,
    pub(crate) claim: DeviceClaim,
    pub(crate) volume: Uuid,
}

pub(crate) struct DriveStatus {
    pub(crate) owner: Option<DriveReadOwner>,
    pub(crate) idle: Option<DeviceClaim>,
    pub(crate) paused: bool,
    pub(crate) recall: Option<recall::DriveRecall>,
}

#[derive(Clone, Copy)]
pub(crate) enum ReadCatalogFence<'a> {
    Library(u64),
    Drive(&'a DriveReadOwner),
    Recalled(&'a DriveReadOwner),
    Writing(u64, &'a str),
    Reclaim(&'a ReclaimReservation, u64, Uuid, &'a str, DeviceClaim),
}

impl ReadCatalogFence<'_> {
    pub(super) async fn namespace(
        self,
        tr: &Transaction,
        serial: &str,
        route: ActiveLibraryRoute,
    ) -> Result<Uuid> {
        match self {
            Self::Library(epoch) => {
                routing::require_runtime_active_owner(tr, serial, route, epoch).await
            }
            Self::Drive(owner) => require_at(tr, serial, route, owner).await,
            Self::Recalled(owner) => recall::require_recalled_at(tr, serial, route, owner).await,
            Self::Writing(epoch, barcode) => {
                volume_write_binding::require_for_barcode(tr, serial, route, epoch, barcode).await
            }
            Self::Reclaim(parent, epoch, volume, drive, claim) => {
                let ns = routing::require_drive_ha_namespace(tr, serial, route).await?;
                if parent.serial() != serial || parent.namespace() != ns {
                    return Err(CatalogError::OwnerFenced);
                }
                control::reclaim::drive_pair::require_actor_volume_at(
                    tr, parent, epoch, drive, claim, volume,
                )
                .await?;
                control::reclaim::require_read_lane_at(tr, parent, epoch, volume).await?;
                Ok(ns)
            }
        }
    }

    pub(super) fn require_volume(self, volume: Uuid) -> Result<()> {
        if matches!(self, Self::Drive(owner) | Self::Recalled(owner) if owner.volume != volume) {
            return Err(CatalogError::OwnerFenced);
        }
        if matches!(self, Self::Reclaim(_, _, expected, _, _) if expected != volume) {
            return Err(CatalogError::OwnerFenced);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, tag = "phase", rename_all = "snake_case")]
pub(super) enum Phase {
    Fencing {
        prior: Option<DeviceClaim>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_volume: Option<Uuid>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        prior_unassigned: bool,
    },
    Reading {
        volume: Uuid,
    },
    Idle,
    /// A present cartridge has no managed volume or read owner.
    UnassignedLoaded,
    Inspecting {
        volume: Uuid,
    },
    Draining {
        volume: Uuid,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallMount {
    pub(crate) address: u16,
    pub(crate) identity: Option<Uuid>,
    pub(crate) volume: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub(super) claim: DeviceClaim,
    pub(super) phase: Phase,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) densities: u16,
    #[serde(default, skip_serializing_if = "zero_densities")]
    pub(super) write_densities: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) write_after_unix_ms: Option<u64>,
    // Keep the original physical cartridge across offer cancellation and
    // fencing, until the drive is verified empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) recall_mount: Option<RecallMount>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) identity_wait: bool,
}

impl Record {
    // Physical occupancy survives a change in execution authority.
    pub(super) fn loaded_volume(self) -> Option<Uuid> {
        match self.phase {
            Phase::Reading { volume }
            | Phase::Inspecting { volume }
            | Phase::Draining { volume } => Some(volume),
            Phase::Fencing { prior_volume, .. } => {
                prior_volume.or(self.recall_mount.map(|m| m.volume))
            }
            Phase::Idle | Phase::UnassignedLoaded => None,
        }
    }
}

fn zero_densities(value: &u16) -> bool {
    *value == 0
}

pub(super) fn owner_key(namespace: Uuid, serial: &str, drive: &str) -> Vec<u8> {
    [
        PREFIX,
        b"drive-read-owner/1/",
        namespace.as_bytes(),
        serial.as_bytes(),
        b"/",
        drive.as_bytes(),
    ]
    .concat()
}

pub(super) async fn current(tr: &Transaction, key: &[u8]) -> Result<Option<Record>> {
    decode_owner(tr.get(key, false).await?.as_deref())
}

pub(super) fn decode_owner(raw: Option<&[u8]>) -> Result<Option<Record>> {
    raw.map(|bytes| {
            let record: Record = serde_json::from_slice(bytes)
                .map_err(|_| CatalogError::Corrupt("驱动器 owner 记录格式无效"))?;
            record.claim.validate()?;
            if let Phase::Fencing { prior_volume, .. } = record.phase
                && ((record.identity_wait && prior_volume.is_none())
                    || prior_volume.is_some_and(|v| v.is_nil() || record.recall_mount.is_some_and(|m| m.volume != v)))
            {
                return Err(CatalogError::Corrupt("隔离意图的暂停卷身份不符"));
            }
            if let Phase::Fencing { prior: Some(prior), .. } = record.phase {
                prior.validate()?;
                if prior.round >= record.claim.round {
                    return Err(CatalogError::Corrupt("驱动器隔离意图的前一 owner 无效"));
                }
            }
            if matches!(record.phase, Phase::Reading { volume } | Phase::Inspecting { volume } | Phase::Draining { volume } if volume.is_nil()) {
                return Err(CatalogError::Corrupt("驱动器 owner 缺少装载卷身份"));
            }
            if let Some(mount) = record.recall_mount
                && (mount.volume.is_nil() || mount.identity.is_some_and(|id| id.is_nil())
                    || matches!(record.phase,Phase::Reading{volume}|Phase::Inspecting{volume}|Phase::Draining{volume} if volume != mount.volume))
            {
                return Err(CatalogError::Corrupt("驱动器原召回装载记录与占用卷不符"));
            }
            Ok(record)
        })
        .transpose()
}

// The task is terminal, but its original cartridge still needs verification.
pub(super) async fn end_inspection_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    drive: &str,
    volume: Uuid,
) -> Result<()> {
    let key = owner_key(ns, serial, drive);
    if let Some(mut record) = current(tr, &key).await?
        && let Phase::Inspecting { volume: original } = record.phase
    {
        if original != volume {
            return Err(CatalogError::OwnerFenced);
        }
        record.phase = Phase::Reading { volume };
        record.identity_wait = true;
        store(tr, &key, record)?;
    }
    Ok(())
}

pub(super) fn store(tr: &Transaction, key: &[u8], mut record: Record) -> Result<()> {
    if let Phase::Reading { volume } = record.phase {
        // A new loaded owner cannot inherit a previous unload.
        super::unload::invalidate(tr, volume);
    }
    if record.phase == Phase::Idle {
        record.recall_mount = None;
        record.identity_wait = false;
    }
    store_record(tr, key, record)
}

fn store_record(tr: &Transaction, key: &[u8], record: Record) -> Result<()> {
    let bytes = serde_json::to_vec(&record)
        .map_err(|_| CatalogError::Invalid("驱动器 owner 记录无法编码"))?;
    tr.set(key, &bytes);
    Ok(())
}

#[cfg(test)]
#[test]
fn interrupted_fence_requires_exclusive_holder_from_the_interrupted_node() {
    let prior = DeviceClaim { node: 1, round: 10 };
    let interrupted = DeviceClaim { node: 2, round: 20 };
    let successor = DeviceClaim { node: 3, round: 30 };
    let report = |claim: DeviceClaim| PrStatus {
        generation: 1,
        keys: vec![claim.reservation().0],
        holder: Some((claim.reservation().0, PR_TYPE_EXCLUSIVE_ACCESS)),
    };
    assert_eq!(
        confirmed_interrupted_holder(successor, interrupted, &report(interrupted)).unwrap(),
        interrupted
    );
    let mut extra = report(interrupted);
    extra.keys.push(prior.reservation().0);
    let empty = PrStatus {
        generation: 1,
        keys: Vec::new(),
        holder: None,
    };
    for observed in [report(prior), extra, empty] {
        assert!(confirmed_interrupted_holder(successor, interrupted, &observed).is_err());
    }
    let same_node = DeviceClaim { node: 2, round: 30 };
    assert!(confirmed_interrupted_holder(same_node, interrupted, &report(interrupted)).is_err());
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn legacy_fencing_without_dispatch_marker_cannot_reuse_only_the_prior_holder() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let ns = Uuid::new_v4();
    let serial = format!("OLD-FENCE-{ns}");
    let drive = format!("DRV-{ns}");
    let route = catalog
        .onboard_test_library_with_drives(&serial, ns, &[&drive])
        .await
        .unwrap();
    let prior = DeviceClaim { node: 1, round: 10 };
    let interrupted = DeviceClaim { node: 2, round: 20 };
    let successor = DeviceClaim { node: 3, round: 30 };
    let tr = catalog.db.create_trx().unwrap();
    store(
        &tr,
        &owner_key(ns, &serial, &drive),
        Record {
            claim: interrupted,
            phase: Phase::Fencing {
                prior: Some(prior),
                prior_volume: None,
                prior_unassigned: false,
            },
            identity_wait: false,
            recall_mount: None,
            densities: 0,
            write_densities: 0,
            write_after_unix_ms: None,
        },
    )
    .unwrap();
    tr.commit().await.unwrap();
    let observed = |claim: DeviceClaim| PrStatus {
        generation: 1,
        keys: vec![claim.reservation().0],
        holder: Some((claim.reservation().0, PR_TYPE_EXCLUSIVE_ACCESS)),
    };
    assert!(matches!(
        catalog
            .begin_drive_read_fence(&serial, route, &drive, successor, &observed(prior))
            .await,
        Err(error) if matches!(error.domain(), CatalogError::OwnerFenced)
    ));
    assert!(matches!(catalog.begin_drive_read_fence(
        &serial, route, &drive, successor, &observed(interrupted),
    ).await.unwrap(), DeviceFencePlan::Existing(Some(holder)) if holder == interrupted));
}

pub(super) async fn read_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    control::validate_physical_serial(serial)?;
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    require_readable_at(tr, ns, serial).await?;
    Ok(ns)
}

pub(super) async fn require_readable_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
    require_inflight_at(tr, ns, serial).await?;
    control::management::moves::require_readable_at(tr, ns, serial).await
}

pub(super) async fn drive_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    let ns = inflight_namespace(tr, serial, route).await?;
    control::management::moves::require_drive_readable_at(tr, ns, serial).await?;
    Ok(ns)
}

pub(crate) struct ReadFence {
    pub(crate) mount: Option<RecallMount>,
    pub(crate) prior_volume: Option<Uuid>,
    pub(crate) reclaim: bool,
    pub(crate) paused: bool,
    pub(crate) returning_source: bool,
    pub(crate) may_retain_unassigned: bool,
}

fn reclaim_owner(original: Record, volume: Uuid, verified_pause: Option<Uuid>) -> Result<Record> {
    if !matches!(
        original.phase,
        Phase::Fencing { .. } | Phase::Draining { .. }
    ) || original
        .loaded_volume()
        .is_some_and(|prior| prior != volume)
        || (original.identity_wait
            && (verified_pause != Some(volume) || original.loaded_volume() != Some(volume)))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(Record {
        phase: Phase::Draining { volume },
        identity_wait: false,
        ..original
    })
}

#[test]
fn paused_reclaim_takeover_requires_bound_label_before_draining() {
    let volume = Uuid::new_v4();
    let other = Uuid::new_v4();
    let original = Record {
        claim: DeviceClaim { node: 2, round: 42 },
        phase: Phase::Fencing {
            prior: Some(DeviceClaim { node: 1, round: 41 }),
            prior_volume: Some(volume),
            prior_unassigned: false,
        },
        densities: 1,
        write_densities: 1,
        write_after_unix_ms: None,
        recall_mount: Some(RecallMount {
            volume,
            address: 12,
            identity: Some(Uuid::new_v4()),
        }),
        identity_wait: true,
    };
    assert!(reclaim_owner(original, volume, None).is_err());
    assert!(reclaim_owner(original, volume, Some(other)).is_err());
    assert!(reclaim_owner(original, other, Some(other)).is_err());
    let recovered = reclaim_owner(original, volume, Some(volume)).unwrap();
    assert!(!recovered.identity_wait);
    assert_eq!(recovered.phase, Phase::Draining { volume });
    assert_eq!(recovered.recall_mount, original.recall_mount);
    assert_eq!(reclaim_owner(recovered, volume, None).unwrap(), recovered);
}

async fn fencing_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    drive: &str,
) -> Result<Uuid> {
    let ns = inflight_namespace(tr, serial, route).await?;
    if control::reclaim::drive_pair::reserved_volume_at(tr, ns, serial, drive)
        .await?
        .is_none()
    {
        control::management::moves::require_drive_readable_at(tr, ns, serial).await?;
    }
    Ok(ns)
}

async fn inflight_namespace(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
) -> Result<Uuid> {
    control::validate_physical_serial(serial)?;
    let ns = routing::require_expected_active_namespace(tr, serial, Some(route)).await?;
    require_inflight_at(tr, ns, serial).await?;
    Ok(ns)
}

async fn require_inflight_at(tr: &Transaction, ns: Uuid, serial: &str) -> Result<()> {
    if !control::management::handoff::drive::allow_inflight(tr, ns, serial).await? {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_read_role(tr: &Transaction, ns: Uuid, drive: &str) -> Result<()> {
    let policy = control::management::extensions::settings(tr, ns, drive).await?;
    require_read_role_policy(&policy)
}

pub(super) fn require_read_role_policy(policy: &serde_json::Value) -> Result<()> {
    if policy["enabled"] != true
        || !policy["role"]
            .as_str()
            .is_some_and(|role| role.contains('r'))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(super) async fn require_volume(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: &DriveReadOwner,
) -> Result<()> {
    let (role, placement) = tokio::join!(
        require_read_role(tr, ns, &owner.drive),
        require_volume_placement(tr, ns, serial, owner),
    );
    role?;
    placement
}

// The caller still checks the drive's read policy, but can reuse a policy
// it has already fetched in this same transaction for another role check.
pub(super) async fn require_volume_placement(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    owner: &DriveReadOwner,
) -> Result<()> {
    let placement = control::verified_placement(tr, owner.volume)
        .await?
        .ok_or(CatalogError::Incomplete)?;
    if placement.namespace != ns || placement.library_serial != serial {
        return Err(CatalogError::Invalid("驱动器装载卷不属于当前带库"));
    }
    require_pool_read_drive_at(tr, ns, serial, placement.pool_id, &owner.drive).await
}

pub(super) async fn require_pool_read_drive_at(
    tr: &Transaction,
    ns: Uuid,
    serial: &str,
    pool: Uuid,
    drive: &str,
) -> Result<()> {
    if control::logical_libraries::pool_resources_at(tr, ns, serial, pool)
        .await?
        .is_some_and(|resources| !resources.drives.iter().any(|member| member == drive))
    {
        return Err(CatalogError::OwnerFenced);
    }
    Ok(())
}

pub(in crate::managed_catalog) async fn require_at(
    tr: &Transaction,
    serial: &str,
    route: ActiveLibraryRoute,
    owner: &DriveReadOwner,
) -> Result<Uuid> {
    let ns = drive_namespace(tr, serial, route).await?;
    let key = owner_key(ns, serial, &owner.drive);
    if !current(tr, &key).await?.is_some_and(|r| {
        r.claim == owner.claim
            && !r.identity_wait
            && r.phase
                == Phase::Reading {
                    volume: owner.volume,
                }
    }) {
        return Err(CatalogError::OwnerFenced);
    }
    require_volume(tr, ns, serial, owner).await?;
    write_isolation::require_drive_at(tr, owner).await?;
    write_isolation::require_volume_at(tr, owner.volume).await?;
    Ok(ns)
}

impl ManagedCatalog {
    pub(crate) async fn predecessor_nexus(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        prior: DeviceClaim,
    ) -> Result<Option<FcPrNexus>> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = predecessor_path_key(ns, serial, device);
                        if let Some(raw) = tr.get(&key, false).await? {
                            let (saved, path): (DeviceClaim, FcPrNexus) =
                                serde_json::from_slice(&raw)
                                    .map_err(|_| CatalogError::Corrupt("设备前驱路径损坏"))?;
                            if saved == prior {
                                return Ok(Some(path));
                            }
                        }
                        if device == serial
                            && let Some(raw) = tr
                                .get(&onboard_changer_pr_receipt_key(ns, serial), false)
                                .await?
                        {
                            let (saved, path): (DeviceClaim, FcPrNexus) =
                                serde_json::from_slice(&raw)
                                    .map_err(|_| CatalogError::Corrupt("机械手预留回执损坏"))?;
                            if saved == prior {
                                return Ok(Some(path));
                            }
                        }
                        Ok(None)
                    }
                    .await,
                )
            })
            .await?
    }
    /// Retain positive read-back of the FC nexus that performed an ordinary
    /// or quiesced fencing sequence before the pending changer becomes ready.
    pub(crate) async fn remember_onboard_changer_pr(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        claim: DeviceClaim,
        nexus: FcPrNexus,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let record = library_registry::pending_onboard_at(&tr, serial)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let port = format!("0x{:016x}", nexus.target);
                        if record.changer_target_port.as_deref() != Some(port.as_str())
                            || recall::changer_fencing_at(&tr, ns, serial).await? != Some(claim)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        library_registry::require_onboard_changer_round_at(&tr, serial, claim)
                            .await?;
                        tr.set(
                            &onboard_changer_pr_receipt_key(ns, serial),
                            &serde_json::to_vec(&(claim, nexus)).unwrap(),
                        );
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn update_quiesced_rekey_target(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        prior: DeviceClaim,
        claim: DeviceClaim,
        issue: Uuid,
        dispatch: bool,
        path: Option<FcPrNexus>,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = quiesced_device_key(ns, serial, device);
                        let mut saved = load_quiesced_device(&tr, &key)
                            .await?
                            .filter(|saved| saved.prior == prior && prior.node == claim.node)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if dispatch {
                            if device == serial {
                                library_registry::require_onboard_changer_round_at(&tr, serial, claim).await?;
                            }
                            library_registry::require_device_onboard_advance_at(&tr, serial, device).await?;
                            let allowed = if serial == device {
                                recall::changer_fencing_at(&tr, ns, serial).await? == Some(claim)
                            } else {
                                current(&tr, &owner_key(ns, serial, device))
                                    .await?
                                    .is_some_and(|record| {
                                        record.claim == claim
                                            && matches!(record.phase, Phase::Fencing { prior: Some(saved), .. } if saved == prior)
                                    })
                            };
                            if !allowed {
                                return Err(CatalogError::OwnerFenced);
                            }
                            if saved.target_issues.contains(&(claim, issue)) {
                                if saved.target_paths.iter().find(|(id,_)|*id==issue).map(|(_,p)|*p)!=path{return Err(CatalogError::OwnerFenced);}
                                return Ok(());
                            }
                            if saved.targets.contains(&claim) {
                                return Err(CatalogError::OwnerFenced);
                            }
                            if saved.targets.len() >= 64 {
                                return Err(CatalogError::Invalid(
                                    "同节点 PR 换键多次结果未确认，需要核验原设备状态",
                                ));
                            }
                            saved.targets.push(claim);
                            saved.target_issues.push((claim, issue));
                            if let Some(p)=path{saved.target_paths.push((issue,p));}
                        } else if saved.target_issues.contains(&(claim, issue)) {
                            saved.target_paths.retain(|(id,_)|*id!=issue);
                            saved.targets.retain(|&target| target != claim);
                            saved.target_issues.retain(|&saved| saved != (claim, issue));
                        } else if saved.targets.contains(&claim) {
                            return Err(CatalogError::OwnerFenced);
                        } else {
                            return Ok(());
                        }
                        tr.set(&key, &serde_json::to_vec(&saved).unwrap());
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn update_ordinary_device_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
        issue: Uuid,
        dispatch: bool,
        path: Option<FcPrNexus>,
    ) -> Result<()> {
        self.update_ordinary_stage(serial, route, device, claim, issue, dispatch, path, None)
            .await
    }

    pub(crate) async fn update_ordinary_stage(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
        issue: Uuid,
        dispatch: bool,
        path: Option<FcPrNexus>,
        registered: Option<bool>,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = ordinary_fence_key(ns, serial, device);
                        let mut attempt = ordinary_fence_at(&tr, &key)
                            .await?
                            .filter(|attempt| attempt.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if dispatch {
                            if device == serial {
                                library_registry::require_onboard_changer_round_at(
                                    &tr, serial, claim,
                                )
                                .await?;
                            }
                            library_registry::require_device_onboard_advance_at(
                                &tr, serial, device,
                            )
                            .await?;
                            let fencing = if device == serial {
                                recall::changer_fencing_at(&tr, ns, serial).await? == Some(claim)
                            } else {
                                current(&tr, &owner_key(ns, serial, device))
                                    .await?
                                    .is_some_and(|record| {
                                        record.claim == claim
                                            && matches!(record.phase, Phase::Fencing { .. })
                                    })
                            };
                            if !fencing {
                                return Err(CatalogError::OwnerFenced);
                            }
                        }
                        if let Some(registered) = registered {
                            if attempt.issue != Some(issue) || attempt.path != path {
                                return Err(CatalogError::OwnerFenced);
                            }
                            attempt.registered = registered;
                            tr.set(&key, &serde_json::to_vec(&attempt).unwrap());
                            return Ok(());
                        }
                        match (dispatch, attempt.issue) {
                            (true, Some(saved)) if saved == issue && attempt.path == path => {
                                return Ok(());
                            }
                            (false, None) => return Ok(()),
                            (true, None) => {
                                attempt.issue = Some(issue);
                                attempt.path = path;
                            }
                            (false, Some(saved)) if saved == issue => {
                                attempt.issue = None;
                                attempt.path = None;
                            }
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        tr.set(&key, &serde_json::to_vec(&attempt).unwrap());
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn update_initial_registration(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
        issue: Uuid,
        update: InitialRegistrationUpdate,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = initial_fence_key(ns, serial, device);
                        let raw = tr
                            .get(&key, false)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let mut attempts = decode_initial_attempts(&raw)?;
                        let attempt = attempts
                            .last_mut()
                            .filter(|attempt| attempt.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if matches!(
                            update,
                            InitialRegistrationUpdate::Issue
                                | InitialRegistrationUpdate::IssueFrom(_)
                        ) {
                            if device == serial {
                                library_registry::require_onboard_changer_round_at(
                                    &tr, serial, claim,
                                )
                                .await?;
                            }
                            library_registry::require_device_onboard_advance_at(
                                &tr, serial, device,
                            )
                            .await?;
                        }
                        match update {
                            InitialRegistrationUpdate::Issue
                            | InitialRegistrationUpdate::IssueFrom(_)
                                if attempt.not_issued && attempt.issue != Some(issue) =>
                            {
                                attempt.not_issued = false;
                                attempt.issue = Some(issue);
                                attempt.non_fc = matches!(update, InitialRegistrationUpdate::Issue);
                                attempt.nexus = match update {
                                    InitialRegistrationUpdate::IssueFrom(nexus) => Some(nexus),
                                    _ => None,
                                };
                            }
                            InitialRegistrationUpdate::Issue
                            | InitialRegistrationUpdate::IssueFrom(_)
                                if attempt.issue == Some(issue) && attempt.unresolved() =>
                            {
                                // The same call may have committed before losing its FDB reply.
                                return Ok(());
                            }
                            InitialRegistrationUpdate::Confirm
                                if attempt.issue == Some(issue) && !attempt.not_issued =>
                            {
                                attempt.registered = true;
                                if attempt.confirmed_non_fc() {
                                    // A successful conditional REGISTER replaced this node's old key.
                                    for old in attempts.iter_mut().rev().skip(1) {
                                        if old.claim.node == claim.node && old.confirmed_non_fc() {
                                            old.registered = false;
                                            old.retired = true;
                                        }
                                    }
                                }
                            }
                            InitialRegistrationUpdate::Reject
                                if attempt.issue == Some(issue) && !attempt.registered =>
                            {
                                attempt.not_issued = true;
                            }
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        tr.set(&key, &encode_initial_attempts(attempts));
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn initial_pr_needs_reconciliation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
    ) -> Result<bool> {
        Ok(self
            .initial_pr_journal_state(serial, route, device)
            .await?
            .unwrap_or(false))
    }

    /// None for ordinary fencing with no initial journal. Otherwise reports
    /// whether the original dispatch must be reconciled before admitting a fence.
    pub(crate) async fn initial_pr_journal_state(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
    ) -> Result<Option<bool>> {
        let tr = self.db.create_trx()?;
        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
        let Some(raw) = tr
            .get(&initial_fence_key(ns, serial, device), false)
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(
            decode_initial_attempts(&raw)?
                .iter()
                .any(InitialFenceAttempt::unresolved),
        ))
    }

    /// Record positive read-back only. In particular, a paused library may
    /// settle this journal, but the transaction cannot acquire a new claim.
    pub(crate) async fn reconcile_initial_pr(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        reader: DeviceClaim,
        observed: &PrRegistrationEvidence,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = initial_fence_key(ns, serial, device);
                        let Some(raw) = tr.get(&key, false).await? else {
                            return Ok(());
                        };
                        let mut attempts = decode_initial_attempts(&raw)?;
                        let attempt = attempts
                            .last_mut()
                            .filter(|attempt| attempt.claim.round <= reader.round)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if !attempt.unresolved()
                            || !observed.confirms(attempt.claim.reservation().0, attempt.nexus)
                        {
                            return Ok(());
                        }
                        if let Some((_, mutation)) = attempt.mutation {
                            if !mutation.confirmed(attempt.claim.reservation().0, &observed.status)
                            {
                                return Ok(());
                            }
                            attempt.mutation = None;
                            retire_preempted_registration(&mut attempts, mutation);
                        } else if attempt.issue.is_some() {
                            attempt.registered = true;
                        } else {
                            return Ok(());
                        }
                        initial_fence_predecessor(&attempts, &observed.status)?;
                        tr.set(&key, &encode_initial_attempts(attempts));
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn update_initial_pr_mutation(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
        issue: Uuid,
        mutation: Option<(InitialPrMutation, Option<&PrRegistrationEvidence>)>,
        observed: Option<&PrStatus>,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        let key = initial_fence_key(ns, serial, device);
                        let raw = tr
                            .get(&key, false)
                            .await?
                            .ok_or(CatalogError::OwnerFenced)?;
                        let mut attempts = decode_initial_attempts(&raw)?;
                        if let Some((step, evidence)) = mutation {
                            let observed = observed.ok_or(CatalogError::Incomplete)?;
                            initial_fence_predecessor(&attempts, observed)?;
                            if matches!(step, InitialPrMutation::Preempt { .. }) {
                                if evidence.is_none() {
                                    require_initial_target_scope(&attempts, None, observed)?;
                                }
                                for old in &attempts {
                                    let key = old.claim.reservation().0;
                                    if evidence.is_none() && old.confirmed_non_fc() {
                                        continue;
                                    }
                                    if observed.keys.contains(&key)
                                        && !evidence.is_some_and(|proof| {
                                            if old.previous_target {
                                                proof.observes_registration(key, old.nexus)
                                            } else {
                                                proof.confirms(key, old.nexus)
                                            }
                                        })
                                    {
                                        return Err(CatalogError::OnboardFenceUnconfirmed);
                                    }
                                }
                            }
                        }
                        let attempt = attempts
                            .last_mut()
                            .filter(|attempt| attempt.claim == claim && attempt.registered)
                            .ok_or(CatalogError::OwnerFenced)?;
                        if mutation.is_some() {
                            if device == serial {
                                library_registry::require_onboard_changer_round_at(
                                    &tr, serial, claim,
                                )
                                .await?;
                            }
                            library_registry::require_device_onboard_advance_at(
                                &tr, serial, device,
                            )
                            .await?;
                        }
                        match (mutation, attempt.mutation) {
                            (Some((mutation, _)), None) => {
                                attempt.mutation = Some((issue, mutation));
                            }
                            (Some((mutation, _)), Some(saved)) if saved == (issue, mutation) => {
                                return Ok(());
                            }
                            (None, Some((saved, completed))) if saved == issue => {
                                attempt.mutation = None;
                                if let Some(observed) = observed {
                                    if !completed.confirmed(claim.reservation().0, observed) {
                                        return Err(CatalogError::OnboardFenceUnconfirmed);
                                    }
                                    retire_preempted_registration(&mut attempts, completed);
                                    initial_fence_predecessor(&attempts, observed)?;
                                }
                            }
                            (None, None) => return Ok(()),
                            _ => return Err(CatalogError::OwnerFenced),
                        }
                        tr.set(&key, &encode_initial_attempts(attempts));
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    /// Admit recovery CDBs after the worker's read-only PR check succeeds.
    pub(crate) async fn begin_drive_read_recovery(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<ReadFence> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = fencing_namespace(&tr, serial, route, drive).await?;
                        // Conflict with Preparing before retiring the initial PR evidence.
                        library_registry::require_device_onboard_advance_at(&tr, serial, drive)
                            .await?;
                        require_read_role(&tr, ns, drive).await?;
                        let record = current(&tr, &owner_key(ns, serial, drive))
                            .await?
                            .filter(|record| {
                                record.claim == claim
                                    && matches!(record.phase, Phase::Fencing { .. })
                            })
                            .ok_or(CatalogError::OwnerFenced)?;
                        // Losing the local worker may also lose its last pause publication.
                        let reclaim = control::reclaim::drive_pair::reserved_volume_at(
                            &tr, ns, serial, drive,
                        )
                        .await?
                        .is_some();
                        let returning_source = reclaim
                            && !record.identity_wait
                            && record.recall_mount.is_some_and(|m| m.identity.is_some())
                            && control::reclaim::drive_pair::returning_source_at(
                                &tr, ns, serial, route, drive,
                            )
                            .await?;
                        let Phase::Fencing {
                            prior,
                            prior_unassigned,
                            ..
                        } = record.phase
                        else {
                            return Err(CatalogError::OwnerFenced);
                        };
                        finish_device_fence(&tr, ns, serial, drive, claim, prior).await?;
                        Ok(ReadFence {
                            mount: record.recall_mount,
                            prior_volume: record.loaded_volume(),
                            reclaim,
                            paused: record.identity_wait,
                            returning_source,
                            may_retain_unassigned: prior_unassigned
                                || library_registry::pending_onboard_at(&tr, serial)
                                    .await?
                                    .is_some_and(|onboard| onboard.namespace == ns),
                        })
                    }
                    .await,
                )
            })
            .await?
    }

    /// The exclusive local worker has stopped issuing device commands and
    /// verified the original PR. A later round may rekey that same nexus.
    pub(crate) async fn record_quiesced_device(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        device: &str,
        claim: DeviceClaim,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = routing::require_drive_ha_namespace(&tr, serial, route).await?;
                        if serial == device {
                            if recall::inventory_changer_at(&tr, ns, serial).await? != Some(claim) {
                                return Err(CatalogError::OwnerFenced);
                            }
                        } else {
                            if recall::require_drive_fence_available(&tr, ns, serial, device)
                                .await?
                                .is_some()
                            {
                                return Err(CatalogError::OwnerFenced);
                            }
                            let owner = current(&tr, &owner_key(ns, serial, device)).await?;
                            if !owner.is_some_and(|owner| {
                                owner.claim == claim
                                    && matches!(
                                        owner.phase,
                                        Phase::Idle
                                            | Phase::Reading { .. }
                                            | Phase::UnassignedLoaded
                                    )
                            }) {
                                return Err(CatalogError::OwnerFenced);
                            }
                        }
                        tr.set(
                            &quiesced_device_key(ns, serial, device),
                            &serde_json::to_vec(&QuiescedDevice {
                                target_paths: vec![],
                                prior: claim,
                                targets: Vec::new(),
                                target_issues: Vec::new(),
                            })
                            .unwrap(),
                        );
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn begin_drive_read_fence(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        observed: &PrStatus,
    ) -> Result<DeviceFencePlan> {
        self.begin_drive_read_fence_on_target(serial, route, drive, claim, observed, None)
            .await
    }

    pub(crate) async fn begin_drive_read_fence_on_target(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        observed: &PrStatus,
        scope: Option<FcPrNexus>,
    ) -> Result<DeviceFencePlan> {
        control::validate_physical_serial(drive)?;
        claim.validate()?;
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = fencing_namespace(&tr, serial, route, drive).await?;
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        require_read_role(&tr, ns, drive).await?;
                        library_registry::require_device_onboard_advance_at(&tr, serial, drive).await?;
                        let key = owner_key(ns, serial, drive);
                        let previous = current(&tr, &key).await?;
                        if let Some(Record { claim: saved, phase: Phase::Fencing { prior, .. }, .. }) = previous
                            && saved == claim
                        {
                            return existing_fence_plan(
                                &tr, ns, serial, drive, claim, prior, observed, scope,
                            ).await;
                        }
                        let rejected = recall::require_drive_fence_available(&tr, ns, serial, drive).await?;
                        let plan = match previous {
                            Some(saved) if saved.claim.round >= claim.round => {
                                return Err(CatalogError::OwnerFenced);
                            }
                            Some(Record {
                                claim: interrupted,
                                phase: Phase::Fencing { prior, .. },
                                ..
                            }) => resume_interrupted_fence(
                                &tr, ns, serial, drive, claim, interrupted, prior, observed, scope,
                            ).await?,
                            Some(Record {
                                claim: saved,
                                phase: Phase::Reading { .. } | Phase::Inspecting { .. } | Phase::Idle | Phase::UnassignedLoaded,
                                ..
                            }) => {
                                let prior = if saved.node == claim.node {
                                    admit_quiesced_rekey(
                                        &tr, ns, serial, drive, saved, claim, observed,
                                    ).await?
                                } else {
                                    saved
                                };
                                DeviceFencePlan::Existing(Some(prior))
                            }
                            None => admit_initial_fence(&tr, ns, serial, drive, claim, observed).await?,
                            Some(record) => {
                                if record.claim.node == claim.node
                                    || !matches!(record.phase,Phase::Draining{volume} if rejected==Some((record.claim,volume)))
                                        && !control::management::moves::require_move_drive_record(
                                        &tr, ns, serial, drive, record,
                                    )
                                    .await?
                                        && !control::native_device::recoverable_unassign_record(
                                            &tr, ns, serial, route, drive, record,
                                        )
                                        .await?
                                        && !matches!(record.phase, Phase::Draining { volume } if
                                            control::tape_import::load::eviction::draining_volume_at(&tr, serial, route, drive).await? == Some(volume))
                                        && !matches!(record.phase, Phase::Draining { volume } if
                                            control::reclaim::drive_pair::reserved_volume_at(&tr, ns, serial, drive).await? == Some(volume))
                                {
                                    return Err(CatalogError::OwnerFenced);
                                }
                                DeviceFencePlan::Existing(Some(record.claim))
                            }
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                claim,
                                phase: Phase::Fencing {
                                    prior: plan.prior(),
                                    prior_volume: previous.and_then(Record::loaded_volume),
                                    prior_unassigned: previous.is_some_and(|record| matches!(
                                        record.phase, Phase::UnassignedLoaded | Phase::Fencing { prior_unassigned: true, .. }
                                    )),
                                },
                                densities: 0,
                                write_densities: 0,
                                write_after_unix_ms: None,
                                identity_wait: previous.is_some_and(|r|r.identity_wait),
                                recall_mount: previous.and_then(|r| r.recall_mount),
                            },
                        )?;
                        track_ordinary_fence(&tr, ns, serial, drive, claim, &plan);
                        Ok(plan)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn recover_reclaim_drive(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
        verified_pause: Option<Uuid>,
        densities: (u16, u16),
    ) -> Result<bool> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        let Some(volume) = control::reclaim::drive_pair::reserved_volume_at(
                            &tr, ns, serial, drive,
                        )
                        .await?
                        else {
                            return Ok(false);
                        };
                        control::management::handoff::drive::require_unsealed(&tr, ns, serial)
                            .await?;
                        let key = owner_key(ns, serial, drive);
                        let original = current(&tr, &key)
                            .await?
                            .filter(|owner| owner.claim == claim)
                            .ok_or(CatalogError::OwnerFenced)?;
                        let recovered = reclaim_owner(original, volume, verified_pause)?;
                        store(
                            &tr,
                            &key,
                            Record {
                                densities: densities.0,
                                write_densities: densities.1,
                                ..recovered
                            },
                        )?;
                        Ok(true)
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn confirm_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        densities: (u16, u16),
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = drive_namespace(&tr, serial, route).await?;
                        require_volume(&tr, ns, serial, owner).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        if record.claim != owner.claim {
                            return Err(CatalogError::OwnerFenced);
                        }
                        let phase = Phase::Reading {
                            volume: owner.volume,
                        };
                        if record.phase == phase {
                            return Ok(());
                        }
                        if !matches!(record.phase, Phase::Fencing { .. }) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if record
                            .loaded_volume()
                            .is_some_and(|prior| prior != owner.volume)
                        {
                            return Err(CatalogError::OwnerFenced);
                        }
                        // Publish Reading and retire the original refusal atomically.
                        Self::clear_rejection_at(&tr, ns, serial, owner, record).await?;
                        let record = Record {
                            identity_wait: false,
                            ..record
                        };
                        store(
                            &tr,
                            &key,
                            Record {
                                phase,
                                densities: densities.0,
                                write_densities: densities.1,
                                ..record
                            },
                        )?;
                        Ok(())
                    }
                    .await,
                )
            })
            .await?
    }

    pub(crate) async fn maintenance_mount(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<RecallMount>> {
        let tr = self.db.create_trx()?;
        let ns = inflight_namespace(&tr, serial, route).await?;
        let record = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|r| r.claim == claim)
            .ok_or(CatalogError::OwnerFenced)?;
        Ok(record.recall_mount)
    }

    pub(crate) async fn current_recall_mount(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<Option<RecallMount>> {
        let tr = self.db.create_trx()?;
        let ns = inflight_namespace(&tr, serial, route).await?;
        let record = current(&tr, &owner_key(ns, serial, &owner.drive))
            .await?
            .filter(|r| {
                r.claim == owner.claim
                    && r.phase
                        == Phase::Reading {
                            volume: owner.volume,
                        }
            })
            .ok_or(CatalogError::OwnerFenced)?;
        // Only the paused worker verifying this exact layout binding may
        // inspect its mount while the reclaim lane is held.
        if !record.identity_wait
            || control::reclaim::drive_pair::reserved_volume_at(&tr, ns, serial, &owner.drive)
                .await?
                != Some(owner.volume)
        {
            control::management::moves::require_drive_readable_at(&tr, ns, serial).await?;
        }
        Ok(record.recall_mount)
    }

    pub(crate) async fn recovering_read_mount(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
        claim: DeviceClaim,
    ) -> Result<Option<(DriveReadOwner, Option<RecallMount>, bool)>> {
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        let Some(record) = current(&tr, &owner_key(ns, serial, drive))
            .await?
            .filter(|r| r.claim == claim)
        else {
            return Ok(None);
        };
        let Phase::Reading { volume } = record.phase else {
            return Ok(None);
        };
        Ok(Some((
            DriveReadOwner {
                volume,
                drive: drive.into(),
                claim,
            },
            record.recall_mount,
            record.identity_wait,
        )))
    }

    pub(crate) async fn active_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<Option<DriveReadOwner>> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        Self::active_drive_read_owner_at(&tr, ns, serial, drive).await
    }

    /// Observe a bounded window of drive candidates in one read version.
    /// Results preserve the candidate order, including absent owners.
    pub(crate) async fn loaded_read_owners(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drives: &[&str],
    ) -> Result<Vec<Option<DriveReadOwner>>> {
        if drives.is_empty() {
            return Ok(Vec::new());
        }
        for drive in drives {
            control::validate_physical_serial(drive)?;
        }
        let tr = self.db.create_trx()?;
        let ns = read_namespace(&tr, serial, route).await?;
        Self::loaded_read_owners_at(&tr, ns, serial, drives).await
    }

    pub(super) async fn loaded_read_owners_at(
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        drives: &[&str],
    ) -> Result<Vec<Option<DriveReadOwner>>> {
        let mut owners = Vec::with_capacity(drives.len());
        for group in drives.chunks(8) {
            for owner in futures_util::future::join_all(
                group
                    .iter()
                    .map(|drive| Self::active_drive_read_owner_at(tr, ns, serial, drive)),
            )
            .await
            {
                owners.push(owner?);
            }
        }
        Ok(owners)
    }

    async fn active_drive_read_owner_at(
        tr: &Transaction,
        ns: Uuid,
        serial: &str,
        drive: &str,
    ) -> Result<Option<DriveReadOwner>> {
        let record = current(tr, &owner_key(ns, serial, drive)).await?;
        if let Some(record) = record {
            if !write_isolation::drive_eligible_at(tr, drive, record.claim.node).await? {
                return Ok(None);
            }
            if let Some(volume) = record.loaded_volume()
                && !write_isolation::volume_eligible_at(tr, volume).await?
            {
                return Ok(None);
            }
        }
        Ok(record.and_then(|record| match record.phase {
            Phase::Reading { volume } if !record.identity_wait => Some(DriveReadOwner {
                drive: drive.into(),
                claim: record.claim,
                volume,
            }),
            _ => None,
        }))
    }

    // Inspection must remain possible while a mechanical gate prevents new
    // work. The owner, pause and recall come from the same read version.
    pub(crate) async fn drive_read_status(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        drive: &str,
    ) -> Result<DriveStatus> {
        control::validate_physical_serial(drive)?;
        let tr = self.db.create_trx()?;
        let ns = inflight_namespace(&tr, serial, route).await?;
        let record = current(&tr, &owner_key(ns, serial, drive)).await?;
        let owner = record.and_then(|r| match r.phase {
            Phase::Reading { volume } | Phase::Draining { volume }
                if r.identity_wait || matches!(r.phase, Phase::Reading { .. }) =>
            {
                Some(DriveReadOwner {
                    drive: drive.into(),
                    claim: r.claim,
                    volume,
                })
            }
            _ => None,
        });
        let idle = record.filter(|r| r.phase == Phase::Idle).map(|r| r.claim);
        let paused = record.is_some_and(|r| r.identity_wait);
        let recall = recall::pending(&tr, ns, serial)
            .await?
            .filter(|r| r.phase.plan().is_some_and(|p| p.drive == drive));
        Ok(DriveStatus {
            owner,
            idle,
            paused,
            recall,
        })
    }

    pub(crate) async fn set_drive_identity_wait(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
        expected: Option<RecallMount>,
        paused: bool,
    ) -> Result<()> {
        self.db
            .run(|tr, _| async move {
                requests::retry_result(
                    async {
                        let ns = inflight_namespace(&tr, serial, route).await?;
                        let key = owner_key(ns, serial, &owner.drive);
                        let mut record = current(&tr, &key).await?.ok_or(CatalogError::OwnerFenced)?;
                        let same_volume = matches!(record.phase,
                            Phase::Reading {volume} | Phase::Draining {volume} if volume == owner.volume
                        );
                        if record.claim != owner.claim || !same_volume || (!paused && record.recall_mount != expected) {
                            return Err(CatalogError::OwnerFenced);
                        }
                        if record.identity_wait != paused {
                            // This changes only the pause bit on the original
                            // claim and mount. No new loaded owner is admitted.
                            record.identity_wait = paused;
                            store_record(&tr, &key, record)?;
                        }
                        Ok(())
                    }.await,
                )
            })
            .await?
    }

    pub(crate) async fn require_drive_read_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        owner: &DriveReadOwner,
    ) -> Result<()> {
        let tr = self.db.create_trx()?;
        require_at(&tr, serial, route, owner).await.map(|_| ())
    }
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn sas_confirmed_registration_survives_restart() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let ns = Uuid::new_v4();
    let serial = format!("SAS-{ns}");
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let route = catalog.onboard_test_library(&serial, ns).await.unwrap();
    let first = DeviceClaim { node: 1, round: 10 };
    let next = DeviceClaim { node: 2, round: 20 };
    let mut observed = PrStatus {
        generation: 0,
        keys: vec![],
        holder: None,
    };
    catalog
        .begin_recall_changer(&serial, route, first, &observed)
        .await
        .unwrap();
    let issue = Uuid::new_v4();
    for update in [
        InitialRegistrationUpdate::Issue,
        InitialRegistrationUpdate::Confirm,
    ] {
        catalog
            .update_initial_registration(&serial, route, &serial, first, issue, update)
            .await
            .unwrap();
    }
    drop(catalog);
    observed.keys.push(first.reservation().0);
    let reopened = ManagedCatalog::open(Some(&cluster)).unwrap();
    let plan = reopened
        .begin_recall_changer(&serial, route, next, &observed)
        .await
        .unwrap();
    assert!(matches!(plan, DeviceFencePlan::Initial { prior: Some(old), .. } if old == first));
}

#[test]
fn sas_registration_requires_exact_typed_receipts() {
    let old = DeviceClaim { node: 1, round: 10 };
    let next = DeviceClaim { node: 2, round: 20 };
    let key = old.reservation().0;
    let mut saved = InitialFenceAttempt::new(old);
    saved.registered = true;
    saved.not_issued = false;
    saved.issue = Some(Uuid::new_v4());
    let status = PrStatus {
        keys: vec![key],
        generation: 1,
        holder: None,
    };
    let plan = |a, observed: &PrStatus, scope| initial_fence_plan(&[a], next, observed, scope);
    let fc = FcPrNexus {
        initiator: 0x5000000000000001,
        target: 0x500000000000005d,
        relative_target: 1,
    };
    // An older receipt with no transport evidence must not imply SAS.
    assert!(plan(saved, &status, None).is_err());
    saved.non_fc = true;
    assert!(plan(saved, &status, Some(fc)).is_err());
    assert!(plan(saved, &status, None).is_ok());
    for keys in [vec![], vec![key, key], vec![key, 42], vec![42]] {
        assert!(
            plan(
                saved,
                &PrStatus {
                    generation: 1,
                    keys,
                    holder: None
                },
                None
            )
            .is_err()
        );
    }
    for holder in [(key, 0), (42, PR_TYPE_EXCLUSIVE_ACCESS)] {
        assert!(
            plan(
                saved,
                &PrStatus {
                    generation: 1,
                    keys: vec![key],
                    holder: Some(holder)
                },
                None
            )
            .is_err()
        );
    }
    saved.non_fc = false;
    saved.nexus = Some(fc);
    assert!(plan(saved, &status, None).is_err());
    assert!(plan(saved, &status, Some(fc)).is_ok());
}

#[tokio::test]
#[ignore = "需要隔离 FDB_TEST_CLUSTER；不访问设备"]
async fn loaded_read_owners_preserve_order_and_exclude_paused_drives() {
    let cluster = std::env::var("FDB_TEST_CLUSTER").unwrap();
    let _network = unsafe { foundationdb::boot() };
    let catalog = ManagedCatalog::open(Some(&cluster)).unwrap();
    let namespace = Uuid::new_v4();
    let serial = format!("LIB-{namespace}");
    let names: Vec<_> = (0..10).map(|n| format!("DRV-{namespace}-{n}")).collect();
    let drives: Vec<_> = names.iter().map(String::as_str).collect();
    let route = catalog
        .onboard_test_library_with_drives(&serial, namespace, &drives)
        .await
        .unwrap();
    let volume = Uuid::new_v4();
    let claim = DeviceClaim { node: 1, round: 10 };
    let record = Record {
        claim,
        phase: Phase::Reading { volume },
        densities: 1,
        write_densities: 1,
        write_after_unix_ms: None,
        recall_mount: None,
        identity_wait: false,
    };
    let tr = catalog.db.create_trx().unwrap();
    store(&tr, &owner_key(namespace, &serial, drives[1]), record).unwrap();
    store(
        &tr,
        &owner_key(namespace, &serial, drives[2]),
        Record {
            identity_wait: true,
            ..record
        },
    )
    .unwrap();
    store(
        &tr,
        &owner_key(namespace, &serial, drives[3]),
        Record {
            phase: Phase::Idle,
            ..record
        },
    )
    .unwrap();
    store(&tr, &owner_key(namespace, &serial, drives[9]), record).unwrap();
    tr.commit().await.unwrap();
    let owners = catalog
        .loaded_read_owners(&serial, route, &drives)
        .await
        .unwrap();
    assert_eq!(owners.len(), drives.len());
    for (index, owner) in owners.iter().enumerate() {
        if [1, 9].contains(&index) {
            let owner = owner.as_ref().unwrap();
            assert_eq!(owner.drive, drives[index]);
            assert_eq!(owner.volume, volume);
            assert_eq!(owner.claim, claim);
        } else {
            assert!(owner.is_none());
        }
    }
    let mut stale = route;
    stale.route.namespace = Uuid::new_v4();
    assert!(
        catalog
            .loaded_read_owners(&serial, stale, &drives)
            .await
            .is_err()
    );
    assert!(
        catalog
            .loaded_read_owners(&serial, route, &[])
            .await
            .unwrap()
            .is_empty()
    );
}

#[cfg(test)]
impl ManagedCatalog {
    /// Establish a new simulator owner, like the existing original-attempt
    /// takeover fixtures, without changing any original reservation.
    pub(crate) async fn fixture_later_paged_drive_owner(
        &self,
        serial: &str,
        route: ActiveLibraryRoute,
        previous: &DriveReadOwner,
    ) -> Result<DriveReadOwner> {
        let mut owner = previous.clone();
        owner.claim.round += 1;
        let tr = self.db.create_trx()?;
        let namespace =
            routing::require_expected_active_namespace(&tr, serial, Some(route)).await?;
        store(
            &tr,
            &owner_key(namespace, serial, &owner.drive),
            Record {
                claim: owner.claim,
                phase: Phase::Reading {
                    volume: owner.volume,
                },
                densities: 1,
                write_densities: 1,
                write_after_unix_ms: None,
                recall_mount: None,
                identity_wait: false,
            },
        )?;
        tr.commit().await.map_err(foundationdb::FdbError::from)?;
        Ok(owner)
    }
}
