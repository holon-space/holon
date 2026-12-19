pub const B_BLOB: &[u8] = include_bytes!("../assets/blob.bin");
pub const B_MACRO: u32 = d::d_value!();
pub const B_COMPILE_ENV: Option<&str> = option_env!("TIK_COMPILE_ENV");

pub fn b() -> u32 {
    a::a() + B_BLOB.len() as u32
}

#[test]
fn b_reads_includes() {
    assert!(b() > 1);
}
