#[test]
fn reads_declared_fixture() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/fixture.txt");
    assert!(
        !std::fs::read_to_string(path)
            .expect("read fixture")
            .is_empty()
    );
}
