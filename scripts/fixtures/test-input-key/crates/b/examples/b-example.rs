const EXAMPLE_DATA: &str = "../../data/example.txt";

fn main() {
    let text = std::fs::read_to_string(EXAMPLE_DATA).expect("read example data");
    println!(
        "{} {} {:?} {}",
        b::b(),
        d::d_value!(),
        option_env!("TIK_EXAMPLE_ENV"),
        text.len()
    );
}
