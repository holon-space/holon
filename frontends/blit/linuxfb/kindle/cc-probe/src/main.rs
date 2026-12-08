unsafe extern "C" {
    fn probe_add(a: i32, b: i32) -> i32;
}

fn main() {
    // safety: probe_add is a pure C function
    println!("{}", unsafe { probe_add(2, 3) });
}
