// Planted forms for scripts/check-admission-sites.sh. The check reports
// exactly the lines that end with `// REPORTED`; the other forms must stay
// silent.

fn parsed_spawn_admits_in_a_macro(engine: Arc<Engine>) {
    tokio::spawn(async move {
        log_result!(engine.execute_operation(op()).await); // REPORTED
    });
}

fn handler() -> Result<()> {
    throws_with_return!({
        tokio::spawn(async move {
            let synced = engine.execute_operation(op()).await; // REPORTED
            tracing::info!("{synced:?}");
        });
        rt.spawn_local(async move {
            dispatch_intent(intent).await; // REPORTED
        });
        defer(move || {
            commit_keystroke(key); // REPORTED
        });

        let sync = engine.execute_operation(op());
        tokio::spawn(async move {
            sync.await;
        });
    })
}

impl Engine {
    fn admits_through_a_method(&self) {
        self.execute_operation(op());
    }
}

fn parsed_calls_in_a_parsed_spawn(engine: Arc<Engine>) {
    tokio::spawn(async move {
        engine.execute_operation(op()).await; // REPORTED
        admits_through_a_helper(&engine); // REPORTED
        engine.admits_through_a_method(); // REPORTED
        #[commit_keystroke(key)]
        let attribute_arguments_are_not_a_call = ();
    });
    tokio::task::spawn_blocking(move || {
        engine.execute_operation(op()); // REPORTED
    });
    tokio::spawn(async move {
        // ALLOW(admit-in-spawn): the spawn's own event is the admission point
        engine.execute_operation(op()).await;
    });
    defer(move || {
        // ALLOW(admit-in-defer): the closure runs at its own gesture
        engine.execute_operation(op());
    });
    tokio::spawn(async move {
        // ALLOW(admit-in-defer): a defer marker does not allow a spawn
        engine.execute_operation(op()).await; // REPORTED
    });
    defer(move || {
        // ALLOW(admit-in-spawn): a spawn marker does not allow a defer
        engine.execute_operation(op()); // REPORTED
    });
    tokio::spawn(async move {
        // ALLOW(admit-in-spawn): a marker counts only directly above its call
        let id = op();
        engine.execute_operation(id).await; // REPORTED
    });
}

#[cfg(test)]
mod tests {
    fn spawn_in_a_test_module(engine: Arc<Engine>) {
        tokio::spawn(async move {
            engine.execute_operation(op()).await;
        });
    }
}

fn method_called_and_entry_defined_in_a_macro_spawn() -> Result<()> {
    throws_with_return!({
        tokio::spawn(async move {
            engine.admits_through_a_method(); // REPORTED
            fn execute_operation(op: Op) {}
        });
    })
}

fn admits_through_a_helper(engine: &Engine) {
    engine.execute_operation(op());
}

fn helper_called_in_a_macro_spawn() -> Result<()> {
    throws_with_return!({
        tokio::spawn(async move {
            admits_through_a_helper(&engine); // REPORTED
        });
    })
}
