//! A device that has a vault of its own is paired with the device of the
//! owner while both run: `device.pair_offer` and `device.pair_with_owner`.
//!
//! Two fixed cases and no drawn ones: the observable is the text of two whole
//! vaults, and what can differ before a pairing is listed below.

use holon_loro::DocScope;
use holon_loro::WriteOrigin;

use super::*;

/// In the page that both have.
const EQUAL: &str = "word1";
/// The first line of that page, with another text on each device.
const OWNERS_TEXT: &str = "word10";
const OWN_TEXT: &str = "word20";
/// Typed outside Holon on the joining device after the pairing.
const LATER: &str = "word30";
/// Two pages with one title: one of them has the file, a notice names the
/// other one, and its text is in Holon.
const WAITS: &str = "The page “Both” cannot get its file name, because the page “Both” has it.";
const QUIT_NAMES: &str = "stop_app: shutdown: the text of Holon is not in Both \
                          (the page Both has its file name)";

fn line(id: &str, word: &str) -> String {
    format!("* {word} text\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

/// The page that both have, and the page that only this device has.
fn vault_of(own: usize, page: &str) -> [(&'static str, String); 2] {
    let both = [
        format!("#+ID: {page}\n"),
        line(&format!("{page}-0"), &format!("word{own}0")),
        line(&format!("{page}-1"), EQUAL),
        line(&format!("{page}-only-{own}"), &format!("word{own}1")),
    ];
    let alone = format!(
        "#+ID: alone-{own}\n{}",
        line(&format!("alone-{own}-0"), &format!("word{own}2"))
    );
    let name = if own == 1 {
        "Owner page.org"
    } else {
        "Joiner page.org"
    };
    [("Both.org", both.concat()), (name, alone)]
}

async fn device_op(vault: &Vault, op: &str, key: &str, value: &str) -> Result<Value> {
    let params = [(key.into(), Value::String(value.to_string()))];
    let engine = vault.app.engine();
    let outcome = engine
        .execute_operation(
            &"device".to_string().into(),
            op,
            params.into_iter().collect(),
            holon_api::OpOrigin::User,
        )
        .await
        .with_context(|| format!("device.{op}"))?;
    outcome.response.context("no response")
}

/// Each device gets the changes of the other one, as a sync round delivers
/// them. A page that waits for its name keeps the file sync from its rest
/// (`waits`).
async fn sync(vaults: &[Vault; 2], waits: bool) -> Result<()> {
    let mut docs = Vec::new();
    for vault in vaults {
        if !waits {
            vault.app.settle().await;
        }
        let store = vault.app.doc_store().context("no Loro store")?.read().await;
        docs.push(store.get_doc(DocScope::Global).await?);
    }
    for (from, to) in [(1, 0), (0, 1)] {
        let updates =
            docs[from].with_read(|doc| Ok(doc.export(::loro::ExportMode::all_updates())?))?;
        docs[to].apply_update_with_origin(WriteOrigin::SyncImport, &updates)?;
    }
    Ok(())
}

fn conditions(vault: &Vault) -> Vec<holon_conditions::Condition> {
    let bus = vault.app.injector().expect("Holon runs");
    bus.resolve::<Arc<holon_conditions::ConditionBus>>()
        .current()
}

/// Each word stands on a page, in the file and in Holon, or in a kept copy
/// that a notice named. No file is gone. `waits`: a page waits for its name
/// ([`WAITS`]).
async fn faults(
    vault: &mut Vault,
    words: &[&str],
    were: &Files,
    waits: bool,
) -> Result<Vec<String>> {
    let files = vault.files()?;
    let [_, in_store] = vault.held().await?;
    let notices: Vec<_> = conditions(vault)
        .iter()
        .map(|notice| format!("{notice:?}"))
        .collect();
    let copies = || files.keys().filter(|name| name.starts_with(KEPT));
    let named = |copy: &&String| {
        let name = copy.rsplit('/').next().expect("a name");
        notices.iter().any(|notice| notice.contains(name))
    };
    let told: Vec<String> = copies().filter(named).cloned().collect();
    vault.told_copies.extend(told);
    let mut faults = Vec::new();
    let told = notices.iter().any(|notice| notice.contains(WAITS));
    if told != waits {
        faults.push(format!(
            "THE NOTICE OF THE NAME stands: {told}, wanted {waits}"
        ));
    }
    for word in words {
        let with_word = |(_, file): &(&String, &File)| typed(&file.text).iter().any(|w| w == word);
        let on: Vec<_> = files
            .iter()
            .filter(with_word)
            .map(|(name, _)| name)
            .collect();
        let on_page = on.iter().any(|name| !name.starts_with(KEPT));
        let in_told_copy = on.iter().any(|name| vault.told_copies.contains(*name));
        let of_both = [OWNERS_TEXT, OWN_TEXT, "word11", "word21"].contains(word);
        let has_page = on_page || waits && told && of_both;
        if !(has_page && in_store.contains(*word)) && !in_told_copy {
            let holon = in_store.contains(*word);
            faults.push(format!(
                "{word} WENT: in the files {on:?}, in Holon {holon}"
            ));
        }
    }
    for copy in copies().filter(|copy| !vault.told_copies.contains(*copy)) {
        faults.push(format!("NO NOTICE for the copy {copy:?}"));
    }
    for name in were.keys().filter(|name| !files.contains_key(*name)) {
        faults.push(format!("FILE GONE: {name:?}"));
    }
    Ok(faults)
}

/// Waits until the device is at rest without a fault, or tells the faults.
async fn at_rest(
    vault: &mut Vault,
    words: &[&str],
    were: &Files,
    waits: bool,
    after: &str,
) -> Result<Files> {
    let start = tokio::time::Instant::now();
    loop {
        if !waits {
            vault.app.settle().await;
        }
        let found = faults(vault, words, were, waits).await?;
        let (files, store) = (vault.files()?, vault.store().await?);
        tokio::time::sleep(QUIET).await;
        let still = files == vault.files()? && store == vault.store().await?;
        if (!still || !found.is_empty()) && start.elapsed() < LATE {
            continue;
        }
        for (name, file) in files
            .iter()
            .filter(|(_, file)| !typed(&file.text).is_empty())
        {
            println!("[{after}] {name:?}\n{}", file.text);
        }
        println!("[{after}] notices {:#?}", conditions(vault));
        let moving = (!still).then(|| "NO REST: files or lines still change".to_string());
        let found = found.into_iter().chain(moving);
        vault
            .broken
            .extend(found.map(|fault| format!("{fault} after {after}")));
        return Ok(files);
    }
}

async fn both_at_rest(
    vaults: &mut [Vault; 2],
    words: &[&str],
    waits: bool,
    after: &str,
) -> Result<[Files; 2]> {
    let [owner, joiner] = vaults;
    let none = Files::new();
    let of_owner = at_rest(owner, words, &none, waits, &format!("{after}, owner")).await?;
    let of_joiner = at_rest(joiner, words, &none, waits, &format!("{after}, joiner")).await?;
    let pages = |files: &Files| -> Vec<(String, Vec<String>)> {
        let typed = files
            .iter()
            .map(|(name, file)| (name.clone(), typed(&file.text)));
        typed
            .filter(|(name, words)| !words.is_empty() && !name.starts_with(KEPT))
            .collect()
    };
    let (one, other) = (pages(&of_owner), pages(&of_joiner));
    // Each device keeps the file of its own page until one of them has another
    // title.
    if one != other && !waits {
        let fault = format!("OTHER PAGES after {after}: owner {one:?}, joiner {other:?}");
        joiner.broken.push(fault);
    }
    Ok([of_owner, of_joiner])
}

/// Each of the two pages has a file of its own with all its words, on both
/// devices.
fn each_page_has_its_file(vaults: &mut [Vault; 2], files: &[Files; 2], own: &[[&str; 4]; 2]) {
    for (vault, files) in vaults.iter_mut().zip(files) {
        for (name, words) in ["Both.org", "Both of the joiner.org"].iter().zip(own) {
            let has = files.get(*name).map(|file| typed(&file.text));
            let wanted: Vec<_> = words[..3].iter().map(|word| word.to_string()).collect();
            if has.as_ref() != Some(&wanted) {
                vault
                    .broken
                    .push(format!("{name} HAS {has:?}, wanted {wanted:?}"));
            }
        }
    }
}

/// `two`: the page `Both` of each device is a page of its own.
async fn pair_and_go_on(vaults: &mut [Vault; 2], two: bool) -> Result<()> {
    let own = [
        [OWNERS_TEXT, EQUAL, "word11", "word12"],
        [OWN_TEXT, EQUAL, "word21", "word22"],
    ];
    let mut all = own.concat();
    let mut were = Vec::new();
    for (vault, words) in vaults.iter_mut().zip(&own) {
        vault.app.start_app(true).await?;
        let slot = vault
            .app
            .injector()
            .expect("Holon runs")
            .resolve::<Arc<IdentitySlot>>();
        let key = slot.loaded().await;
        key.map_err(|e| anyhow::anyhow!("no device key: {e}"))?;
        were.push(at_rest(vault, words, &Files::new(), false, "the first start").await?);
    }
    let offer = device_op(&vaults[0], "pair_offer", "capability", "write").await?;
    let offer: serde_json::Value = serde_json::from_str(offer.as_string().context("no text")?)?;
    let invite = offer["invite"].as_str().context("no invite")?;
    let join = device_op(&vaults[1], "pair_with_owner", "invite", invite).await?;
    let join = join.as_i64().context("no number of the join")?;
    let joins = vaults[1].app.injector().expect("Holon runs");
    let joins = joins
        .resolve_async::<Arc<dyn holon_api::DeviceJoins>>()
        .await;
    let end = joins.end(join).await;
    anyhow::ensure!(end == holon_api::JoinEnd::Ready, "the join ended: {end:?}");
    // The next start of the joining device joins the two stores.
    drop(joins);
    vaults[1].app.stop_app().await?;
    vaults[1].app.start_app(true).await?;
    at_rest(&mut vaults[1], &all, &were[1], two, "the pairing, joiner").await?;
    at_rest(
        &mut vaults[0],
        &own[0],
        &were[0],
        false,
        "the pairing, owner",
    )
    .await?;

    sync(vaults, two).await?;
    let mut now = both_at_rest(vaults, &all, two, "the pairing and a sync").await?;
    for (vault, files) in vaults.iter_mut().zip(&mut now) {
        *files = vault.nothing(files.clone()).await?;
        let quit = vault.app.stop_app().await.map_err(|e| format!("{e:#}"));
        let wanted = if two {
            Err(QUIT_NAMES.to_string())
        } else {
            Ok(())
        };
        anyhow::ensure!(quit == wanted, "the quit says {quit:?}, wanted {wanted:?}");
        vault.same_files(files, &vault.files()?, "the stop");
        vault.app.start_app(true).await?;
    }
    let mut started = both_at_rest(vaults, &all, two, "a quit and a start").await?;
    for ((vault, files), started) in vaults.iter_mut().zip(&now).zip(&started) {
        vault.same_files(files, started, "a quit and a start");
    }

    if two {
        vaults[0]
            .set_title("block:both-joiner", "Both of the joiner")
            .await?;
        sync(vaults, two).await?;
        started = both_at_rest(vaults, &all, false, "another title and a sync").await?;
        each_page_has_its_file(vaults, &started, &own);
    }

    let (name, file) = (started[1].iter())
        .find(|(name, file)| !name.starts_with(KEPT) && file.text.contains("* word10 text"))
        .context("no page with the text of the owner")?;
    let text = file
        .text
        .replacen("* word10 text", &format!("* word10 text {LATER}"), 1);
    std::fs::write(vaults[1].app.org_root().join(name), text)?;
    all.push(LATER);
    at_rest(
        &mut vaults[1],
        &all,
        &started[1],
        false,
        "an edit outside, joiner",
    )
    .await?;
    sync(vaults, false).await?;
    both_at_rest(vaults, &all, false, "an edit outside and a sync").await?;
    Ok(())
}

/// `pages`: the id of the page `Both.org` on the owner's device and on the
/// joining one.
fn paired(pages: [&str; 2]) {
    let start = std::time::Instant::now();
    let rt = runtime();
    let of = |own, page| Vault::with_files(&rt, true, &vault_of(own, page)).expect("a vault");
    let mut vaults = [of(1, pages[0]), of(2, pages[1])];
    let ended = rt.block_on(pair_and_go_on(&mut vaults, pages[0] != pages[1]));
    let mut broken: Vec<_> = vaults
        .iter()
        .flat_map(|vault| vault.broken.clone())
        .collect();
    broken.extend(ended.err().map(|e| format!("STOPPED: {e:#}")));
    report("pairing", start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

#[test]
fn a_pairing_loses_no_text_of_a_page_that_both_have() {
    paired(["both", "both"]);
}

#[test]
fn a_pairing_loses_no_text_of_two_pages_with_one_title() {
    paired(["both-owner", "both-joiner"]);
}
