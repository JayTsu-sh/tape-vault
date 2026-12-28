//! Read-only preview and durable intent for temporarily handing off a library.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBasis {
    pub cluster: String,
    pub namespace: Uuid,
    pub previous: Option<Uuid>,
    pub replica_scope: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReplicaImpact {
    pub id: Uuid,
    pub name: String,
    pub local_members: Vec<String>,
    pub other_libraries: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ReleasePreview {
    pub serial: String,
    pub basis: ReleaseBasis,
    pub replicated_pools: Vec<ReleaseReplicaImpact>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedLibraryRelease {
    pub operation: Uuid,
    pub preview: ReleasePreview,
}

impl PreparedLibraryRelease {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        crate::library::validate_physical_serial(&self.preview.serial)?;
        let basis = &self.preview.basis;
        if self.operation.is_nil()
            || basis.namespace.is_nil()
            || basis.previous.is_some_and(|id| id.is_nil())
            || !valid_identity(&basis.cluster)
            || !valid_identity(&basis.replica_scope)
        {
            return Err("暂时交还请求的原操作、目录或多副本预览无效");
        }
        Ok(())
    }
}

fn valid_identity(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|c| c.is_ascii_hexdigit())
}
