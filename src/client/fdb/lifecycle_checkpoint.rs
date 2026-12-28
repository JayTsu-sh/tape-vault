use super::*;
use serde::{Serialize, de::DeserializeOwned};

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(super) fn save_new(path: &Path, value: &impl Serialize, limit: usize) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| invalid("带库请求无法编码"))?;
    if bytes.len() > limit {
        return Err(invalid("带库请求文件过长"));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    File::open(parent(path))?.sync_all()?;
    Ok(())
}

pub(super) fn load<T: DeserializeOwned>(path: &Path, limit: usize) -> Result<T> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("带库请求须为本地普通文件"));
    }
    let mut bytes = Vec::new();
    (&file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("带库请求文件过长"));
    }
    let value = serde_json::from_slice(&bytes).map_err(|_| invalid("带库请求文件无效"))?;
    // An interrupted preparation also needs a durable checkpoint before submitting.
    file.sync_all()?;
    File::open(parent(path))?.sync_all()?;
    Ok(value)
}
