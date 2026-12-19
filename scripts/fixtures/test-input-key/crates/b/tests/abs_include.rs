const ABS: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/abs.txt"));

#[test]
fn abs_include() {
    assert!(!ABS.is_empty());
}
