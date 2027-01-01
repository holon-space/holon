//! The text of a code block and the path of a picture are stored as they were
//! written: no link, format sign or task keyword is read out of them. Undo
//! gives the old code back, redo the new one. The page file and the next
//! session hold the same code.
//!
//! @pbt kind harness
//! @pbt covers code-as-typed — the stored text, marks and task state of a code
//! block and a picture after each way to write them, on both stores, with undo
//! and redo, and what the page file and the next session hold of them

use std::time::Duration;

use holon_api::Block;
use holon_api::ContentType;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_api::content_canonical::canonicalize_stored_content;
use holon_core::WriteAuthorityReads;
use holon_org_format::extract_block_marks;
use holon_orgmode::parser::parse_org_file;
use holon_pbt_core::BootFault;
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use super::typed_over_line::Way;
use super::typed_over_line::a_way;
use super::typed_over_line::few_cases;
use super::typed_over_line::row;
use super::typed_over_line::type_into;
use super::typed_over_line::undo_and_redo;
use crate::pbt::frontend_slice::components::HeadlessFrontendComponent;
use crate::pbt::frontend_slice::components::keystone_boot_clock;

#[derive(Debug, Clone, Copy)]
enum Write {
    /// The keys of an editor on the code block.
    Typed(Way),
    /// `set_field` of `content`.
    Content,
    /// `set_field` of `source_text`, which can name a task keyword.
    SourceText,
    /// `update` of `content`.
    Update,
    /// `create` of the block.
    Create,
    /// `update` of a line of text that names the new kind and the text.
    NewKind,
}

#[derive(Debug, Clone)]
struct Case {
    write: Write,
    by_agent: bool,
    kind: ContentType,
    /// The code has a task state, which the editor shows before the text.
    task: bool,
    text: String,
}

const OLD: &str = "old *b* [[c]]";
const TASK: &str = "TODO";
const OLD_PATH: &str = "old.png";

fn origin(by_agent: bool) -> OpOrigin {
    if by_agent {
        OpOrigin::Agent {
            session_id: "s".into(),
            tool_call_id: "t".into(),
        }
    } else {
        OpOrigin::User
    }
}

/// The fields of a block that a reading of its text can change.
type Seen = (
    String,
    Vec<holon_api::MarkSpan>,
    ContentType,
    Option<String>,
);

fn seen(block: &Block) -> Seen {
    (
        block.content.clone(),
        block.marks.clone().unwrap_or_default(),
        block.content_type,
        block
            .get_property_str("task_state")
            .filter(|keyword| !keyword.is_empty()),
    )
}

/// What the block can hold once `written` is stored: the text, or the text
/// without the whitespace at its end, which most writes drop. An editor that
/// lost the keyword it showed has cleared the task state.
fn wanted(case: &Case, written: &str) -> [Seen; 2] {
    let shown = format!("{TASK} ");
    let (written, task) = match case.write {
        Write::Typed(Way::Appended) if case.task => (
            written.strip_prefix(&shown).expect("the shown keyword"),
            true,
        ),
        Write::Typed(_) => (written, false),
        _ => (written, case.task),
    };
    let trimmed = canonicalize_stored_content(written, case.kind == ContentType::Source);
    [written.to_string(), trimmed]
        .map(|text| (text, vec![], case.kind, task.then(|| TASK.to_string())))
}

/// Whether a page file can hold the picture.
fn on_a_page(path: &str) -> bool {
    path.ends_with(".png") && !path.contains(['[', ']'])
}

/// A path that no page file can hold is read like a line of text.
fn is_left_out(case: &Case) -> bool {
    case.kind == ContentType::Image && !on_a_page(&case.text)
}

async fn read(authority: &dyn WriteAuthorityReads, id: &EntityUri) -> Option<Seen> {
    let block = authority.block(id).await.expect("read the block");
    block.as_ref().map(seen)
}

async fn boot(loro: bool, cases: &[Case]) -> HeadlessFrontendComponent {
    let blocks: String = cases
        .iter()
        .enumerate()
        .filter(|(_, case)| {
            case.kind == ContentType::Source
                && !matches!(case.write, Write::Create | Write::NewKind)
        })
        .map(|(n, _)| format!("#+BEGIN_SRC bash :id code-{n}\n{OLD}\n#+END_SRC\n"))
        .collect();
    let lines: String = cases
        .iter()
        .enumerate()
        .filter(|(_, case)| matches!(case.write, Write::NewKind))
        .map(|(n, _)| format!("* a line\n:PROPERTIES:\n:ID: code-{n}\n:END:\n"))
        .collect();
    let text =
        format!("#+ID: code-page\n* a line\n:PROPERTIES:\n:ID: above\n:END:\n{blocks}{lines}");
    HeadlessFrontendComponent::new_for_wiring(
        &[("code.org", &text)],
        Duration::from_millis(300),
        loro,
        EditorLeg::Dispatch,
        keystone_boot_clock(),
        None,
        IntegrationConnectTiming::Instant,
        &BootFault::None,
        None,
    )
    .await
}

fn text(text: &str) -> Value {
    Value::String(text.to_string())
}

/// The fields that name `kind`.
fn named(kind: ContentType) -> Vec<(&'static str, Value)> {
    let mut fields = vec![("content_type", text(&kind.to_string()))];
    if kind == ContentType::Source {
        fields.push(("source_language", text("bash")));
    }
    fields
}

async fn execute(
    app: &HeadlessFrontendComponent,
    id: &EntityUri,
    op: &str,
    params: Vec<(&'static str, Value)>,
    by_agent: bool,
) -> Result<(), String> {
    let params = std::iter::once(("id", text(id.as_str())))
        .chain(params)
        .map(|(key, value)| (key.into(), value))
        .collect();
    app.engine()
        .execute_operation(&EntityName::new("block"), op, params, origin(by_agent))
        .await
        .map_err(|e| format!("refused: {e:#}"))?;
    Ok(())
}

fn creation(kind: ContentType, content: &str) -> Vec<(&'static str, Value)> {
    let mut params = named(kind);
    params.extend([
        ("parent_id", text("block:above")),
        ("content", text(content)),
    ]);
    params
}

/// Write the text of `case` into `id`; returns the text that was written.
async fn write(
    app: &HeadlessFrontendComponent,
    case: &Case,
    id: &EntityUri,
) -> Result<String, String> {
    let set = |field: &str| vec![("field", text(field)), ("value", text(&case.text))];
    let update = || vec![("content", text(&case.text))];
    let (op, params) = match case.write {
        Write::Typed(way) => return Ok(type_into(app, way, id, &case.text).await.1),
        Write::Content => ("set_field", set("content")),
        Write::SourceText => ("set_field", set("source_text")),
        Write::Update => ("update", update()),
        Write::Create => ("create", creation(case.kind, &case.text)),
        Write::NewKind => ("update", [update(), named(case.kind)].concat()),
    };
    execute(app, id, op, params, case.by_agent).await?;
    Ok(case.text.clone())
}

/// The blocks as the page file holds them.
async fn in_page_file(app: &HeadlessFrontendComponent) -> Vec<Block> {
    app.converge(Duration::from_secs(30), "code as typed").await;
    let files = app.vault_file_contents().await;
    let (path, text) = files
        .iter()
        .find(|(path, _)| path.ends_with("code.org"))
        .expect("the page file");
    parse_org_file(path, text, &EntityUri::no_parent(), app.org_root())
        .expect("the page file parses")
        .blocks
}

fn check(loro: bool, cases: &[Case]) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = boot(loro, cases).await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        let mut wrong = Vec::new();
        let mut held = Vec::new();
        for (n, case) in cases.iter().enumerate() {
            let id = EntityUri::block(&format!("code-{n}"));
            if case.kind == ContentType::Image
                && !matches!(case.write, Write::Create | Write::NewKind)
            {
                let old = creation(case.kind, OLD_PATH);
                execute(&app, &id, "create", old, false)
                    .await
                    .expect("a picture");
            }
            if case.task {
                let state = vec![("field", text("task_state")), ("value", text(TASK))];
                execute(&app, &id, "set_field", state, false)
                    .await
                    .expect("a task state");
                // An editor opened before its row has the state shows no
                // keyword.
                row(&app.reactive(), &id, |row| {
                    row.task_state.as_deref() == Some(TASK)
                })
                .await;
            }
            let before = read(authority.as_ref(), &id).await;
            let written = write(&app, case, &id).await;
            let after = read(authority.as_ref(), &id).await;
            let as_written = match &written {
                // `update` reads no marks, in no kind of block.
                _ if is_left_out(case) => {
                    matches!(case.write, Write::Update | Write::NewKind)
                        || !on_a_page(&extract_block_marks(&case.text).0)
                        || after.as_ref().is_some_and(|(text, ..)| on_a_page(text))
                }
                Ok(text) => after
                    .as_ref()
                    .is_some_and(|held| wanted(case, text).contains(held)),
                // The Loro store takes no `update` of content.
                Err(_) => {
                    loro && matches!(case.write, Write::Update | Write::NewKind) && after == before
                }
            };
            // An agent's write is not on the person's undo list, and an
            // `update` has no undo.
            let undoes = match case.write {
                Write::Typed(_) => true,
                Write::Update | Write::NewKind => false,
                Write::Content | Write::SourceText | Write::Create => !case.by_agent,
            };
            let history = if undoes && after != before && !is_left_out(case) {
                undo_and_redo(
                    &app,
                    async || read(authority.as_ref(), &id).await,
                    &before,
                    &after,
                    80,
                )
                .await
            } else {
                Ok(())
            };
            let row = format!(
                "loro={loro} {case:?}: stored {before:?}, written {written:?}, stored {after:?}, \
                 undo and redo {history:?}"
            );
            eprintln!(
                "[code-as-typed] {} {row}",
                if as_written { "same" } else { "CHANGED" }
            );
            if !as_written || history.is_err() {
                wrong.push(row);
            }
            held.push((id, after));
        }
        let pictures = cases.iter().filter(|case| case.kind == ContentType::Image);
        eprintln!(
            "[code-as-typed] left out, no page file can hold them: {} of {} pictures",
            pictures.clone().filter(|case| is_left_out(case)).count(),
            pictures.count(),
        );
        // A page with such a path is not written and the session does not
        // end, so these get a plain path.
        for (case, (id, after)) in cases.iter().zip(&mut held) {
            let path = after.as_ref().map_or("", |(text, ..)| text);
            if case.kind == ContentType::Image && !on_a_page(path) {
                let plain = vec![("field", text("content")), ("value", text(OLD_PATH))];
                execute(&app, id, "set_field", plain, false)
                    .await
                    .expect("a plain path");
                *after = read(authority.as_ref(), id).await;
            }
        }
        let lines = in_page_file(&app).await;
        drop(authority);
        app.reboot().await;
        let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
        for (case, (id, after)) in cases.iter().zip(held) {
            // A picture has no id in the page file.
            let line = lines.iter().find(|line| line.id == id).map(seen);
            let next = read(authority.as_ref(), &id).await;
            // The head of a code block has no place for a task state.
            let on_page = after
                .clone()
                .map(|(text, marks, kind, _)| (text, marks, kind, None));
            let kept = next == after && (case.kind == ContentType::Image || line == on_page);
            let row = format!(
                "loro={loro} {case:?}: stored {after:?}, page file {line:?}, next session {next:?}"
            );
            eprintln!(
                "[code-kept] {} {row}",
                if kept { "same" } else { "CHANGED" }
            );
            if !kept {
                wrong.push(row);
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(format!("{} wrong:\n{}", wrong.len(), wrong.join("\n")))
        }
    })
}

fn a_text() -> impl Strategy<Value = String> {
    let part = prop_oneof![
        3 => prop::sample::select(vec![
            "[", "]", "[[", "]]", "*", "/", "=", "~", "_", ":", "TODO ", "DONE ", "\n", " ",
        ]).prop_map(String::from),
        2 => "[a-z]{1,4}",
        // A word that a line of text would show with a format, as in `a *b* c`.
        2 => ("[*/=~_+]", "[a-z]{1,3}").prop_map(|(sign, word)| format!(" {sign}{word}{sign} ")),
    ];
    prop::collection::vec(part, 1..=10).prop_map(|parts| parts.concat())
}

fn a_write() -> impl Strategy<Value = Write> {
    prop_oneof![
        2 => a_way().prop_map(Write::Typed),
        5 => prop::sample::select(vec![
            Write::Content, Write::SourceText, Write::Update, Write::Create, Write::NewKind,
        ]),
    ]
}

fn a_case() -> impl Strategy<Value = Case> {
    (
        a_write(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        a_text(),
        prop::sample::select(vec![".png", ".png", ".png", ".png*", ".pdf"]),
    )
        .prop_map(
            |(write, by_agent, picture, task, text, ending)| match write {
                // A picture has no text editor, and its path is one line.
                Write::Typed(_) => Case {
                    write,
                    by_agent,
                    kind: ContentType::Source,
                    task,
                    text,
                },
                _ if picture => Case {
                    write,
                    by_agent,
                    kind: ContentType::Image,
                    task: false,
                    text: format!("{}{ending}", text.replace('\n', "/")),
                },
                _ => Case {
                    write,
                    by_agent,
                    kind: ContentType::Source,
                    task: task && matches!(write, Write::Content),
                    text,
                },
            },
        )
}

fn check_fixed(loro: bool) {
    let codes = [
        "[[t-widget:aa]]\nprint(1)",
        "[[ -f file ]]",
        "a *b* c",
        "TODO x",
    ];
    let paths = [
        "pics/ _x_ .png",
        "a/b/c.png",
        "TODO x.png",
        "a[[x]]b.png",
        "*a.png*",
    ];
    let writes = [
        Write::Typed(Way::Replaced),
        Write::Typed(Way::Appended),
        Write::Content,
        Write::SourceText,
        Write::Update,
        Write::Create,
        Write::NewKind,
    ];
    let of = |kind: ContentType, task: bool, texts: &[&str], writes: &[Write]| -> Vec<Case> {
        writes
            .iter()
            .flat_map(|write| {
                texts.iter().flat_map(move |text| {
                    [false, true].map(|by_agent| Case {
                        write: *write,
                        by_agent,
                        kind,
                        task,
                        text: text.to_string(),
                    })
                })
            })
            .collect()
    };
    let mut cases = of(ContentType::Source, false, &codes, &writes);
    cases.extend(of(ContentType::Source, true, &codes, &writes[..3]));
    cases.extend(of(ContentType::Image, false, &paths, &writes[2..]));
    check(loro, &cases).unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn fixed_code_is_stored_as_written_sql() {
    check_fixed(false);
}

#[test]
fn fixed_code_is_stored_as_written_loro() {
    check_fixed(true);
}

#[test]
fn drawn_code_is_stored_as_written() {
    proptest!(few_cases(), |(
        loro in any::<bool>(),
        cases in prop::collection::vec(a_case(), 1..=12),
    )| {
        check(loro, &cases).map_err(TestCaseError::fail)?;
    });
}

/// `code` as an editor writes it between the lines of an org code block: a
/// line that org would read as a headline or a keyword gets a comma.
fn escaped(code: &str) -> String {
    code.split('\n')
        .map(|line| {
            let bare = line.trim_start_matches(',');
            let comma = bare.starts_with('*') || bare.starts_with("#+");
            format!("{}{line}", if comma { "," } else { "" })
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn page_of(blocks: impl Iterator<Item = (String, String)>) -> String {
    let blocks: String = blocks
        .map(|(id, code)| format!("#+BEGIN_SRC bash :id {id}\n{code}\n#+END_SRC\n"))
        .collect();
    format!("#+ID: code-page\n* a line\n:PROPERTIES:\n:ID: above\n:END:\n{blocks}")
}

/// Another program writes `codes`, as they stand between the lines of the
/// block, into the page file: each into a block that the app knows and into a
/// new one, or all before the first start. Each comes with the code it means.
fn check_file(loro: bool, at_start: bool, codes: &[(String, String)]) -> Result<(), String> {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let known = |n: usize| format!("known-{n}");
        let new = |n: usize| format!("new-{n}");
        let written = page_of(codes.iter().enumerate().flat_map(|(n, (raw, _))| {
            [(known(n), raw.clone()), (new(n), raw.clone())]
        }));
        let old = page_of((0..codes.len()).map(|n| (known(n), OLD.to_string())));
        let app = HeadlessFrontendComponent::new_for_wiring(
            &[("code.org", if at_start { &written } else { &old })],
            Duration::from_millis(300),
            loro,
            EditorLeg::Dispatch,
            keystone_boot_clock(),
            None,
            IntegrationConnectTiming::Instant,
            &BootFault::None,
            None,
        )
        .await;
        let path = app.org_root().join("code.org");
        if !at_start {
            app.write_org_file_and_await_ingest(&path, &written, "code from outside")
                .await;
        }
        let mut wrong = Vec::new();
        for session in ["first", "next"] {
            if session == "next" {
                app.reboot().await;
            }
            app.converge(Duration::from_secs(30), "code from outside").await;
            let authority = app.injector().resolve::<dyn WriteAuthorityReads>();
            for (n, (raw, code)) in codes.iter().enumerate() {
                for id in [known(n), new(n)] {
                    let held = read(authority.as_ref(), &EntityUri::block(&id)).await;
                    let same = [code.clone(), canonicalize_stored_content(code, true)]
                        .map(|text| Some((text, vec![], ContentType::Source, None)))
                        .contains(&held);
                    let row = format!(
                        "loro={loro} at_start={at_start} {session} session {id}: file {raw:?}, \
                         code {code:?}, stored {held:?}"
                    );
                    eprintln!("[code-in] {} {row}", if same { "same" } else { "CHANGED" });
                    if !same {
                        wrong.push(row);
                    }
                }
            }
            let files = app.vault_file_contents().await;
            let (_, now) = files.iter().find(|(p, _)| *p == path).expect("the page");
            let same = *now == written;
            eprintln!("[code-file] {} loro={loro} at_start={at_start} {session}", if same { "same" } else { "CHANGED" });
            if !same {
                wrong.push(format!(
                    "loro={loro} at_start={at_start} {session} session: file {written:?} is now {now:?}"
                ));
            }
        }
        if wrong.is_empty() { Ok(()) } else { Err(wrong.join("\n")) }
    })
}

#[test]
fn fixed_code_written_into_the_page_file_is_taken_in_as_written() {
    let codes = [
        "[[t-widget:aa]]\nprint(1)",
        "[[ -f file ]]",
        "[[t-widget:aa]]",
        "a ** b",
        "x\n**",
        "TODO x",
        "TODO x\nprint(1)",
        "a *b* =c= ~d~ _e_ /f/",
    ]
    .map(|code| (code.to_string(), code.to_string()));
    let wrong: Vec<String> = [(false, false), (false, true), (true, false), (true, true)]
        .into_iter()
        .filter_map(|(loro, at_start)| check_file(loro, at_start, &codes).err())
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn drawn_code_written_into_the_page_file_is_taken_in_as_written() {
    proptest!(few_cases(), |(
        loro in any::<bool>(),
        at_start in any::<bool>(),
        codes in prop::collection::vec(a_text(), 1..=12),
    )| {
        let codes: Vec<_> = codes.into_iter().map(|code| (escaped(&code), code)).collect();
        check_file(loro, at_start, &codes).map_err(TestCaseError::fail)?;
    });
}
