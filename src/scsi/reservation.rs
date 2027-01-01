//! SCSI 持久预留（PERSISTENT RESERVE IN/OUT）与设备层隔离流程。
//!
//! 用途：Raft 决定谁有资格执行，但驱动器不认识任期。新执行者用本模块对每个受管设备
//! 抢占预留并**回读确认**，此后旧执行者的介质命令由设备自己拒绝。
//!
//! 纪律（与 IBM LTFS 相反，它遇冲突会抢回）：持有者一旦看到 [`ownership_lost`] 为真的错误，
//! 必须停止，不得重新注册或抢占。抢占只发生在 [`fence`] 里，由上层在取得执行资格后调用。

use log::{info, warn};

use crate::error::{Result, TapeError};
use crate::scsi::cdb;
use crate::scsi::device::ScsiResult;
use crate::scsi::transport::ScsiTransport;

#[cfg(test)]
mod successor;
mod successor_capture;
pub use successor_capture::{CaptureOutcome, CaptureRequest, capture_b_pr_evidence};

/// Exclusive Access：非持有者的介质命令全部被拒绝（Write Exclusive 仍允许读和定位）。
pub const PR_TYPE_EXCLUSIVE_ACCESS: u8 = 0x03;

const SA_IN_READ_KEYS: u8 = 0x00;
const SA_IN_READ_RESERVATION: u8 = 0x01;
#[cfg(feature = "fdb")]
pub(crate) const SA_IN_READ_FULL_STATUS: u8 = 0x03;
pub(crate) const SA_OUT_REGISTER: u8 = 0x00;
pub(crate) const SA_OUT_RESERVE: u8 = 0x01;
const SA_OUT_RELEASE: u8 = 0x02;
const SA_OUT_PREEMPT: u8 = 0x04;
pub(crate) const SA_OUT_PREEMPT_ABORT: u8 = 0x05;
const SA_OUT_REGISTER_IGNORE: u8 = 0x06;

const PR_TIMEOUT_MS: u32 = 30_000;

/// Only complete current UNIT ATTENTION identifies a rejected PR command.
/// Deferred or short sense cannot settle a dispatched registration.
pub(crate) fn current_unit_attention(error: &TapeError) -> bool {
    matches!(error,TapeError::ScsiCommand{ status:super::sg_io::SCSI_STATUS_CHECK_CONDITION,sense_key:6,asc,ascq,sense:Some(sense) }
        if sense.current_condition()==Some((6,*asc,*ascq)))
}

fn through_unit_attention<T>(
    what: &str,
    dev: &dyn ScsiTransport,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut seen = 0;
    loop {
        match f() {
            Err(ref error @ TapeError::ScsiCommand { asc, ascq, .. })
                if seen < 8 && current_unit_attention(error) =>
            {
                seen += 1;
                info!(
                    "{}: {} 前越过 UNIT ATTENTION {:02x}/{:02x}",
                    dev.identity(),
                    what,
                    asc,
                    ascq
                );
            }
            other => return other,
        }
    }
}
/// 键的首字节。区别于 IBM LTFS 的 0x10/0x40/0x60，现场一眼能认出是谁的键。
pub const KEY_PREFIX: u8 = 0x4C;

/// 8 字节预留键：前缀 + 节点号 + 48 位执行轮次。同一节点新一轮当选得到新键，
/// 所以旧轮次、旧实例的键天然陈旧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReservationKey(pub u64);

impl ReservationKey {
    pub fn new(node: u8, round: u64) -> Self {
        Self(((KEY_PREFIX as u64) << 56) | ((node as u64) << 48) | (round & 0xFFFF_FFFF_FFFF))
    }
    pub fn node(self) -> u8 {
        (self.0 >> 48) as u8
    }
    pub fn round(self) -> u64 {
        self.0 & 0xFFFF_FFFF_FFFF
    }
    pub fn is_ours(self) -> bool {
        (self.0 >> 56) as u8 == KEY_PREFIX
    }
}

/// 设备自己报告的注册与预留现状。
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "fdb", derive(serde::Serialize, serde::Deserialize))]
pub struct PrStatus {
    pub generation: u32,
    pub keys: Vec<u64>,
    /// 持有者的键与预留类型。
    pub holder: Option<(u64, u8)>,
}

fn pr_in(dev: &dyn ScsiTransport, service_action: u8) -> Result<Vec<u8>> {
    through_unit_attention("PERSISTENT RESERVE IN", dev, || {
        pr_in_once(dev, service_action)
    })
}

fn pr_in_once(dev: &dyn ScsiTransport, service_action: u8) -> Result<Vec<u8>> {
    pr_in_with(service_action, |cdb, buf| {
        dev.execute_read(cdb, buf, PR_TIMEOUT_MS)
    })
}

fn pr_in_with(
    service_action: u8,
    read: impl FnOnce(&[u8], &mut [u8]) -> Result<ScsiResult>,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; 1024];
    let c = cdb::persistent_reserve_in(service_action, buf.len() as u16);
    let r = read(&c, &mut buf)?;
    buf.truncate(r.good_transfer(buf.len())?);
    Ok(buf)
}

fn pr_out(dev: &dyn ScsiTransport, sa: u8, pr_type: u8, key: u64, sa_key: u64) -> Result<()> {
    let mut param = [0u8; 24];
    param[0..8].copy_from_slice(&key.to_be_bytes());
    param[8..16].copy_from_slice(&sa_key.to_be_bytes());
    let c = cdb::persistent_reserve_out(sa, pr_type, param.len() as u32);
    let result = through_unit_attention("PERSISTENT RESERVE OUT", dev, || {
        dev.execute_write(&c, &param, PR_TIMEOUT_MS)
    })?;
    let actual = result.good_transfer(param.len())?;
    if actual != param.len() {
        return Err(TapeError::InvalidResponse {
            expected: param.len(),
            actual,
        });
    }
    Ok(())
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) fn fixture_cycle_registration(dev: &dyn ScsiTransport) {
    pr_out(dev, SA_OUT_REGISTER, 0, 0, 991).unwrap();
    pr_out(dev, SA_OUT_REGISTER, 0, 991, 0).unwrap();
}

/// 读注册表与预留持有者。只读，任何发起方都可以执行。
pub fn read_status(dev: &dyn ScsiTransport) -> Result<PrStatus> {
    read_status_with(|action| pr_in(dev, action))
}

/// 发现阶段区分首次读失败与已取得部分 PR 证据后的失败。
pub(crate) fn read_discovery_status(
    dev: &dyn ScsiTransport,
    observe_keys: impl FnOnce(&PrStatus),
) -> (Result<PrStatus>, bool, Option<PrStatus>) {
    let raw = match pr_in(dev, SA_IN_READ_KEYS) {
        Ok(raw) => raw,
        Err(e) => return (Err(e), true, None),
    };
    let keys = match parse_keys(&raw) {
        Ok(keys) => keys,
        Err(e) => return (Err(e), false, None),
    };
    observe_keys(&keys);
    let result = pr_in(dev, SA_IN_READ_RESERVATION).and_then(|raw| parse_reservation(&keys, &raw));
    match result {
        Ok(holder) => (Ok(PrStatus { holder, ..keys }), false, None),
        Err(e) => (Err(e), false, Some(keys)),
    }
}

fn pr_payload(raw: &[u8]) -> Result<(u32, &[u8])> {
    let header = raw.get(..8).ok_or(TapeError::InvalidResponse {
        expected: 8,
        actual: raw.len(),
    })?;
    let generation = u32::from_be_bytes(header[..4].try_into().expect("PR generation"));
    let length = u32::from_be_bytes(header[4..].try_into().expect("PR length")) as usize;
    let payload =
        (raw.len() - 8 == length)
            .then_some(&raw[8..])
            .ok_or(TapeError::InvalidResponse {
                expected: length.saturating_add(8),
                actual: raw.len(),
            })?;
    Ok((generation, payload))
}

fn read_status_with(mut pr_in: impl FnMut(u8) -> Result<Vec<u8>>) -> Result<PrStatus> {
    let keys = parse_keys(&pr_in(SA_IN_READ_KEYS)?)?;
    let holder = parse_reservation(&keys, &pr_in(SA_IN_READ_RESERVATION)?)?;
    Ok(PrStatus { holder, ..keys })
}

fn parse_keys(raw: &[u8]) -> Result<PrStatus> {
    let (generation, registrations) = pr_payload(raw)?;
    let (entries, tail) = registrations.as_chunks::<8>();
    if !tail.is_empty() {
        return Err(TapeError::NotReady("PR 注册键长度不正确".into()));
    }
    let keys: Vec<_> = entries.iter().copied().map(u64::from_be_bytes).collect();
    if keys.contains(&0) {
        return Err(TapeError::NotReady("PR 注册表包含无效零键".into()));
    }
    Ok(PrStatus {
        generation,
        keys,
        holder: None,
    })
}

fn parse_reservation(status: &PrStatus, raw: &[u8]) -> Result<Option<(u64, u8)>> {
    parse_reservation_with(status, raw, |_| Ok(()))
}

fn parse_reservation_with(
    status: &PrStatus,
    raw: &[u8],
    on_change: impl FnOnce(u32) -> Result<()>,
) -> Result<Option<(u64, u8)>> {
    let (observed, reservation) = pr_payload(raw)?;
    if observed != status.generation {
        on_change(observed)?;
        return Err(TapeError::NotReady("PR 注册表在读取期间变化".into()));
    }
    let keys = &status.keys;
    let holder = match reservation.len() {
        0 => None,
        16 => {
            let key = u64::from_be_bytes(reservation[..8].try_into().expect("PR key"));
            // READ RESERVATION 对 All Registrants 返回零键，仍须存在注册者。
            // 匹配完整字节，同时拒绝非 LU 的作用域和保留的类型。
            match reservation[13] {
                1 | 3 | 5 | 6 if key != 0 && keys.contains(&key) => {}
                7 | 8 if key == 0 && !keys.is_empty() => {}
                _ => {
                    return Err(TapeError::NotReady(
                        "PR 预留作用域、类型或持有者与注册表不一致".into(),
                    ));
                }
            }
            Some((key, reservation[13]))
        }
        _ => return Err(TapeError::NotReady("PR 预留描述符长度不正确".into())),
    };
    Ok(holder)
}

/// 隔离一个设备的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceOutcome {
    /// 已抢占（或取得）预留，并经回读确认：注册表只含本轮键，持有者是本轮键。
    Fenced { before: PrStatus, after: PrStatus },
    /// 设备不支持持久预留（ILLEGAL REQUEST）。不算"无法确认"，由上层按设备类型决定。
    Unsupported,
    /// 回读与预期不符。不得据此接管。
    Unconfirmed {
        reason: String,
        status: Option<PrStatus>,
    },
    /// 持有者是本系统的键且轮次比本轮高：本轮已被取代，什么也没改。
    /// 轮次来自 Raft，单调递增，所以迟到的旧一轮隔离不会把预留从新一轮手里抢走。
    Superseded { holder: ReservationKey },
}

fn is_unsupported(e: &TapeError) -> bool {
    matches!(
        e,
        TapeError::ScsiCommand {
            sense_key: 0x05,
            asc: 0x20 | 0x24,
            ..
        }
    )
}

fn newer_round_holder(st: &PrStatus, key: ReservationKey) -> Option<ReservationKey> {
    let (h, _) = st.holder?;
    let h = ReservationKey(h);
    (h.is_ours() && h.round() > key.round()).then_some(h)
}

/// 接管时对单个设备执行：读现状 → 注册本轮键 → 抢占或预留 → 回读确认。
/// 命令本身失败（传输错误、超时）以 `Err` 返回，调用方按"无法确认"处理。
pub fn fence(dev: &dyn ScsiTransport, key: ReservationKey) -> Result<FenceOutcome> {
    fence_inner(dev, key, FenceTarget::Any, None)
}

/// A drive-specific handover needs an actual PREEMPT AND ABORT of the
/// original holder. A disappearing or transferred registration is insufficient.
#[cfg(feature = "fdb")]
pub(crate) fn fence_expected(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    prior: Option<ReservationKey>,
) -> Result<FenceOutcome> {
    fence_inner(dev, key, FenceTarget::Known(prior), None)
}

#[cfg(feature = "fdb")]
pub(crate) fn resume_registered(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    prior: ReservationKey,
    local: ReservationKey,
) -> Result<FenceOutcome> {
    fence_inner(dev, key, FenceTarget::Known(Some(prior)), Some(local))
}

/// Rekey only after the old local executor has durably certified a clean stop.
#[cfg(feature = "fdb")]
pub(crate) fn rekey_quiesced(
    dev: &dyn ScsiTransport,
    prior: ReservationKey,
    next: ReservationKey,
) -> Result<FenceOutcome> {
    let before = read_handoff_status(dev)?;
    if !FenceTarget::Known(Some(prior)).matches(&before, None) {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "停机轮次原持久预留未确认".into(),
            status: Some(before),
        });
    }
    // REGISTER with the prior key is conditional on this exact I_T nexus.
    pr_out(dev, SA_OUT_REGISTER, 0, prior.0, next.0)?;
    let after = read_handoff_status(dev)?;
    if FenceTarget::Known(Some(next)).matches(&after, None) && after.generation != before.generation
    {
        Ok(FenceOutcome::Fenced { before, after })
    } else {
        Ok(FenceOutcome::Unconfirmed {
            reason: "停机设备轮次更新后的持久预留未确认".into(),
            status: Some(after),
        })
    }
}

/// Settle an initial fencing attempt's exact registrations. The caller has
/// checked the keys against the FDB intent and has not admitted media I/O.
#[cfg(feature = "fdb")]
pub(crate) fn fence_initial_registrations(
    dev: &dyn ScsiTransport,
    observed_keys: &[u64],
    local_key: Option<ReservationKey>,
    next: ReservationKey,
) -> Result<FenceOutcome> {
    let before = read_handoff_status(dev)?;
    if before.keys.len() != observed_keys.len()
        || before
            .keys
            .iter()
            .enumerate()
            .any(|(index, key)| before.keys[..index].contains(key) || !observed_keys.contains(key))
        || before.holder.is_some_and(|(key, kind)| {
            !observed_keys.contains(&key) || kind != PR_TYPE_EXCLUSIVE_ACCESS
        })
    {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "首次隔离的原 PR 注册已变化".into(),
            status: Some(before),
        });
    }
    // REGISTER with the original key can proceed only on that exact I_T nexus.
    let previous_key = local_key.map_or(0, |key| key.0);
    pr_out(dev, SA_OUT_REGISTER, 0, previous_key, next.0)?;
    let registered = read_handoff_status(dev)?;
    if !registered.keys.contains(&next.0)
        || registered.keys.contains(&previous_key)
        || registered.keys.iter().enumerate().any(|(index, key)| {
            registered.keys[..index].contains(key)
                || (*key != next.0 && !observed_keys.contains(key))
        })
    {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "首次隔离接续期间出现其他 PR 注册".into(),
            status: Some(registered),
        });
    }
    let settled = if registered.keys.as_slice() == [next.0] {
        registered
    } else {
        for key in registered.keys.iter().copied().filter(|key| *key != next.0) {
            pr_out(
                dev,
                SA_OUT_PREEMPT_ABORT,
                PR_TYPE_EXCLUSIVE_ACCESS,
                next.0,
                key,
            )?;
        }
        read_handoff_status(dev)?
    };
    if settled.keys.as_slice() != [next.0]
        || settled
            .holder
            .is_some_and(|holder| holder != (next.0, PR_TYPE_EXCLUSIVE_ACCESS))
    {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "首次隔离的原 PR 注册尚未结清".into(),
            status: Some(settled),
        });
    }
    if settled.holder.is_none() {
        pr_out(dev, SA_OUT_RESERVE, PR_TYPE_EXCLUSIVE_ACCESS, next.0, 0)?;
    }
    let after = read_handoff_status(dev)?;
    Ok(
        if FenceTarget::Known(Some(next)).matches(&after, None)
            && after.generation != before.generation
        {
            FenceOutcome::Fenced { before, after }
        } else {
            FenceOutcome::Unconfirmed {
                reason: "首次隔离接管后的持久预留未确认".into(),
                status: Some(after),
            }
        },
    )
}

enum FenceTarget {
    Any,
    #[cfg(feature = "fdb")]
    Known(Option<ReservationKey>),
}

impl FenceTarget {
    fn matches(&self, status: &PrStatus, registered: Option<ReservationKey>) -> bool {
        #[cfg(not(feature = "fdb"))]
        let _ = (status, registered);
        match self {
            Self::Any => true,
            #[cfg(feature = "fdb")]
            Self::Known(prior) => {
                let holder = prior.map(|k| (k.0, PR_TYPE_EXCLUSIVE_ACCESS));
                status.holder == holder
                    && status.keys.len()
                        == usize::from(prior.is_some()) + usize::from(registered.is_some())
                    && prior.is_none_or(|k| status.keys.contains(&k.0))
                    && registered.is_none_or(|k| status.keys.contains(&k.0))
            }
        }
    }
}

fn fence_inner(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    target: FenceTarget,
    local: Option<ReservationKey>,
) -> Result<FenceOutcome> {
    let before = match read_status(dev) {
        Ok(s) => s,
        Err(e) if is_unsupported(&e) => return Ok(FenceOutcome::Unsupported),
        Err(e) => return Err(e),
    };
    if !target.matches(&before, local) {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "原持有者与驱动器隔离意图不符".into(),
            status: Some(before),
        });
    }
    info!(
        "{}: 预留现状 generation={} keys={:x?} holder={:x?}",
        dev.identity(),
        before.generation,
        before.keys,
        before.holder
    );

    if let Some(newer) = newer_round_holder(&before, key) {
        warn!(
            "{}: 持有者轮次 {} 高于本轮 {}，放弃隔离",
            dev.identity(),
            newer.round(),
            key.round()
        );
        return Ok(FenceOutcome::Superseded { holder: newer });
    }

    let register = match target {
        FenceTarget::Any => SA_OUT_REGISTER_IGNORE,
        #[cfg(feature = "fdb")]
        // RK=0 with REGISTER requires an unregistered I_T nexus. The target
        // rejects a shared nexus atomically, preserving the original key.
        FenceTarget::Known(_) => SA_OUT_REGISTER,
    };
    pr_out(dev, register, 0, local.map_or(0, |k| k.0), key.0)?;
    // Standalone fencing can rekey the current nexus. Managed fencing must
    // still see the original holder and abort its tasks before proceeding.
    let mid = read_status(dev)?;
    if !target.matches(&mid, Some(key)) {
        return Ok(FenceOutcome::Unconfirmed {
            reason: "注册后无法确认要中止的原持有者".into(),
            status: Some(mid),
        });
    }
    if let Some(newer) = newer_round_holder(&mid, key) {
        // 两次读之间被更新的轮次抢先：撤回刚才的注册，不抢占
        pr_out(dev, SA_OUT_REGISTER, 0, key.0, 0)?;
        return Ok(FenceOutcome::Superseded { holder: newer });
    }
    match mid.holder {
        Some((h, _)) if h != key.0 => {
            pr_out(
                dev,
                SA_OUT_PREEMPT_ABORT,
                PR_TYPE_EXCLUSIVE_ACCESS,
                key.0,
                h,
            )?;
        }
        Some((_, t)) if t != PR_TYPE_EXCLUSIVE_ACCESS => {
            pr_out(dev, SA_OUT_RELEASE, t, key.0, 0)?;
            pr_out(dev, SA_OUT_RESERVE, PR_TYPE_EXCLUSIVE_ACCESS, key.0, 0)?;
        }
        Some(_) => {}
        None => pr_out(dev, SA_OUT_RESERVE, PR_TYPE_EXCLUSIVE_ACCESS, key.0, 0)?,
    }
    // 其余陈旧注册逐个移除（PREEMPT 对非持有者的键只删除注册）。抢占持有者时同键的注册已一并移除。
    let held = mid.holder.map(|(h, _)| h);
    let mut stale: Vec<u64> = mid
        .keys
        .iter()
        .copied()
        .filter(|&k| k != key.0 && Some(k) != held)
        .collect();
    stale.dedup();
    for k in stale {
        pr_out(dev, SA_OUT_PREEMPT, PR_TYPE_EXCLUSIVE_ACCESS, key.0, k)?;
    }

    let after = read_status(dev)?;
    let reason = if after.keys != [key.0] {
        Some(format!("注册表不是只含本轮键: {:x?}", after.keys))
    } else if after.holder != Some((key.0, PR_TYPE_EXCLUSIVE_ACCESS)) {
        Some(format!("持有者不是本轮键: {:x?}", after.holder))
    } else if after.generation == before.generation {
        Some("generation 没有变化".to_string())
    } else {
        None
    };
    Ok(match reason {
        Some(reason) => {
            warn!("{}: 隔离未能确认: {}", dev.identity(), reason);
            FenceOutcome::Unconfirmed {
                reason,
                status: Some(after),
            }
        }
        None => FenceOutcome::Fenced { before, after },
    })
}

/// 持有者自检：设备报告的持有者是不是 `key`。用于每次卷提交的屏障之前。
pub fn verify_holder(dev: &dyn ScsiTransport, key: ReservationKey) -> Result<()> {
    // A completed load or FORMAT can leave a current media/mode change.
    // Restart the whole read-only snapshot for those two notices only.
    for attempt in 0..=8 {
        match verify_holder_without_ua_retry(dev, key) {
            Err(ref error @ TapeError::ScsiCommand { asc, ascq, .. })
                if attempt < 8
                    && current_unit_attention(error)
                    && matches!((asc, ascq), (0x28, 0) | (0x2a, 1)) =>
            {
                continue;
            }
            result => return result,
        }
    }
    unreachable!()
}

// Serving has a known key. Once KEYS excludes it, a later failing
// RESERVATION must not downgrade that fact to a retryable probe failure.
fn read_owned_status(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    mut read: impl FnMut(u8) -> Result<Vec<u8>>,
) -> Result<PrStatus> {
    let keys = parse_keys(&read(SA_IN_READ_KEYS)?)?;
    if !keys.keys.contains(&key.0) {
        return Err(TapeError::OwnershipLost {
            device: dev.identity().into(),
            detail: "本轮 PR 注册已消失".into(),
        });
    }
    // A split snapshot can itself witness a change. Report that conflict
    // before the normal inconsistent-snapshot rejection, never accept it.
    let holder = parse_reservation_with(&keys, &read(SA_IN_READ_RESERVATION)?, |_observed| {
        #[cfg(feature = "fdb")]
        {
            dev.check_pr_generation(keys.generation)?;
            dev.check_pr_generation(_observed)?;
        }
        Ok(())
    })?;
    let status = PrStatus { holder, ..keys };
    verify_reported_holder(dev, key, &status)?;
    #[cfg(feature = "fdb")]
    dev.check_pr_generation(status.generation)?;
    Ok(status)
}

/// 首次上线须核验一致 PR 快照中的唯一注册与对应独占预留。
#[cfg(feature = "fdb")]
pub(crate) fn verify_initial_online_holder(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    expected: Option<FcPrNexus>,
) -> Result<()> {
    // Serving cannot clear a loss notification as historical UA.
    let observed = read_owned_status(dev, key, |action| pr_in_once(dev, action))?;
    let sole_registration = observed.keys.as_slice() == [key.0];
    if sole_registration && (expected.is_some() || dev.has_fc_path()) {
        let nexus = FcPrNexus::try_read(dev)?
            .ok_or_else(|| TapeError::NotReady("首次上线缺少 FC 路径".into()))?;
        if expected != Some(nexus) {
            return Err(TapeError::OwnershipLost {
                device: dev.identity().into(),
                detail: "FC 发令端已变化".into(),
            });
        }
        let raw = pr_in_once(dev, SA_IN_READ_FULL_STATUS)?;
        verify_fc_holder(
            dev,
            key,
            (nexus.initiator, nexus.target, nexus.relative_target),
            &raw,
        )?;
        if pr_payload(&raw)?.0 != observed.generation {
            return Err(TapeError::NotReady("首次上线核验期间 PR 代次已变化".into()));
        }
    }
    if !sole_registration {
        return Err(TapeError::NotReady(format!(
            "设备 {} 的本轮预留存在额外 PR 注册",
            dev.identity()
        )));
    }
    Ok(())
}

#[cfg(all(test, feature = "fdb"))]
pub(crate) mod onboard_pr_fixture {
    use super::*;
    use crate::scsi::{device::ScsiResult, onboarding_test_fixture::SimTransport};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ReadFault {
        EmptyKeys,
        ForeignTarget,
        EmptyThenFailure,
        LostInquiry,
        ForeignInitiator,
        LostUa,
        MediaChanged,
        ModeChanged,
        TrailingKeys,
        TruncatedKeys,
        ChangedGeneration,
        ExtraRegistration,
        NonLuScope,
    }

    pub(crate) struct PrRead(
        pub(crate) SimTransport,
        pub(crate) Arc<Mutex<Option<ReadFault>>>,
    );

    impl ScsiTransport for PrRead {
        fn pr_initiator_port(&self) -> Option<u64> {
            self.0.pr_initiator_port()
        }

        fn pr_target_port(&self) -> Option<crate::scsi::transport::FcTargetPort> {
            let mut port = self.0.pr_target_port()?;
            if *self.1.lock().unwrap() == Some(ReadFault::LostInquiry) {
                port.relative_id = None;
            }
            Some(port)
        }

        fn identity(&self) -> &str {
            self.0.identity()
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            if cdb[0] == 0x12 && *self.1.lock().unwrap() == Some(ReadFault::ForeignTarget) {
                return Err(TapeError::ScsiHost(3));
            }
            if cdb[0] == 0x12 && *self.1.lock().unwrap() == Some(ReadFault::LostInquiry) {
                return Err(TapeError::OwnershipLost {
                    device: self.identity().into(),
                    detail: "RTPI".into(),
                });
            }
            let mut reply = self.0.execute_read(cdb, data, timeout)?;
            if cdb[0] != crate::scsi::cdb::opcode::PERSISTENT_RESERVE_IN {
                return Ok(reply);
            }
            let mut pending = self.1.lock().unwrap();
            match (*pending, cdb[1] & 0x1f) {
                (Some(ReadFault::EmptyKeys), SA_IN_READ_KEYS) => {
                    data[4..8].fill(0);
                    reply.transferred = 8;
                    return Ok(reply);
                }
                (Some(ReadFault::EmptyKeys), SA_IN_READ_RESERVATION) => {
                    return Err(TapeError::ScsiHost(3));
                }
                (Some(ReadFault::ForeignTarget), SA_IN_READ_FULL_STATUS) => {
                    data[26..28].copy_from_slice(&99u16.to_be_bytes());
                    return Ok(reply);
                }
                (Some(ReadFault::EmptyThenFailure), SA_IN_READ_RESERVATION) => {
                    data[4..8].fill(0);
                    reply.transferred = 8;
                    return Ok(reply);
                }
                (Some(ReadFault::EmptyThenFailure), SA_IN_READ_FULL_STATUS) => {
                    return Err(TapeError::ScsiHost(3));
                }
                (Some(ReadFault::ForeignInitiator), SA_IN_READ_FULL_STATUS) => {
                    data[40..48].copy_from_slice(&109u64.to_be_bytes());
                }
                (
                    Some(
                        fault @ (ReadFault::LostUa
                        | ReadFault::MediaChanged
                        | ReadFault::ModeChanged),
                    ),
                    SA_IN_READ_KEYS | SA_IN_READ_FULL_STATUS,
                ) => {
                    let (asc, ascq) = match fault {
                        ReadFault::MediaChanged => (0x28, 0),
                        ReadFault::ModeChanged => (0x2a, 1),
                        _ => (0x2a, 3),
                    };
                    *pending = None;
                    return Err(TapeError::ScsiCommand {
                        status: 2,
                        sense_key: 6,
                        asc,
                        ascq,
                        sense: Some(Box::new(crate::scsi::sense::SenseInfo::from_bytes(&[
                            0x72, 6, asc, ascq, 0, 0, 0, 0,
                        ]))),
                    });
                }
                (Some(ReadFault::TrailingKeys), SA_IN_READ_KEYS) => {
                    data[16..24].copy_from_slice(&999u64.to_be_bytes());
                    reply.transferred = 24;
                }
                (Some(ReadFault::TruncatedKeys), SA_IN_READ_KEYS) => {
                    data[4..8].copy_from_slice(&16u32.to_be_bytes());
                    reply.transferred = 16;
                }
                (Some(ReadFault::ChangedGeneration), SA_IN_READ_RESERVATION) => {
                    let generation = u32::from_be_bytes(data[..4].try_into().unwrap());
                    data[..4].copy_from_slice(&generation.wrapping_add(1).to_be_bytes());
                }
                (Some(ReadFault::ExtraRegistration), SA_IN_READ_KEYS) => {
                    data[4..8].copy_from_slice(&16u32.to_be_bytes());
                    data[16..24].copy_from_slice(&0xf00du64.to_be_bytes());
                    reply.transferred = 24;
                }
                (Some(ReadFault::NonLuScope), SA_IN_READ_RESERVATION) => {
                    data[21] |= 0x10;
                }
                _ => return Ok(reply),
            }
            *pending = None;
            Ok(reply)
        }

        fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.0.execute_write(cdb, data, timeout)
        }

        fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
            self.0.execute_no_data(cdb, timeout)
        }
    }
}

/// Body reads can check registration and reservation in one device snapshot.
/// Capability fallback is local to this read and only for a confirmed rejection.
#[cfg(feature = "fdb")]
#[derive(Default)]
pub(crate) struct ReadHolderCheck {
    legacy: std::cell::Cell<bool>,
}

#[cfg(feature = "fdb")]
impl ReadHolderCheck {
    pub(crate) fn uses_legacy(&self) -> bool {
        self.legacy.get()
    }

    pub(crate) fn verify(
        &self,
        dev: &dyn ScsiTransport,
        key: ReservationKey,
        authorize: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let observe = |action| {
            authorize()?;
            pr_in_once(dev, action)
        };
        if let Some(binding) = dev.fenced_fc_path() {
            return verify_fc_holder(dev, key, binding, &observe(SA_IN_READ_FULL_STATUS)?);
        }
        if !self.legacy.get() {
            match observe(SA_IN_READ_FULL_STATUS) {
                Ok(raw) => return verify_reported_holder(dev, key, &parse_full_status(&raw)?),
                Err(error) if full_status_unsupported(&error) => self.legacy.set(true),
                Err(error) => return Err(error),
            }
        }
        read_owned_status(dev, key, observe).map(|_| ())
    }
}

#[cfg(feature = "fdb")]
pub(crate) fn full_status_unsupported(error: &TapeError) -> bool {
    matches!(error, TapeError::ScsiCommand {
        status: 2,
        sense: Some(sense),
        ..
    } if matches!(sense.current_condition(), Some((0x05, 0x20 | 0x24, 0x00))))
}

#[cfg(feature = "fdb")]
fn parse_full_status(raw: &[u8]) -> Result<PrStatus> {
    const DESCRIPTOR_BYTES: usize = 24;
    let (generation, mut remaining) = pr_payload(raw)?;
    let mut keys = Vec::new();
    let mut holder = None;
    while !remaining.is_empty() {
        let descriptor = remaining
            .get(..DESCRIPTOR_BYTES)
            .ok_or(TapeError::InvalidResponse {
                expected: DESCRIPTOR_BYTES,
                actual: remaining.len(),
            })?;
        let key = u64::from_be_bytes(descriptor[..8].try_into().expect("registration key"));
        let transport_bytes =
            u32::from_be_bytes(descriptor[20..24].try_into().expect("TransportID length")) as usize;
        remaining = remaining[DESCRIPTOR_BYTES..].get(transport_bytes..).ok_or(
            TapeError::InvalidResponse {
                expected: DESCRIPTOR_BYTES.saturating_add(transport_bytes),
                actual: remaining.len(),
            },
        )?;
        keys.push(key);
        if descriptor[12] & 1 != 0 {
            if descriptor[13] >> 4 != 0 || holder.is_some() {
                return Err(TapeError::NotReady("PR 完整状态持有者描述不一致".into()));
            }
            holder = Some((key, descriptor[13] & 0x0f));
        }
    }
    Ok(PrStatus {
        generation,
        keys,
        holder,
    })
}

#[cfg(feature = "fdb")]
#[derive(Debug, Clone, Copy, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FcPrNexus {
    pub(crate) initiator: u64,
    pub(crate) target: u64,
    pub(crate) relative_target: u16,
}

#[cfg(feature = "fdb")]
impl FcPrNexus {
    pub(crate) fn read(dev: &dyn ScsiTransport) -> Option<Self> {
        Self::try_read(dev).ok().flatten()
    }

    pub(crate) fn try_read(dev: &dyn ScsiTransport) -> Result<Option<Self>> {
        Self::try_read_after_inquiry(dev, None)
    }

    /// Only discovery may supply the standard INQUIRY it just completed on
    /// this open transport. Never cache an FC nexus or reuse one across opens.
    pub(crate) fn try_read_after_inquiry(
        dev: &dyn ScsiTransport,
        inquiry: Option<&super::inquiry::InquiryStandard>,
    ) -> Result<Option<Self>> {
        let (Some(initiator), Some(target)) = (dev.pr_initiator_port(), dev.pr_target_port())
        else {
            return Ok(None);
        };
        if dev
            .opened_fc_target()
            .is_some_and(|wwpn| wwpn != target.wwpn)
        {
            return Err(TapeError::OwnershipLost {
                device: dev.identity().into(),
                detail: "FC 目标端口已变化".into(),
            });
        }
        let relative_target = match target.relative_id {
            Some(id) => id,
            None => {
                let relative = match inquiry {
                    Some(reply) => super::inquiry::read_fc_relative_port_for_type(
                        dev,
                        target.wwpn,
                        reply.peripheral_type,
                    )?,
                    None => super::inquiry::read_fc_relative_target_port(dev, target.wwpn)?,
                };
                let Some(id) = relative else {
                    return Ok(None);
                };
                id
            }
        };
        let nexus = Self {
            initiator,
            target: target.wwpn,
            relative_target,
        };
        if !nexus.matches_path_metadata(dev) {
            return Err(TapeError::OwnershipLost {
                device: dev.identity().into(),
                detail: "FC 路径在查询期间变化".into(),
            });
        }
        Ok(nexus.valid().then_some(nexus))
    }

    pub(crate) fn valid(self) -> bool {
        self.initiator != 0 && self.target != 0 && self.relative_target != 0
    }

    pub(crate) fn same_target(self, other: Self) -> bool {
        self.target == other.target && self.relative_target == other.relative_target
    }

    pub(crate) fn is_bound_to(self, dev: &dyn ScsiTransport) -> Result<bool> {
        Ok(Self::try_read(dev)? == Some(self))
    }

    fn matches_path_metadata(self, dev: &dyn ScsiTransport) -> bool {
        dev.pr_initiator_port() == Some(self.initiator)
            && dev.pr_target_port().is_some_and(|target| {
                target.wwpn == self.target
                    && target
                        .relative_id
                        .is_none_or(|relative| relative == self.relative_target)
            })
    }
}

#[cfg(feature = "fdb")]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct PrRegistrationEvidence {
    pub(crate) status: PrStatus,
    registrations: std::collections::BTreeMap<u64, (u64, u16)>,
    pub(crate) scope: Option<FcPrNexus>,
    target_ports: std::collections::BTreeMap<u64, u16>,
}

#[cfg(feature = "fdb")]
impl PrRegistrationEvidence {
    pub(crate) fn same_registrations(&self, other: &Self) -> bool {
        self.status == other.status && self.registrations == other.registrations
    }

    /// Each (WWPN, relative port) pair must be attested by one complete
    /// read with this exact registration table. Never infer a missing pair
    /// from separate fragments, or promote a remote mapping to local scope.
    pub(crate) fn combine(
        mut reads: impl Iterator<Item = Self>,
    ) -> std::result::Result<Option<Self>, &'static str> {
        let Some(mut first) = reads.next() else {
            return Ok(None);
        };
        let mut ports = std::collections::BTreeMap::new();
        let mut reverse = std::collections::BTreeMap::new();
        for read in std::iter::once(first.clone()).chain(reads) {
            if !first.same_registrations(&read) {
                return Err("跨节点 PR 注册证据不一致");
            }
            for (port, relative) in read
                .target_ports
                .into_iter()
                .chain(read.scope.map(|path| (path.target, path.relative_target)))
            {
                if ports
                    .insert(port, relative)
                    .is_some_and(|id| id != relative)
                    || reverse.insert(relative, port).is_some_and(|id| id != port)
                {
                    return Err("跨节点 FC 端口映射不一致");
                }
            }
        }
        first.target_ports = ports;
        Ok(Some(first))
    }

    #[cfg(test)]
    pub(crate) fn empty_for_test() -> Self {
        Self {
            status: PrStatus {
                generation: 0,
                keys: Vec::new(),
                holder: None,
            },
            registrations: Default::default(),
            scope: None,
            target_ports: Default::default(),
        }
    }

    pub(crate) fn confirms(&self, key: u64, nexus: Option<FcPrNexus>) -> bool {
        nexus.is_some_and(|nexus| {
            self.registrations.get(&key) == Some(&(nexus.initiator, nexus.relative_target))
                && self.scope.is_some_and(|scope| scope.same_target(nexus))
        })
    }

    /// A switch may see a registration from another port of the same PR
    /// domain. This observes it without settling an unknown original dispatch.
    pub(crate) fn observes_registration(&self, key: u64, nexus: Option<FcPrNexus>) -> bool {
        self.confirms(key, nexus)
            || nexus.is_some_and(|nexus| {
                self.registrations.get(&key) == Some(&(nexus.initiator, nexus.relative_target))
                    && self.target_ports.get(&nexus.target) == Some(&nexus.relative_target)
            })
    }
}

/// Match the complete READ FULL STATUS to the separately read keys and holder.
#[cfg(feature = "fdb")]
pub(crate) fn read_fc_registration_evidence(
    dev: &dyn ScsiTransport,
) -> Result<PrRegistrationEvidence> {
    complete_fc_registration_evidence(dev, read_status(dev)?)
}

#[cfg(feature = "fdb")]
pub(crate) fn complete_fc_registration_evidence(
    dev: &dyn ScsiTransport,
    mut status: PrStatus,
) -> Result<PrRegistrationEvidence> {
    let read = || {
        let mut raw = vec![0u8; 4096];
        let cdb = cdb::persistent_reserve_in(SA_IN_READ_FULL_STATUS, raw.len() as u16);
        let response = dev.execute_read(&cdb, &mut raw, PR_TIMEOUT_MS)?;
        raw.truncate(response.good_transfer(raw.len())?);
        Ok(raw)
    };
    let raw = through_unit_attention("READ FULL STATUS", dev, read)?;
    let inconsistent = || TapeError::NotReady("PR 完整状态与原 FC 注册不能共同核实".into());
    let mut reported = parse_full_status(&raw)?;
    reported.keys.sort_unstable();
    status.keys.sort_unstable();
    if reported != status {
        return Err(inconsistent());
    }
    let (_, mut payload) = pr_payload(&raw)?;
    let mut registrations = std::collections::BTreeMap::new();
    let mut nexuses = std::collections::BTreeSet::new();
    while !payload.is_empty() {
        // A single-port FCP TransportID follows each 24-byte descriptor.
        let row = payload.get(..48).ok_or_else(inconsistent)?;
        let key = u64::from_be_bytes(row[..8].try_into().unwrap());
        let initiator = u64::from_be_bytes(row[32..40].try_into().unwrap());
        let target = u16::from_be_bytes(row[18..20].try_into().unwrap());
        if row[12] & !1 != 0
            || row[20..24] != 24u32.to_be_bytes()
            || row[24..32] != [0; 8]
            || row[40..48] != [0; 8]
            || initiator == 0
            || target == 0
            || !nexuses.insert((initiator, target))
            || registrations.insert(key, (initiator, target)).is_some()
        {
            return Err(inconsistent());
        }
        payload = &payload[48..];
    }
    let scope = if registrations.is_empty() {
        None
    } else {
        Some(FcPrNexus::try_read(dev)?.ok_or_else(inconsistent)?)
    };
    let target_ports = if scope.is_some_and(|path| {
        registrations
            .values()
            .any(|(_, relative)| *relative != path.relative_target)
    }) {
        let ports = super::inquiry::read_fc_target_port_map(dev)?.unwrap_or_default();
        if scope.is_some_and(|path| {
            ports
                .get(&path.target)
                .is_some_and(|id| *id != path.relative_target)
                || ports
                    .iter()
                    .any(|(&port, &id)| id == path.relative_target && port != path.target)
        }) {
            return Err(inconsistent());
        }
        if scope.is_some_and(|path| ports.get(&path.target) == Some(&path.relative_target)) {
            ports
        } else {
            Default::default()
        }
    } else {
        Default::default()
    };
    Ok(PrRegistrationEvidence {
        status,
        registrations,
        scope,
        target_ports,
    })
}

#[cfg(feature = "fdb")]
type HolderRead<'a> =
    dyn Fn(&[u8], usize, &mut dyn FnMut() -> Result<ScsiResult>) -> Result<ScsiResult> + 'a;

/// Only this module constructs requests. Wrappers can retain their normal
/// per-command checks, but cannot choose an opcode, action, or response buffer.
#[cfg(feature = "fdb")]
pub struct HolderSnapshot<'a> {
    key: ReservationKey,
    issue: &'a HolderRead<'a>,
}

#[cfg(feature = "fdb")]
impl HolderSnapshot<'_> {
    pub(crate) fn through(
        self,
        inner: &dyn ScsiTransport,
        guard: &HolderRead<'_>,
    ) -> Option<Result<()>> {
        inner.guarded_holder_snapshot(HolderSnapshot {
            key: self.key,
            issue: &|cdb, len, read| (self.issue)(cdb, len, &mut || guard(cdb, len, read)),
        })
    }

    pub(crate) fn verify(&self, dev: &dyn ScsiTransport, expected: ReservationKey) -> Result<()> {
        if self.key != expected {
            return Err(TapeError::ReadIntegrity("延迟索引预留键已改变"));
        }
        verify_holder_with(dev, expected, |action| {
            pr_in_with(action, |cdb, buf| {
                (self.issue)(cdb, buf.len(), &mut || {
                    dev.execute_read(cdb, buf, PR_TIMEOUT_MS)
                })
            })
        })
    }
}

/// For a bracketed read, Unit Attention invalidates the previous observation
/// even if the current PR holder would still match after a retry.
pub(crate) fn verify_holder_without_ua_retry(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
) -> Result<()> {
    #[cfg(feature = "fdb")]
    if let Some(result) = dev.guarded_holder_snapshot(HolderSnapshot {
        key,
        issue: &|_, _, read| read(),
    }) {
        return result;
    }
    verify_holder_with(dev, key, |action| pr_in_once(dev, action))
}

fn verify_holder_with(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    read: impl Fn(u8) -> Result<Vec<u8>>,
) -> Result<()> {
    #[cfg(feature = "fdb")]
    if let Some(binding) = dev.fenced_fc_path() {
        return verify_fc_holder(dev, key, binding, &read(SA_IN_READ_FULL_STATUS)?);
    }
    read_owned_status(dev, key, read).map(|_| ())
}

// A single FULL STATUS snapshot preserves the one-CDB read barrier. Check
// the FCP TransportID and local path against the actual fence, not a key alone.
#[cfg(feature = "fdb")]
fn verify_fc_holder(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    (initiator, target, relative_target): (u64, u64, u16),
    raw: &[u8],
) -> Result<()> {
    let expected = FcPrNexus {
        initiator,
        target,
        relative_target,
    };
    let status = parse_full_status(raw)?;
    verify_reported_holder(dev, key, &status)?;
    let (_, row) = pr_payload(raw)?;
    if row.len() != 48
        || row[12] != 1
        || row[18..20] != relative_target.to_be_bytes()
        || row[20..24] != 24u32.to_be_bytes()
        || row[24..32] != [0; 8]
        || row[32..40] != initiator.to_be_bytes()
        || row[40..] != [0; 8]
        || !expected.matches_path_metadata(dev)
        || dev.opened_fc_target().is_some_and(|port| port != target)
    {
        return Err(TapeError::OwnershipLost {
            device: dev.identity().into(),
            detail: "独占预留与原 FC 发令路径不符".into(),
        });
    }
    dev.check_pr_generation(status.generation)
}
fn verify_reported_holder(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    st: &PrStatus,
) -> Result<()> {
    if st.holder == Some((key.0, PR_TYPE_EXCLUSIVE_ACCESS)) && st.keys.contains(&key.0) {
        return Ok(());
    }
    Err(TapeError::OwnershipLost {
        device: dev.identity().to_string(),
        detail: format!(
            "预留持有者 {:x?}，注册表 {:x?}，本轮键 {:x}",
            st.holder, st.keys, key.0
        ),
    })
}

/// 计划移交：释放预留并注销本轮键。不使用 CLEAR，以免清掉别人的注册。
pub fn release_and_unregister(dev: &dyn ScsiTransport, key: ReservationKey) -> Result<()> {
    pr_out(dev, SA_OUT_RELEASE, PR_TYPE_EXCLUSIVE_ACCESS, key.0, 0)?;
    // 同一发起方可能已注册后继轮次。让设备按原键注销，保留后继注册。
    pr_out(dev, SA_OUT_REGISTER, 0, key.0, 0)
}

/// 兼容严格只读核验调用方，普通接管共用同一解析器。
pub use read_status as read_strict_status;

/// 交还、加载与普通 HA 使用相同的完整 PR 读回检查。
#[cfg(any(feature = "fdb", test))]
pub(crate) use read_status as read_handoff_status;

/// 外部应用交回后，使用设备约束的 REGISTER 和 RESERVE 获取预留。
#[cfg(any(feature = "fdb", test))]
pub(crate) fn reserve_for_reload(dev: &dyn ScsiTransport, key: ReservationKey) -> Result<()> {
    let before = read_handoff_status(dev)?;
    if before.holder.is_some() || !before.keys.is_empty() {
        return Err(TapeError::NotReady(format!(
            "{} 仍有设备预留或注册",
            dev.identity()
        )));
    }
    pr_out(dev, SA_OUT_REGISTER, 0, 0, key.0)?;
    pr_out(dev, SA_OUT_RESERVE, PR_TYPE_EXCLUSIVE_ACCESS, key.0, 0)?;
    let after = read_handoff_status(dev)?;
    if after.keys != [key.0] || after.holder != Some((key.0, PR_TYPE_EXCLUSIVE_ACCESS)) {
        return Err(TapeError::NotReady(format!(
            "{} 重新加载预留未确认",
            dev.identity()
        )));
    }
    Ok(())
}

#[cfg(feature = "fdb")]
pub(crate) fn clear_reload_registration(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
) -> Result<()> {
    let before = read_handoff_status(dev)?;
    if before.keys.contains(&key.0) {
        if before.holder == Some((key.0, PR_TYPE_EXCLUSIVE_ACCESS)) {
            release_and_unregister(dev, key)?;
        } else {
            pr_out(dev, SA_OUT_REGISTER, 0, key.0, 0)?;
        }
        let after = read_handoff_status(dev)?;
        if after.keys.contains(&key.0) || after.holder.is_some_and(|(owner, _)| owner == key.0) {
            return Err(TapeError::NotReady(format!(
                "{} 本轮注册仍未清除",
                dev.identity()
            )));
        }
    }
    Ok(())
}

/// 这个错误是否意味着"已失去执行资格或无法再证明它"。为真时调用方必须停止，
/// 不得重试，也不得重新注册或抢占。
pub fn ownership_lost(e: &TapeError) -> bool {
    match e {
        TapeError::CommitFailed { source, .. } => ownership_lost(source),
        TapeError::ReservationConflict { .. } | TapeError::OwnershipLost { .. } => true,
        TapeError::ScsiWriteResidual { status, sense, .. } => {
            *status == crate::scsi::sg_io::SCSI_STATUS_RESERVATION_CONFLICT
                || (sense.sense_key == 0x06
                    && (sense.asc == 0x29
                        || (sense.asc == 0x2a && matches!(sense.ascq, 0x03..=0x05))))
        }
        // 2A/03 注册被抢占，2A/04 预留被释放，2A/05 预留被抢占；29/xx 上电或复位（预留可能已丢）
        TapeError::ScsiCommand {
            sense_key: 0x06,
            asc: 0x2A,
            ascq: 0x03..=0x05,
            ..
        } => true,
        TapeError::ScsiCommand {
            sense_key: 0x06,
            asc: 0x29,
            ..
        } => true,
        _ => false,
    }
}

#[cfg(test)]
mod bracketed_read_tests {
    use super::*;

    #[cfg(feature = "fdb")]
    #[test]
    fn fc_nexus_binding_rechecks_the_rtpi_when_only_wwpn_is_in_path_metadata() {
        use crate::scsi::{device::ScsiResult, sense::SenseInfo, transport::FcTargetPort};

        const TARGET: u64 = 0x5000_e111_7018_605d;
        struct FcPath(std::cell::Cell<u16>, std::cell::Cell<usize>);

        impl ScsiTransport for FcPath {
            fn identity(&self) -> &str {
                "bound FC target"
            }

            fn pr_initiator_port(&self) -> Option<u64> {
                Some(0x5000_0000_0000_0001)
            }

            fn pr_target_port(&self) -> Option<FcTargetPort> {
                Some(FcTargetPort {
                    wwpn: TARGET,
                    relative_id: None,
                })
            }

            fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }

            fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
                if matches!(cdb, [0x12, 0, ..]) {
                    self.1.set(self.1.get() + 1);
                    buf[..36].fill(b' ');
                    buf[0] = 8;
                    buf[4] = 31;
                    return Ok(ScsiResult {
                        status: 0,
                        sense: SenseInfo::from_bytes(&[]),
                        transferred: 36,
                        duration_ms: 0,
                    });
                }
                assert!(matches!(cdb, [0x12, 1, 0x83, ..]));
                let mut page = vec![0x08, 0x83, 0, 20, 0x01, 0x93, 0, 8];
                page.extend(TARGET.to_be_bytes());
                page.extend([0x01, 0x94, 0, 4, 0, 0]);
                page.extend(self.0.get().to_be_bytes());
                buf[..page.len()].copy_from_slice(&page);
                Ok(ScsiResult {
                    status: 0,
                    sense: SenseInfo::from_bytes(&[]),
                    transferred: page.len(),
                    duration_ms: 0,
                })
            }

            fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
                unreachable!()
            }
        }

        let path = FcPath(std::cell::Cell::new(2), std::cell::Cell::new(0));
        let inquiry = crate::scsi::inquiry::standard_inquiry(&path).unwrap();
        assert_eq!(
            FcPrNexus::try_read_after_inquiry(&path, Some(&inquiry))
                .unwrap()
                .unwrap()
                .relative_target,
            2
        );
        assert_eq!(path.1.get(), 1);
        let original = FcPrNexus::read(&path).unwrap();
        assert!(original.is_bound_to(&path).unwrap());
        path.0.set(1);
        assert!(!original.is_bound_to(&path).unwrap());
        assert_eq!(FcPrNexus::read(&path).unwrap().relative_target, 1);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn initial_readback_rejects_two_keys_claiming_one_fc_nexus() {
        use crate::scsi::onboarding_test_fixture::SimLibrary;

        let simulator = SimLibrary::new(1, 1, 1);
        let first = simulator.drive_as(0, 1);
        let duplicate = simulator.drive_as(0, 2);
        simulator.set_drive_pr_nexus(0, 2, first.pr_initiator_port().unwrap(), 1);
        pr_out(&first, SA_OUT_REGISTER, 0, 0, ReservationKey::new(1, 1).0).unwrap();
        pr_out(
            &duplicate,
            SA_OUT_REGISTER,
            0,
            0,
            ReservationKey::new(2, 1).0,
        )
        .unwrap();
        assert!(read_fc_registration_evidence(&first).is_err());
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn full_status_requires_complete_logical_unit_holder_descriptors() {
        let key = ReservationKey::new(1, 7).0;
        let mut raw = vec![0; 8 + 48];
        raw[..4].copy_from_slice(&7u32.to_be_bytes());
        raw[4..8].copy_from_slice(&48u32.to_be_bytes());
        raw[8..16].copy_from_slice(&key.to_be_bytes());
        raw[20] = 1;
        raw[21] = PR_TYPE_EXCLUSIVE_ACCESS;
        raw[28..32].copy_from_slice(&24u32.to_be_bytes());
        assert_eq!(
            parse_full_status(&raw).unwrap(),
            PrStatus {
                generation: 7,
                keys: vec![key],
                holder: Some((key, PR_TYPE_EXCLUSIVE_ACCESS)),
            }
        );
        assert!(parse_full_status(&raw[..55]).is_err());
        raw[28..32].copy_from_slice(&25u32.to_be_bytes());
        assert!(parse_full_status(&raw).is_err());
        raw[28..32].copy_from_slice(&24u32.to_be_bytes());
        raw[21] = 0x13;
        assert!(parse_full_status(&raw).is_err());
    }
}

#[cfg(test)]
#[test]
fn key_encodes_node_and_round() {
    let k = ReservationKey::new(2, 0x1234_5678_9abc);
    assert_eq!(k.0, 0x4C02_1234_5678_9ABC);
    assert_eq!(
        (k.node(), k.round(), k.is_ours()),
        (2, 0x1234_5678_9abc, true)
    );
    assert!(
        !ReservationKey(0x4000_0000_0a83_0948).is_ours(),
        "IBM LTFS 的 IPv4 键"
    );
    assert_ne!(
        ReservationKey::new(2, 7),
        ReservationKey::new(2, 8),
        "同节点新一轮得到新键"
    );
}

#[cfg(test)]
mod pr_in_tests {
    use super::*;
    use crate::scsi::{device::ScsiResult, sense::SenseInfo};

    struct Reply {
        action: u8,
        status: u8,
        declared: u32,
        transferred: usize,
    }

    impl ScsiTransport for Reply {
        fn identity(&self) -> &str {
            "fixed-pr"
        }
        fn execute_read(&self, cdb: &[u8], buf: &mut [u8], _: u32) -> Result<ScsiResult> {
            assert_eq!(cdb[0], 0x5e);
            let inject = cdb[1] == self.action;
            if inject {
                buf[4..8].copy_from_slice(&self.declared.to_be_bytes());
                if self.action == SA_IN_READ_RESERVATION {
                    buf[21] = PR_TYPE_EXCLUSIVE_ACCESS;
                }
            }
            Ok(ScsiResult {
                status: if inject { self.status } else { 0 },
                sense: SenseInfo::from_bytes(&[]),
                transferred: if inject { self.transferred } else { 8 },
                duration_ms: 1,
            })
        }
        fn execute_write(&self, _: &[u8], _: &[u8], _: u32) -> Result<ScsiResult> {
            panic!("不完整的 PR 证据不得触发 PR OUT")
        }
        fn execute_no_data(&self, _: &[u8], _: u32) -> Result<ScsiResult> {
            unreachable!()
        }
    }

    #[test]
    fn reject_failed_pr_in_even_with_complete_header() {
        for action in [SA_IN_READ_KEYS, SA_IN_READ_RESERVATION] {
            let dev = Reply {
                action,
                status: 2,
                declared: 0,
                transferred: 8,
            };
            assert!(matches!(
                read_status(&dev),
                Err(TapeError::ScsiCommand {
                    status: 2,
                    sense: Some(_),
                    ..
                })
            ));
        }
    }

    #[test]
    fn incomplete_pr_in_stops_before_registration() {
        for (action, declared, transferred) in [
            (SA_IN_READ_RESERVATION, 16, 23),
            (SA_IN_READ_RESERVATION, 16, 24),
            (SA_IN_READ_RESERVATION, 8, 16),
            (SA_IN_READ_KEYS, 16, 16),
            (SA_IN_READ_KEYS, 9, 17),
            (SA_IN_READ_KEYS, 0xfffffff8, 8),
            (SA_IN_READ_KEYS, 0, 1025),
        ] {
            let dev = Reply {
                action,
                status: 0,
                declared,
                transferred,
            };
            assert!(fence(&dev, ReservationKey::new(1, 2)).is_err());
        }
    }

    #[test]
    fn only_consistent_logical_unit_reservations_prove_ownership() {
        let observe = |generation, holder: u64, scope_type| {
            read_status_with(|action| {
                let mut data = vec![0u8; 24];
                if action == SA_IN_READ_KEYS {
                    data[7] = 8;
                    data[8..16].copy_from_slice(&7u64.to_be_bytes());
                    data.truncate(16);
                } else {
                    data[3] = generation;
                    data[7] = 16;
                    data[8..16].copy_from_slice(&holder.to_be_bytes());
                    data[21] = scope_type;
                }
                Ok(data)
            })
        };
        assert_eq!(observe(0, 7, 3).unwrap().holder, Some((7, 3)));
        assert!(observe(1, 7, 3).is_err());
        assert!(observe(0, 8, 3).is_err());
        assert!(observe(0, 7, 0x13).is_err());
        assert!(observe(0, 0, 3).is_err());
        assert!(observe(0, 7, 0).is_err());
        for kind in [7, 8] {
            assert_eq!(observe(0, 0, kind).unwrap().holder, Some((0, kind)));
            assert!(observe(0, 7, kind).is_err());
        }
    }
}
