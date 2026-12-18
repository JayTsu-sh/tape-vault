//! 真实 RC17 DP54/57/62 原始 XML 的公开 API 回归；默认不访问硬件。
//! 来源：2026-10-16 EE/LE Recovery 后 Full14副本→Rust Incremental15。
use tape_rs::ltfs::index::LtfsIndex;

const DP54: &[u8] = include_bytes!("fixtures/ee-recovery-dp-54.xml");
const DP57: &[u8] = include_bytes!("fixtures/ee-recovery-dp-57.xml");
const DP62: &[u8] = include_bytes!("fixtures/ee-recovery-dp-62.xml");

#[test]
fn actual_delta_replays_over_ee_recovery_full() {
    let base = LtfsIndex::parse(DP57).unwrap();
    assert_eq!(
        LtfsIndex::parse(DP54).unwrap().root,
        base.root,
        "实际两份 Full 的所有节点元数据、extent、xattr 与顺序应一致"
    );
    let delta = LtfsIndex::parse(DP62).unwrap();
    let replayed = base.apply_incremental(&delta).unwrap();
    assert_eq!(replayed.generation, 15);
    assert_eq!(
        replayed
            .find_file("interop-completion-20261016/incremental.bin")
            .unwrap()
            .length,
        716800
    );
    base.walk_files(|path, file| assert_eq!(replayed.find_file(path), Some(file)));
}
