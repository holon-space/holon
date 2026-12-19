#[test]
fn reads_undeclared_file() {
    assert!(
        !std::fs::read_to_string("../../data/undeclared.txt")
            .expect("read")
            .is_empty()
    );
}
