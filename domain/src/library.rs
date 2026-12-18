//! 逻辑带库的资源、名称与选择规则。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_RESOURCES: usize = 4096;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalLibraryResources {
    pub drives: Vec<String>,
    /// Absolute addresses in the physical library's storage element range.
    pub storage_slots: Vec<u16>,
    /// Absolute addresses in the physical library's import/export element range.
    pub ie_slots: Vec<u16>,
}

impl LogicalLibraryResources {
    /// 检查每项资源是否存在于物理库对应的元素类型中。
    pub fn belongs_to(&self, physical: &Self) -> bool {
        self.drives.iter().all(|id| physical.drives.contains(id))
            && self
                .storage_slots
                .iter()
                .all(|addr| physical.storage_slots.contains(addr))
            && self
                .ie_slots
                .iter()
                .all(|addr| physical.ie_slots.contains(addr))
    }

    /// 一次重新分配需要释放的资源。删除逻辑带库时释放其全部资源。
    pub fn removed_by(&self, replacement: Option<&Self>) -> Self {
        let Some(replacement) = replacement else {
            return self.clone();
        };
        Self {
            drives: self
                .drives
                .iter()
                .filter(|id| !replacement.drives.contains(id))
                .cloned()
                .collect(),
            storage_slots: self
                .storage_slots
                .iter()
                .copied()
                .filter(|addr| !replacement.storage_slots.contains(addr))
                .collect(),
            ie_slots: self
                .ie_slots
                .iter()
                .copied()
                .filter(|addr| !replacement.ie_slots.contains(addr))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLogicalLibrary {
    pub version: u8,
    pub id: Uuid,
    pub name: String,
    pub resources: LogicalLibraryResources,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReplaceLogicalLibrary {
    pub name: String,
    pub resources: LogicalLibraryResources,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeLogicalLibrary {
    pub version: u8,
    pub operation: Uuid,
    pub revision: u64,
    pub replacement: Option<ReplaceLogicalLibrary>,
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !matches!(name, "." | "..")
        && name.trim() == name
        && !name.contains('/')
        && !name.chars().any(char::is_control)
        && Uuid::parse_str(name).is_err()
}

impl CreateLogicalLibrary {
    pub fn normalize(&mut self) -> Result<(), &'static str> {
        if self.resources.drives.is_empty()
            && self.resources.storage_slots.is_empty()
            && self.resources.ie_slots.is_empty()
        {
            return Err("逻辑带库资源数量或驱动器序列号无效");
        }
        self.normalize_stored()
    }

    /// Moving the last exclusive I/E slot to physical sharing may leave an
    /// existing library without exclusive resources. New requests still need one.
    pub fn normalize_stored(&mut self) -> Result<(), &'static str> {
        if self.version != 1 || self.id.is_nil() || !valid_name(&self.name) {
            return Err("逻辑带库版本、UUID 或名称无效");
        }
        let resources = &mut self.resources;
        let count =
            resources.drives.len() + resources.storage_slots.len() + resources.ie_slots.len();
        if count > MAX_RESOURCES
            || resources.drives.iter().any(|drive| {
                drive.is_empty()
                    || drive.len() > 255
                    || drive.contains('/')
                    || drive.chars().any(|c| c.is_whitespace() || c.is_control())
            })
        {
            return Err("逻辑带库资源数量或驱动器序列号无效");
        }
        fn unique<T: Ord>(items: &mut [T]) -> bool {
            items.sort_unstable();
            !items.windows(2).any(|pair| pair[0] == pair[1])
        }
        if !unique(&mut resources.drives)
            || !unique(&mut resources.storage_slots)
            || !unique(&mut resources.ie_slots)
            || resources
                .storage_slots
                .iter()
                .any(|slot| resources.ie_slots.binary_search(slot).is_ok())
        {
            return Err("逻辑带库请求含重复资源");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_only_library_is_readable_but_not_creatable_without_resources() {
        let mut library = CreateLogicalLibrary {
            version: 1,
            id: Uuid::from_u128(1),
            name: "archive".into(),
            resources: LogicalLibraryResources {
                drives: vec![],
                storage_slots: vec![],
                ie_slots: vec![101],
            },
        };
        library.normalize().unwrap();
        library.resources.ie_slots.clear();
        assert!(library.normalize().is_err());
        library.normalize_stored().unwrap();
    }

    #[test]
    fn inventory_and_replacement_preserve_element_kind() {
        let original = LogicalLibraryResources {
            drives: vec!["DRIVE".into()],
            storage_slots: vec![10],
            ie_slots: vec![20],
        };
        let replacement = LogicalLibraryResources {
            drives: vec!["DRIVE".into()],
            ie_slots: vec![10],
            ..Default::default()
        };
        assert!(original.belongs_to(&original));
        assert!(!replacement.belongs_to(&original));
        assert_eq!(original.removed_by(Some(&replacement)).storage_slots, [10]);
        assert_eq!(original.removed_by(None), original);
    }
}
