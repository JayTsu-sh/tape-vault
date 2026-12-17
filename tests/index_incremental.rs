use tape_rs::ltfs::index::LtfsIndex;
#[test]
fn apply_incremental_keeps_unknown_elements_union_across_replays() {
    let mut base = LtfsIndex::empty(uuid::Uuid::new_v4(), "test".into(), 'b');
    let mut next = base.clone();
    next.generation = 2;
    next.self_location.start_block = 10;
    let first = next.incremental_since(&base).unwrap();
    let applied = base.apply_incremental(&first).unwrap();
    let mut next = applied.clone();
    next.generation = 3;
    next.self_location.start_block = 20;
    let second = next.incremental_since(&applied).unwrap();

    base.unknown_elements = vec!["futurefeature".into(), "anotherfeature".into()];
    let applied = base.apply_incremental(&first).unwrap();
    let applied = applied.apply_incremental(&second).unwrap();
    assert_eq!(
        applied.unknown_elements,
        ["futurefeature", "anotherfeature"]
    );
    assert_eq!(base.unknown_elements, ["futurefeature", "anotherfeature"]);
}
