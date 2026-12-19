#[path = "../../../shared/common.rs"]
mod common;

#[test]
fn path_attr() {
    assert_eq!(common::shared(), 1);
}
