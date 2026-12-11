//! Shared policy validation for both management requests and stored settings.
use super::{CatalogError, Result, valid_media_restriction, validate_pool_name};
use serde_json::Value;
use tape_rs_domain::drive_roles::DriveRoles;

#[derive(Clone, Copy)]
pub(super) enum PolicyResource {
    Pool,
    Drive,
}

pub(super) fn validate_patch(value: &Value, resource: PolicyResource) -> Result<()> {
    let fields = value
        .as_object()
        .filter(|v| !v.is_empty())
        .ok_or(CatalogError::Invalid("策略 patch 必须是非空对象"))?;
    for (key, value) in fields {
        let good = match (resource, key.as_str()) {
            (PolicyResource::Pool, "name") => value
                .as_str()
                .is_some_and(|name| validate_pool_name(name).is_ok()),
            (PolicyResource::Pool, "file_limit") => value.as_u64().is_some_and(|n| n > 0),
            (PolicyResource::Pool, "media_restriction") => {
                value.as_str().is_some_and(valid_media_restriction)
            }
            (PolicyResource::Pool, "mount_limit" | "low_space_warning_threshold") => {
                value.as_u64().is_some_and(|n| n <= 32767)
            }
            (PolicyResource::Pool, "low_space_warning_enabled" | "no_space_warning_enabled")
            | (PolicyResource::Drive, "enabled") => value.is_boolean(),
            (PolicyResource::Drive, "role") => value.as_str().and_then(DriveRoles::parse).is_some(),
            _ => false,
        };
        if !good {
            return Err(CatalogError::Invalid("策略字段、类型或范围无效"));
        }
    }
    Ok(())
}
