//! 物理带库生命周期任务的公开标识，与目录内的管理任务标识独立。

use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub struct LibraryTaskId {
    pub serial: String,
    pub namespace: Uuid,
    /// 首次纳管由目录 UUID 标识。交还和接回各有自己的操作 UUID。
    pub operation: Option<Uuid>,
}

impl LibraryTaskId {
    pub fn has_prefix(id: &str) -> bool {
        id.starts_with("onboard:") || id.starts_with("handoff:")
    }
}

impl fmt::Display for LibraryTaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.operation {
            Some(operation) => write!(f, "handoff:{}:{}:{operation}", self.serial, self.namespace),
            None => write!(f, "onboard:{}:{}", self.serial, self.namespace),
        }
    }
}

impl FromStr for LibraryTaskId {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let error = "带库生命周期任务号无效";
        let uuid = |part: &str| {
            Uuid::parse_str(part)
                .ok()
                .filter(|id| !id.is_nil() && id.to_string() == part)
                .ok_or(error)
        };
        let mut parts = text.split(':');
        let kind = parts.next().ok_or(error)?;
        let serial = parts.next().ok_or(error)?;
        crate::library::validate_physical_serial(serial)?;
        let namespace = uuid(parts.next().ok_or(error)?)?;
        let operation = match (kind, parts.next(), parts.next()) {
            ("onboard", None, None) => None,
            ("handoff", Some(operation), None) => Some(uuid(operation)?),
            _ => return Err(error),
        };
        Ok(Self {
            serial: serial.to_owned(),
            namespace,
            operation,
        })
    }
}
