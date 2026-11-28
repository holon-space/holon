//! net_to_tla <net file> <shape module> <env module> <behaviour module> <out
//! dir>
//!
//! Writes `<shape module>.tla` and `<behaviour module>.tla` into `<out dir>`.
//! The net file path is relative, because the modules name it.

mod generate;

use std::path::Path;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, net, shape, env, behaviour, out] = args.as_slice() else {
        panic!(
            "usage: net_to_tla <net file> <shape module> <env module> <behaviour module> <out dir>"
        );
    };
    assert!(
        Path::new(net).is_relative(),
        "the net file path {net} is absolute; the modules name it"
    );
    let def = generate::read_net(Path::new(net)).unwrap_or_else(|e| panic!("{net}: {e}"));
    let names = generate::Names {
        source: net,
        shape,
        env,
        behaviour,
    };
    let modules = generate::generate(&def, &names).unwrap_or_else(|e| panic!("{net}: {e}"));
    for (module, text) in [(shape, &modules.shape), (behaviour, &modules.behaviour)] {
        let path = Path::new(out).join(format!("{module}.tla"));
        std::fs::write(&path, text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    }
}
