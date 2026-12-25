//! A program saves a code block again and again, its lines end with blanks:
//! each save arrives and no conflict copy exists. With Loro: see #2482.
//!
//! @pbt kind harness
//! @pbt covers code-line-blanks — a blank at the end of a code line is no edit

use std::sync::Arc;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

fn file(n: usize) -> String {
    format!("probe-{n}.org")
}

async fn copies(app: &TestEnvironment, n: usize) -> Vec<String> {
    let mut found = Vec::new();
    for path in app
        .org_fs
        .scan_directory(app.org_root())
        .await
        .expect("scan")
        .files
    {
        if path.to_string_lossy().contains(&format!("probe-{n}."))
            && holon_core::conflict_copy::is_conflict_copy(&path)
        {
            found.push(app.org_fs.read_to_string(&path).await.expect("read"));
        }
    }
    found
}

async fn row(app: &TestEnvironment, id: &str) -> String {
    let sql = format!("SELECT content, marks FROM block_raw WHERE id = 'block:{id}'");
    let rows = app.query_sql(&sql).await.expect("row");
    rows.first().map_or("no row".into(), |r| {
        format!(
            "{:?} {:?}",
            r["content"].as_string(),
            r["marks"].as_string()
        )
    })
}

fn finish(name: &str, red: Vec<usize>, all: usize) {
    println!("[probe] {name}: {} red of {all}", red.len());
    assert!(
        red.is_empty(),
        "{name}: {} of {all} red: {red:?}",
        red.len()
    );
}

fn code_page(n: usize, code: &str) -> String {
    format!(
        "#+ID: probe-page-{n}\n* Holder\n:PROPERTIES:\n:ID: probe-{n}\n:END:\n\
         #+BEGIN_SRC python :id probe-code-{n}\n{code}\n#+END_SRC\n"
    )
}

/// A save that changes only the blanks of a code block, then a real change.
/// The first line's indentation is a part of the code, not a blank of the form.
#[test]
fn a_blank_before_a_code_line_is_a_change() {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let versions = [
        "  x = 1\n  y = 2",
        "x = 1\n  y = 2",
        "\tx = 1\n  y = 2",
        "  x = 1  \n  y = 2",
        "  x = 1\n  y = 2  ",
    ];
    let mut cases = Vec::new();
    for from in versions {
        for to in versions {
            if from != to {
                cases.push((from, to));
            }
        }
    }
    let mut builder = TestEnvironmentBuilder::new().without_loro();
    for (n, c) in cases.iter().enumerate() {
        builder = builder.with_org_file(file(n), code_page(n, c.0));
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let mut red = Vec::new();
        for (n, &(from, to)) in cases.iter().enumerate() {
            let last = to.replace("y = 2", "y = 3");
            let mut ok = true;
            let mut rows = Vec::new();
            for code in [to, &last] {
                app.write_org_file(&file(n), &code_page(n, code))
                    .await
                    .expect("save");
                app.settle().await;
                let row = row(&app, &format!("probe-code-{n}")).await;
                ok &= row.starts_with(&format!("Some({:?})", code.trim_end()));
                rows.push(row);
            }
            let copies = copies(&app, n).await;
            ok &= copies.is_empty();
            println!(
                "[case] code {n} {} {from:?} -> {to:?}: {rows:?} copies {}",
                if ok { "green" } else { "RED" },
                copies.len()
            );
            if !ok {
                red.push(n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    finish("code", red, cases.len());
}

/// A series of saves of a code block without indentation: blanks stand only at
/// the ends of its lines.
fn code_ends(loro: bool) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let mut cases = Vec::new();
    for first in ["", "  ", "\t"] {
        for inner in ["", "  "] {
            for last in ["", "  "] {
                cases.push((first, inner, last));
            }
        }
    }
    let mut builder = TestEnvironmentBuilder::new();
    let text = |n, (a, b, c): (&str, &str, &str), i: usize| {
        code_page(n, &format!("x = {i}{a}\ny = {i}{b}\nz = {i}{c}"))
    };
    for (n, c) in cases.iter().enumerate() {
        builder = builder.with_org_file(file(n), text(n, *c, 0));
    }
    if !loro {
        builder = builder.without_loro();
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let mut red = Vec::new();
        for (n, case) in cases.iter().enumerate() {
            let id = format!("probe-code-{n}");
            let mut rows = vec![row(&app, &id).await];
            for i in 1..=4 {
                app.write_org_file(&file(n), &text(n, *case, i))
                    .await
                    .expect("save");
                app.settle().await;
                rows.push(row(&app, &id).await);
            }
            let copies = copies(&app, n).await;
            let ok = rows[4].contains("x = 4") && rows[4].contains("z = 4") && copies.is_empty();
            println!(
                "[probe] ends loro {loro} {n} {} {case:?}: {rows:?} copies {}",
                if ok { "green" } else { "RED" },
                copies.len()
            );
            if !ok {
                red.push(n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    finish("ends", red, cases.len());
}

#[test]
#[ignore = "#2482: with Loro the store cuts a code block as a text"]
fn loro() {
    code_ends(true);
}

#[test]
fn store() {
    code_ends(false);
}
