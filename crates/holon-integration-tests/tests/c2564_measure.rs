//! Measurement of #2564: what taking in ONE recipe reads, writes and costs at
//! 100 and at 400 recipes. Made-up recipes only.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use holon_api::c2564::Rec;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

const WAIT: Duration = Duration::from_secs(600);
const CHUNK: usize = 25;
const TABLES: [&str; 6] = [
    "recipe",
    "ingredient_use",
    "recipe_section",
    "cookware",
    "recipe_timer",
    "block_raw",
];

fn recipe(i: usize) -> String {
    format!(
        "---\ntitle: Made Up Dish {i}\nservings: 4\ncourse: main\n---\n\
         == Dough ==\n\n\
         Mix the @flour{{{a}%g}} with @water{{200%ml}} and @salt{{5%g}} in a #bowl{{}}.\n\n\
         Rest it for ~{{30%minutes}}.\n\n\
         == Filling ==\n\n\
         Fry the @onion{{2}} and @spice{i}{{3%g}} in a #pan{{}}.\n\n\
         Add @tomato{{400%g}} and cook for ~{{20%minutes}}.\n",
        a = 100 + i
    )
}

async fn put(session: &TestEnvironment, i: usize) {
    session
        .write_org_file(&format!("Dish{i:04}.cook"), &recipe(i))
        .await
        .expect("write a recipe");
}

async fn taken_in(session: &TestEnvironment) {
    session
        .wait_for_org_change_processed(session.org_fs.last_change_seq(), WAIT)
        .await;
    session.settle().await;
}

/// Wall time and count of each span, by name.
#[derive(Clone, Default)]
struct Spans(Arc<std::sync::Mutex<BTreeMap<String, (u64, u64, u64)>>>);

struct Busy(Instant, Option<Instant>, u64);

impl<S> tracing_subscriber::Layer<S> for Spans
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        _: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let span = ctx.span(id).expect("registered");
        span.extensions_mut().insert(Busy(Instant::now(), None, 0));
    }
    fn on_enter(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let span = ctx.span(id).expect("registered");
        if let Some(b) = span.extensions_mut().get_mut::<Busy>() {
            b.1 = Some(Instant::now());
        }
    }
    fn on_exit(&self, id: &tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let span = ctx.span(id).expect("registered");
        if let Some(b) = span.extensions_mut().get_mut::<Busy>() {
            b.2 += b.1.take().map_or(0, |t| t.elapsed().as_nanos() as u64);
        }
    }
    fn on_close(&self, id: tracing::span::Id, ctx: tracing_subscriber::layer::Context<'_, S>) {
        let span = ctx.span(&id).expect("registered");
        let ext = span.extensions();
        let Some(b) = ext.get::<Busy>() else { return };
        let name = format!("{}::{}", span.metadata().target(), span.name());
        let mut all = self.0.lock().unwrap();
        let e = all.entry(name).or_default();
        e.0 += 1;
        e.1 += b.0.elapsed().as_nanos() as u64;
        e.2 += b.2;
    }
}

static SPANS: std::sync::OnceLock<Spans> = std::sync::OnceLock::new();

fn take_spans() -> BTreeMap<String, (u64, u64, u64)> {
    SPANS
        .get()
        .map(|s| std::mem::take(&mut *s.0.lock().unwrap()))
        .unwrap_or_default()
}

/// `sql` with its literals taken out, so one statement has one shape.
fn shape(sql: &str) -> String {
    let mut out = String::new();
    let mut it = sql.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\'' {
            while let Some(d) = it.next() {
                if d == '\'' && it.next_if_eq(&'\'').is_none() {
                    break;
                }
            }
            out.push('?');
        } else if c.is_ascii_digit()
            && !out.ends_with(|p: char| p.is_alphanumeric() || p == '_' || p == '$')
        {
            while it.next_if(|d| d.is_ascii_digit() || *d == '.').is_some() {}
            out.push('?');
        } else if c.is_whitespace() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
    }
    while out.contains("?, ?") {
        out = out.replace("?, ?", "?");
    }
    let out = out.trim().to_string();
    match out.split_once(" (") {
        Some((head, _)) if head.starts_with("INSERT INTO ") => format!("{head} (...)"),
        _ => out,
    }
}

fn short(s: &str) -> String {
    let n = s.chars().count();
    if n <= 420 {
        return s.to_string();
    }
    let head: String = s.chars().take(200).collect();
    let tail: String = s.chars().skip(n - 200).collect();
    format!("{head} ... {tail}")
}

async fn plan(session: &TestEnvironment, sql: &str) -> String {
    let mut probe = String::new();
    let mut quoted = false;
    let mut it = sql.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\'' {
            quoted = !quoted;
        }
        if c == '$' && !quoted {
            while it.next_if(|d| d.is_alphanumeric() || *d == '_').is_some() {}
            probe.push_str("'x'");
        } else {
            probe.push(c);
        }
    }
    let rows = session
        .engine()
        .db_handle()
        .query(&format!("EXPLAIN QUERY PLAN {probe}"), HashMap::new())
        .await;
    match rows {
        Ok(rows) => rows
            .iter()
            .map(|r| {
                r.get("detail")
                    .and_then(|v| v.as_string())
                    .unwrap_or("?")
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join(" | "),
        Err(e) => format!("no plan: {}", short(&e.to_string())),
    }
}

async fn report(session: &TestEnvironment, tag: &str, recs: Vec<Rec>, plans: bool) {
    let mut by: BTreeMap<(&'static str, String), (u64, Rec)> = BTreeMap::new();
    for r in recs {
        let (n, sum) = by.entry((r.kind, shape(&r.text))).or_insert_with(|| {
            let first = Rec {
                text: r.text.clone(),
                ..Rec::default()
            };
            (0, first)
        });
        *n += 1;
        sum.rows_read += r.rows_read;
        sum.rows_written += r.rows_written;
        sum.fullscan += r.fullscan;
        sum.seeks += r.seeks;
        sum.insns += r.insns;
        sum.ns += r.ns;
    }
    for ((kind, text), (n, r)) in &by {
        println!(
            "C2564ROW {tag} kind={kind} times={n} read={} written={} fullscan={} seeks={} \
             insns={} ms={:.3} :: {}",
            r.rows_read,
            r.rows_written,
            r.fullscan,
            r.seeks,
            r.insns,
            r.ns as f64 / 1e6,
            short(text)
        );
    }
    if !plans {
        return;
    }
    for ((kind, text), (_, r)) in &by {
        if matches!(*kind, "read" | "write" | "tx") {
            let plan = plan(session, &r.text).await;
            println!("C2564PLAN {tag} {} => {plan}", short(text));
        }
    }
}

async fn schema(session: &TestEnvironment, mode: &str) {
    let master = session
        .engine()
        .db_handle()
        .query(
            "SELECT type, name, tbl_name, sql FROM sqlite_master",
            HashMap::new(),
        )
        .await
        .expect("read the schema");
    for row in &master {
        let text = |k: &str| {
            row.get(k)
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string()
        };
        if text("type") == "view" || TABLES.contains(&text("tbl_name").as_str()) {
            println!(
                "C2564SCHEMA mode={mode} {} {} on {} :: {}",
                text("type"),
                text("name"),
                text("tbl_name"),
                short(&shape(&text("sql")))
            );
        }
    }
}

async fn one_series(session: &TestEnvironment, mode: &str, run: usize) {
    let mut held = 0;
    for size in [100, 400] {
        while held < size {
            let at = Instant::now();
            let to = (held + CHUNK).min(size);
            for i in held..to {
                put(session, i).await;
            }
            taken_in(session).await;
            println!(
                "C2564CURVE mode={mode} run={run} from={held} to={to} ms_each={:.1}",
                at.elapsed().as_secs_f64() * 1e3 / (to - held) as f64
            );
            held = to;
        }
        holon_api::c2564::take();
        let at = Instant::now();
        take_spans();
        put(session, held).await;
        session
            .wait_for_org_change_processed(session.org_fs.last_change_seq(), WAIT)
            .await;
        let processed = at.elapsed().as_secs_f64() * 1e3;
        let early = holon_api::c2564::take();
        session.settle().await;
        let all = at.elapsed().as_secs_f64() * 1e3;
        let late = holon_api::c2564::take();
        let spans = take_spans();
        // A settle with nothing to do: the cost of asking.
        let idle_at = Instant::now();
        session.settle().await;
        let idle = idle_at.elapsed().as_secs_f64() * 1e3;
        let sum = |r: &[Rec]| {
            r.iter()
                .filter(|r| matches!(r.kind, "read" | "write" | "tx" | "commit"))
                .map(|r| r.ns)
                .sum::<u64>() as f64
                / 1e6
        };
        println!(
            "C2564SPLIT mode={mode} run={run} n={size} processed_ms={processed:.1} sql_ms={:.1} after_ms={:.1} \
             sql_after_ms={:.1} idle_settle_ms={idle:.1}",
            sum(&early), all - processed, sum(&late)
        );
        for (name, (n, wall, busy)) in spans {
            println!(
                "C2564SPAN mode={mode} n={size} {name} times={n} wall_ms={:.2} busy_ms={:.2}",
                wall as f64 / 1e6, busy as f64 / 1e6
            );
        }
        let recs: Vec<Rec> = early.into_iter().chain(late).collect();
        held += 1;
        let tag = format!("mode={mode} run={run} n={size}");
        println!("C2564ALL {tag} ms={all:.1} records={}", recs.len());
        report(session, &tag, recs, run == 1).await;
        for table in TABLES {
            let rows = session
                .engine()
                .db_handle()
                .query(
                    &format!("SELECT COUNT(*) AS n FROM {table}"),
                    HashMap::new(),
                )
                .await;
            println!("C2564COUNT {tag} {table} {rows:?}");
        }
        if run == 1 && size == 400 {
            schema(session, mode).await;
        }
    }
}

fn series(loro: bool) {
    let mode = match (loro, holon_api::c2564::fixed()) {
        (true, false) => "loro",
        (false, _) => "sql",
        (true, true) => "loro+index",
    };
    let runs: usize = std::env::var("C2564_RUNS").map_or(1, |r| r.parse().expect("a number"));
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime"),
    );
    if std::env::var("C2564_SPANS").is_ok() {
        use tracing_subscriber::Layer;
        use tracing_subscriber::prelude::*;
        let spans = SPANS.get_or_init(Spans::default).clone();
        tracing_subscriber::registry()
            .with(spans.with_filter(tracing_subscriber::filter::LevelFilter::INFO))
            .try_init()
            .expect("the only subscriber");
    }
    for run in 1..=runs {
        holon_loro::loro_entity_operations::C2564_SCOPES
            .lock()
            .unwrap()
            .clear();
        rt.clone().block_on(async {
            let builder = TestEnvironmentBuilder::new();
            let builder = if loro {
                builder
            } else {
                builder.without_loro()
            };
            let session = builder.build(rt.clone()).await.expect("the session boots");
            one_series(&session, mode, run).await;
        });
    }
}

#[test]
fn with_loro() {
    series(true);
}

#[test]
fn without_loro() {
    series(false);
}
