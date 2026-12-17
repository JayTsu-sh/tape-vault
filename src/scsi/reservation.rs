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
use crate::scsi::transport::ScsiTransport;

mod successor_capture;
pub use successor_capture::{CaptureOutcome, CaptureRequest, capture_b_pr_evidence};

/// Exclusive Access：非持有者的介质命令全部被拒绝（Write Exclusive 仍允许读和定位）。
pub const PR_TYPE_EXCLUSIVE_ACCESS: u8 = 0x03;

const SA_IN_READ_KEYS: u8 = 0x00;
const SA_IN_READ_RESERVATION: u8 = 0x01;
#[cfg(feature = "fdb")]
pub(crate) const SA_IN_READ_FULL_STATUS: u8 = 0x03;
const SA_OUT_REGISTER: u8 = 0x00;
const SA_OUT_RESERVE: u8 = 0x01;
const SA_OUT_RELEASE: u8 = 0x02;
const SA_OUT_PREEMPT: u8 = 0x04;
const SA_OUT_PREEMPT_ABORT: u8 = 0x05;
const SA_OUT_REGISTER_IGNORE: u8 = 0x06;

const PR_TIMEOUT_MS: u32 = 30_000;

/// PR 命令自己的 UNIT ATTENTION 处理：全部越过，包括 2A/03—05。
/// 这些信号在这里是历史（上一次被抢占时留下的），而本模块接下来读到的注册表才是现状；
/// `verify_holder` 读到的现状不对就会报失去资格，所以越过它们不会掩盖问题。
fn through_unit_attention<T>(
    what: &str,
    dev: &dyn ScsiTransport,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let mut seen = 0;
    loop {
        match f() {
            Err(TapeError::ScsiCommand {
                sense_key: 0x06,
                asc,
                ascq,
                ..
            }) if seen < 8 => {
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
    let mut buf = vec![0u8; 1024];
    let c = cdb::persistent_reserve_in(service_action, buf.len() as u16);
    let r = dev.execute_read(&c, &mut buf, PR_TIMEOUT_MS)?;
    buf.truncate(r.transferred);
    Ok(buf)
}

fn pr_out(dev: &dyn ScsiTransport, sa: u8, pr_type: u8, key: u64, sa_key: u64) -> Result<()> {
    let mut param = [0u8; 24];
    param[0..8].copy_from_slice(&key.to_be_bytes());
    param[8..16].copy_from_slice(&sa_key.to_be_bytes());
    let c = cdb::persistent_reserve_out(sa, pr_type, param.len() as u32);
    through_unit_attention("PERSISTENT RESERVE OUT", dev, || {
        dev.execute_write(&c, &param, PR_TIMEOUT_MS)
    })?;
    Ok(())
}

/// 读注册表与预留持有者。只读，任何发起方都可以执行。
pub fn read_status(dev: &dyn ScsiTransport) -> Result<PrStatus> {
    read_status_with(|action| pr_in(dev, action))
}

fn read_status_with(pr_in: impl Fn(u8) -> Result<Vec<u8>>) -> Result<PrStatus> {
    let k = pr_in(SA_IN_READ_KEYS)?;
    if k.len() < 8 {
        return Err(TapeError::InvalidResponse {
            expected: 8,
            actual: k.len(),
        });
    }
    let generation = u32::from_be_bytes([k[0], k[1], k[2], k[3]]);
    let add = u32::from_be_bytes([k[4], k[5], k[6], k[7]]) as usize;
    let end = (8 + add).min(k.len());
    let keys = k[8..end]
        .as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(u64::from_be_bytes)
        .collect();

    let r = pr_in(SA_IN_READ_RESERVATION)?;
    if r.len() < 8 {
        return Err(TapeError::InvalidResponse {
            expected: 8,
            actual: r.len(),
        });
    }
    let add = u32::from_be_bytes([r[4], r[5], r[6], r[7]]) as usize;
    let holder = if add >= 16 && r.len() >= 24 {
        let key = u64::from_be_bytes(r[8..16].try_into().expect("8 bytes"));
        Some((key, r[21] & 0x0F))
    } else {
        None
    };
    Ok(PrStatus {
        generation,
        keys,
        holder,
    })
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
    fence_inner(dev, key, FenceTarget::Any)
}

/// A drive-specific handover needs an actual PREEMPT AND ABORT of the
/// original holder. A disappearing or transferred registration is insufficient.
#[cfg(feature = "fdb")]
pub(crate) fn fence_expected(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    prior: Option<ReservationKey>,
) -> Result<FenceOutcome> {
    fence_inner(dev, key, FenceTarget::Known(prior))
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
) -> Result<FenceOutcome> {
    let before = match read_status(dev) {
        Ok(s) => s,
        Err(e) if is_unsupported(&e) => return Ok(FenceOutcome::Unsupported),
        Err(e) => return Err(e),
    };
    if !target.matches(&before, None) {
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
    pr_out(dev, register, 0, 0, key.0)?;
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
    verify_reported_holder(dev, key, read_status(dev)?)
}

/// 首次上线须核验一致 PR 快照中的唯一注册与对应独占预留。
#[cfg(feature = "fdb")]
pub(crate) fn verify_initial_online_holder(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
) -> Result<()> {
    let observed = read_strict_status(dev)?;
    let sole_registration = observed.keys.as_slice() == [key.0];
    verify_reported_holder(dev, key, observed)?;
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
    use crate::scsi::{device::ScsiResult, sim::SimTransport};
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum ReadFault {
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
        fn identity(&self) -> &str {
            self.0.identity()
        }

        fn execute_read(&self, cdb: &[u8], data: &mut [u8], timeout: u32) -> Result<ScsiResult> {
            let mut reply = self.0.execute_read(cdb, data, timeout)?;
            if cdb[0] != crate::scsi::cdb::opcode::PERSISTENT_RESERVE_IN {
                return Ok(reply);
            }
            let mut pending = self.1.lock().unwrap();
            match (*pending, cdb[1] & 0x1f) {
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
        if !self.legacy.get() {
            match observe(SA_IN_READ_FULL_STATUS) {
                Ok(raw) => return verify_reported_holder(dev, key, parse_full_status(&raw)?),
                Err(error) if full_status_unsupported(&error) => self.legacy.set(true),
                Err(error) => return Err(error),
            }
        }
        verify_reported_holder(dev, key, read_status_with(observe)?)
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
    const HEADER_BYTES: usize = 8;
    const DESCRIPTOR_BYTES: usize = 24;
    let header = raw.get(..HEADER_BYTES).ok_or(TapeError::InvalidResponse {
        expected: HEADER_BYTES,
        actual: raw.len(),
    })?;
    let generation = u32::from_be_bytes(header[..4].try_into().expect("PR generation"));
    let payload_bytes = u32::from_be_bytes(header[4..].try_into().expect("PR length")) as usize;
    let mut remaining =
        raw[HEADER_BYTES..]
            .get(..payload_bytes)
            .ok_or(TapeError::InvalidResponse {
                expected: HEADER_BYTES.saturating_add(payload_bytes),
                actual: raw.len(),
            })?;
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

/// For a bracketed read, Unit Attention invalidates the previous observation
/// even if the current PR holder would still match after a retry.
#[cfg(any(feature = "fdb", test))]
pub(crate) fn verify_holder_without_ua_retry(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
) -> Result<()> {
    verify_reported_holder(
        dev,
        key,
        read_status_with(|action| pr_in_once(dev, action))?,
    )
}

fn verify_reported_holder(
    dev: &dyn ScsiTransport,
    key: ReservationKey,
    st: PrStatus,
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

/// 严格读取设备 PR 注册表与预留持有者：
/// 校验 8 字节响应头、描述符附加长度对齐与截断、两次 READ 间 generation 一致性，
/// 以及预留持有者键必须存在于已注册键列表中。
pub fn read_strict_status(dev: &dyn ScsiTransport) -> Result<PrStatus> {
    let keys = pr_in(dev, SA_IN_READ_KEYS)?;
    let reservation = pr_in(dev, SA_IN_READ_RESERVATION)?;
    for (raw, descriptor) in [
        (&keys, SA_IN_READ_KEYS),
        (&reservation, SA_IN_READ_RESERVATION),
    ] {
        let header = raw.get(..8).ok_or(TapeError::InvalidResponse {
            expected: 8,
            actual: raw.len(),
        })?;
        let length = u32::from_be_bytes(header[4..8].try_into().expect("PR 响应头"));
        if if descriptor == SA_IN_READ_KEYS {
            length % 8 != 0
        } else {
            !matches!(length, 0 | 16)
        } {
            return Err(TapeError::NotReady("PR 描述符长度不正确".into()));
        }
        if raw.len() - 8 < length as usize {
            return Err(TapeError::InvalidResponse {
                expected: 8 + length as usize,
                actual: raw.len(),
            });
        }
        if descriptor == SA_IN_READ_RESERVATION && length == 16 && raw[21] & 0xF0 != 0 {
            return Err(TapeError::NotReady("PR 预留范围不是逻辑单元".into()));
        }
    }
    if keys[..4] != reservation[..4] {
        return Err(TapeError::NotReady("PR 注册表在读取期间变化".into()));
    }
    let status = read_status_with(|action| {
        Ok(if action == SA_IN_READ_KEYS {
            keys.clone()
        } else {
            reservation.clone()
        })
    })?;
    if status
        .holder
        .is_some_and(|(key, _)| key != 0 && !status.keys.contains(&key))
    {
        return Err(TapeError::NotReady(
            "PR 持有者和注册表在读取期间不一致".into(),
        ));
    }
    Ok(status)
}

/// 交还和加载须拒绝截断的注册表。普通 HA 接管继续使用原读回策略。
#[cfg(any(feature = "fdb", test))]
pub(crate) fn read_handoff_status(dev: &dyn ScsiTransport) -> Result<PrStatus> {
    read_strict_status(dev)
}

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
    use crate::scsi::sim::{Fault, FaultAction, SimLibrary};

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

    #[cfg(feature = "fdb")]
    #[test]
    fn read_holder_check_falls_back_once_on_confirmed_unsupported_service_action() {
        let drive = SimLibrary::new(1, 1, 1).drive(0);
        let key = ReservationKey::new(1, 7);
        fence(&drive, key).unwrap();
        let check = ReadHolderCheck::default();
        let start = drive.command_log().len();
        check.verify(&drive, key, || Ok(())).unwrap();
        assert_eq!(drive.command_log().len(), start + 3);
        check.verify(&drive, key, || Ok(())).unwrap();
        assert_eq!(
            drive.command_log()[start..],
            [cdb::opcode::PERSISTENT_RESERVE_IN; 5]
        );
        assert!(ownership_lost(
            &check
                .verify(&drive, ReservationKey::new(1, 8), || Ok(()))
                .unwrap_err()
        ));
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn legacy_read_holder_check_stops_if_authority_expires_between_commands() {
        let drive = SimLibrary::new(1, 1, 1).drive(0);
        let key = ReservationKey::new(1, 7);
        fence(&drive, key).unwrap();
        let check = ReadHolderCheck::default();
        check.verify(&drive, key, || Ok(())).unwrap();

        let before = drive.command_log().len();
        let authorized = std::cell::Cell::new(true);
        let result = check.verify(&drive, key, || {
            if authorized.replace(false) {
                Ok(())
            } else {
                Err(TapeError::NotReady(
                    "测试读许可在第一条 PR IN 后到期".into(),
                ))
            }
        });
        assert!(matches!(result, Err(TapeError::NotReady(_))));
        assert_eq!(drive.command_log().len(), before + 1);
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn legacy_read_holder_check_does_not_consume_unit_attention() {
        let drive = SimLibrary::new(1, 1, 1).drive(0);
        let key = ReservationKey::new(1, 7);
        fence(&drive, key).unwrap();
        let check = ReadHolderCheck::default();
        check.verify(&drive, key, || Ok(())).unwrap();

        let before = drive.command_log().len();
        drive.inject(Fault {
            opcode: cdb::opcode::PERSISTENT_RESERVE_IN,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        assert!(matches!(
            check.verify(&drive, key, || Ok(())),
            Err(TapeError::ScsiCommand {
                sense_key: 6,
                asc: 0x29,
                ascq: 0,
                ..
            })
        ));
        assert_eq!(drive.command_log().len(), before + 1);
    }

    #[test]
    fn reload_loses_a_reserve_race_without_preempting() {
        use crate::scsi::device::ScsiResult;

        struct ForeignReservation<'a> {
            local: &'a dyn ScsiTransport,
            foreign: &'a dyn ScsiTransport,
            key: ReservationKey,
        }

        impl ScsiTransport for ForeignReservation<'_> {
            fn identity(&self) -> &str {
                self.local.identity()
            }

            fn execute_no_data(&self, cdb: &[u8], timeout: u32) -> Result<ScsiResult> {
                self.local.execute_no_data(cdb, timeout)
            }

            fn execute_read(
                &self,
                cdb: &[u8],
                data: &mut [u8],
                timeout: u32,
            ) -> Result<ScsiResult> {
                self.local.execute_read(cdb, data, timeout)
            }

            fn execute_write(&self, cdb: &[u8], data: &[u8], timeout: u32) -> Result<ScsiResult> {
                let result = self.local.execute_write(cdb, data, timeout)?;
                if cdb[0] == crate::scsi::cdb::opcode::PERSISTENT_RESERVE_OUT
                    && cdb[1] & 0x1f == SA_OUT_REGISTER
                {
                    pr_out(self.foreign, SA_OUT_REGISTER, 0, 0, self.key.0)?;
                    pr_out(
                        self.foreign,
                        SA_OUT_RESERVE,
                        PR_TYPE_EXCLUSIVE_ACCESS,
                        self.key.0,
                        0,
                    )?;
                }
                Ok(result)
            }
        }

        let lib = SimLibrary::new(1, 1, 1);
        let local = lib.drive_as(0, 1);
        let foreign = lib.drive_as(0, 2);
        let key = ReservationKey(0x2300_0000_0000_0001);
        let racing = ForeignReservation {
            local: &local,
            foreign: &foreign,
            key,
        };
        assert!(matches!(
            reserve_for_reload(&racing, ReservationKey::new(1, 2)),
            Err(TapeError::ReservationConflict { .. })
        ));
        verify_holder(&foreign, key).unwrap();
    }

    #[cfg(feature = "fdb")]
    #[test]
    fn expected_takeover_cannot_replace_the_holder_on_the_same_initiator() {
        use crate::scsi::sim::SimCartridge;
        use crate::tape::commands::TapeDrive;

        let library = SimLibrary::new(1, 1, 1);
        library
            .insert_cartridge(SimCartridge::blank("SAME01L8", 64 << 20), 0)
            .unwrap();
        library.load_into_drive("SAME01L8", 0).unwrap();

        let original = library.drive_as(0, 7);
        let successor = library.drive_as(0, 7);
        let different_initiator = library.drive_as(0, 8);
        let drive = TapeDrive::new(&original);
        let old_key = ReservationKey::new(1, 10);
        let new_key = ReservationKey::new(1, 11);
        assert!(matches!(
            fence(&original, old_key).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        drive.write_block(b"first").unwrap();
        drive.write_block(b"second").unwrap();
        drive.rewind().unwrap();
        verify_holder(&original, old_key).unwrap();

        let mut data = [0; 32];
        let count = drive.read_block(&mut data).unwrap();
        assert_eq!(&data[..count], b"first");
        let reservation = read_status(&original).unwrap();
        assert!(matches!(
            fence_expected(&successor, new_key, Some(old_key)),
            Err(TapeError::ReservationConflict { .. })
        ));
        assert_eq!(read_status(&original).unwrap(), reservation);
        verify_holder(&original, old_key).unwrap();
        assert!(ownership_lost(
            &TapeDrive::new(&different_initiator)
                .read_block(&mut data)
                .unwrap_err()
        ));

        assert!(matches!(
            fence_expected(&different_initiator, new_key, Some(old_key)).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        assert!(ownership_lost(&drive.read_block(&mut data).unwrap_err()));
        // The refused takeover and the fenced old handle left the position alone.
        let count = TapeDrive::new(&different_initiator)
            .read_block(&mut data)
            .unwrap();
        assert_eq!(&data[..count], b"second");
    }

    #[test]
    fn holder_check_without_ua_retry_preserves_live_reservation() {
        let library = SimLibrary::new(1, 1, 1);
        let drive = library.drive(0);
        let key = ReservationKey::new(1, 7);
        assert!(matches!(
            fence(&drive, key).unwrap(),
            FenceOutcome::Fenced { .. }
        ));
        let before = drive.command_log().len();
        drive.inject(Fault {
            opcode: cdb::opcode::PERSISTENT_RESERVE_IN,
            action: FaultAction::CheckCondition {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
            },
            after: 0,
            remaining: 1,
        });
        assert!(matches!(
            verify_holder_without_ua_retry(&drive, key),
            Err(TapeError::ScsiCommand {
                sense_key: 6,
                asc: 0x28,
                ascq: 0,
                ..
            })
        ));
        assert_eq!(
            drive.command_log().len(),
            before + 1,
            "UA must not retry PR IN"
        );
        verify_holder_without_ua_retry(&drive, key).unwrap();
        assert!(matches!(
            verify_holder_without_ua_retry(&drive, ReservationKey::new(1, 8)),
            Err(TapeError::OwnershipLost { .. }),
        ));
    }
}
