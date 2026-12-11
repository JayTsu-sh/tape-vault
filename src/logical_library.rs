//! 逻辑带库请求和目录共享同一套资源规则。

pub use tape_rs_domain::library::{
    ChangeLogicalLibrary, CreateLogicalLibrary, LogicalLibraryResources, ReplaceLogicalLibrary,
};
pub(crate) use tape_rs_domain::library::{MAX_RESOURCES, valid_name};

pub(crate) const MAX_REQUEST_BYTES: usize = 90_000;
