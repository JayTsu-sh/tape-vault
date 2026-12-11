//! Native reclaim executor continuation. Temporary completion ledgers have a
//! durable cleanup queue and are drained before ordinary takeover recovery.
use super::*;
#[path = "reclaim_driver.rs"]
mod driver;
#[cfg(test)]
pub(super) use driver::arm_original_probe_seal_for_test;
#[cfg(test)]
pub(super) use driver::probe_original_for_test;
pub(in crate::daemon) use driver::{
    FreshReclaimGroupIo, ObserveReclaimGroupIo, OriginalAttemptProbeIo, drive_pair_copy_step,
};
#[cfg(test)]
pub(super) use driver::{OriginalS4StopFacts, arm_original_checkpoint_s4_stop_for_test};
#[cfg(test)]
pub(super) use driver::{
    ReadbackSealMode, arm_readback_seal_for_test, observe_group_read_for_test,
};
