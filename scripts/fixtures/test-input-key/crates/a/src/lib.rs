mod common {
    include!("../../../shared/common.rs");
}

pub const A_TEXT: &str = include_str!("../../../data/a.txt");

pub fn a() -> u32 {
    let flags = cfg!(tik_input_on) as u32 + cfg!(tik_env_on) as u32;
    common::shared() + flags
}

#[test]
fn a_reads_include() {
    assert!(!A_TEXT.is_empty());
}
