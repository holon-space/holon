//! Each kind of loss the org writer knows names the block, the field and the
//! exact value; a page without a loss gives an empty list.

use std::path::Path;

use holon_api::DrawerFault;
use holon_api::EntityUri;
use holon_api::LossKind;
use holon_api::RenderLoss;
use holon_api::TaskState;
use holon_api::Value;
use holon_api::block::Block;
use holon_org_format::OrgBlockExt;
use holon_org_format::OrgDocumentExt;
use holon_org_format::OrgRenderer;
use holon_org_format::models::KeywordLine;
use holon_org_format::org_props;
use holon_org_format::parse_org_file;
use proptest::prelude::*;

const FILE: &str = "/vault/p.org";

/// The closed list of kinds: a new kind does not compile until it stands here,
/// and is red until a case gives it.
macro_rules! kinds {
    ($($kind:ident)*; no render gives $($other:ident)*) => {
        const KINDS: &[&str] = &[$(stringify!($kind)),*];
        fn name(kind: &LossKind) -> &'static str {
            match kind {
                $(LossKind::$kind { .. } => stringify!($kind),)*
                $(LossKind::$other { .. } => panic!("a render gave {kind:?}"),)*
            }
        }
    };
}
kinds! {
    NoHeadlineDrawerKey NoFileDrawerKey NoHeaderArgKey Unreadable NoReading NotText NoPlace OtherValueInFile IdInUnreadDrawer IdInBody
    IdMovedFromBody SeveralIdLines IdLineRemoved DrawerStaysAsText NoKeywordLine
    WrittenBeforeSource WrittenAfterSource UndeclaredTaskState MixedLineBreaks ReadsBackAs IdAdded
    OldTitleLineRemoved TitleLineRemoved TaskKeywordLineRemoved;
    no render gives Refused
}

#[derive(Clone)]
struct Page {
    document: Block,
    blocks: Vec<Block>,
}

impl Page {
    fn read(text: &str) -> Self {
        let parsed = parse_org_file(
            Path::new(FILE),
            text,
            &EntityUri::no_parent(),
            Path::new("/vault"),
        )
        .unwrap_or_else(|e| panic!("parse of {text:?} failed: {e:#}"));
        Self {
            document: parsed.document,
            blocks: parsed.blocks,
        }
    }

    fn with(mut self, change: impl FnOnce(&mut Self)) -> Self {
        change(&mut self);
        self
    }

    fn block(&mut self, id: &str) -> &mut Block {
        self.blocks
            .iter_mut()
            .find(|b| b.id.id() == id)
            .unwrap_or_else(|| panic!("the page has the block {id}"))
    }

    /// Sets a property as the store gives it: beside the block's other
    /// properties, with no drawer JSON.
    fn property(self, id: &str, key: &str, value: &str) -> Self {
        self.with(|page| {
            let block = page.block(id);
            block.set_org_properties(None);
            block.set_property(key, Value::String(value.into()));
        })
    }

    fn value(self, id: &str, key: &str, value: Value) -> Self {
        self.with(|page| page.block(id).set_property(key, value))
    }

    fn losses(&self) -> Vec<RenderLoss> {
        OrgRenderer::render_document(
            &self.document,
            &self.blocks,
            Path::new(FILE),
            &self.document.id,
        )
        .expect("org render")
        .losses
    }
}

struct Case {
    without_loss: Page,
    lossy: Page,
    losses: Vec<RenderLoss>,
}

fn lost(block: &str, field: &str, value: impl Into<String>, kind: LossKind) -> RenderLoss {
    RenderLoss {
        block: EntityUri::block(block),
        field: field.into(),
        value: value.into(),
        kind,
    }
}

const K: &str = "#+ID: p\n* K\n:PROPERTIES:\n:ID: k\n:END:\n";
const SOURCE: &str = "#+BEGIN_SRC rust :id s\nx\n#+END_SRC\n";

/// At least one case for each kind, with `word` and `text` in the values.
fn cases(word: &str, text: &str) -> Vec<Case> {
    let headline = Page::read(K);
    let source = Page::read(&format!("{K}{SOURCE}"));
    let ends_a_drawer = SOURCE.replace("x\n", ":END:\n");
    let file_head = Page::read(&format!("{K}{}", SOURCE.to_lowercase()));
    let file_drawer = |key: &str| {
        let drawer = [(key.to_string(), text.into())].into_iter().collect();
        headline
            .clone()
            .with(|page| page.document.set_file_drawer(Some(drawer)))
    };
    let keyword_line = |raw: &str| {
        let line = KeywordLine {
            before_line: 0,
            raw: raw.into(),
            after_source: false,
        };
        headline
            .clone()
            .with(|page| page.block("k").set_keyword_lines(vec![line]))
    };
    let mut cases = vec![
        Case {
            without_loss: headline.clone().property("k", "ab", text),
            lossy: headline.clone().property("k", "a b", text),
            losses: vec![lost("k", "a b", text, LossKind::NoHeadlineDrawerKey)],
        },
        Case {
            without_loss: file_drawer("ab"),
            lossy: file_drawer("a b"),
            losses: vec![lost("p", "a b", text, LossKind::NoFileDrawerKey)],
        },
        Case {
            without_loss: source.clone().property("s", "ab", text),
            lossy: source.clone().property("s", "a b", text),
            losses: vec![lost("s", "a b", text, LossKind::NoHeaderArgKey)],
        },
        // The file's own head, in a spelling that the writer would not choose.
        Case {
            without_loss: file_head.clone().property("s", "ab", text),
            lossy: file_head.property("s", "a b", text),
            losses: vec![lost("s", "a b", text, LossKind::NoHeaderArgKey)],
        },
        Case {
            without_loss: headline.clone().with(|page| {
                page.block("k")
                    .set_property(org_props::KEYWORD_LINES, Value::String("[]".into()))
            }),
            lossy: headline.clone().with(|page| {
                let not_json = format!("no json {text}");
                page.block("k")
                    .set_property(org_props::KEYWORD_LINES, Value::String(not_json))
            }),
            losses: vec![lost(
                "k",
                org_props::KEYWORD_LINES,
                format!("no json {text}"),
                LossKind::Unreadable,
            )],
        },
        Case {
            without_loss: keyword_line(&format!("#+FOO: {word}\n")),
            lossy: keyword_line(word),
            losses: vec![lost(
                "k",
                org_props::KEYWORD_LINES,
                word,
                LossKind::NoKeywordLine,
            )],
        },
        Case {
            without_loss: Page::read(&format!("{K}#+FOO: {word}\n{SOURCE}")),
            lossy: Page::read(&format!("{K}{SOURCE}#+FOO: {word}\n")),
            losses: vec![lost(
                "k",
                org_props::KEYWORD_LINES,
                format!("#+FOO: {word}\n"),
                LossKind::WrittenBeforeSource,
            )],
        },
        Case {
            without_loss: Page::read(&format!("{K}{word}\n{SOURCE}")),
            lossy: Page::read(&format!("{K}{SOURCE}{word}\n")),
            losses: vec![lost(
                "k",
                "content",
                format!("K\n{word}"),
                LossKind::WrittenBeforeSource,
            )],
        },
        // The text of the source block has the line that ends the drawer.
        Case {
            without_loss: Page::read(&format!("{K}{ends_a_drawer}:LOGBOOK:\n{word}\n")),
            lossy: Page::read(&format!("{K}{word}\n{ends_a_drawer}{word}\n"))
                .with(|page| page.block("k").content = format!("K\n:LOGBOOK:\n{word}")),
            losses: vec![lost(
                "k",
                "content",
                format!("K\n:LOGBOOK:\n{word}"),
                LossKind::WrittenAfterSource,
            )],
        },
        Case {
            without_loss: Page::read(&K.replace('\n', "\r\n")),
            lossy: Page::read(&K.replacen('\n', "\r\n", 2)),
            losses: vec![lost(
                "p",
                org_props::LINE_BREAKS,
                "\"Mixed\"",
                LossKind::MixedLineBreaks,
            )],
        },
        Case {
            without_loss: headline
                .clone()
                .with(|page| page.block("k").content = format!("K {word}")),
            lossy: headline
                .clone()
                .with(|page| page.block("k").content = format!("K :{word}:")),
            losses: vec![
                lost("k", "tags", "", LossKind::ReadsBackAs(word.into())),
                lost(
                    "k",
                    "content",
                    format!("K :{word}:"),
                    LossKind::ReadsBackAs("K".into()),
                ),
            ],
        },
    ];

    let unusable = format!("no {word}");
    let date = "<2026-07-04 Sat>";
    for (field, usable) in [
        ("PRIORITY", Value::String("A".into())),
        (org_props::PRIORITY, Value::Integer(1)),
        ("SCHEDULED", date.into()),
        (org_props::SCHEDULED, date.into()),
        ("DEADLINE", date.into()),
        (org_props::DEADLINE, date.into()),
    ] {
        for (value, stored) in [
            (Value::String(unusable.clone()), unusable.clone()),
            (Value::Boolean(true), "true".to_string()),
        ] {
            cases.push(Case {
                without_loss: headline.clone().value("k", field, usable.clone()),
                lossy: headline.clone().value("k", field, value),
                losses: vec![lost("k", field, stored, LossKind::NoReading)],
            });
        }
    }
    // The usable spelling is written, the other one is the only loss.
    cases.push(Case {
        without_loss: headline.clone().value("k", "SCHEDULED", date.into()),
        lossy: headline.clone().value("k", "SCHEDULED", date.into()).value(
            "k",
            org_props::SCHEDULED,
            unusable.as_str().into(),
        ),
        losses: vec![lost(
            "k",
            org_props::SCHEDULED,
            unusable.clone(),
            LossKind::NoReading,
        )],
    });
    let other = "<2026-07-05 Sun>";
    cases.push(Case {
        without_loss: headline.clone().value("k", "SCHEDULED", date.into()),
        lossy: headline
            .clone()
            .value("k", org_props::SCHEDULED, date.into())
            .value("k", "SCHEDULED", other.into()),
        losses: vec![lost(
            "k",
            "SCHEDULED",
            other,
            LossKind::OtherValueInFile(date.into()),
        )],
    });
    cases.push(Case {
        without_loss: headline.clone().value("k", "PRIORITY", "A".into()),
        lossy: source.clone().value("s", "PRIORITY", "A".into()),
        losses: vec![lost("s", "PRIORITY", "A", LossKind::NoPlace)],
    });
    let list = Value::Array(vec![Value::String(text.into()), Value::Integer(1)]);
    let map = Value::Object([("a".to_string(), list.clone())].into());
    let key = format!("zz{word}");
    let json_list = serde_json::json!([text, 1]);
    for (value, stored) in [
        (Value::Integer(42), "42".to_string()),
        (Value::Float(1.5), "1.5".to_string()),
        (Value::Boolean(false), "false".to_string()),
        (list, json_list.to_string()),
        (map, serde_json::json!({ "a": json_list }).to_string()),
        (Value::Json("{\"a\": 1}".into()), "{\"a\": 1}".to_string()),
        (
            Value::DateTime("2026-07-04T00:00:00Z".into()),
            "2026-07-04T00:00:00Z".to_string(),
        ),
    ] {
        for (page, id, key) in [
            (&headline, "k", key.as_str()),
            (&headline, "k", "TODO"),
            (&source, "s", &key),
        ] {
            let usable = if key == "TODO" { "TODO" } else { text };
            cases.push(Case {
                without_loss: page.clone().property(id, key, usable),
                lossy: page.clone().value(id, key, value.clone()),
                losses: vec![lost(id, key, stored.clone(), LossKind::NotText)],
            });
        }
    }
    // A null holds no value, and a drawer JSON writes a number as its text.
    cases.push(Case {
        without_loss: headline.clone().value("k", &key, Value::Null).value(
            "k",
            "SCHEDULED",
            Value::Null,
        ),
        lossy: headline
            .clone()
            .with(|page| {
                let drawer = serde_json::json!({ "ID": "k", (key.as_str()): 42 });
                page.block("k").set_org_properties(Some(drawer.to_string()));
            })
            .value("k", &key, Value::Integer(42))
            .value("k", "other-key", Value::Integer(43)),
        losses: vec![lost("k", "other-key", "43", LossKind::NotText)],
    });

    let states = |page: Page, state: &str| {
        page.with(|page| {
            page.block("k")
                .set_task_state(Some(TaskState::from_keyword(state)))
        })
    };
    let declared = Page::read(&format!("#+TODO: NEXT | DONE\n{K}"));
    let waits = word.to_uppercase() + "X";
    cases.push(Case {
        without_loss: states(declared.clone(), "NEXT"),
        lossy: states(declared.clone(), &waits),
        losses: vec![lost(
            "k",
            org_props::TASK_STATE,
            waits,
            LossKind::UndeclaredTaskState(vec!["NEXT".into(), "DONE".into()]),
        )],
    });
    cases.push(Case {
        without_loss: declared.clone(),
        lossy: declared.with(|page| page.document.set_todo_keywords(None)),
        losses: vec![lost(
            "p",
            org_props::HEADER_LINES,
            "#+TODO: NEXT | DONE\n",
            LossKind::TaskKeywordLineRemoved,
        )],
    });

    let one_title = Page::read(&format!("#+TITLE: {word}\n{K}"));
    cases.push(Case {
        without_loss: one_title.clone(),
        lossy: one_title.with(|page| page.document.set_file_title(None)),
        losses: vec![lost(
            "p",
            org_props::HEADER_LINES,
            format!("#+TITLE: {word}\n"),
            LossKind::TitleLineRemoved,
        )],
    });
    let two_titles = Page::read(&format!("#+TITLE: one\n#+TITLE: {word}\n{K}"));
    cases.push(Case {
        without_loss: two_titles.clone(),
        lossy: two_titles.with(|page| page.document.set_file_title(Some("new".into()))),
        losses: vec![lost(
            "p",
            org_props::HEADER_LINES,
            format!("#+TITLE: {word}\n"),
            LossKind::OldTitleLineRemoved("new".into()),
        )],
    });

    let no_id = Page::read(&format!("{K}#+BEGIN_SRC rust\nx\n#+END_SRC\n"));
    cases.push(Case {
        without_loss: no_id.clone(),
        lossy: no_id.property("k::src::0", &format!("zz{word}"), text),
        losses: vec![lost("k::src::0", "id", "k::src::0", LossKind::IdAdded)],
    });

    let id = format!("k{word}");
    let in_drawer = |before: &str, line: &str| {
        Page::read(&format!(
            "#+ID: p\n* K\n{before}:PROPERTIES:\n:ID: {id}\n{line}:END:\n"
        ))
    };
    let no_line = format!("{word} is no line");
    for (before, line, fault) in [
        ("\n", String::new(), DrawerFault::BlankLineBefore),
        ("", "\n".into(), DrawerFault::BlankLineInside),
        (
            "",
            format!("{no_line}\n"),
            DrawerFault::NoPropertyLine(no_line.clone()),
        ),
    ] {
        let page = in_drawer(before, &line);
        cases.push(Case {
            without_loss: in_drawer("", ""),
            lossy: page.clone(),
            losses: vec![lost(
                &id,
                "id",
                id.clone(),
                LossKind::IdInUnreadDrawer(fault.clone()),
            )],
        });
        cases.push(Case {
            without_loss: in_drawer("", "").property(&id, "NOTE", text),
            lossy: page.property(&id, "NOTE", text),
            losses: vec![
                lost(
                    &id,
                    org_props::DRAWER_TEXT,
                    format!("{before}:PROPERTIES:\n:ID: {id}\n{line}:END:"),
                    LossKind::DrawerStaysAsText(fault),
                ),
                lost(
                    &id,
                    "content",
                    "K",
                    LossKind::ReadsBackAs(format!("K\n:PROPERTIES:\n:ID: {id}\n{line}:END:")),
                ),
            ],
        });
    }
    let in_body = in_drawer(&format!("{word}\n"), "");
    cases.push(Case {
        without_loss: in_drawer("", ""),
        lossy: in_body.clone(),
        losses: vec![lost(&id, "id", id.clone(), LossKind::IdInBody)],
    });
    cases.push(Case {
        without_loss: in_drawer("", "").property(&id, "NOTE", text),
        lossy: in_body.property(&id, "NOTE", text),
        losses: vec![lost(&id, "id", id.clone(), LossKind::IdMovedFromBody)],
    });
    let two_ids = Page::read(&format!(
        "#+ID: p\n* K\n:PROPERTIES:\n:ID: old\n:ID: {id}\n:END:\n"
    ));
    let lines = vec![":ID: old".to_string(), format!(":ID: {id}")];
    cases.push(Case {
        without_loss: in_drawer("", ""),
        lossy: two_ids.clone(),
        losses: vec![lost(&id, "id", id.clone(), LossKind::SeveralIdLines(lines))],
    });
    cases.push(Case {
        without_loss: in_drawer("", "").property(&id, "NOTE", text),
        lossy: two_ids.property(&id, "NOTE", text),
        losses: vec![lost(&id, "id", ":ID: old", LossKind::IdLineRemoved)],
    });
    cases
}

fn check(word: &str, text: &str) {
    let cases = cases(word, text);
    let missing: Vec<&&str> = KINDS
        .iter()
        .filter(|kind| {
            !cases
                .iter()
                .flat_map(|c| &c.losses)
                .any(|l| name(&l.kind) == **kind)
        })
        .collect();
    assert!(missing.is_empty(), "no case gives {missing:?}");
    let of_a_value = |losses: &[RenderLoss]| -> Vec<RenderLoss> {
        losses
            .iter()
            .filter(|l| !l.kind.told_by_a_write())
            .cloned()
            .collect()
    };
    let mut wrong = Vec::new();
    for case in cases {
        let losses = case.lossy.losses();
        let Page { document, blocks } = &case.lossy;
        let without_page = OrgRenderer::render_entitys(blocks, Path::new(FILE), &document.id)
            .expect("org render")
            .losses;
        if of_a_value(&without_page) != of_a_value(&case.losses) {
            wrong.push(format!(
                "wanted without the page {:#?}\ngot {without_page:#?}",
                case.losses
            ));
        }
        if losses != case.losses {
            wrong.push(format!("wanted {:#?}\ngot {losses:#?}", case.losses));
        }
        let none = case.without_loss.losses();
        if !none.is_empty() {
            wrong.push(format!(
                "the page beside {:?} has no loss, got {none:#?}",
                case.losses
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n---\n"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn each_kind_of_loss_names_its_field_and_its_exact_value(
        word in "[a-z]{1,8}",
        text in "[a-zA-Z0-9 :\"\\\\\n\té]{0,200}",
    ) {
        for (word, text) in [("w", "v"), (word.as_str(), text.as_str())] {
            check(word, text);
        }
    }
}
