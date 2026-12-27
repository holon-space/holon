#!/usr/bin/env bash
# #2567 point 5: rows read of block_raw while the APP deletes one line, at 1,000 and 8,000 made-up lines.
# Start it in the root of a checkout of the public main commit 5bcb820c. It works in a copy, the checkout stays as it is.
# Then it deletes whole pages of 500 lines at 8,000 lines: two for the time (counter off), one for the rows (counter on).
# Usage: run-2567-6.sh [short|full]
set -uo pipefail
rev=fb7667a07e6ac0629495a94a74317f64c9d72fe7
W=${P5_WORK:-/tmp/c2567-app6}; mkdir -p "$W/tree" "$W/runs"
if [ ! -d "$W/tree/vendor/turso/core" ]; then
  tar --exclude=./target --exclude=./.git --exclude=./.jj -cf - . | tar -xf - -C "$W/tree" || exit 4
  mkdir -p "$W/tree/vendor"
  src=$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/git/checkouts/turso-*/fb7667a 2>/dev/null | head -1)
  if [ -n "$src" ]; then cp -r "$src" "$W/tree/vendor/turso"; else
    git clone -q https://github.com/nightscape/turso.git "$W/tree/vendor/turso" && git -C "$W/tree/vendor/turso" checkout -q "$rev" || exit 4; fi
  rm -rf "$W/tree/vendor/turso/.git"
  chmod -R u+w "$W/tree/vendor/turso"
  cat > "$W/engine.patch" <<'P5_END'
diff -ruN a/core/lib.rs b/core/lib.rs
--- a/core/lib.rs	2026-12-27 01:48:13
+++ b/core/lib.rs	2026-12-27 01:48:13
@@ -71,6 +71,7 @@
 mod ext;
 mod fast_lock;
 mod function;
+pub mod p0;
 mod incremental;
 mod incremental_blob;
 pub use incremental_blob::Blob;
diff -ruN a/core/p0.rs b/core/p0.rs
--- a/core/p0.rs	1970-01-01 01:00:00
+++ b/core/p0.rs	2026-12-27 01:48:13
@@ -0,0 +1,45 @@
+//! Rows read per materialized view or SQL text and per b-tree, while switched on.
+use crate::vdbe::builder::CursorType;
+use std::cell::RefCell;
+use std::collections::BTreeMap;
+use std::sync::atomic::{AtomicBool, Ordering};
+use std::sync::Mutex;
+
+pub static ON: AtomicBool = AtomicBool::new(false);
+thread_local! { static VIEW: RefCell<String> = const { RefCell::new(String::new()) }; }
+static ROWS: Mutex<BTreeMap<(String, String), u64>> = Mutex::new(BTreeMap::new());
+
+pub fn view(name: &str) {
+    if ON.load(Ordering::Relaxed) {
+        VIEW.with(|v| *v.borrow_mut() = name.to_string());
+    }
+}
+
+#[inline(always)]
+pub fn row(cursor: &CursorType, sql: &str) {
+    if ON.load(Ordering::Relaxed) {
+        count(cursor, sql);
+    }
+}
+
+#[inline(never)]
+fn count(cursor: &CursorType, sql: &str) {
+    let from = match cursor {
+        CursorType::BTreeTable(t) | CursorType::MaterializedView(t, _) => t.name.clone(),
+        CursorType::BTreeIndex(i) => format!("{}/{}", i.table_name, i.name),
+        CursorType::ViewDelta { table, .. } => format!("delta of {}", table.name),
+        _ => "other".to_string(),
+    };
+    let view = VIEW.with(|v| v.borrow().clone());
+    let by = if view.is_empty() {
+        let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
+        format!("SQL {}", flat.chars().take(140).collect::<String>())
+    } else {
+        format!("VIEW {view}")
+    };
+    *ROWS.lock().unwrap().entry((by, from)).or_insert(0) += 1;
+}
+
+pub fn take() -> BTreeMap<(String, String), u64> {
+    std::mem::take(&mut *ROWS.lock().unwrap())
+}
diff -ruN a/core/vdbe/execute.rs b/core/vdbe/execute.rs
--- a/core/vdbe/execute.rs	2026-12-27 01:48:13
+++ b/core/vdbe/execute.rs	2026-12-27 01:55:48
@@ -1812,7 +1812,7 @@
 }
 
 pub fn op_rewind(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -1848,6 +1848,7 @@
         state.pc = pc_if_empty.as_offset_int();
     } else {
         // Rewind positions to the first row, which is effectively a read
+        crate::p0::row(&program.cursor_ref[*cursor_id].1, &program.sql);
         state.record_rows_read(1);
         state.pc += 1;
     }
@@ -3539,7 +3540,7 @@
 // pointer-identity check.
 #[cfg_attr(not(test), inline(always))]
 pub fn op_next(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -3569,6 +3570,7 @@
     };
     if !is_empty {
         // Increment metrics for row read
+        crate::p0::row(&program.cursor_ref[*cursor_id].1, &program.sql);
         state.record_rows_read(1);
         state.metrics.btree_next = state.metrics.btree_next.wrapping_add(1);
         state.metrics.search_count = state.metrics.search_count.wrapping_add(1);
@@ -6364,7 +6366,7 @@
 }
 
 pub fn op_seek_rowid(
-    _program: &Program,
+    program: &Program,
     state: &mut ProgramState,
     insn: &Insn,
     _pager: &Arc<Pager>,
@@ -6416,6 +6418,7 @@
                         let pc = if !matches!(seek_result, SeekResult::Found) {
                             target_pc.as_offset_int()
                         } else {
+                            crate::p0::row(&program.cursor_ref[*cursor_id].1, &program.sql);
                             state.pc + 1
                         };
                         (pc, true)
@@ -6638,6 +6641,7 @@
         op,
     ) {
         Ok(SeekInternalResult::Found) => {
+            crate::p0::row(&program.cursor_ref[*cursor_id].1, &program.sql);
             state.metrics.search_count = state.metrics.search_count.wrapping_add(1);
             state.pc += 1;
             Ok(InsnFunctionStepResult::Step)
@@ -13948,6 +13952,7 @@
         },
         insn
     );
+    let p0_from = &program.cursor_ref[*cursor].1;
     let cursor = must_be_btree_cursor!(*cursor, program.cursor_ref, state, "NotExists");
     let cursor = cursor.as_btree_mut();
     let exists = return_if_io!(
@@ -13956,6 +13961,7 @@
     );
 
     if exists {
+        crate::p0::row(p0_from, &program.sql);
         state.pc += 1;
     } else {
         state.pc = target_pc.as_offset_int();
diff -ruN a/core/vdbe/mod.rs b/core/vdbe/mod.rs
--- a/core/vdbe/mod.rs	2026-12-27 01:48:13
+++ b/core/vdbe/mod.rs	2026-12-27 01:48:13
@@ -257,7 +257,10 @@
                 }
 
                 let statement = stmt.as_mut().expect("maintenance statement was just built");
-                match statement.step_subprogram()? {
+                crate::p0::view(view_name);
+                let p0_step = statement.step_subprogram();
+                crate::p0::view("");
+                match p0_step? {
                     StepResult::Done => {
                         *stmt = None;
                         *current_index += 1;
P5_END
  (cd "$W/tree/vendor/turso" && patch -s -p1 < "$W/engine.patch") || exit 4
  cd "$W/tree" || exit 4
  sed -i 's/^exclude = \[$/exclude = [\n  "vendor",/' Cargo.toml
  cat >> Cargo.toml <<'P5_END'

[patch."https://github.com/nightscape/turso.git"]
turso = { path = "vendor/turso/bindings/rust" }
turso_core = { path = "vendor/turso/core" }
turso_sdk_kit = { path = "vendor/turso/sdk-kit" }
turso_ext = { path = "vendor/turso/extensions/core" }
turso_sqlite = { path = "vendor/turso/sqlite/frontend" }
P5_END
  # The build script reads the engine commit from the lock file; a path has none.
  cat > crates/holon-turso/build.rs <<P5_END
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-env=HOLON_TURSO_CORE_COMMIT=$rev");
}
P5_END
  echo 'mod p0_2567;' >> crates/holon-app/tests/main.rs
  cat > crates/holon-app/tests/p0_2567.rs <<'P5_END'
//! #2567, point 5: rows read while the app deletes ONE line. Made-up vault only.
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityName;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::owner_identity::OwnerCustody;
use holon_loro::share_credentials::ShareCredentials;
use holon_secrets::KeychainStore;

struct Keys(PathBuf);
impl KeychainStore for Keys {
    fn store(&self, account: &str, secret: &[u8]) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.0)?;
        Ok(std::fs::write(
            self.0.join(account.replace('/', "_")),
            secret,
        )?)
    }
    fn load(&self, account: &str) -> anyhow::Result<Option<Vec<u8>>> {
        match std::fs::read(self.0.join(account.replace('/', "_"))) {
            Ok(secret) => Ok(Some(secret)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
    fn delete(&self, account: &str) -> anyhow::Result<()> {
        Ok(std::fs::remove_file(
            self.0.join(account.replace('/', "_")),
        )?)
    }
    fn reaches_machine_keychain(&self) -> bool {
        false
    }
}

/// `lines` headlines, 20 a page: 40 % journal days, else areas, topics below
/// areas, notes below topics.
fn write_vault(root: &Path, lines: usize) {
    let mut left = lines;
    let mut page = 0;
    while left > 0 {
        let n = left.min(20);
        left -= n;
        let (path, id) = if page == 0 {
            (
                "Journals/2025-12-31.org".to_string(),
                "p0-first".to_string(),
            )
        } else if page % 5 < 2 {
            let d = page / 5 * 2 + page % 5;
            let (y, m, day) = (1990 + d / 336, d / 28 % 12 + 1, d % 28 + 1);
            (
                format!("Journals/{y}-{m:02}-{day:02}.org"),
                format!("p0-day-{page}"),
            )
        } else if page < 60 && page % 5 == 2 {
            (format!("Area{page}.org"), format!("p0-page-{page}"))
        } else if page % 5 == 4 {
            (
                format!("Area{}/Topic{page}.org", page % 12 * 5 + 2),
                format!("p0-page-{page}"),
            )
        } else {
            let topic = page % 20 * 5 + 4;
            (
                format!("Area{}/Topic{topic}/Note{page}.org", topic % 12 * 5 + 2),
                format!("p0-page-{page}"),
            )
        };
        let mut text = format!("#+ID: {id}\n");
        for i in 0..n {
            let stars = "*".repeat([1, 2, 3, 2][i % 4]);
            let task = ["TODO ", "", "DONE ", "", ""][(i + page) % 5];
            let tag = if i % 5 == 1 { " :work:" } else { "" };
            let link = if i % 4 == 2 {
                format!(" see [[Area{}]]", (page + i) % 12 * 5 + 2)
            } else {
                String::new()
            };
            text += &format!(
                "{stars} {task}Line {i} of page {page} with some made-up words{link}{tag}\n:PROPERTIES:\n:ID: p0-l-{page}-{i}\n:END:\n"
            );
        }
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        assert!(!file.exists(), "{}", file.display());
        std::fs::write(file, text).unwrap();
        page += 1;
    }
}

async fn boot(
    place: &Path,
) -> (
    fluxdi::Injector,
    Arc<holon::api::BackendEngine>,
    Arc<holon_frontend::FrontendSession>,
) {
    let state = place.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(place.join("vault")).unwrap();
    let keys: Arc<dyn KeychainStore> = Arc::new(Keys(place.join("keys")));
    let (session, engine, injector) = holon_app::new_from_config_with_di(
        HolonConfig {
            db_path: Some(state.join("holon.db")),
            vault: VaultConfig {
                root: Some(place.join("vault")),
            },
            ..Default::default()
        },
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        state,
        HashSet::new(),
        Arc::new(holon_conditions::ConditionBus::new()),
        move |injector| {
            let credentials = Arc::new(ShareCredentials::with_stores(
                keys.clone(),
                OwnerCustody::with_keychain(keys.clone(), "owner/p0"),
            ));
            injector.override_provider::<ShareCredentials>(fluxdi::Provider::root(move |_| {
                credentials.clone()
            }));
            injector.override_provider::<holon_secrets::DeviceKeychain>(fluxdi::Provider::root(
                move |_| Arc::new(holon_secrets::DeviceKeychain(keys.clone())),
            ));
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("boot");
    (injector, engine, session)
}

async fn number(engine: &holon::api::BackendEngine, sql: &str) -> i64 {
    engine.db_handle().query(sql, HashMap::new()).await.unwrap()[0]
        .get("n")
        .and_then(|v| v.as_i64())
        .unwrap()
}

async fn run() {
    let place = PathBuf::from(std::env::var("P0_DIR").unwrap());
    let lines: usize = std::env::var("P0_LINES").unwrap().parse().unwrap();
    let big = if lines >= 8000 { 500 } else { 50 };
    write_vault(&place.join("vault"), lines - 3 * big);
    for page in 0..3 {
        let mut text = format!("#+ID: p0-big-{page}\n");
        for i in 0..big {
            let stars = "*".repeat([1, 2, 3, 2][i % 4]);
            let tag = if i % 5 == 1 { " :work:" } else { "" };
            text += &format!(
                "{stars} Line {i} of big page {page} with some made-up words{tag}\n:PROPERTIES:\n:ID: p0-big-{page}-l-{i}\n:END:\n"
            );
        }
        std::fs::write(place.join("vault").join(format!("Big{page}.org")), text).unwrap();
    }
    let t = Instant::now();
    let (injector, engine, _session) = boot(&place).await;
    injector
        .resolve::<holon_orgmode::VaultBacklogDrained>()
        .wait_drained()
        .await
        .unwrap();
    println!("P5BOOT lines={lines} ms={}", t.elapsed().as_millis());
    tokio::time::sleep(Duration::from_secs(5)).await;
    let foreign_keys = engine.db_handle().query("PRAGMA foreign_keys", HashMap::new()).await;
    println!(
        "P5STATE lines={lines} foreign_keys={foreign_keys:?} block_raw={} views={}",
        number(&engine, "SELECT count(*) AS n FROM block_raw").await,
        number(&engine, "SELECT count(*) AS n FROM sqlite_schema WHERE type = 'view'").await
    );
    // Lines without a child: 19 has no tag and no link, 6 has both.
    for (what, i) in [("plain", 19), ("tagged", 6)] {
        for page in [3, 4, 8] {
            let id = format!("block:p0-l-{page}-{i}");
            let here = format!("SELECT count(*) AS n FROM block_raw WHERE id = '{id}'");
            assert_eq!(number(&engine, &here).await, 1, "{id}");
            turso_core::p0::take();
            turso_core::p0::ON.store(true, Ordering::Relaxed);
            let t = Instant::now();
            engine
                .execute_operation(
                    &EntityName::new("block"),
                    "delete",
                    [("id".into(), Value::String(id.clone()))].into_iter().collect(),
                    OpOrigin::User,
                )
                .await
                .unwrap_or_else(|e| panic!("delete {id}: {e:#}"));
            let answered = t.elapsed();
            while number(&engine, &here).await != 0 {
                assert!(t.elapsed() < Duration::from_secs(120), "{id} stays");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let gone = t.elapsed();
            tokio::time::sleep(Duration::from_secs(3)).await;
            turso_core::p0::ON.store(false, Ordering::Relaxed);
            let rows = turso_core::p0::take();
            let raw = |sql: &str| -> u64 {
                rows.iter()
                    .filter(|((by, from), _)| by.starts_with(sql) && (from == "block_raw" || from.starts_with("block_raw/")))
                    .map(|(_, n)| n)
                    .sum()
            };
            println!(
                "P5DEL lines={lines} {what} id={id} block_raw_read_by_delete={} block_raw_read_by_all={} all_rows={} answered_ms={:.0} gone_ms={:.0}",
                raw("SQL DELETE FROM block_raw"),
                raw(""),
                rows.values().sum::<u64>(),
                answered.as_secs_f64() * 1e3,
                gone.as_secs_f64() * 1e3
            );
            for ((by, from), n) in &rows {
                if *n >= 100 || by.starts_with("SQL DELETE FROM block_raw") {
                    println!("  P5READ lines={lines} {what} rows={n} from={from} by={by}");
                }
            }
        }
    }
    for page in 0..3 {
        let counted = page == 2;
        let id = format!("block:p0-big-{page}");
        let here = format!("SELECT count(*) AS n FROM block_raw WHERE id = '{id}'");
        let all = format!("SELECT count(*) AS n FROM block_raw WHERE id = '{id}' OR id LIKE '{id}-l-%'");
        let before = number(&engine, &all).await;
        assert_eq!(before, big as i64 + 1, "{id}");
        let table = number(&engine, "SELECT count(*) AS n FROM block_raw").await;
        turso_core::p0::take();
        turso_core::p0::ON.store(counted, Ordering::Relaxed);
        let t = Instant::now();
        engine
            .execute_operation(
                &EntityName::new("block"),
                // `delete` refuses a line with children; this is the operation the app names for it.
                "delete_subtree",
                [("id".into(), Value::String(id.clone()))].into_iter().collect(),
                OpOrigin::User,
            )
            .await
            .unwrap_or_else(|e| panic!("delete_subtree {id}: {e:#}"));
        let answered = t.elapsed();
        while number(&engine, &here).await != 0 {
            assert!(t.elapsed() < Duration::from_secs(600), "{id} stays");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let page_gone = t.elapsed();
        while number(&engine, &all).await != 0 {
            assert!(t.elapsed() < Duration::from_secs(600), "lines of {id} stay");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let all_gone = t.elapsed();
        tokio::time::sleep(Duration::from_secs(3)).await;
        turso_core::p0::ON.store(false, Ordering::Relaxed);
        let rows = turso_core::p0::take();
        // The number in the text of a statement or in an id must not split the sum.
        let mut sums: std::collections::BTreeMap<(String, String), u64> = Default::default();
        for ((by, from), n) in &rows {
            let by = by.split("'block:p0-big").next().unwrap().to_string();
            *sums.entry((by, from.clone())).or_insert(0) += n;
        }
        let by_delete: u64 = sums
            .iter()
            .filter(|((by, from), _)| by.starts_with("SQL DELETE FROM block_raw") && from == "block_raw")
            .map(|(_, n)| n)
            .sum();
        println!(
            "P5PAGE lines={lines} page={id} deleted_rows={before} table_before={table} counter_on={counted} \
             answered_ms={:.0} page_gone_ms={:.0} all_gone_ms={:.0} block_raw_read_by_delete={by_delete} all_rows={}",
            answered.as_secs_f64() * 1e3,
            page_gone.as_secs_f64() * 1e3,
            all_gone.as_secs_f64() * 1e3,
            sums.values().sum::<u64>()
        );
        for ((by, from), n) in &sums {
            if *n >= 10000 {
                println!("  P5READ lines={lines} page rows={n} from={from} by={by}");
            }
        }
    }
    println!("P5DONE lines={lines}");
    std::process::exit(0);
}

#[test]
fn p5() {
    if std::env::var("P0_DIR").is_err() {
        return;
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap()
        .block_on(run());
}
P5_END
fi
cd "$W/tree" || exit 5
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-16} CARGO_TARGET_DIR=$W/target
echo "CELL build START $(date -u +%T)"
cargo test --release -p holon-app --test main --no-run > "$W/build.log" 2>&1; rc=$?
echo "CELL build EXIT $rc $(date -u +%T)"
if [ $rc != 0 ]; then grep -aE -A12 '^error' "$W/build.log" | head -80; tail -5 "$W/build.log"; exit 3; fi
bin=$(grep -a Executable "$W/build.log" | grep -aoE '\(.*\)' | tr -d '()' | tail -1)
case $bin in /*) ;; *) bin=$PWD/$bin ;; esac
all=0
sizes="1000 8000"; [ "${1:-full}" = short ] && sizes="400 1000"
for n in $sizes; do
  rm -rf "$W/runs/$n"; mkdir -p "$W/runs/$n"
  echo "CELL app lines=$n START $(date -u +%T)"
  (cd crates/holon-app && P0_DIR=$W/runs/$n P0_LINES=$n RUST_LOG=error timeout 2400 "$bin" p0_2567::p5 --exact --nocapture > "$W/runs/$n.log" 2>&1); rc=$?
  grep -aE '^ *P5[A-Z]+ |panicked' "$W/runs/$n.log" | cut -c1-400
  grep -aq '^P5DONE' "$W/runs/$n.log" || { echo "no P5DONE"; tail -c 1500 "$W/runs/$n.log"; all=1; }
  echo "CELL app lines=$n EXIT $rc $(date -u +%T)"
  [ $rc = 0 ] || all=1
done
exit $all
