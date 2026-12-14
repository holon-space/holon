#!/usr/bin/env bash
# holon-filesystem is in the browser worker's wasm graph: compile it for that target,
# so a `#[cfg(not(target_arch = "wasm32"))]` gate that lost its item is red.
set -euo pipefail
check_wasm_graph() {
    cargo check -j 2 --locked --offline -p holon-filesystem --lib --target wasm32-wasip1-threads
}
check_wasm_graph
