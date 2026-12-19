#[test]
fn reads_runtime_env() {
    let value = std::env::var("TIK_RUNTIME_ENV").unwrap_or_default();
    assert!(value.len() < 1000);
}
