//! 每个节点的本地目录库（SQLite）。只由 Raft 应用线程写，内容完全由已提交的日志决定，
//! 所以三个节点上的库是一致的。P1 只有池与磁带归属；文件目录在 P2 加入。
//!
//! 节点重启后 raft-rs 会从头重放已提交的条目。库里记着自己应用到了哪个索引，
//! 重放时跳过已经落库的条目，所以重放是幂等的。

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use super::state::{Applied, Command, ControlState};
use crate::error::{Result, TapeError};

pub struct Directory {
    db: Connection,
    applied: u64,
}

struct NodeSummary {
    length: u64,
    is_dir: bool,
}

fn db_err(e: rusqlite::Error) -> TapeError {
    TapeError::Ltfs(format!("目录库: {}", e))
}

/// 目录里的一个文件：在哪盘带、哪一代索引。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    pub barcode: String,
    pub generation: u64,
    pub length: u64,
    pub sha256: String,
    /// 这一行是墓碑：路径已被删除，`barcode` 是墓碑所在的带。`stat`/`list` 不返回这种行。
    pub deleted: bool,
    pub version: (u64, u64),
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolRow {
    pub uuid: String,
    pub name: String,
    pub file_limit: u64,
    pub tapes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTaskRow {
    pub path: String,
    pub status: String,
    pub generation: Option<u64>,
    pub reason: String,
}

/// 切换前的本节点目录水位与债务，来自同一条 SQLite 查询、同一读快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CutoverAudit {
    pub applied_index: u64,
    pub frozen_index: Option<u64>,
    pub has_staging: bool,
    pub has_unresolved_file_tasks: bool,
    /// 原生初始化要求无池、磁带、文件（含墓碑）及任何文件任务历史。
    pub has_catalog_rows: bool,
}

impl Directory {
    /// 只读连接，给 HTTP 线程查询用。WAL 模式下读不阻塞 Raft 应用线程的写。
    pub fn open_reader(path: &Path) -> Result<Self> {
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        Ok(Self { db, applied: 0 })
    }

    /// 仅用于已证明无 WAL/SHM 的冻结来源；URI 的路径字节完整编码。
    pub(crate) fn open_immutable_reader(path: &Path) -> Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        if !path.is_absolute() {
            return Err(TapeError::Ltfs("冻结审计源必须是绝对路径".into()));
        }
        let encoded: String = path
            .as_os_str()
            .as_bytes()
            .iter()
            .map(|b| format!("%{b:02X}"))
            .collect();
        let db = Connection::open_with_flags(
            format!("file:{encoded}?mode=ro&immutable=1"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        Ok(Self { db, applied: 0 })
    }

    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path).map_err(db_err)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS pools (uuid TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, file_limit INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS tapes (barcode TEXT PRIMARY KEY, pool_uuid TEXT NOT NULL REFERENCES pools(uuid),
                 volume_uuid TEXT NOT NULL DEFAULT '', generation INTEGER NOT NULL DEFAULT 0,
                 files INTEGER NOT NULL DEFAULT 0, bytes_used INTEGER NOT NULL DEFAULT 0,
                 bytes_written INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS files (pool_uuid TEXT NOT NULL, path TEXT NOT NULL, barcode TEXT NOT NULL,
                 generation INTEGER NOT NULL, length INTEGER NOT NULL, sha256 TEXT NOT NULL,
                 ver_round INTEGER NOT NULL DEFAULT 0, ver_seq INTEGER NOT NULL DEFAULT 0,
                 deleted INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (pool_uuid, path));
             CREATE INDEX IF NOT EXISTS files_by_tape ON files (barcode);
             CREATE TABLE IF NOT EXISTS staging (barcode TEXT NOT NULL, generation INTEGER NOT NULL, part INTEGER NOT NULL,
                 path TEXT NOT NULL, length INTEGER NOT NULL, sha256 TEXT NOT NULL,
                 ver_round INTEGER NOT NULL DEFAULT 0, ver_seq INTEGER NOT NULL DEFAULT 0,
                 deleted INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS staging_by_batch ON staging (barcode, generation, part);
             CREATE TABLE IF NOT EXISTS file_tasks (pool_uuid TEXT NOT NULL, task INTEGER NOT NULL,
                 round INTEGER NOT NULL, path TEXT NOT NULL, status TEXT NOT NULL,
                 generation INTEGER, reason TEXT NOT NULL DEFAULT '', PRIMARY KEY(pool_uuid, task));",
        )
        .map_err(db_err)?;
        // 版本列、墓碑列是后加的。老库里没有时补上，默认 0：没有版本的记录不会抢走任何路径，
        // 老记录都是文件
        for (t, cols) in [
            ("files", &["ver_round", "ver_seq", "deleted"][..]),
            ("staging", &["ver_round", "ver_seq", "deleted"]),
            ("tapes", &["bytes_written"]),
        ] {
            for c in cols {
                let _ = db.execute(
                    &format!(
                        "ALTER TABLE {} ADD COLUMN {} INTEGER NOT NULL DEFAULT 0",
                        t, c
                    ),
                    [],
                );
            }
        }
        for table in ["files", "staging"] {
            let mut stmt = db
                .prepare(&format!("PRAGMA table_info({})", table))
                .map_err(db_err)?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .map_err(db_err)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(db_err)?;
            if !cols.iter().any(|c| c == "metadata") {
                db.execute(
                    &format!(
                        "ALTER TABLE {} ADD COLUMN metadata TEXT NOT NULL DEFAULT 'null'",
                        table
                    ),
                    [],
                )
                .map_err(db_err)?;
            }
        }
        let applied: Option<i64> = db
            .query_row("SELECT v FROM meta WHERE k = 'applied_index'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)?;
        Ok(Self {
            db,
            applied: applied.unwrap_or(0) as u64,
        })
    }

    /// 已经落库的最后一个日志索引。
    pub fn applied_index(&self) -> u64 {
        self.applied
    }

    pub fn cutover_audit(&self) -> Result<CutoverAudit> {
        Self::audit_readonly_connection(&self.db)
    }

    pub(crate) fn audit_readonly_connection(db: &Connection) -> Result<CutoverAudit> {
        let (applied, frozen, staging, tasks, rows): (Option<i64>, Option<i64>, i64, i64, i64) = db
            .query_row(
                "SELECT (SELECT v FROM meta WHERE k='applied_index'),
                        (SELECT v FROM meta WHERE k='catalog_frozen_index'),
                        EXISTS(SELECT 1 FROM staging LIMIT 1),
                        EXISTS(SELECT 1 FROM file_tasks
                               WHERE status NOT IN ('committed','failed') LIMIT 1),
                        EXISTS(SELECT 1 FROM pools LIMIT 1) OR
                        EXISTS(SELECT 1 FROM tapes LIMIT 1) OR
                        EXISTS(SELECT 1 FROM files LIMIT 1) OR
                        EXISTS(SELECT 1 FROM file_tasks LIMIT 1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .map_err(db_err)?;
        let applied_index = applied
            .and_then(|index| u64::try_from(index).ok())
            .ok_or_else(|| TapeError::Ltfs("目录库缺少有效的已应用日志索引".into()))?;
        let frozen_index = frozen
            .map(|index| {
                u64::try_from(index)
                    .ok()
                    .filter(|index| *index > 0 && *index <= applied_index)
                    .ok_or_else(|| TapeError::Ltfs("目录库冻结索引无效".into()))
            })
            .transpose()?;
        Ok(CutoverAudit {
            applied_index,
            frozen_index,
            has_staging: staging != 0,
            has_unresolved_file_tasks: tasks != 0,
            has_catalog_rows: rows != 0,
        })
    }

    pub fn file_task(&self, pool_uuid: &str, task: u64) -> Result<Option<FileTaskRow>> {
        if task > i64::MAX as u64 {
            return Ok(None);
        }
        self.db
            .query_row(
                "SELECT path,status,generation,reason FROM file_tasks WHERE pool_uuid=?1 AND task=?2",
                params![pool_uuid, task as i64],
                |r| {
                    Ok(FileTaskRow {
                        path: r.get(0)?,
                        status: r.get(1)?,
                        generation: r.get::<_, Option<i64>>(2)?.map(|g| g as u64),
                        reason: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    /// 目录库快照文件放在实况库旁边：`directory.db` → `directory.snap.db`。
    pub fn snapshot_path(live: &Path) -> std::path::PathBuf {
        live.with_extension("snap.db")
    }

    /// 从别的节点拉回来的目录库先落在这里。不能用 `snapshot_path`：那是本节点自己要对外
    /// 提供的那一份，两边同时写会互相盖掉。
    pub fn incoming_path(live: &Path) -> std::path::PathBuf {
        live.with_extension("incoming.db")
    }

    /// 只读地看一个目录库文件应用到了哪个日志索引（网络线程给落后节点送快照时用）。
    pub fn applied_index_of(path: &Path) -> Result<u64> {
        let v: Option<i64> = Self::open_reader(path)?
            .db
            .query_row("SELECT v FROM meta WHERE k = 'applied_index'", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)?;
        Ok(v.unwrap_or(0) as u64)
    }

    /// 把当前内容整份复制成一个独立的库文件（`VACUUM INTO`，读到的是一个一致的时点）。
    /// 先写临时文件再改名，所以拉取方要么看到旧的一份，要么看到新的一份。
    ///
    /// 这一步在 Raft 循环线程上做。实验室规模的目录库只有几 MB，耗时可以忽略；
    /// 库大到复制要以秒计时，得挪到别的线程上去。
    pub fn write_snapshot(&self, dest: &Path) -> Result<()> {
        let tmp = dest.with_extension("tmp");
        let _ = std::fs::remove_file(&tmp);
        self.db
            .execute("VACUUM INTO ?1", params![tmp.to_string_lossy()])
            .map_err(db_err)?;
        std::fs::rename(&tmp, dest)?;
        Ok(())
    }

    /// 用拉来的快照文件替换本地目录库。调用前必须先放掉本地库的连接，否则换的是同一个 inode
    /// 之外的东西，旧连接还会继续读到旧内容。
    pub fn install(live: &Path, fetched: &Path, at_least: u64) -> Result<Self> {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", live.display(), suffix));
        }
        std::fs::rename(fetched, live)?;
        let mut d = Self::open(live)?;
        if d.applied < at_least {
            d.db.execute(
                "INSERT INTO meta (k, v) VALUES ('applied_index', ?1) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![at_least as i64],
            )
            .map_err(db_err)?;
            d.applied = at_least;
        }
        Ok(d)
    }

    /// 把一条已应用的命令落库。`outcome` 是状态机给出的结论：被拒绝的命令不改变任何东西。
    /// 索引不大于 `applied_index` 的条目（重放）直接跳过。
    pub fn apply(&mut self, index: u64, cmd: &Command, outcome: &Applied) -> Result<()> {
        if let (Command::ExecutorReport { command, .. }, Applied::Reported(inner)) = (cmd, outcome)
        {
            return self.apply(index, command, inner);
        }
        if index <= self.applied {
            return Ok(());
        }
        // 每次应用都会更新 applied_index，先取得写锁，避免合并先读 staging
        // 后升级事务时直接 SQLITE_BUSY，绕过连接已有的锁等待。
        let tx = self
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(db_err)?;
        if matches!(outcome, Applied::CatalogRejected) {
            tx.execute(
                "INSERT INTO meta (k, v) VALUES ('applied_index', ?1) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                params![index as i64],
            )
            .map_err(db_err)?;
            tx.commit().map_err(db_err)?;
            self.applied = index;
            return Ok(());
        }
        if let (Command::CatalogFreeze { .. }, Applied::Admin(Ok(reply))) = (cmd, outcome) {
            let result: serde_json::Value = serde_json::from_str(reply)
                .map_err(|e| TapeError::Ltfs(format!("目录冻结结论解析失败: {e}")))?;
            let frozen = result["frozen_index"]
                .as_u64()
                .filter(|frozen| *frozen > 0 && *frozen <= index && *frozen <= i64::MAX as u64)
                .ok_or_else(|| TapeError::Ltfs("目录冻结结论缺少有效索引".into()))?;
            if frozen == index {
                tx.execute(
                    "INSERT OR IGNORE INTO meta(k,v) VALUES('catalog_frozen_index',?1)",
                    [frozen as i64],
                )
                .map_err(db_err)?;
            }
            let saved: Option<i64> = tx
                .query_row(
                    "SELECT v FROM meta WHERE k='catalog_frozen_index'",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_err)?;
            if saved != Some(frozen as i64) {
                return Err(TapeError::Ltfs("目录冻结投影与控制状态不一致".into()));
            }
        }
        if matches!(outcome, Applied::NewExecutor(_))
            && matches!(
                cmd,
                Command::Takeover { .. } | Command::AssignExecutor { .. }
            )
        {
            tx.execute(
                "UPDATE file_tasks SET status='indeterminate', reason='设备 owner 已变更；请查询文件路径确认提交结果'
                 WHERE status='staged' AND round < ?1",
                [index as i64],
            )
            .map_err(db_err)?;
        }
        if let Command::FileTask {
            task,
            round,
            pool,
            path,
            status,
            generation,
            reason,
        } = cmd
        {
            if *task > i64::MAX as u64
                || *round > i64::MAX as u64
                || generation.is_some_and(|g| g > i64::MAX as u64)
            {
                return Err(TapeError::Ltfs(
                    "文件任务号、轮次或索引代数超出目录库范围".into(),
                ));
            }
            match status.as_str() {
                "staged" => {
                    tx.execute(
                        "INSERT OR IGNORE INTO file_tasks(pool_uuid,task,round,path,status,generation,reason)
                         VALUES(?1,?2,?3,?4,'staged',NULL,'')",
                        params![pool, *task as i64, *round as i64, path],
                    ).map_err(db_err)?;
                }
                "committed" | "failed" | "indeterminate" => {
                    tx.execute(
                        "UPDATE file_tasks SET status=?5,generation=?6,reason=?7
                         WHERE pool_uuid=?1 AND task=?2 AND round=?3 AND path=?4 AND status='staged'",
                        params![pool, *task as i64, *round as i64, path, status, generation.map(|g| g as i64), reason],
                    ).map_err(db_err)?;
                }
                _ => return Err(TapeError::Ltfs("文件任务状态无效".into())),
            }
        }
        if let Applied::Management(result) = outcome {
            if let Some(p) = result.get("pool_update") {
                tx.execute(
                    "UPDATE pools SET name=?2,file_limit=?3 WHERE uuid=?1",
                    params![
                        p["uuid"].as_str(),
                        p["name"].as_str(),
                        p["file_limit"].as_u64()
                    ],
                )
                .map_err(db_err)?;
            }
            if let Some(a) = result.get("assignment") {
                tx.execute(
                    "INSERT INTO tapes(barcode,pool_uuid) VALUES(?1,?2)",
                    params![a["barcode"].as_str(), a["pool_uuid"].as_str()],
                )
                .map_err(db_err)?;
            }
            if let Some(b) = result.get("unassigned").and_then(serde_json::Value::as_str) {
                tx.execute("DELETE FROM tapes WHERE barcode=?1", [b])
                    .map_err(db_err)?;
            }
        }
        if let (Command::Manage { request }, Applied::Admin(Ok(reply))) = (cmd, outcome) {
            let result: serde_json::Value = serde_json::from_str(reply)
                .map_err(|e| TapeError::Ltfs(format!("管理结论解析失败: {e}")))?;
            if request["resource"] == "pools" && request["action"] == "delete" {
                tx.execute("DELETE FROM pools WHERE uuid=?1", [result["uuid"].as_str()])
                    .map_err(db_err)?;
            }
        }
        if let Applied::Admin(Ok(_)) = outcome {
            match cmd {
                Command::PoolCreate {
                    uuid,
                    name,
                    file_limit,
                } => {
                    tx.execute(
                        "INSERT OR REPLACE INTO pools (uuid, name, file_limit) VALUES (?1, ?2, ?3)",
                        params![uuid, name, *file_limit as i64],
                    )
                    .map_err(db_err)?;
                }
                Command::TapeAssign { barcode, pool } => {
                    // 命令里可以是池名；落库用 UUID
                    let uuid: String = tx
                        .query_row(
                            "SELECT uuid FROM pools WHERE uuid = ?1 OR name = ?1",
                            params![pool],
                            |r| r.get(0),
                        )
                        .map_err(db_err)?;
                    tx.execute(
                        "INSERT OR REPLACE INTO tapes (barcode, pool_uuid) VALUES (?1, ?2)",
                        params![barcode, uuid],
                    )
                    .map_err(db_err)?;
                }
                Command::TapeUnassign { barcode } => {
                    tx.execute("DELETE FROM tapes WHERE barcode = ?1", params![barcode])
                        .map_err(db_err)?;
                }
                _ => {}
            }
        }
        match (cmd, outcome) {
            (
                Command::CatalogPart {
                    barcode,
                    generation,
                    part,
                    files,
                },
                _,
            ) => {
                let mut ins = tx
                    .prepare(
                        "INSERT INTO staging (barcode, generation, part, path, length, sha256, ver_round, ver_seq, deleted, metadata)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    )
                    .map_err(db_err)?;
                for f in files {
                    ins.execute(params![
                        barcode,
                        *generation as i64,
                        *part as i64,
                        f.path,
                        f.length as i64,
                        f.sha256,
                        f.version.0 as i64,
                        f.version.1 as i64,
                        f.deleted as i64,
                        f.metadata.to_string()
                    ])
                    .map_err(db_err)?;
                }
                if files.is_empty() {
                    // 空片也要留痕，片数才对得上
                    ins.execute(params![
                        barcode,
                        *generation as i64,
                        *part as i64,
                        "",
                        -1i64,
                        "",
                        0i64,
                        0i64,
                        0i64,
                        "null"
                    ])
                    .map_err(db_err)?;
                }
            }
            (
                Command::TapeCommitted {
                    barcode,
                    volume_uuid,
                    generation,
                    files,
                    bytes_used,
                    bytes_written,
                    parts,
                    full,
                },
                Applied::CatalogCommitted,
            ) => {
                let have: i64 = tx
                    .query_row(
                        "SELECT COUNT(DISTINCT part) FROM staging WHERE barcode = ?1 AND generation = ?2",
                        params![barcode, *generation as i64],
                        |r| r.get(0),
                    )
                    .map_err(db_err)?;
                // 片齐全才并入：一批目录记录原子出现。片不齐（Leader 中途失败）则整批丢弃，
                // 该带的目录停在旧代数，等下次装载时按磁带对账补齐。
                if have == *parts as i64 {
                    if *full {
                        tx.execute("DELETE FROM files WHERE barcode = ?1", params![barcode])
                            .map_err(db_err)?;
                    }
                    // 同一路径可以同时存在于多盘带上：被重写的旧副本还留在原带上，回收搬迁
                    // 期间新旧两份并存。哪一份算数只看版本，不看合并顺序——否则装载一盘旧带
                    // 做一次对账就会把目录指回旧内容。同一盘带自己报的记录无条件采纳（它是
                    // 自己内容的权威）。
                    //
                    // 墓碑也是一行（`deleted = 1`），与文件按同一套版本比较：删除之后再装载一盘带着
                    // 旧副本的带做对账，旧副本的版本低，抢不回路径；重新上传得到更大的版本，路径复活。
                    tx.execute(
                        "INSERT INTO files (pool_uuid, path, barcode, generation, length, sha256, ver_round, ver_seq, deleted, metadata)
                         SELECT t.pool_uuid, s.path, s.barcode, s.generation, s.length, s.sha256, s.ver_round, s.ver_seq, s.deleted, s.metadata
                         FROM staging s JOIN tapes t ON t.barcode = s.barcode
                         WHERE s.barcode = ?1 AND s.generation = ?2 AND s.length >= 0
                         ON CONFLICT(pool_uuid, path) DO UPDATE SET
                             barcode = excluded.barcode, generation = excluded.generation, length = excluded.length,
                             sha256 = excluded.sha256, ver_round = excluded.ver_round, ver_seq = excluded.ver_seq,
                             deleted = excluded.deleted, metadata = excluded.metadata
                         WHERE excluded.barcode = files.barcode
                            OR excluded.ver_round > files.ver_round
                            OR (excluded.ver_round = files.ver_round AND excluded.ver_seq > files.ver_seq)",
                        params![barcode, *generation as i64],
                    )
                    .map_err(db_err)?;
                    tx.execute(
                        "UPDATE tapes SET volume_uuid = ?2, generation = ?3, files = ?4, bytes_used = ?5, bytes_written = ?6
                         WHERE barcode = ?1",
                        params![barcode, volume_uuid, *generation as i64, *files as i64, *bytes_used as i64, *bytes_written as i64],
                    )
                    .map_err(db_err)?;
                }
                tx.execute(
                    "DELETE FROM staging WHERE barcode = ?1 AND generation <= ?2",
                    params![barcode, *generation as i64],
                )
                .map_err(db_err)?;
            }
            (
                Command::TapeReclaimed {
                    barcode,
                    volume_uuid,
                },
                Applied::Reclaimed,
            ) => {
                // 带已重新格式化。状态机在应用这条之前已经确认它还在回收中，而执行者在格式化
                // 之前已经确认目录里没有任何路径还指向它，所以这里删的都是被搬走或被重写的旧副本。
                tx.execute("DELETE FROM files WHERE barcode = ?1", params![barcode])
                    .map_err(db_err)?;
                tx.execute("DELETE FROM staging WHERE barcode = ?1", params![barcode])
                    .map_err(db_err)?;
                tx.execute(
                    "UPDATE tapes SET volume_uuid = ?2, generation = 1, files = 0, bytes_used = 0, bytes_written = 0
                     WHERE barcode = ?1",
                    params![barcode, volume_uuid],
                )
                .map_err(db_err)?;
            }
            _ => {}
        }
        tx.execute(
            "INSERT INTO meta (k, v) VALUES ('applied_index', ?1) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            params![index as i64],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        self.applied = index;
        Ok(())
    }

    pub fn pools(&self) -> Result<Vec<PoolRow>> {
        let mut out = Vec::new();
        let mut stmt = self
            .db
            .prepare("SELECT uuid, name, file_limit FROM pools ORDER BY name")
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(db_err)?;
        for row in rows {
            let (uuid, name, file_limit) = row.map_err(db_err)?;
            let mut t = self
                .db
                .prepare("SELECT barcode FROM tapes WHERE pool_uuid = ?1 ORDER BY barcode")
                .map_err(db_err)?;
            let tapes = t
                .query_map(params![uuid], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<std::result::Result<_, _>>()
                .map_err(db_err)?;
            out.push(PoolRow {
                uuid,
                name,
                file_limit: file_limit as u64,
                tapes,
            });
        }
        Ok(out)
    }

    /// 目录里该带的索引代数；0 表示还没有任何目录记录。
    pub fn tape_generation(&self, barcode: &str) -> Result<u64> {
        let g: Option<i64> = self
            .db
            .query_row(
                "SELECT generation FROM tapes WHERE barcode = ?1",
                params![barcode],
                |r| r.get(0),
            )
            .optional()
            .map_err(db_err)?;
        Ok(g.unwrap_or(0) as u64)
    }

    /// 目录认为还活在这盘带上的记录：条数与字节数。带上已用字节减去它就是可回收空间
    /// （被重写、被搬迁、被删除的旧副本，以及收尾放弃的块）。条数包含目录和墓碑（零字节）：
    /// 墓碑在带上也是活的，回收要把它搬走，所以格式化前的闸门一同算它。
    pub fn live_on(&self, barcode: &str) -> Result<(u64, u64)> {
        let (n, b): (i64, i64) = self
            .db
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length), 0) FROM files WHERE barcode = ?1",
                params![barcode],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db_err)?;
        Ok((n as u64, b as u64))
    }

    /// 回收的工作单：目录里还指向这盘带的全部路径，按路径排序（各节点结论一致，也便于续跑）。
    pub fn paths_on(&self, barcode: &str) -> Result<Vec<String>> {
        let mut stmt = self
            .db
            .prepare("SELECT path FROM files WHERE barcode = ?1 ORDER BY path")
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![barcode], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// 路径的当前版本；被删除的路径返回 `None`。
    pub fn stat(&self, pool_uuid: &str, path: &str) -> Result<Option<FileRow>> {
        Ok(self.lookup(pool_uuid, path)?.filter(|f| !f.deleted))
    }

    /// 路径在目录里的那一行，墓碑也返回。回收用它判断带上的一份是不是已被别处的新版本
    /// （文件或墓碑）取代。
    pub fn lookup(&self, pool_uuid: &str, path: &str) -> Result<Option<FileRow>> {
        self.db
            .query_row(
                "SELECT barcode, generation, length, sha256, deleted, ver_round, ver_seq, metadata FROM files WHERE pool_uuid = ?1 AND path = ?2",
                params![pool_uuid, path],
                |r| {
                    Ok(FileRow {
                        barcode: r.get(0)?,
                        generation: r.get::<_, i64>(1)? as u64,
                        length: r.get::<_, i64>(2)? as u64,
                        sha256: r.get(3)?,
                        deleted: r.get::<_, i64>(4)? != 0,
                        version: (r.get::<_, i64>(5)? as u64, r.get::<_, i64>(6)? as u64),
                        metadata: serde_json::from_str(&r.get::<_, String>(7)?).map_err(|e| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    fn list_nodes(&self, pool_uuid: &str) -> Result<Vec<(String, NodeSummary)>> {
        self.list_nodes_scoped(pool_uuid, None)
    }

    /// `dir` 是规范化的目录路径；同时查询自身以区分空目录、文件和不存在的路径。
    fn list_nodes_scoped(
        &self,
        pool_uuid: &str,
        dir: Option<&str>,
    ) -> Result<Vec<(String, NodeSummary)>> {
        let mut values = vec![pool_uuid.to_owned()];
        let sql = if let Some(dir) = dir {
            // BINARY 排序下 '/' 的后继是 '0'；不用 LIKE，避免 %、_ 被解释为通配符。
            // 两个分支分别使用 (pool_uuid, path) 主键的等值和范围查找。
            values.extend([dir.to_owned(), format!("{dir}/"), format!("{dir}0")]);
            "SELECT path, metadata, length FROM files WHERE pool_uuid = ?1 AND path = ?2 AND deleted = 0
             UNION ALL
             SELECT path, metadata, length FROM files WHERE pool_uuid = ?1 AND path >= ?3 AND path < ?4 AND deleted = 0
             ORDER BY path"
        } else {
            "SELECT path, metadata, length FROM files WHERE pool_uuid = ?1 AND deleted = 0 ORDER BY path"
        };
        let mut stmt = self.db.prepare(sql).map_err(db_err)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), |r| {
                let metadata: serde_json::Value = serde_json::from_str(&r.get::<_, String>(1)?)
                    .map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            1,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                Ok((
                    r.get(0)?,
                    NodeSummary {
                        length: r.get::<_, i64>(2)? as u64,
                        is_dir: metadata["kind"] == "directory",
                    },
                ))
            })
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    pub fn list(&self, pool_uuid: &str) -> Result<Vec<(String, u64)>> {
        Ok(self
            .list_nodes(pool_uuid)?
            .into_iter()
            .filter(|(_, n)| !n.is_dir)
            .map(|(p, n)| (p, n.length))
            .collect())
    }

    /// 库里的内容是否与内存里的控制状态一致（自检用）。
    pub fn matches(&self, ctl: &ControlState) -> Result<bool> {
        let rows = self.pools()?;
        if rows.len() != ctl.pools.len() {
            return Ok(false);
        }
        for r in &rows {
            let Some(p) = ctl.pools.get(&r.uuid) else {
                return Ok(false);
            };
            let mut want: Vec<&String> = ctl
                .tapes
                .iter()
                .filter(|(_, u)| **u == r.uuid)
                .map(|(b, _)| b)
                .collect();
            want.sort();
            if p.name != r.name
                || p.file_limit != r.file_limit
                || want != r.tapes.iter().collect::<Vec<_>>()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_empty_audit_keeps_tombstones_empty_pools_and_history() {
        let root = std::env::temp_dir().join(format!("native-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let mut d = Directory::open(&root.join("directory.db")).unwrap();
        d.apply(1, &Command::CatalogQuiesce, &Applied::Nothing)
            .unwrap();
        for (table, sql) in [
            ("pools", "INSERT INTO pools VALUES('P','p',0)"),
            (
                "tapes",
                "INSERT INTO tapes(barcode,pool_uuid) VALUES('T','P')",
            ),
            (
                "files",
                "INSERT INTO files(pool_uuid,path,barcode,generation,length,sha256,deleted) VALUES('P','/x','T',1,0,'',1)",
            ),
            (
                "file_tasks",
                "INSERT INTO file_tasks(pool_uuid,task,round,path,status) VALUES('P',1,1,'/x','committed')",
            ),
        ] {
            assert!(!d.cutover_audit().unwrap().has_catalog_rows);
            if table == "tapes" {
                d.db.execute("INSERT INTO pools VALUES('P','p',0)", [])
                    .unwrap();
            }
            d.db.execute(sql, []).unwrap();
            let audit = d.cutover_audit().unwrap();
            assert!(audit.has_catalog_rows, "{table}");
            assert!(!audit.has_unresolved_file_tasks);
            d.db.execute(&format!("DELETE FROM {table}"), []).unwrap();
            d.db.execute("DELETE FROM pools", []).unwrap();
        }
        drop(d);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cutover_audit_reads_one_local_snapshot_and_rejects_invalid_index() {
        let root = std::env::temp_dir().join(format!("cutover-audit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let mut directory = Directory::open(&path).unwrap();
        directory
            .apply(7, &Command::CatalogQuiesce, &Applied::Nothing)
            .unwrap();
        assert_eq!(
            Directory::open_reader(&path)
                .unwrap()
                .cutover_audit()
                .unwrap(),
            CutoverAudit {
                applied_index: 7,
                frozen_index: None,
                has_staging: false,
                has_unresolved_file_tasks: false,
                has_catalog_rows: false,
            }
        );
        directory.db.execute(
            "INSERT INTO staging(barcode,generation,part,path,length,sha256) VALUES('T1',1,0,'/f',1,'x')",
            [],
        ).unwrap();
        directory.db.execute(
            "INSERT INTO file_tasks(pool_uuid,task,round,path,status) VALUES('P',1,1,'/f','staged')",
            [],
        ).unwrap();
        let debt = Directory::open_reader(&path)
            .unwrap()
            .cutover_audit()
            .unwrap();
        assert!(debt.has_staging && debt.has_unresolved_file_tasks);
        directory.db.execute("DELETE FROM staging", []).unwrap();
        directory
            .db
            .execute("UPDATE file_tasks SET status='indeterminate'", [])
            .unwrap();
        let debt = Directory::open_reader(&path)
            .unwrap()
            .cutover_audit()
            .unwrap();
        assert!(!debt.has_staging && debt.has_unresolved_file_tasks);
        directory
            .db
            .execute("UPDATE file_tasks SET status='committed'", [])
            .unwrap();
        assert!(
            !Directory::open_reader(&path)
                .unwrap()
                .cutover_audit()
                .unwrap()
                .has_unresolved_file_tasks
        );
        directory
            .db
            .execute("UPDATE meta SET v=-1 WHERE k='applied_index'", [])
            .unwrap();
        assert!(
            Directory::open_reader(&path)
                .unwrap()
                .cutover_audit()
                .is_err()
        );
        drop(directory);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepted_freeze_is_projected_with_the_directory_snapshot() {
        let root =
            std::env::temp_dir().join(format!("catalog-freeze-proof-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let snapshot = root.join("cutover.db");
        let mut directory = Directory::open(&path).unwrap();
        let mut control = ControlState::default();
        let quiesce = Command::CatalogQuiesce;
        let outcome = control.apply(1, &quiesce);
        directory.apply(1, &quiesce, &outcome).unwrap();
        let rejected = Command::CatalogFreeze { quiesce_index: 99 };
        let outcome = control.apply(2, &rejected);
        assert!(matches!(outcome, Applied::Admin(Err(_))));
        directory.apply(2, &rejected, &outcome).unwrap();
        assert_eq!(directory.cutover_audit().unwrap().frozen_index, None);
        let freeze = Command::CatalogFreeze { quiesce_index: 1 };
        let outcome = control.apply(3, &freeze);
        assert!(matches!(outcome, Applied::Admin(Ok(_))));
        directory
            .db
            .execute(
                "INSERT INTO meta(k,v) VALUES('catalog_frozen_index',99)",
                [],
            )
            .unwrap();
        assert!(directory.apply(3, &freeze, &outcome).is_err());
        directory
            .db
            .execute("DELETE FROM meta WHERE k='catalog_frozen_index'", [])
            .unwrap();
        directory.apply(3, &freeze, &outcome).unwrap();
        let duplicate = control.apply(4, &freeze);
        directory.apply(4, &freeze, &duplicate).unwrap();
        assert_eq!(directory.cutover_audit().unwrap().frozen_index, Some(3));
        directory.write_snapshot(&snapshot).unwrap();
        let copy = Directory::open_reader(&snapshot)
            .unwrap()
            .cutover_audit()
            .unwrap();
        assert_eq!(copy.applied_index, 4);
        assert_eq!(copy.frozen_index, Some(3));
        drop(directory);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn frozen_catalog_rejects_staging_and_tasks_but_advances_projection_index() {
        let root = std::env::temp_dir().join(format!("catalog-freeze-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let mut directory = Directory::open(&path).unwrap();
        directory
            .apply(
                1,
                &Command::CatalogPart {
                    barcode: "A001L8".into(),
                    generation: 1,
                    part: 0,
                    files: Vec::new(),
                },
                &Applied::CatalogRejected,
            )
            .unwrap();
        directory
            .apply(
                2,
                &Command::FileTask {
                    task: 1,
                    round: 1,
                    pool: "P".into(),
                    path: "/file".into(),
                    status: "staged".into(),
                    generation: None,
                    reason: String::new(),
                },
                &Applied::CatalogRejected,
            )
            .unwrap();
        assert_eq!(directory.applied_index(), 2);
        let rows: i64 = directory
            .db
            .query_row("SELECT COUNT(*) FROM staging", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        assert!(directory.file_task("P", 1).unwrap().is_none());
        drop(directory);
        assert_eq!(Directory::open(&path).unwrap().applied_index(), 2);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_task_survives_reopen_and_old_owner_staged_result_becomes_indeterminate() {
        let root = std::env::temp_dir().join(format!("file-task-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let mut directory = Directory::open(&path).unwrap();
        let staged = |task, round| Command::FileTask {
            task,
            round,
            pool: "P".into(),
            path: "/file".into(),
            status: "staged".into(),
            generation: None,
            reason: String::new(),
        };
        let old = (5u64 << 32) | 1;
        directory
            .apply(5, &staged(old, 5), &Applied::Nothing)
            .unwrap();
        let takeover = Command::AssignExecutor {
            node: 2,
            instance: 1,
            term: 2,
            expected_round: Some(5),
            group: "lab".into(),
        };
        directory
            .apply(
                6,
                &takeover,
                &Applied::NewExecutor(super::super::state::Executor {
                    node: 2,
                    term: 2,
                    round: 6,
                    fenced: false,
                }),
            )
            .unwrap();
        assert_eq!(
            directory.file_task("P", old).unwrap().unwrap().status,
            "indeterminate"
        );
        let fresh = (6u64 << 32) | 1;
        directory
            .apply(7, &staged(fresh, 6), &Applied::Nothing)
            .unwrap();
        directory
            .apply(
                8,
                &Command::FileTask {
                    task: fresh,
                    round: 6,
                    pool: "P".into(),
                    path: "/file".into(),
                    status: "committed".into(),
                    generation: Some(42),
                    reason: String::new(),
                },
                &Applied::Nothing,
            )
            .unwrap();
        drop(directory);
        let reader = Directory::open_reader(&path).unwrap();
        assert_eq!(
            reader.file_task("P", old).unwrap().unwrap().status,
            "indeterminate"
        );
        let row = reader.file_task("P", fresh).unwrap().unwrap();
        assert_eq!(
            (row.status.as_str(), row.generation),
            ("committed", Some(42))
        );
        assert!(
            reader
                .file_task("P", i64::MAX as u64 + 1)
                .unwrap()
                .is_none()
        );
        drop(reader);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scoped_nodes_preserve_boundaries_and_skip_unrelated_metadata() {
        let d = Directory::open(Path::new(":memory:")).unwrap();
        for path in [
            "/a",
            "/a/child",
            "/a/nested/文件",
            "/ab/child",
            "/a%_/child",
            "/aXX/child",
            "/目录/child",
            "/目录外/child",
        ] {
            d.db.execute("INSERT INTO files(pool_uuid,path,barcode,generation,length,sha256,metadata) VALUES('p',?1,'T',1,0,'','null')", [path]).unwrap();
        }
        d.db.execute_batch("INSERT INTO files(pool_uuid,path,barcode,generation,length,sha256,metadata,deleted) VALUES
            ('p','/a/gone','T',1,0,'','invalid',1),
            ('other','/a/other-pool','T',1,0,'','invalid',0),
            ('p','/unrelated','T',1,0,'','invalid',0);").unwrap();
        for (dir, expected) in [
            ("/a", vec!["/a", "/a/child", "/a/nested/文件"]),
            ("/a%_", vec!["/a%_/child"]),
            ("/目录", vec!["/目录/child"]),
            ("/missing", vec![]),
        ] {
            let paths: Vec<_> = d
                .list_nodes_scoped("p", Some(dir))
                .unwrap()
                .into_iter()
                .map(|(p, _)| p)
                .collect();
            assert_eq!(paths, expected);
        }
        // 全池接口仍读取全部记录；范围查询不应解析无关目录的 metadata。
        assert!(d.list_nodes("p").is_err());
    }

    fn script() -> Vec<Command> {
        vec![
            Command::PoolCreate {
                uuid: "u-1".into(),
                name: "archive".into(),
                file_limit: 100,
            },
            Command::PoolCreate {
                uuid: "u-2".into(),
                name: "archive".into(),
                file_limit: 100,
            }, // 被拒
            Command::TapeAssign {
                barcode: "T1".into(),
                pool: "archive".into(),
            },
            Command::TapeAssign {
                barcode: "T2".into(),
                pool: "u-1".into(),
            },
            Command::Takeover { node: 1, term: 1 },
            Command::TapeUnassign {
                barcode: "T1".into(),
            },
        ]
    }

    #[test]
    fn older_directory_migrates_without_losing_versions() {
        let path = std::env::temp_dir().join(format!("tape-old-meta-{}.db", uuid::Uuid::new_v4()));
        let d = Directory::open(&path).unwrap();
        d.db.execute_batch("ALTER TABLE files DROP COLUMN metadata; ALTER TABLE staging DROP COLUMN metadata;
            INSERT INTO files(pool_uuid,path,barcode,generation,length,sha256,ver_round,ver_seq,deleted)
            VALUES('p','/a','T1',2,3,'',7,12,0);").unwrap();
        drop(d);
        let d = Directory::open(&path).unwrap();
        let row = d.stat("p", "/a").unwrap().unwrap();
        assert_eq!(row.version, (7, 12));
        assert!(row.metadata.is_null());
        assert_eq!(row.length, 3);
        drop(d);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn replay_after_restart_is_idempotent_and_matches_the_state_machine() {
        let dir = std::env::temp_dir().join(format!("ltfsd-directory-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("directory.db");
        let _ = std::fs::remove_file(&path);

        let mut ctl = ControlState::default();
        {
            let mut d = Directory::open(&path).unwrap();
            for (i, c) in script().iter().enumerate().take(4) {
                let out = ctl.apply(i as u64 + 1, c);
                d.apply(i as u64 + 1, c, &out).unwrap();
            }
            assert_eq!(d.applied_index(), 4);
        }
        // 重启：状态机从头重放，库跳过已落库的前 4 条，只应用后面的
        let mut ctl2 = ControlState::default();
        let mut d = Directory::open(&path).unwrap();
        assert_eq!(d.applied_index(), 4);
        for (i, c) in script().iter().enumerate() {
            let out = ctl2.apply(i as u64 + 1, c);
            d.apply(i as u64 + 1, c, &out).unwrap();
        }
        assert_eq!(d.applied_index(), 6);
        assert!(d.matches(&ctl2).unwrap());
        assert_eq!(
            d.pools().unwrap(),
            vec![PoolRow {
                uuid: "u-1".into(),
                name: "archive".into(),
                file_limit: 100,
                tapes: vec!["T2".into()]
            }]
        );
        let _ = (ctl, std::fs::remove_dir_all(&dir));
    }

    #[test]
    fn catalog_merge_waits_for_writer_before_reading_staging() {
        use crate::ltfs::index_projection::VolumePathRecord;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("directory-writer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("directory.db");
        let mut directory = Directory::open(&path).unwrap();
        let mut control = ControlState::default();
        let commands = [
            Command::PoolCreate {
                uuid: "p".into(),
                name: "pool".into(),
                file_limit: 100,
            },
            Command::TapeAssign {
                barcode: "T".into(),
                pool: "p".into(),
            },
            Command::CatalogPart {
                barcode: "T".into(),
                generation: 1,
                part: 0,
                files: vec![VolumePathRecord {
                    path: "/file".into(),
                    length: 7,
                    sha256: String::new(),
                    version: (0, 0),
                    deleted: false,
                    metadata: serde_json::Value::Null,
                }],
            },
        ];
        for (offset, command) in commands.iter().enumerate() {
            let index = offset as u64 + 1;
            directory
                .apply(index, command, &control.apply(index, command))
                .unwrap();
        }
        let commit = Command::TapeCommitted {
            barcode: "T".into(),
            volume_uuid: "v".into(),
            generation: 1,
            files: 1,
            bytes_used: 7,
            bytes_written: 7,
            parts: 1,
            full: true,
        };
        let outcome = control.apply(4, &commit);
        assert!(matches!(outcome, Applied::CatalogCommitted));
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let result = directory.apply(4, &commit, &outcome);
            done_tx.send((result, directory)).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let early = done_rx.recv_timeout(Duration::from_millis(200));
        let waiting = matches!(early, Err(mpsc::RecvTimeoutError::Timeout));
        let reader = Directory::open_reader(&path).unwrap();
        assert!(reader.stat("p", "/file").unwrap().is_none());
        // Release before asserting, so failure also joins and cleans up the worker.
        blocker.execute_batch("COMMIT").unwrap();
        let (result, directory) =
            early.unwrap_or_else(|_| done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        worker.join().unwrap();
        let applied = directory.applied_index();
        let file = directory.stat("p", "/file").unwrap();
        drop((directory, blocker, reader));
        std::fs::remove_dir_all(root).unwrap();
        assert!(waiting, "目录合并应等待写锁，实际提前结束: {result:?}");
        result.unwrap();
        assert_eq!(applied, 4);
        assert_eq!(file.unwrap().length, 7);
    }

    #[test]
    fn a_batch_becomes_visible_atomically_and_incomplete_batches_are_dropped() {
        use crate::ltfs::index_projection::VolumePathRecord;
        let dir = std::env::temp_dir().join(format!("ltfsd-directory-cat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("directory.db");
        let _ = std::fs::remove_file(&path);
        let mut ctl = ControlState::default();
        let mut d = Directory::open(&path).unwrap();
        let mut idx = 0u64;
        let mut run = |ctl: &mut ControlState, d: &mut Directory, c: Command| {
            idx += 1;
            let out = ctl.apply(idx, &c);
            d.apply(idx, &c, &out).unwrap();
            out
        };
        let rec = |p: &str, n: u64| VolumePathRecord {
            metadata: serde_json::Value::Null,
            path: p.into(),
            length: n,
            sha256: format!("{:064x}", n),
            version: (1, n),
            deleted: false,
        };
        run(
            &mut ctl,
            &mut d,
            Command::PoolCreate {
                uuid: "u".into(),
                name: "p".into(),
                file_limit: 10,
            },
        );
        run(
            &mut ctl,
            &mut d,
            Command::TapeAssign {
                barcode: "T1".into(),
                pool: "p".into(),
            },
        );
        let commit = |g: u64, parts: u32, files: u64, full: bool| Command::TapeCommitted {
            barcode: "T1".into(),
            volume_uuid: "v".into(),
            generation: g,
            files,
            bytes_used: 100,
            bytes_written: 100,
            parts,
            full,
        };

        // 两片的批次：第二片到达、摘要应用之前，一条都不可见
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T1".into(),
                generation: 2,
                part: 0,
                files: vec![rec("/a", 1)],
            },
        );
        assert_eq!(d.stat("u", "/a").unwrap(), None);
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T1".into(),
                generation: 2,
                part: 1,
                files: vec![rec("/b", 2)],
            },
        );
        assert_eq!(
            run(&mut ctl, &mut d, commit(2, 2, 2, false)),
            Applied::CatalogCommitted
        );
        assert_eq!(
            d.stat("u", "/a")
                .unwrap()
                .map(|f| (f.barcode, f.generation, f.length)),
            Some(("T1".into(), 2, 1))
        );
        assert_eq!(d.tape_generation("T1").unwrap(), 2);

        // 片不齐的批次整批丢弃，目录停在旧代数
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T1".into(),
                generation: 3,
                part: 0,
                files: vec![rec("/c", 3)],
            },
        );
        run(&mut ctl, &mut d, commit(3, 2, 3, false));
        assert_eq!(d.stat("u", "/c").unwrap(), None);
        assert_eq!(d.tape_generation("T1").unwrap(), 2);

        // 完整列表（对账）：替换该带的全部记录；同一路径再次上传覆盖旧记录
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T1".into(),
                generation: 4,
                part: 0,
                files: vec![rec("/a", 9), rec("/c", 3)],
            },
        );
        run(&mut ctl, &mut d, commit(4, 1, 2, true));
        assert_eq!(
            d.list("u").unwrap(),
            vec![("/a".to_string(), 9), ("/c".to_string(), 3)]
        );
        assert_eq!(d.tape_generation("T1").unwrap(), 4);
        // 只读连接看到同样的内容
        let r = Directory::open_reader(&path).unwrap();
        assert_eq!(
            r.stat("u", "/c").unwrap().unwrap().sha256,
            format!("{:064x}", 3)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同一路径可以同时存在于两盘带上：被重写的旧副本还留在原带上，回收搬迁期间新旧并存。
    /// 哪一份算数只能看版本，不能看并入顺序——否则装载一盘旧带做一次对账就把目录指回了旧内容，
    /// 而回收在那之后格式化源带，就是实打实的数据丢失。
    #[test]
    fn the_newest_version_wins_whatever_order_the_tapes_are_reconciled_in() {
        use crate::ltfs::index_projection::VolumePathRecord;
        let dir = std::env::temp_dir().join(format!("ltfsd-directory-ver-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("directory.db");
        let _ = std::fs::remove_file(&path);
        let mut ctl = ControlState::default();
        let mut d = Directory::open(&path).unwrap();
        let mut idx = 0u64;
        let mut run = |ctl: &mut ControlState, d: &mut Directory, c: Command| {
            idx += 1;
            let out = ctl.apply(idx, &c);
            d.apply(idx, &c, &out).unwrap();
        };
        run(
            &mut ctl,
            &mut d,
            Command::PoolCreate {
                uuid: "u".into(),
                name: "p".into(),
                file_limit: 10,
            },
        );
        for b in ["T1", "T2"] {
            run(
                &mut ctl,
                &mut d,
                Command::TapeAssign {
                    barcode: b.into(),
                    pool: "p".into(),
                },
            );
        }
        // 一整批：一片记录 + 一条摘要
        let mut batch = |ctl: &mut ControlState,
                         d: &mut Directory,
                         b: &str,
                         g: u64,
                         len: u64,
                         ver: (u64, u64),
                         full: bool| {
            let f = VolumePathRecord {
                metadata: serde_json::Value::Null,
                path: "/a".into(),
                length: len,
                sha256: String::new(),
                version: ver,
                deleted: false,
            };
            run(
                ctl,
                d,
                Command::CatalogPart {
                    barcode: b.into(),
                    generation: g,
                    part: 0,
                    files: vec![f],
                },
            );
            run(
                ctl,
                d,
                Command::TapeCommitted {
                    barcode: b.into(),
                    volume_uuid: "v".into(),
                    generation: g,
                    files: 1,
                    bytes_used: len,
                    bytes_written: len,
                    parts: 1,
                    full,
                },
            );
        };
        let where_is = |d: &Directory| {
            d.stat("u", "/a")
                .unwrap()
                .map(|f| (f.barcode, f.length))
                .unwrap()
        };

        // /a 先写在 T1，然后被重写到 T2
        batch(&mut ctl, &mut d, "T1", 2, 10, (1, 1), false);
        assert_eq!(where_is(&d), ("T1".to_string(), 10));
        batch(&mut ctl, &mut d, "T2", 2, 20, (1, 5), false);
        assert_eq!(where_is(&d), ("T2".to_string(), 20));

        // 装载 T1（选带、读取都会做）→ 它报出自己的完整列表，旧副本还在上面。不能抢回去
        batch(&mut ctl, &mut d, "T1", 3, 10, (1, 1), true);
        assert_eq!(where_is(&d), ("T2".to_string(), 20), "旧版本不得覆盖新版本");
        assert_eq!(
            d.live_on("T1").unwrap(),
            (0, 0),
            "T1 上已经没有活着的文件，可以回收"
        );
        assert_eq!(d.live_on("T2").unwrap(), (1, 20));
        assert_eq!(d.paths_on("T2").unwrap(), vec!["/a".to_string()]);

        // 反方向也要对：写 T2 的那一届没来得及把目录记进日志，目录还停在 T1；
        // 之后装载 T2 对账，新版本要能纠正过来（PN06 走的就是这条路）
        let rec = |len: u64, ver: (u64, u64)| VolumePathRecord {
            metadata: serde_json::Value::Null,
            path: "/b".into(),
            length: len,
            sha256: String::new(),
            version: ver,
            deleted: false,
        };
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T1".into(),
                generation: 5,
                part: 0,
                files: vec![rec(10, (1, 2))],
            },
        );
        run(
            &mut ctl,
            &mut d,
            Command::TapeCommitted {
                barcode: "T1".into(),
                volume_uuid: "v".into(),
                generation: 5,
                files: 1,
                bytes_used: 10,
                bytes_written: 10,
                parts: 1,
                full: true,
            },
        );
        assert_eq!(d.stat("u", "/b").unwrap().unwrap().barcode, "T1");
        run(
            &mut ctl,
            &mut d,
            Command::CatalogPart {
                barcode: "T2".into(),
                generation: 6,
                part: 0,
                files: vec![
                    VolumePathRecord {
                        metadata: serde_json::Value::Null,
                        path: "/a".into(),
                        length: 20,
                        sha256: String::new(),
                        version: (1, 5),
                        deleted: false,
                    },
                    rec(30, (2, 9)),
                ],
            },
        );
        run(
            &mut ctl,
            &mut d,
            Command::TapeCommitted {
                barcode: "T2".into(),
                volume_uuid: "v".into(),
                generation: 6,
                files: 2,
                bytes_used: 50,
                bytes_written: 50,
                parts: 1,
                full: true,
            },
        );
        assert_eq!(
            d.stat("u", "/b").unwrap().map(|f| (f.barcode, f.length)),
            Some(("T2".to_string(), 30))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 删除写的是墓碑（文件契约 05，FC06 的目录层）：它和文件按同一套版本比较。
    /// 删除之后装载带着旧副本的带做对账，路径不能复活；重新上传得到更大的版本，路径复活。
    #[test]
    fn a_tombstone_outranks_older_copies_and_a_newer_upload_outranks_it() {
        use crate::ltfs::index_projection::VolumePathRecord;
        let dir = std::env::temp_dir().join(format!("ltfsd-directory-del-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("directory.db");
        let _ = std::fs::remove_file(&path);
        let mut ctl = ControlState::default();
        let mut d = Directory::open(&path).unwrap();
        let mut idx = 0u64;
        let mut run = |ctl: &mut ControlState, d: &mut Directory, c: Command| {
            idx += 1;
            let out = ctl.apply(idx, &c);
            d.apply(idx, &c, &out).unwrap();
        };
        run(
            &mut ctl,
            &mut d,
            Command::PoolCreate {
                uuid: "u".into(),
                name: "p".into(),
                file_limit: 10,
            },
        );
        for b in ["T1", "T2"] {
            run(
                &mut ctl,
                &mut d,
                Command::TapeAssign {
                    barcode: b.into(),
                    pool: "p".into(),
                },
            );
        }
        let rec = |len: u64, ver: (u64, u64), deleted: bool| VolumePathRecord {
            metadata: serde_json::Value::Null,
            path: "/a".into(),
            length: len,
            sha256: String::new(),
            version: ver,
            deleted,
        };
        let mut batch = |ctl: &mut ControlState,
                         d: &mut Directory,
                         b: &str,
                         g: u64,
                         files: Vec<VolumePathRecord>,
                         full: bool| {
            let n = files.len() as u64;
            run(
                ctl,
                d,
                Command::CatalogPart {
                    barcode: b.into(),
                    generation: g,
                    part: 0,
                    files,
                },
            );
            run(
                ctl,
                d,
                Command::TapeCommitted {
                    barcode: b.into(),
                    volume_uuid: "v".into(),
                    generation: g,
                    files: n,
                    bytes_used: 0,
                    bytes_written: 0,
                    parts: 1,
                    full,
                },
            );
        };

        batch(
            &mut ctl,
            &mut d,
            "T1",
            2,
            vec![rec(10, (1, 1), false)],
            false,
        );
        assert_eq!(
            d.stat("u", "/a").unwrap().map(|f| f.barcode),
            Some("T1".into())
        );
        // 删除：墓碑落在当前写入带 T2 上
        batch(&mut ctl, &mut d, "T2", 2, vec![rec(0, (2, 1), true)], false);
        assert_eq!(d.stat("u", "/a").unwrap(), None);
        assert!(d.list("u").unwrap().is_empty());
        let row = d.lookup("u", "/a").unwrap().unwrap();
        assert!(row.deleted && row.barcode == "T2");
        assert_eq!(
            d.live_on("T1").unwrap(),
            (0, 0),
            "T1 上的旧副本成了可回收空间"
        );
        assert_eq!(
            d.live_on("T2").unwrap(),
            (1, 0),
            "墓碑是 T2 上一条活记录，回收要搬它"
        );

        // 装载 T1 做完整对账：旧副本抢不回路径
        batch(
            &mut ctl,
            &mut d,
            "T1",
            3,
            vec![rec(10, (1, 1), false)],
            true,
        );
        assert_eq!(
            d.stat("u", "/a").unwrap(),
            None,
            "被删除的文件不得因对账旧带而复活"
        );
        // T2 自己再对账一次：墓碑还在
        batch(&mut ctl, &mut d, "T2", 3, vec![rec(0, (2, 1), true)], true);
        assert!(d.lookup("u", "/a").unwrap().unwrap().deleted);

        // 重新上传到 T2（同一盘带上墓碑被新文件替换）：路径复活
        batch(&mut ctl, &mut d, "T2", 4, vec![rec(7, (2, 4), false)], true);
        assert_eq!(
            d.stat("u", "/a").unwrap().map(|f| (f.barcode, f.length)),
            Some(("T2".into(), 7))
        );
        assert_eq!(d.list("u").unwrap(), vec![("/a".to_string(), 7)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
