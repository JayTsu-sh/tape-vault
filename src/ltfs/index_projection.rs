//! Project a volume index into path records for catalog reconciliation.
use std::collections::BTreeMap;

use serde_json::Value;

use super::index::LtfsIndex;
use super::volume::{XATTR_DELETED_PATH, XATTR_VERSION, is_tombstone_path};

/// 从卷索引投影得到的路径、版本和元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumePathRecord {
    pub path: String,
    pub length: u64,
    /// 十六进制小写；没有哈希属性的文件为空串
    pub sha256: String,
    /// 这一份内容的版本 (轮次, 序号)，取自带上的 `tapers.version`。见 `ltfs::volume::XATTR_VERSION`。
    /// 目录按它取大者：同一路径的多份物理副本（重写、回收搬迁）里只有最新的一份算数。
    pub version: (u64, u64),
    /// 墓碑：该路径在这个版本被删除（带上是 `.tapers/deleted/<哈希>`，见 `ltfs::volume::TOMBSTONE_DIR`）。
    /// 与文件按同一套版本比较，版本更高者胜。
    pub deleted: bool,
    /// 原始索引修改时间与 xattr；旧日志未缓存时为 null。
    pub metadata: Value,
}

/// 一盘带索引里的全部目录记录与活着的字节数。墓碑按它记的被删路径报告（`deleted`），
/// 墓碑目录下没有 `tapers.deletedPath` 的文件不认。同一盘带上一个路径只应有一条记录
/// （写入会去掉同带上的墓碑，删除会去掉同带上的文件）。外部 LTFS 改回旧名时
/// 可能保留私有墓碑；此时原生节点是本卷现状，优先于墓碑，但不提升其跨带版本。
pub fn project_volume_index(index: &LtfsIndex) -> (Vec<VolumePathRecord>, u64) {
    let mut by_path: BTreeMap<String, VolumePathRecord> = BTreeMap::new();
    let mut bytes = 0u64;
    index.walk_files(|p, f| {
        let version = f.xattr(XATTR_VERSION).and_then(parse_index_version).unwrap_or((0, 0));
        let rec = if is_tombstone_path(p) {
            let Some(target) = f.xattr(XATTR_DELETED_PATH) else { return };
            VolumePathRecord { metadata: if f.xattr("tapers.deletedKind") == Some("directory") { serde_json::json!({"kind":"directory"}) } else { serde_json::Value::Null }, path: target.to_string(), length: 0, sha256: String::new(), version, deleted: true }
        } else {
            bytes += f.length;
            let mut metadata = serde_json::json!({
                "modify_time": f.meta.modify_time,
                "node": {"readonly":f.meta.readonly,"creation_time":f.meta.creation_time,"change_time":f.meta.change_time,"modify_time":f.meta.modify_time,"access_time":f.meta.access_time,"backup_time":f.meta.backup_time},
                "xattrs": f.xattrs.iter().map(|x| serde_json::json!({"key": x.key, "value": x.value, "base64": x.base64})).collect::<Vec<_>>()
            });
            if let Some(target) = &f.symlink {
                metadata["kind"] = serde_json::json!("symlink");
                metadata["symlink"] = serde_json::json!(target);
            }
            VolumePathRecord { metadata,
                path: format!("/{}", p),
                length: f.length,
                sha256: f.xattr(crate::ltfs::index::XATTR_SHA256).unwrap_or("").to_string(),
                version,
                deleted: false,
            }
        };
        match by_path.get(&rec.path) {
            Some(old)
                if (rec.deleted && !old.deleted)
                    || (old.deleted == rec.deleted && old.version >= rec.version) => {}
            _ => {
                by_path.insert(rec.path.clone(), rec);
            }
        }
    });
    index.walk_directories(|p, d| {
        if p == ".tapers" || p.starts_with(".tapers/") { return; }
        let version = d.xattrs.iter().find(|x| x.key == XATTR_VERSION).and_then(|x| parse_index_version(&x.value)).unwrap_or_default();
        let rec = VolumePathRecord {
            path: format!("/{}", p), length: 0, sha256: String::new(), version, deleted: false,
            metadata: serde_json::json!({"kind": "directory", "modify_time": d.meta.modify_time, "xattrs": d.xattrs.iter().map(|x| serde_json::json!({"key":x.key,"value":x.value,"base64":x.base64})).collect::<Vec<_>>(), "node": {"readonly":d.meta.readonly,"creation_time":d.meta.creation_time,"change_time":d.meta.change_time,"modify_time":d.meta.modify_time,"access_time":d.meta.access_time,"backup_time":d.meta.backup_time}}),
        };
        if by_path.get(&rec.path).is_none_or(|old| old.deleted || old.version < rec.version) {
            by_path.insert(rec.path.clone(), rec);
        }
    });
    (by_path.into_values().collect(), bytes)
}

/// 版本属性的文本形式是 `轮次.序号`。认不出来的按 (0, 0) 处理：它抢不走任何路径。
fn parse_index_version(s: &str) -> Option<(u64, u64)> {
    let (round, seq) = s.split_once('.')?;
    Some((round.parse().ok()?, seq.parse().ok()?))
}
