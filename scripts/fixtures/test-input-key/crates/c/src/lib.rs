pub const SCANNED: &str = include_str!("scanned.rs");

pub fn c() -> u32 {
    3
}

#[cfg(test)]
mod tests {
    #[test]
    fn c_unit() {
        let open = "{";
        assert_eq!(super::c(), 3);
        assert!(
            !std::fs::read_to_string("../../data/undeclared.txt")
                .expect("read")
                .is_empty()
        );
        assert_eq!(open.len(), 1);
    }
}
