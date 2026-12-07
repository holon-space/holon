// Planted forms for scripts/check-admission-sites.sh. The check reports
// exactly the lines that end with `// REPORTED`; the other forms admit before
// the spawn and must stay silent.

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
