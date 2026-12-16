//! The stub engine plugs into the harness constructor with no changes.

#[test]
fn null_engine_runs() {
    let e = lanternfish_harness::make_engine("null").unwrap();
    assert_eq!(e.name(), "null");
    for n in lanternfish_harness::engine_names() {
        assert_eq!(lanternfish_harness::make_engine(n).unwrap().name(), *n);
    }
}
