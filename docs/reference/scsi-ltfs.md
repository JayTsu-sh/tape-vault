# SCSI/LTFS 低层实现参考

仅在设备协议、介质格式、故障恢复和现场任务涉及对应内容时读取。自原 CLAUDE.md 迁入，保留低层技术及历史实测证据；旧整库 owner、SQLite 目录、Full-only 提交和历史硬件部署不是现役受管合同。以 [FDB](../foundationdb.md)、[ADR 0005](../adr/0005-drive-level-ha.md)、[ADR 0006](../adr/0006-managed-tape-read-layout-admission.md)、[原生回收](../native-reclaim.md) 和 [介质与索引](../design/media-and-index.md) 约束现行服务。Linux-only，Windows/macOS 不编译 SG_IO；在获授权 Linux 环境构建和验证。真实硬件授权见 [AGENTS.md](../../AGENTS.md)，现场主机、设备和隔离介质从最新 [交接](../../.scratch/ltfs-ha/handoff-to-codex.md) 及实测预检确定，不用历史地址。

## SCSI standards this project implements

SCSI is T10 (INCITS), not IETF. Relevant specs:
- **SPC-5** — `INQUIRY (0x12)`, `TEST UNIT READY (0x00)`, `MODE SENSE(10) (0x5A)`, `REQUEST SENSE (0x03)`, sense data formats (0x70/0x71 fixed, 0x72/0x73 descriptor).
- **SSC-5** — tape stream commands: `READ(6) (0x08)`, `WRITE(6) (0x0A)`, `REWIND (0x01)`, `WRITE FILEMARKS(6) (0x10)`, `SPACE(6) (0x11)`, `LOAD/UNLOAD (0x1B)`, `READ POSITION (0x34)`.
- **SMC-3** — media changer: `MOVE MEDIUM (0xA5)`, `READ ELEMENT STATUS (0xB8)`, `INITIALIZE ELEMENT STATUS (0x07)`, `MODE SENSE` page `0x1D` (Element Address Assignment).

The TS4300 presents both an SMC device (changer) and one or two SSC devices (LTO drives) on the same Fibre Channel/SAS bus.

## Build, Run

```bash
cargo build --release -p tape-rs-server     # ltfsd, requires the FDB C library
cargo build --release -p tape-rs --bin ltfsctl
cargo run -p tape-rs --bin tape-rs -- <subcommand> [args]
```

直连 CLI defaults: `--device /dev/sg2` for changer ops, `/dev/sg1` for drive ops. All user-facing strings (help, command descriptions) are in Chinese — keep that consistent.

## Critical gotcha: `SG_IO` ioctl number

`SG_IO` in `<scsi/sg.h>` is defined as the literal `0x2285`. It does **not** follow the modern `_IO*` encoding. Do not use `nix::ioctl_readwrite!` (that encodes `sizeof(SgIoHdr)` and yields `0xC058_5385`, producing `EINVAL`) and do not use `nix::request_code_none!(b'S', 0x85)` either (that yields `0x5385`, which the kernel silently routes to a different handler — the observable symptom is that 84 bytes of an HBA description string get written into the `sg_io_hdr` struct itself, the dxfer buffer stays zero, and `host_status` comes back as nonsense like `0x7562`).

The correct binding is `ioctl_readwrite_bad!(sg_io, 0x2285u64, SgIoHdr);` (done in `src/scsi/sg_io.rs`). If you ever port the SG_IO call elsewhere, copy the literal number verbatim.

## Architecture

当前架构见 [模块地图](module-layout.md)。以下低层说明包含历史测试所得的设备行为；现役 FDB、逐驱动器及提交协议以对应 ADR/现行规范为准。

Four-layer stack, low → high:

1. **`scsi/sg_io.rs`** — `SgIoHdr` `#[repr(C)]` mirror of `sg_io_hdr_t` from `<scsi/sg.h>` (88 bytes on x86_64 with natural 4-byte padding before `usr_ptr`). Only the raw ioctl binding lives here.

2. **`scsi/cdb.rs`** — Pure functions that return fixed-size CDB byte arrays (`inquiry`, `mode_sense_10`, `read_element_status`, `move_medium`, `read_6`, `write_6`, `space`, …). Opcodes live in `cdb::opcode`. Keep these allocation-free and side-effect-free.

3. **`scsi/device.rs` + `scsi/sense.rs`** — `ScsiDevice` owns the fd to a `/dev/sg*` node and exposes `execute{,_no_data,_read,_write}`. It builds the `SgIoHdr`, invokes the ioctl, inspects `host_status`/`driver_status`, and parses sense data. `CHECK CONDITION` with a non-OK sense key becomes `TapeError::ScsiCommand { status, sense_key, asc, ascq }`. `SenseInfo::from_bytes` handles both fixed (0x70/0x71) and descriptor (0x72/0x73) formats.

4. **Domain wrappers** — `changer::commands::MediumChanger` and `tape::commands::TapeDrive`. They borrow a `&ScsiDevice` (lifetime `'a`), compose CDB builders, and translate SCSI responses into domain structs.

### Changer flow (non-obvious)

`MediumChanger` is **stateful**: `load_address_map()` must be called before `read_all_status()` or `move_medium()`, otherwise those methods return `TapeError::NotReady`. The address map comes from `MODE SENSE(10)` page `0x1D` (Element Address Assignment) and gives the base addresses + counts for Transport / Storage / I-E / Data Transfer elements. All CLI slot/drive numbers in `main.rs` are 1-based (slots) or 0-based (drives) offsets layered on top of those bases — see `cmd_load` / `cmd_unload` / `cmd_move` for the arithmetic.

On the real TS4300 we see: Transport `0x0000×1`, Drives `0x0001×2`, I/E `0x0065×5`, Storage `0x03E9×35`. Drives and I/E slots live in different SCSI address spaces — when moving, always recompute the absolute address from the map.

`read_all_status()` calls `READ ELEMENT STATUS` with `voltag=true` across all element types in one shot, then `parse_element_status_data` walks the response: 8-byte header → one or more Element Status Pages, each with its own 8-byte header, fixed `desc_len`, and a run of descriptors. When `desc_len >= 48` and the PVolTag flag is set, bytes `offset+12..offset+44` hold the barcode. Empty slots return 32 NUL bytes there — `String::from_utf8_lossy(...).trim()` does not strip NULs, so empty barcodes currently render as 32 `^@` chars; if that matters, filter with `tag_bytes.iter().any(|&b| b != 0)` before constructing the string.

### Transport seam and simulator

`scsi/transport.rs` defines `ScsiTransport` (execute_no_data / execute_read / execute_write / identity). `ScsiDevice` implements it over `SG_IO`; `scsi/sim.rs` implements it as an in-memory library (`SimLibrary::changer()` / `SimLibrary::drive(i)`) that parses the same CDB bytes. `TapeDrive`, `MediumChanger`, `Mam`, `LtfsVolume`, `mkltfs`, `standard_inquiry` and `sync_from_device` all take `&dyn ScsiTransport`, so `&ScsiDevice` call sites coerce without change. Status classification is shared via `device::finish_command`, so filemark detection is `Ok(transferred = 0)` and BLANK CHECK is `ScsiCommand { sense_key: 0x08 }` on both. The simulator models records/filemarks per partition, buffered-vs-flushed objects (`SimLibrary::power_cut()` drops unflushed), and per-opcode fault injection (`Fault { opcode, action, after, remaining }`). Integration tests in `tests/` run the full LTFS path on it; a simulator pass never substitutes for hardware verification.

### Sense flags and UNIT ATTENTION

SenseInfo 解析 SSC 固定格式的 filemark、EOM、ILI 与有效 INFORMATION 字段。历史 Holo-VTL 曾在 filemark 时仅返回 FM 位而无残差；不能仅以 transferred == 0 或 sg residual 判断 EOF。短读、残差、块模式与内容长度须按当前 [TapeDrive](../../src/tape/commands.rs) 及上层校验协议解释，不得将不完整正文当作成功。

[传输层](../../src/scsi/transport.rs) 的 retry_unit_attention 提供有界 UA 重试，并排除 2A/03–05 等预留失权信号；其存在不表示所有调用者或设备动作均可重试。只读状态查询在现行执行权、位置有效性及错误分类允许时可重试；直连工具依其独占设备协议处理。READ/WRITE/WRITE FILEMARKS/SPACE/ERASE 等位置相关或有副作用的命令不得通过通用 UA 重试掩盖位置丢失或未知结果。

FDB 受管的 MOVE、LOAD/UNLOAD、FORMAT、MODE SELECT、MAM 写及其他有状态动作必须遵循各自已批准的持久意图、原子准入、命令检查点和取证协议；即使与正文位置无关也不能据此推导可重发。受管机械手采用 move_medium_once 等与原检查点对应的接口；不得替换为自动重试包装。出现未知结果先核验原后置条件，只有现行协议明确允许且已取得所需未执行/结清证明时才能继续原尝试。失权按下节围栏及原任务恢复合同停止新命令，不以重试重获权力。参见 [介质管理安全](../management-model.md#介质安全边界)、[异步搬带](../fdb-tape-move.md) 和 [一致性合同](../design/consistency.md)。

历史 Holo 的 FORMAT 后 2A/01、介质装入后 28/00、SPACE 在 BOP/EOD 的 ILLEGAL REQUEST 等现象只作模拟器和故障分类证据，不是所有设备的行为保证。

### Volume recovery on mount (D02; low-level historical evidence, not normal managed GET)

`ltfs/recovery.rs` runs on every `LtfsVolume::mount`: SPACE to EOD on each partition, step back over filemarks region by region (regions alternate index / data), validate the self pointer of each candidate (`volumeuuid`, partition, `startblock`), classify the tail after the last valid index (T0 Complete / T1 UnindexedData / T2 TruncatedIndex / T3 FakeIndex / T4 Unknown, plus EmptyData for a data partition that has only the label), verify the DP `previousgenerationlocation` chain, and check the append position (`EOD == closing FM + 1`, then LOCATE + READ POSITION). Before stepping back it tries the LTFS 2.5.1 §10.3 fast path: read the medium VCR (MAM 0x0009, drive-maintained) and each partition's VCI (MAM 0x080C, layout per Table 17/18: VCR length, VCR, generation, block, ACSI); a VCI whose VCR equals the current VCR gives that partition's last-index block as a hint, which is still read and validated (`hint_used` in the report). Any write changes the VCR, so a stale VCI simply falls back to the standard search. A fresh VCI is still not enough: the hinted index is accepted only if its closing filemark is immediately followed by EOD, otherwise the standard search runs — this keeps a newer committed index from being missed when the VCI was not updated (barrier/VCI-stage failure) or on a device whose VCR does not change on writes (seen on an unpatched Holo-VTL). The view is the DP last index (may be newer than IP; IP lag is recorded as `ip_debt`). Non-complete tails mount read-only: `append_file`/`commit` return `TapeError::RecoveryRestricted`. No automatic repair, no test writes. `mkltfs` writes a generation-1 index on the data partition too (LTFS 2.5.1 §5.3), and `commit` back-points to the previous DP Full (§5.4.3). Both end with the §10.3 sequence: write index → `WRITE FILEMARKS(0)` flush → read VCR → write a VCI to every partition (each pointing at its own last index).

### Index fidelity: xattrs, symlinks, hashes

`ltfs/index.rs` round-trips `<extendedattributes>` (files and directories; `Xattr { key, value, base64 }` keeps the text verbatim), `<symlink>` and `<volumelockstate>`. `commit` rewrites the whole index, so anything the parser does not know would be lost: unknown element names are collected in `LtfsIndex::unknown_elements`, and a non-empty list mounts the volume read-only with the names in `restricted_reason`. When adding support for a new element, add it to `KNOWN_ELEMENTS` **and** to the writer in the same change. `read_file_to_writer` follows one symlink level inside the volume (IBM EE layout: data in `.LTFSEE_DATA/<id>`, user paths are symlinks). `append_file` records content hashes per LTFS 2.5.1 Annex F.3: `HashPolicy` defaults to `ltfs.hash.sha256sum` only; `md5sum` is opt-in because computing both on one thread (about 290 MiB/s measured) is slower than LTO-8. `verify_file` / `ltfs-verify` prefer sha256, then md5. `ltfs-write --xattr KEY=VALUE` (repeatable) and `--md5` expose this on the CLI; keys are stored without the `user.` prefix, which IBM LTFS adds on Linux (index key `origin` shows up as `user.origin`). VCRs are compared numerically (`vcr_matches`) and written 8 bytes wide in the VCI, matching IBM LTFS byte for byte (`decodes_vci_written_by_ibm_ltfs`).

### On-tape format rules verified against IBM LTFS 2.4.8.3

The reference implementation (same build number as the EE cluster's LE) rejected tapes written by earlier tape-rs. These rules are now pinned by `on_tape_layout_matches_what_ibm_ltfs_requires`; do not regress them:

- Timestamps come from `label::ltfs_time_now()` only: `YYYY-MM-DDThh:mm:ss.nnnnnnnnnZ`, nine fractional digits are mandatory.
- Both partition labels must be identical except `<location>`; mkltfs takes `formattime` once.
- An Index Construct is filemark + index + filemark (§5.2.3). After the label construct (blocks 0–3) block 4 is the opening filemark and the first index is at block 5 (`FIRST_INDEX_BLOCK`). `commit` rewrites the IP from block 4 (`P1_DATA_START` is the content-area start on both partitions): filemark, index, filemark.
- `fileuid` 0 is reserved; `ensure_dir` allocates from `highestfileuid`.
- The IP index back pointer points at the DP index of the **same** generation (definition of a consistent volume). Pointing at the previous generation makes IBM LTFS rewrite the IP on mount.
- Recovery accepts IBM's "IP ahead" state (`RecoveryReport::ip_ahead()`: IP generation newer and its back pointer equals the DP last index) and uses the IP index as the view; only a mismatching back pointer is a conflict. Because commit rewrites the whole IP, a view with any extent on the index partition mounts read-only, and with no IP data a complete DP tail is enough to allow appends regardless of the IP tail.

### Device-level fencing (persistent reservations)

执行权与物理隔离必须遵循 [逐驱动器 HA](../adr/0005-drive-level-ha.md)、[ADR 0006](../adr/0006-managed-tape-read-layout-admission.md) 和 [一致性合同](../design/consistency.md)。Raft 多数派许可、FDB 执行轮次及设备 PR 不可互相替代。以下区分直连工具和 FDB 受管设备，不能把一种模式的隔离机制移植到另一种模式。

- **独占设备的直连工具**：`scsi::reservation::fence` 及 `pr-fence` 属于直连隔离路径；使用前必须证明设备已经安全交还且没有其他执行者。普通 `fence` 的注册更新语义不构成受管接管时中止原命令的证明。
- **FDB 受管驱动器**：使用原持有者身份绑定的 `fence_expected` 及现有逐设备接管协议。原持有者仍存在时，必须取得符合 ADR 0006 的实际中止与隔离证明；同一 I_T nexus 已注册时保持原键并拒绝接管，不把重新登记或持有者变化当成旧命令已结束。禁止用普通 `fence`、直连 CLI 或重新抢占来绕过受管接管。外部应用（含同主机 st/bsg）使用 [带库交还流程](library-handoff.md)。
- **执行与失权**：保留逐 CDB 的现行 GuardedTransport、Raft/PR/FDB/Serving 检查及相应恢复协议；ADR 0006 的限定读窗口是专门例外，不可扩大。卷内 reservation guard 只是辅助检查，不能代替受管执行权、同 initiator 访问隔离或原命令结清。PR 不支持、超时或隔离结果未知均不得当作成功；出现 ownership_lost 或其他规定失权条件时立即停止发令，按原任务恢复，不盲目重试或重新注册。UNIT ATTENTION 分类与重试遵循当前传输协议。

实现参见 [reservation.rs](../../src/scsi/reservation.rs) 与 [逐设备模块入口](module-layout.md)。历史 LIO 两 initiator、Holo 和 Sim 结果只证明当时覆盖的场景，不替代现役逐驱动器真实带库验收；实际设备和接管结果以相应实测证据为准。

### Closing the tail — standalone recovery and managed recovery boundaries

历史直连 LTFS 恢复将 T1（未索引正文）和 T2（截断索引）尾部视作只读限制。底层 close_tail 的 Discard 是追加空收尾索引并记录放弃范围，不截断或覆盖已经确认的正文；Salvage 是独立的直连打捞行为。旧 IBM LTFS 2.4.8.3 互操作与 Sim 结果证明当时的底层行为，不授予现役设备操作许可。直连恢复仅适用于经授权、已安全交还且没有受管未结清任务的独占介质，不得以直连 takeover、普通 fence 或手工修尾代替受管恢复。

FDB 受管卷在任何修尾前必须按原身份核对活动路由、设备执行权、实际卷/索引/前驱链、原尝试、占用及策略，并识别未结清的任务类型。普通文件批次、单节点修改、多卷 rename、回收及索引维护分别遵循 [FDB 上传与节点/rename 恢复](../foundationdb.md#上传)、[原生回收](../native-reclaim.md) 和 [介质索引维护](../design/media-and-index.md) 的现行合同；通用索引观察或修尾不能绕过节点卷占用。已发生的原 S4 先按原证据接纳，不重写；仅 T1/T2 分类、空尾或 PR 持有不能证明原尝试未发生，也不足以授权 Discard。未知较高构造、损坏或证据不足时保留原恢复占用并报告，不自动 Salvage，不修复猜测的来源。

修尾本身是物理副作用。只在对应原任务的明确授权、持久检查点和现行守护下执行；采用该任务专用的未发生/关闭或提交证明，按原协议原子推进 FDB 卷头、历史和必要回执，再结清精确自有占用。其他卷的原成功结果不得因此撤销。

### ltfsd runtime

For server startup, control requests, drive ownership, catalog transactions, and their test seams, see [current module layout](module-layout.md) and [Drive-level HA](../adr/0005-drive-level-ha.md).

### Commit semantics (S3–S5; low-level legacy Full commit, not the managed Incremental contract)

`LtfsVolume` keeps two indexes: `working` (includes uncommitted appends; `pending_files()`) and `index` (the published committed view served by `list`/`read_file_to_writer`/`index()`). `commit` runs the device steps in stages (`locate`, `opening_fm`, `index_records`, `closing_fm`, `index_partition` (filemark + index + filemark from block 4), `barrier`, `vci`) and on any failure returns `TapeError::CommitFailed { stage, .. }`, freezes the volume (`writable() == false`, further `append_file`/`commit` return `RecoveryRestricted`) and leaves the published view untouched. A failed commit is "result indeterminate": the caller must remount and let the recovery protocol decide — the DP index may be complete (stages `index_partition` and later) even though the call failed. `unmount` no longer auto-commits a frozen volume. `tests/sim_commit_faults.rs` covers each stage plus the 04 "threading scenario" (files 甲/乙 under three fault branches recovered by a fresh instance).

### Core volume state (D03; historical in-process sequencer)

`core/volume_state.rs` is the first ltfsd-core module and does no device I/O. `VolumeState` is a per-volume sequencer over an immutable `VolumeRoot` (epoch, instance, committed directory tree, generation, pending set, ledger, sessions, commit slot, capability). Readers `load()` an `Arc` of the whole root; every update builds a new root and swaps one pointer; replaced roots go to `retired` and `reclaim()` frees those with no readers. The committed view is a directory tree updated by path copying, so a publish allocates in proportion to changed paths × depth, not tree size (`PublishStats::last_publish_nodes_copied`). Flow: `admit` (reservation + in_progress entry) → `ingest` → `complete` → `freeze` (S2, one batch per volume) → caller writes the index and proves S4 → `publish(batch, S4Evidence)` (CP2 evidence check, CP3 read current root, CP4 diff by identity: only covered ranges leave pending, prefix covers keep the entry and its earliest-registered time, reservations release only their unconsumed remainder, calibration after freeze is not double-counted, CP5 swap, CP6 notify exact waiters). `fail_next_publish()` exercises the pre-built poisoned root (O(1), no allocation). Session deadlines use a caller-supplied monotonic clock; `tick(now, observed_epoch)` ignores sessions renewed after `observed_epoch`. `tests/volume_state.rs` covers PC01–PC06 and PR01/04/06.

### Tape drive flow

`TapeDrive::read_file` terminates on either `BLANK CHECK` (sense key `0x08`) or the filemark-detected sense signature `sense_key=0x00, asc=0x00, ascq=0x01` — both are treated as normal EOF, not errors. `write_file` writes a single filemark after the last block. Both use **variable-length** `READ(6)`/`WRITE(6)` (the `fixed` bool in the CDB is `false`); if you add fixed-block support, note that `transfer_len` then counts **blocks**, not bytes.

### Timeouts

Timeouts are baked into each call site (ms): INQUIRY 10s, MODE SENSE 30s, READ ELEMENT STATUS 60s, MOVE MEDIUM 300s, INITIALIZE ELEMENT STATUS 600s, REWIND/LOAD/UNLOAD 300s, READ/WRITE block 120s. Mechanical operations need the long ones — don't shrink them without testing on real hardware.

## Conventions

- Errors: every fallible function returns `crate::error::Result<T>` (alias for `Result<T, TapeError>`). `nix::errno::Errno` and `std::io::Error` have `From` impls; don't wrap them manually.
- Logging: `info!` for user-visible milestones, `debug!` for per-CDB detail. User-facing output in `main.rs` uses `println!` directly.
- Hardware scenarios: `examples/hw_tapers.rs` runs the D02 recovery scenarios on a real drive. It is destructive (mkltfs per scenario), requires `TAPE_RS_HW_DRIVE` and `TAPE_RS_HW_SERIAL`, and refuses to run unless the drive's VPD 0x80 serial matches. It is an example rather than a `#[test]` because libtest needs GLIBC_2.39 (`pidfd_spawnp`) and the lab hosts run glibc 2.34.
- Tests: unit tests live next to the code; `tests/sim_ltfs.rs` and `tests/sim_recovery.rs` exercise the full stack on `SimTransport` and run anywhere (`cargo test`). Anything touching `/dev/sg*` must stay behind an env var or `#[ignore]` — CI and non-hardware hosts can't run it.

### Reclaim initialization recovery (2026-09-27; historical Raft implementation, current managed protocol see native-reclaim.md)

After migration, reclaim verifies both zero live catalog references to the source and a durable destination for every source-index path. It then proposes `TapeState=reformatting` and waits until that phase has been applied before issuing FORMAT. The phase survives Raft snapshots and takeover: the new executor may initialize the source without mounting its erased or partial labels, but must still check zero catalog references and current pool membership. Failure during this phase ends the execution round without converting the tape back to appendable. Only completion returns it to appendable. Ordinary unreadable `reclaiming` media do not receive implicit authorization to erase. `TapeReclaimed` still accepts legacy reclaiming log entries for replay compatibility. Upgrade all isolated nodes together; old binaries do not implement the new phase, so do not mix versions or roll back while it is pending.
