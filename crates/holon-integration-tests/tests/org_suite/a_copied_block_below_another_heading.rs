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
}

#[derive(Debug, Clone, Copy)]
struct Case {
    kind: Kind,
    place: Place,
    edited: bool,
    /// The user pastes the whole heading `d` first and takes `c` out of it.
    out_of_d: bool,
    /// Holon restarts between the copy and the cut.
    restarted: bool,
}

fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    for kind in [Kind::Source, Kind::Heading] {
        for place in [Place::Top, Place::BelowE, Place::AfterO] {
            for edited in [false, true] {
                for (out_of_d, restarted) in
                    [(false, false), (false, true), (true, false), (true, true)]
                {
                    all.push(Case {
                        kind,
                        place,
                        edited,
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

    fn own_lines(&self, at: usize) -> String {
        let o = match self.place {
            Place::AfterO => source(at, "o", "echo o"),
            Place::Top | Place::BelowE => String::new(),
        };
        [heading(at, "*", "e"), o].concat()
    }

    fn pasted(&self, at: usize) -> String {
        let d = if self.out_of_d {
            [heading(at, "*", "d"), self.c(at, "**", false)].concat()
        } else {
            String::new()
        };
        self.page(at, "pb", &[self.own_lines(at), d].concat())
    }

    fn put(&self, at: usize) -> String {
        let own = self.own_lines(at);
        let mut lines = match self.place {
            Place::Top => [self.c(at, "*", self.edited), own].concat(),
            Place::BelowE | Place::AfterO => [own, self.c(at, "**", self.edited)].concat(),
        };
        if self.out_of_d {
            lines.push_str(&heading(at, "*", "d"));
        }
        self.page(at, "pb", &lines)
    }

    fn below(&self) -> &'static str {
        match self.place {
            Place::Top => "pb",
            Place::BelowE | Place::AfterO => "e",
        }
    }
}

struct App {
    rig: TestEnvironment,
}

impl App {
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

    /// Each block of the page file with the id it is below and its text.
    async fn file(&self, at: usize, page: &str) -> Vec<(String, String, String)> {
        let root = self.rig.org_root();
        let path = root.join(format!("{}.org", name(at, page)));
        let text = FileSystem::read_to_string(self.rig.org_fs.as_ref(), &path)
            .await
            .expect("the page file");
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
        if !self.told(at, "BlockInTwoFiles") && !self.told(at, "BlockEditedInTwoFiles") {
            wrong.push("no notice names the two places of c".into());
        }
        wrong
    }

    fn told(&self, at: usize, reason: &str) -> bool {
        let subject = format!("subject: \"{}\"", uri(at, "c"));
        let mut conditions = self.conditions().into_iter();
        conditions.any(|c| c.contains(&subject) && c.contains(reason))
    }

    async fn after_the_cut(&self, at: usize, case: &Case) -> Vec<String> {
        // Holon knows the copied text only of a block that came into the file
        // alone and in this session. Else it cannot tell which side the user
        // edited, and keeps both.
        let base_unknown = case.restarted || case.out_of_d;
        if case.edited && base_unknown && self.told(at, "BlockEditedInTwoFiles") {
            return self.while_both_stand(at, case).await;
        }
        let copy = case.content(at, case.edited);
        let mut wrong = self.c_in_file(at, "pa", None).await;
        let place = Some((case.below(), copy.clone()));
        wrong.extend(self.c_in_file(at, "pb", place).await);
        wrong.extend(self.c_in_store(at, case.below(), copy).await);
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

fn the_copy_stays_and_becomes_the_block(loro: bool) {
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
        let mut app = App { rig };
        let cases = cases();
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
            app.holon_writes(at, "y").await;
            note("both", at, app.while_both_stand(at, case).await);
            if !case.restarted {
                app.save(at, "pa", &case.first(at, false)).await;
                note("cut", at, app.after_the_cut(at, case).await);
            }
        }
        app.rig.stop_app().await.expect("stop_app");
        app.rig.start_app(true).await.expect("restart");
        app.rig.settle().await;
        for (at, case) in cases.iter().enumerate() {
            app.holon_writes(at, "z").await;
            if case.restarted {
                note("both, restarted", at, app.while_both_stand(at, case).await);
                app.save(at, "pa", &case.first(at, false)).await;
                app.holon_writes(at, "w").await;
            }
            note("cut, restarted", at, app.after_the_cut(at, case).await);
        }
        assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
    });
}

#[test]
fn a_copied_block_below_another_heading_stays_loro() {
    the_copy_stays_and_becomes_the_block(true);
}

#[test]
fn a_copied_block_below_another_heading_stays_sqlonly() {
    the_copy_stays_and_becomes_the_block(false);
}
