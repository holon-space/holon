//! The user copies a block into another page, puts it at a place of that page
//! itself, and Holon writes that page. The copy stays there with the text the
//! user gave it, the first block keeps its page and its text, and when the
//! user cuts the first one the copy is the block.
//!
//! Not drawn: the cases are the whole product of their few inputs.
//!
//! @pbt kind harness
//! @pbt covers cross-doc-membership(copies) — a copied source block below a
//! heading of the copying page, with the Loro store and without it
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone copies headings
//! only

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::Value;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Source,
    Heading,
}

/// Where the copy of `c` stands in the second page, whose own heading is `e`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    /// Before every heading.
    Top,
    BelowE,
    /// Below `e`, after a source block `o` of the page itself.
    AfterO,
    /// Below `e`, before `o`.
    BeforeO,
}

/// How the lines around the text of a source block copy are written.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    Plain,
    /// Indented, with a list behind the last source block beside it.
    ListBehind,
    /// Indented, with a list and two empty lines before the first source
    /// block beside it.
    ListBefore,
}

#[derive(Debug, Clone, Copy)]
struct Case {
    kind: Kind,
    place: Place,
    form: Form,
    edited: bool,
    /// The user pastes the whole heading `d` first and takes `c` out of it.
    out_of_d: bool,
    /// Holon restarts between the copy and the cut.
    restarted: bool,
}

const WAYS: [(bool, bool); 4] = [(false, false), (false, true), (true, false), (true, true)];

/// Every way to copy a block of `kind` in the places and forms given.
fn cases(kind: Kind, places: &[Place], forms: &[Form], edited: &[bool]) -> Vec<Case> {
    let mut all = Vec::new();
    for place in places {
        for form in forms {
            for edited in edited {
                for (out_of_d, restarted) in WAYS {
                    all.push(Case {
                        kind,
                        place: *place,
                        form: *form,
                        edited: *edited,
                        out_of_d,
                        restarted,
                    });
                }
            }
        }
    }
    all
}

fn name(at: usize, line: &str) -> String {
    format!("cs{at}-{line}")
}

fn uri(at: usize, line: &str) -> String {
    format!("block:{}", name(at, line))
}

fn heading(at: usize, stars: &str, line: &str) -> String {
    let id = name(at, line);
    format!("{stars} {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

fn source(at: usize, line: &str, text: &str) -> String {
    let id = name(at, line);
    format!("#+BEGIN_SRC sh :id {id}\n{text}\n#+END_SRC\n")
}

impl Case {
    fn c(&self, at: usize, stars: &str, edited: bool) -> String {
        match self.kind {
            Kind::Source => source(at, "c", if edited { "echo changed" } else { "echo c" }),
            Kind::Heading => {
                let text = if edited { "changed\n" } else { "text\n" };
                heading(at, stars, "c") + text
            }
        }
    }

    fn content(&self, at: usize, edited: bool) -> String {
        match (self.kind, edited) {
            (Kind::Source, false) => "echo c".into(),
            (Kind::Source, true) => "echo changed".into(),
            (Kind::Heading, false) => format!("{}\ntext", name(at, "c")),
            (Kind::Heading, true) => format!("{}\nchanged", name(at, "c")),
        }
    }

    fn page(&self, at: usize, page: &str, lines: &str) -> String {
        let id = name(at, page);
        format!("#+TITLE: {id}\n#+ID: {id}\n{lines}")
    }

    fn first(&self, at: usize, with_c: bool) -> String {
        let c = if with_c {
            self.c(at, "**", false)
        } else {
            String::new()
        };
        let lines = [heading(at, "*", "d"), c, heading(at, "*", "a")].concat();
        self.page(at, "pa", &lines)
    }

    /// The section that takes the copy: its own source block, the copy when
    /// `c` is given, and its list.
    fn section(&self, at: usize, c: &str) -> String {
        let o = match self.place {
            Place::AfterO | Place::BeforeO => source(at, "o", "echo o"),
            Place::Top | Place::BelowE => String::new(),
        };
        let c = match self.form {
            Form::Plain => c.to_string(),
            Form::ListBehind | Form::ListBefore => c.replace("#+", "  #+"),
        };
        let sources = match self.place {
            Place::BeforeO => [c, o].concat(),
            Place::Top | Place::BelowE | Place::AfterO => [o, c].concat(),
        };
        match self.form {
            Form::Plain => sources,
            Form::ListBehind => sources + "- item\n",
            Form::ListBefore => format!("- item\n\n\n{sources}"),
        }
    }

    /// The lines of the second page around the copy `c`.
    fn own_lines(&self, at: usize, c: &str) -> String {
        let (e, section) = (heading(at, "*", "e"), self.section(at, c));
        match self.place {
            Place::Top => [section, e].concat(),
            Place::BelowE | Place::AfterO | Place::BeforeO => [e, section].concat(),
        }
    }

    fn pasted(&self, at: usize) -> String {
        let d = if self.out_of_d {
            [heading(at, "*", "d"), self.c(at, "**", false)].concat()
        } else {
            String::new()
        };
        self.page(at, "pb", &[self.own_lines(at, ""), d].concat())
    }

    fn put(&self, at: usize) -> String {
        let stars = if self.place == Place::Top { "*" } else { "**" };
        let mut lines = self.own_lines(at, &self.c(at, stars, self.edited));
        if self.out_of_d {
            lines.push_str(&heading(at, "*", "d"));
        }
        self.page(at, "pb", &lines)
    }

    fn below(&self) -> &'static str {
        match self.place {
            Place::Top => "pb",
            Place::BelowE | Place::AfterO | Place::BeforeO => "e",
        }
    }
}

struct App {
    rig: TestEnvironment,
}

impl App {
    async fn restart(&mut self) {
        self.rig.stop_app().await.expect("stop_app");
        self.rig.start_app(true).await.expect("restart");
        self.rig.settle().await;
    }

    async fn text(&self, at: usize, page: &str) -> String {
        let path = self.rig.org_root().join(format!("{}.org", name(at, page)));
        FileSystem::read_to_string(self.rig.org_fs.as_ref(), &path)
            .await
            .expect("the page file")
    }

    async fn save(&self, at: usize, page: &str, text: &str) {
        self.rig
            .write_org_file(&format!("{}.org", name(at, page)), text)
            .await
            .expect("the editor saves");
        let seq = self.rig.org_fs.last_change_seq();
        self.rig
            .wait_for_org_change_processed(seq, Duration::from_secs(60))
            .await;
        self.rig.settle().await;
    }

    /// Holon adds a line below `e`, which makes it write the second page.
    async fn holon_writes(&self, at: usize, line: &str) {
        let params = [
            ("id", uri(at, line)),
            ("parent_id", uri(at, "e")),
            ("content", name(at, line)),
        ];
        let params = params
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::String(v)))
            .collect();
        self.rig
            .execute_operation("block", "create", params)
            .await
            .unwrap_or_else(|e| panic!("create {line}: {e:#}"));
        self.rig.settle().await;
    }

    /// Holon adds `line` as above, and it is in the file.
    async fn a_line_reaches_the_file(&self, at: usize, page: &str, line: &str) -> Vec<String> {
        self.holon_writes(at, line).await;
        let there = self.file(at, page).await;
        if there
            .iter()
            .any(|(id, below, _)| *id == uri(at, line) && *below == uri(at, "e"))
        {
            Vec::new()
        } else {
            vec![format!("{page} has no {line}: {there:?}")]
        }
    }

    /// Each block of the page file with the id it is below and its text.
    async fn file(&self, at: usize, page: &str) -> Vec<(String, String, String)> {
        let root = self.rig.org_root();
        let path = root.join(format!("{}.org", name(at, page)));
        let text = self.text(at, page).await;
        holon_org_format::parser::parse_org_file(
            &path,
            &text,
            &EntityUri::no_parent(),
            Path::new(&root),
        )
        .unwrap_or_else(|e| panic!("{e:#}:\n{text}"))
        .blocks
        .into_iter()
        .map(|b| (b.id.to_string(), b.parent_id.to_string(), b.content))
        .collect()
    }

    async fn stored(&self, at: usize) -> BTreeMap<String, (String, String)> {
        let sql =
            format!("SELECT id, parent_id, content FROM block_raw WHERE id LIKE 'block:cs{at}-%'");
        let rows = self.rig.query_sql(&sql).await.expect("the stored blocks");
        rows.iter()
            .map(|row| {
                let text = |key: &str| {
                    let value = row.get(key).and_then(|v| v.as_string());
                    value.expect("a text column").to_string()
                };
                (text("id"), (text("parent_id"), text("content")))
            })
            .collect()
    }

    /// `c` stands once in `page`, below `below`, with `content`.
    async fn c_in_file(
        &self,
        at: usize,
        page: &str,
        wanted: Option<(&str, String)>,
    ) -> Vec<String> {
        let lines = self.file(at, page).await;
        let c: Vec<_> = lines
            .iter()
            .filter(|(id, ..)| *id == uri(at, "c"))
            .map(|(_, below, content)| (below.clone(), content.clone()))
            .collect();
        let wanted: Vec<_> = wanted
            .into_iter()
            .map(|(below, content)| (uri(at, below), content))
            .collect();
        if c == wanted {
            Vec::new()
        } else {
            vec![format!("{page} has c as {c:?}, not {wanted:?}")]
        }
    }

    async fn c_in_store(&self, at: usize, below: &str, content: String) -> Vec<String> {
        let c = self.stored(at).await.remove(&uri(at, "c"));
        let wanted = Some((uri(at, below), content));
        if c == wanted {
            Vec::new()
        } else {
            vec![format!("the store has c as {c:?}, not {wanted:?}")]
        }
    }

    async fn while_both_stand(&self, at: usize, case: &Case) -> Vec<String> {
        let first = case.content(at, false);
        let copy = case.content(at, case.edited);
        let mut wrong = self.c_in_file(at, "pa", Some(("d", first.clone()))).await;
        wrong.extend(self.c_in_file(at, "pb", Some((case.below(), copy))).await);
        wrong.extend(self.c_in_store(at, "d", first).await);
        let told = self.conditions().iter().any(|c| {
            c.contains(&format!("subject: \"{}\"", uri(at, "c")))
                && (c.contains("BlockInTwoFiles") || c.contains("BlockEditedInTwoFiles"))
        });
        if !told {
            wrong.push("no notice names the two places of c".into());
        }
        wrong
    }

    async fn after_the_cut(&self, at: usize, case: &Case) -> Vec<String> {
        let copy = case.content(at, case.edited);
        let mut wrong = self.c_in_file(at, "pa", None).await;
        let place = Some((case.below(), copy.clone()));
        wrong.extend(self.c_in_file(at, "pb", place).await);
        wrong.extend(self.c_in_store(at, case.below(), copy).await);
        // Holon knows the copied text only of a block that came into the file
        // alone and in this session. Else it cannot tell which side the user
        // edited, and may keep both.
        let base_unknown = case.restarted || case.out_of_d;
        // The indent of the block's own lines is a part of what it compares.
        let differs = case.edited || case.form != Form::Plain;
        if !wrong.is_empty() && differs && base_unknown {
            let wrong = self.while_both_stand(at, case).await;
            println!(
                "TWICE loro={} {at} {case:?} told={}",
                self.rig.loro_enabled(),
                wrong.is_empty()
            );
            return wrong;
        }
        wrong
    }

    fn conditions(&self) -> Vec<String> {
        self.rig
            .injector()
            .expect("injector")
            .resolve::<Arc<holon_conditions::ConditionBus>>()
            .current()
            .into_iter()
            .map(|c| format!("{c:?}"))
            .collect()
    }
}

/// A page whose own source block `o` is indented beside `text`, below `e`.
#[derive(Debug, Clone, Copy)]
struct OwnBlock {
    indent: usize,
    text: &'static str,
    behind: bool,
}

fn own_blocks() -> Vec<OwnBlock> {
    let mut all = Vec::new();
    for indent in [2, 4] {
        for text in ["para\n", "- item\n", "1. num\n", "- item\n  - nested\n"] {
            for behind in [false, true] {
                // Two empty lines end only the inner list for our parser: it
                // reads no source block in this page.
                if text.contains("nested") && !behind {
                    continue;
                }
                all.push(OwnBlock {
                    indent,
                    text,
                    behind,
                });
            }
        }
    }
    all
}

impl OwnBlock {
    /// The page after Holon wrote it. Text behind the source block goes in
    /// front of it, and there a list would take an indented block in.
    fn written(&self, at: usize) -> String {
        if !self.behind {
            return self.page(at);
        }
        let o = source(at, "o", "  echo o");
        let own = if self.text == "para\n" {
            let indent = " ".repeat(self.indent);
            format!("{}{}", self.text, o.replace("#+", &format!("{indent}#+")))
        } else {
            format!("{}\n{o}", self.text)
        };
        self.around(at, &own)
    }

    fn page(&self, at: usize) -> String {
        let o =
            source(at, "o", "  echo o").replace("#+", &format!("{}#+", " ".repeat(self.indent)));
        let lines = if self.behind {
            o + self.text
        } else {
            format!("{}\n\n{o}", self.text)
        };
        self.around(at, &lines)
    }

    fn around(&self, at: usize, lines: &str) -> String {
        let id = name(at, "po");
        format!(
            "#+TITLE: {id}\n#+ID: {id}\n{}{lines}",
            heading(at, "*", "e")
        )
    }
}

fn an_own_indented_block_stays(loro: bool) {
    with_app(loro, |mut app| async move {
        let cases = own_blocks();
        let mut red = Vec::new();
        for (at, case) in cases.iter().enumerate() {
            app.save(at, "po", &case.page(at)).await;
        }
        for when in ["saved", "restarted"] {
            for (at, case) in cases.iter().enumerate() {
                let text = app.text(at, "po").await;
                let kept = text == case.page(at);
                println!("BYTES loro={loro} {when} {at} {case:?} kept={kept}");
                if text != case.written(at) {
                    red.push(format!("{when}, {at} {case:?}: nobody edited, now\n{text}"));
                }
            }
            if when == "saved" {
                app.restart().await;
            }
        }
        for line in ["y", "z", "w"] {
            if line == "w" {
                app.restart().await;
            }
            for (at, case) in cases.iter().enumerate() {
                let before = app.text(at, "po").await;
                let mut wrong = app.a_line_reaches_the_file(at, "po", line).await;
                let after = app.text(at, "po").await;
                if !after.starts_with(&before) {
                    wrong.push(format!("the write changed more than {line}:\n{after}"));
                }
                let o = (uri(at, "o"), uri(at, "e"), "  echo o".to_string());
                let there = app.file(at, "po").await;
                if !there.contains(&o) {
                    wrong.push(format!("the file has no {o:?}: {there:?}"));
                }
                println!("OWN loro={loro} {line} {at} {case:?} {wrong:?}");
                if !wrong.is_empty() {
                    red.push(format!("{line}, {at} {case:?}: {wrong:#?}"));
                }
            }
        }
        assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    });
}

#[test]
fn an_own_indented_block_beside_a_list_stays_loro() {
    an_own_indented_block_stays(true);
}

#[test]
fn an_own_indented_block_beside_a_list_stays_sqlonly() {
    an_own_indented_block_stays(false);
}

fn with_app<F: Future<Output = ()>>(loro: bool, steps: impl FnOnce(App) -> F) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("runtime"),
    );
    rt.clone().block_on(async {
        let rig = TestEnvironment::new(rt).expect("TestEnvironment::new");
        rig.set_enable_loro(loro);
        rig.start_app(true).await.expect("start_app");
        steps(App { rig }).await;
    });
}

fn the_copies_stay_and_become_the_blocks(loro: bool, cases: Vec<Case>) {
    with_app(loro, |mut app| async move {
        let mut red = Vec::new();
        let mut note = |when: &str, at: usize, wrong: Vec<String>| {
            println!("COPIED loro={loro} {when} {at} {:?} {wrong:?}", cases[at]);
            if !wrong.is_empty() {
                red.push(format!("{when}, {at} {:?}: {wrong:#?}", cases[at]));
            }
        };
        for (at, case) in cases.iter().enumerate() {
            app.save(at, "pa", &case.first(at, true)).await;
            app.save(at, "pb", &case.pasted(at)).await;
            app.save(at, "pb", &case.put(at)).await;
            note(
                "write",
                at,
                app.a_line_reaches_the_file(at, "pb", "y").await,
            );
            note("both", at, app.while_both_stand(at, case).await);
            if !case.restarted {
                app.save(at, "pa", &case.first(at, false)).await;
                note("cut", at, app.after_the_cut(at, case).await);
                note(
                    "write",
                    at,
                    app.a_line_reaches_the_file(at, "pb", "x").await,
                );
            }
        }
        app.restart().await;
        for (at, case) in cases.iter().enumerate() {
            note(
                "write",
                at,
                app.a_line_reaches_the_file(at, "pb", "z").await,
            );
            if case.restarted {
                note("both, restarted", at, app.while_both_stand(at, case).await);
                app.save(at, "pa", &case.first(at, false)).await;
                note(
                    "write",
                    at,
                    app.a_line_reaches_the_file(at, "pb", "w").await,
                );
            }
            note("cut, restarted", at, app.after_the_cut(at, case).await);
        }
        assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    });
}

const PLACES: [Place; 4] = [Place::Top, Place::BelowE, Place::AfterO, Place::BeforeO];

fn a_copied_source_block_stays(loro: bool) {
    let cases = cases(Kind::Source, &PLACES, &[Form::Plain], &[false, true]);
    the_copies_stay_and_become_the_blocks(loro, cases);
}

fn a_copied_heading_stays(loro: bool) {
    let cases = cases(Kind::Heading, &PLACES[..3], &[Form::Plain], &[false, true]);
    the_copies_stay_and_become_the_blocks(loro, cases);
}

/// Holon takes the indent of such a copy as an edit, so no text is edited here.
fn a_copied_source_block_beside_a_list_stays(loro: bool) {
    let forms = [Form::ListBehind, Form::ListBefore];
    let cases = cases(Kind::Source, &PLACES, &forms, &[false]);
    the_copies_stay_and_become_the_blocks(loro, cases);
}

#[test]
fn a_copied_block_below_another_heading_stays_loro() {
    a_copied_source_block_stays(true);
}

#[test]
fn a_copied_block_below_another_heading_stays_sqlonly() {
    a_copied_source_block_stays(false);
}

#[test]
fn a_copied_heading_below_another_heading_stays_loro() {
    a_copied_heading_stays(true);
}

#[test]
fn a_copied_heading_below_another_heading_stays_sqlonly() {
    a_copied_heading_stays(false);
}

#[test]
fn a_copied_block_beside_a_list_stays_loro() {
    a_copied_source_block_beside_a_list_stays(true);
}

#[test]
fn a_copied_block_beside_a_list_stays_sqlonly() {
    a_copied_source_block_beside_a_list_stays(false);
}

/// A copy of `c` before a source block that has no end.
#[derive(Debug, Clone, Copy)]
struct OpenBlock {
    top: bool,
    indent: usize,
    before: &'static str,
    open: &'static str,
}

fn open_blocks() -> Vec<OpenBlock> {
    let mut all = Vec::new();
    for top in [true, false] {
        for indent in [0, 2] {
            for before in ["", "para\n"] {
                for open in ["#+BEGIN_SRC sh\nnever\n", "#+begin_src\nnever\n"] {
                    all.push(OpenBlock {
                        top,
                        indent,
                        before,
                        open,
                    });
                }
            }
        }
    }
    all
}

impl OpenBlock {
    fn page(&self, at: usize) -> String {
        let indent = " ".repeat(self.indent);
        let c = source(at, "c", "echo c").replace("#+", &format!("{indent}#+"));
        let lines = [self.before, &c, self.open].concat();
        let (e, f) = (heading(at, "*", "e"), heading(at, "*", "f"));
        let id = name(at, "pb");
        let body = if self.top {
            [lines, e, f]
        } else {
            [e, lines, f]
        };
        format!("#+TITLE: {id}\n#+ID: {id}\n{}", body.concat())
    }
}

/// Each heading that Holon adds is in the page file, or a notice names the
/// file as one that Holon does not write. The copy stays in the file.
fn a_page_is_written_or_named(loro: bool) {
    with_app(loro, |mut app| async move {
        let cases = open_blocks();
        let mut red = Vec::new();
        for (at, case) in cases.iter().enumerate() {
            let id = name(at, "pa");
            let first = [heading(at, "*", "d"), source(at, "c", "echo c")].concat();
            app.save(at, "pa", &format!("#+TITLE: {id}\n#+ID: {id}\n{first}"))
                .await;
            app.save(at, "pb", &case.page(at)).await;
        }
        for line in ["x", "y", "z"] {
            if line == "z" {
                if let Err(e) = app.rig.stop_app().await {
                    println!("STOP loro={loro} {}", format!("{e:#}").replace('\n', " "));
                }
                app.rig.start_app(true).await.expect("restart");
                app.rig.settle().await;
            }
            for (at, case) in cases.iter().enumerate() {
                app.holon_writes(at, line).await;
                let text = app.text(at, "pb").await;
                let written = text.contains(&heading(at, "**", line));
                if !text.contains(&format!(":id {}\n", name(at, "c"))) {
                    red.push(format!(
                        "{line}, {at} {case:?}: the copy is not in the file"
                    ));
                }
                let file = format!("{}.org", name(at, "pb"));
                let told: Vec<_> = app
                    .conditions()
                    .into_iter()
                    .filter(|c| c.contains(&file))
                    .filter(|c| c.contains("is not written") || c.contains("VaultIngestFailed"))
                    .collect();
                println!(
                    "OPEN loro={loro} {line} {at} {case:?} written={written} told={}",
                    told.len()
                );
                if !written && told.is_empty() {
                    red.push(format!("{line}, {at} {case:?}: not in the file, no notice"));
                }
            }
        }
        assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    });
}

#[test]
fn a_page_with_a_copy_before_an_open_block_is_written_or_named_loro() {
    a_page_is_written_or_named(true);
}

#[test]
fn a_page_with_a_copy_before_an_open_block_is_written_or_named_sqlonly() {
    a_page_is_written_or_named(false);
}
