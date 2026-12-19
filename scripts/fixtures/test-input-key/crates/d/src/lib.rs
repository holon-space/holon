use proc_macro::TokenStream;

#[proc_macro]
pub fn d_value(_input: TokenStream) -> TokenStream {
    "4".parse().expect("a literal")
}
