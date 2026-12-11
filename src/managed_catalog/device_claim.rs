use super::{CatalogError, Result};
use crate::scsi::reservation::ReservationKey;

/// A node and takeover round for a device. Current permission is checked separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct DeviceClaim {
    pub(crate) node: u8,
    pub(crate) round: u64,
}

impl DeviceClaim {
    pub(crate) fn reservation(self) -> ReservationKey {
        ReservationKey::new(self.node, self.round)
    }

    pub(super) fn validate(self) -> Result<()> {
        if self.node == 0 || !(1..=0xffff_ffff_ffff).contains(&self.round) {
            return Err(CatalogError::Invalid("驱动器 owner 节点或代次无效"));
        }
        Ok(())
    }
}
