//! Node-local runtime settings. File I/O and TOML parsing never run on S3 workers.
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tape_rs::daemon::http::s3::RequestLimit;

const MAX_BYTES: u64 = 64 * 1024;
const KEY: &str = "s3-max-inflight";

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn read(path: &Path) -> io::Result<usize> {
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid("配置路径必须是普通文件"));
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_BYTES {
        return Err(invalid("配置文件超过 64 KiB"));
    }
    let doc = toml_edit::Document::parse(text)
        .map_err(|e| invalid(format!("TOML 配置无效: {}", e.message())))?;
    if let Some((name, _)) = doc.iter().find(|(name, _)| *name != KEY) {
        return Err(invalid(format!("不支持的配置项 {name}")));
    }
    match doc.get(KEY) {
        None => Ok(RequestLimit::DEFAULT),
        Some(item) => item
            .as_integer()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| invalid("s3-max-inflight 须为 1 到 256 的整数")),
    }
}

pub(super) fn load(path: Option<&Path>, fixed: Option<u16>) -> io::Result<Arc<RequestLimit>> {
    let limit = Arc::new(RequestLimit::default());
    let Some(path) = path else {
        if let Some(n) = fixed {
            limit.set(usize::from(n))?;
        }
        return Ok(limit);
    };
    let apply = |path: &Path, limit: &RequestLimit| {
        let value = read(path)?;
        let old = limit.set(value)?;
        Ok::<_, io::Error>((old, value))
    };
    apply(path, &limit)
        .map_err(|e| io::Error::new(e.kind(), format!("读取配置 {} 失败: {e}", path.display())))?;
    let path = path.to_owned();
    let weak = Arc::downgrade(&limit);
    std::thread::Builder::new()
        .name("ltfsd-config".into())
        .spawn(move || {
            let mut failed = false;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let Some(limit) = weak.upgrade() else { break };
                match apply(&path, &limit) {
                    Ok((old, value)) => {
                        if failed || old != value {
                            log::info!(
                                "动态配置 {} 已生效，s3-max-inflight = {value}",
                                path.display()
                            );
                        }
                        failed = false;
                    }
                    Err(e) if !failed => {
                        log::warn!("动态配置 {} 加载失败，保留上次有效值: {e}", path.display());
                        failed = true;
                    }
                    Err(_) => {}
                }
            }
        })?;
    Ok(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Instant;

    #[test]
    fn rejects_bad_toml_and_limits_before_startup() {
        let path = std::env::temp_dir().join(format!("ltfsd-{}.toml", uuid::Uuid::new_v4()));
        assert!(load(Some(&path), None).is_err());
        for text in [
            "s3-max-inflight = 0",
            "s3-max-inflight = 257",
            "s3-max-inflight = -1",
            "s3-max-inflight = \"16\"",
            "s3-max-inflight = 1\ns3-max-inflight = 2",
            "s3-max-inflight =",
            "s3-max-inflght = 4",
            &" ".repeat(65537),
        ] {
            fs::write(&path, text).unwrap();
            assert!(load(Some(&path), None).is_err());
        }
        fs::remove_file(path).unwrap();
        assert_eq!(load(None, Some(24)).unwrap().current(), 24);
        assert_eq!(load(None, None).unwrap().current(), RequestLimit::DEFAULT);
    }

    #[test]
    fn reload_toml_after_atomic_replace_and_failed_update() {
        let path = std::env::temp_dir().join(format!("ltfsd-{}.toml", uuid::Uuid::new_v4()));
        let update = |text| {
            let tmp = path.with_extension("new");
            fs::write(&tmp, text).unwrap();
            fs::rename(tmp, &path).unwrap();
        };
        update("# defaults\n");
        let gate = load(Some(&path), None).unwrap();
        assert_eq!(gate.current(), RequestLimit::DEFAULT);
        let wait_for = |expected| {
            let end = Instant::now() + Duration::from_secs(6);
            while gate.current() != expected {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        update("s3-max-inflight = 1 # slow\n");
        wait_for(1);
        update("s3-max-inflight = 0");
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(gate.current(), 1);
        update("s3-max-inflight = 32");
        wait_for(32);
        update("# restore default\n");
        wait_for(RequestLimit::DEFAULT);
        fs::remove_file(path).unwrap();
    }
}
