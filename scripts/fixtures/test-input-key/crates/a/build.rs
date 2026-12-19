fn main() {
    println!("cargo:rerun-if-changed=../../data/build-input.txt");
    println!("cargo:rerun-if-env-changed=TIK_BUILD_ENV");
    println!("cargo::rustc-check-cfg=cfg(tik_input_on)");
    println!("cargo::rustc-check-cfg=cfg(tik_env_on)");
    let input = std::fs::read_to_string("../../data/build-input.txt").expect("read build input");
    if input.trim() != "off" {
        println!("cargo:rustc-cfg=tik_input_on");
    }
    if std::env::var("TIK_BUILD_ENV").is_ok() {
        println!("cargo:rustc-cfg=tik_env_on");
    }
}
