// A method that admits in a file that methods.inventory classifies `below` is
// not followed: its calls run inside an admitted operation.

impl Provider {
    fn writes_inside_an_admitted_operation(&self) {
        self.execute_operation(op());
    }
}

fn below_method_called_in_a_macro_spawn() -> Result<()> {
    throws_with_return!({
        tokio::spawn(async move {
            provider.writes_inside_an_admitted_operation();
        });
    })
}
