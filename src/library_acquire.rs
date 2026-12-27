//! Prepared intent for acquiring a physical library without guessing its current lifecycle.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AcquireTarget {
    Initial {
        previous: Option<Uuid>,
    },
    Onboarding {
        namespace: Uuid,
    },
    Released {
        namespace: Uuid,
        release: Uuid,
    },
    Loading {
        namespace: Uuid,
        release: Uuid,
        operation: Uuid,
    },
    Online {
        namespace: Uuid,
        operation: Option<Uuid>,
    },
    Busy {
        namespace: Uuid,
        operation: Uuid,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedLibraryAcquire {
    pub serial: String,
    pub operation: Uuid,
    pub target: AcquireTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_resume: Option<bool>,
}

impl PreparedLibraryAcquire {
    pub fn validate(&self) -> Result<(), &'static str> {
        crate::library::validate_physical_serial(&self.serial)?;
        if self.operation.is_nil() {
            return Err("取得操作 UUID 不能为空");
        }
        if matches!(self.target, AcquireTarget::Busy { .. }) {
            return Err("带库交还尚未完成");
        }
        if let Some(name) = &self.name {
            crate::library::validate_onboard_name(name)?;
        }
        if !matches!(
            self.target,
            AcquireTarget::Initial { .. } | AcquireTarget::Onboarding { .. }
        ) && (self.name.is_some() || self.auto_resume.is_some())
        {
            return Err("已有目录的接回或上线查询不接受首次纳管选项");
        }
        Ok(())
    }

    pub fn task_id(&self) -> Option<crate::library_task_id::LibraryTaskId> {
        let (namespace, operation) = match self.target {
            AcquireTarget::Initial { .. } => (self.operation, None),
            AcquireTarget::Onboarding { namespace } => (namespace, None),
            AcquireTarget::Released { namespace, .. } => (namespace, Some(self.operation)),
            AcquireTarget::Loading {
                namespace,
                operation,
                ..
            } => (namespace, Some(operation)),
            AcquireTarget::Online { .. } | AcquireTarget::Busy { .. } => return None,
        };
        Some(crate::library_task_id::LibraryTaskId {
            serial: self.serial.clone(),
            namespace,
            operation,
        })
    }
}
