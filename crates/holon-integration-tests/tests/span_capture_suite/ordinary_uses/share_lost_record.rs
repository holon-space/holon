//! Row 8: a word of the guest comes while Holon lost what it knew of the
//! owner's file.

use super::*;

impl Pair {
    /// The word ends in the page, or in a kept copy that a notice names. The
    /// file is held by its permissions: Holon takes in a file without a record
    /// as soon as it can read it.
    pub(super) async fn beside_a_lost_record(&mut self) -> Result<()> {
        let [owner, guest] = &mut self.vaults;
        let path = owner.app.org_root().join("My notes.org");
        let mode = |mode| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode));
        let old = std::fs::read_to_string(&path)?;
        let db = owner.app.engine().db_handle().clone();
        for table in ["file_sync", "file"] {
            let sql = format!("DELETE FROM {table} WHERE id LIKE '%notes.org'");
            let rows = db.execute(&sql, Vec::new()).await;
            let rows = rows.map_err(|e| anyhow::anyhow!("{sql}: {e}"))?;
            anyhow::ensure!(rows == 1, "{sql}: {rows} rows");
        }
        drop(db);
        owner.app.stop_app().await?;
        mode(0o000)?;
        anyhow::ensure!(std::fs::read(&path).is_err(), "the file can still be read");
        owner.app.start_app(true).await?;
        owner.app.settle().await;

        let was = guest.pages.last().expect("the notes").words.clone();
        guest.act(Act::Type(LAST_PAGE, 1), true).await?;
        let now = &guest.pages.last().expect("the notes").words;
        let word = now.iter().find(|word| !was.contains(word));
        let word = word.context("the guest typed no word")?.clone();
        guest.app.settle().await;
        exchange(&owner.app, &guest.app, &self.tree).await;
        owner.app.settle().await;
        // Not `held`: it reads the files too, and this one cannot be read now.
        let store = owner.store().await?;
        let mut in_store = store.iter_blocks().flat_map(|block| typed(&block.content));
        anyhow::ensure!(
            in_store.any(|typed| typed == word),
            "{word} did not reach the owner"
        );

        // The word is in no file, and Holon says so, also when it stops.
        let bus = owner.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let told: Vec<_> = (bus.current().iter())
            .filter_map(|condition| match &condition.reason {
                ConditionKind::FileSync(notice) => Some(notice.clone()),
                _ => None,
            })
            .filter(|notice| format!("{notice:?}").contains("My notes"))
            .collect();
        println!("[refusal] the held file: {told:#?}");
        let of = |kind: FileSyncKind| told.iter().filter(move |notice| notice.kind == kind);
        let cannot_read: Vec<_> = of(FileSyncKind::CannotRead).collect();
        // The page has a notice of its own: its text is in no file.
        let refused = of(FileSyncKind::Refused).count();
        let names_the_file = matches!(&cannot_read[..],
            [notice] if notice.detail.headline.contains("My notes.org"));
        if !names_the_file || refused > 1 || told.len() != 1 + refused {
            let fault = format!("THE NOTICES OF THE HELD FILE: {told:?}");
            owner.broken.push(fault);
        }
        let stopped = owner.app.stop_app().await;
        let said = stopped.as_ref().err().map(|e| format!("{e:#}"));
        anyhow::ensure!(
            (said.as_ref()).is_some_and(|e| e.contains("the text of Holon is not in My notes (")),
            "the stop does not say that a word is in no file: {said:?}"
        );
        mode(0o644)?;
        anyhow::ensure!(
            std::fs::read_to_string(&path)? == old,
            "a held file was written"
        );
        owner.app.start_app(true).await?;
        let start = tokio::time::Instant::now();
        loop {
            owner.app.settle().await;
            let files = owner.files()?;
            let with_word = |(_, file): &(&String, &File)| typed(&file.text).contains(&word);
            let on: Vec<_> = files
                .iter()
                .filter(with_word)
                .map(|(name, _)| name)
                .collect();
            let bus = owner.app.injector().expect("Holon runs");
            let notices = bus
                .resolve::<Arc<holon_conditions::ConditionBus>>()
                .current();
            let told = |copy: &str| {
                let name = copy.rsplit('/').next().expect("a name");
                notices
                    .iter()
                    .any(|notice| format!("{notice:?}").contains(name))
            };
            let [_, in_store] = owner.held().await?;
            let in_page = in_store.contains(&word) && on.iter().any(|on| !on.starts_with(KEPT));
            if in_page || on.iter().any(|on| on.starts_with(KEPT) && told(on)) {
                break;
            }
            if start.elapsed() > LATE {
                let fault = format!("THE GUEST'S {word} WENT: only in {on:?}, {notices:?}");
                owner.broken.push(fault);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let words = owner.pages.iter().flat_map(|p| p.words.clone()).collect();
        owner
            .all_there(&words, "the start with a file without a record")
            .await
    }
}
