//! A person goes on while the answer to an Enter or a join is late. The answer
//! moves the caret only if the person stayed or their line is gone, and the
//! next letters go into the line that has the caret.
//!
//! Each operation is committed at once and its answer is held, so the answers
//! come in any order.
//!
//! @pbt kind harness
//! @pbt covers caret-after-late-answer — which line has the caret, and takes
//! the letters, after drawn moves and late answers

use std::collections::HashMap;
use std::time::Duration;

use holon_api::Block;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OpOrigin;
use holon_api::Value;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncKind;
use holon_core::WriteAuthorityReads;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::row_origin::RowOrigin;
use holon_pbt_core::BootFault;
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::IntegrationConnectTiming;
use holon_pbt_core::capabilities::SutEditorMirrorWrite;
use holon_pbt_core::capabilities::SutSeamMutate;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt::frontend_slice::components::HeadlessFrontendComponent;
use crate::pbt::frontend_slice::components::keystone_boot_clock;

const LIMIT: Duration = Duration::from_secs(30);
const LINES: usize = 4;

/// The ways to send an operation whose future the caller holds.
#[derive(Debug, Clone, Copy)]
enum Door {
    Sync,
    Awaitable,
    AwaitingResult,
}

#[derive(Debug, Clone, Copy)]
enum Pick {
    PersonsLine,
    Any(u8),
}
use Pick::*;

/// Numbers pick among what is there, modulo its count.
#[derive(Debug, Clone, Copy)]
enum Step {
    Enter {
        door: Door,
        at: u8,
    },
    EnterBehindTheEnd(Door),
    Join(Door),
    Indent(Door),
    Click(u8),
    ClickAwayAndBack(u8),
    GoHome,
    GoBack,
    OtherPage,
    /// Click a link to a page that is not there yet.
    LinkToNewPage,
    /// Click the empty row under the first page, which is no stored block yet.
    ClickSlot,
    /// Start a line in that empty row, and get the answers before it is stored.
    /// Not drawn: the app deletes such a line when the caret leaves it empty.
    LineFromSlot,
    Delete(Door),
    AgentSplit {
        line: u8,
        at: u8,
    },
    AgentDelete(Pick),
    /// Another program deletes the person's line from the file. Not drawn: each
    /// one waits until the file is written and read again.
    FileDelete {
        /// It reads the file only after Holon has written each line into it.
        /// Else its save can meet that write, and then the line comes back.
        reads_all: bool,
    },
    /// Move a line to the other page.
    AgentMove(Pick),
    Answer(u8),
}
use Step::*;

type Answer = futures::future::BoxFuture<'static, Result<(), String>>;

/// An operation that is committed and whose answer has not arrived.
struct Held {
    answer: Answer,
    op: String,
    sent: usize,
    moves: usize,
    /// Where the answer puts the caret.
    target: Option<EntityUri>,
    /// The line that loses the caret with the answer, because it is deleted.
    clears: Option<EntityUri>,
}

struct Walk<'a> {
    app: &'a HeadlessFrontendComponent,
    pages: [EntityUri; 2],
    /// The line where the person expects the caret.
    place: Option<EntityUri>,
    moves: usize,
    sent: usize,
    answered: usize,
    held: Vec<Held>,
    /// The lines that a delete took away.
    deleted: Vec<EntityUri>,
    /// The person's line is on its way into the store.
    unborn: bool,
}

fn is_slot(line: &EntityUri) -> bool {
    RowOrigin::from_id(line.as_str()).is_creation_placeholder()
}

fn block_op(op: &str, id: &EntityUri, position: Option<usize>) -> OperationIntent {
    let mut params = HashMap::from([("id".to_string(), Value::String(id.to_string()))]);
    if let Some(at) = position {
        params.insert("position".into(), Value::Integer(at as i64));
    }
    OperationIntent::new(EntityName::new("block"), op.into(), params)
}

fn pick<T: Clone>(from: &[T], n: u8) -> T {
    from[n as usize % from.len()].clone()
}

impl Walk<'_> {
    fn authority(&self) -> std::sync::Arc<dyn WriteAuthorityReads> {
        self.app.injector().resolve::<dyn WriteAuthorityReads>()
    }

    async fn block(&self, id: &EntityUri) -> Option<Block> {
        self.authority().block(id).await.expect("read the block")
    }

    async fn text(&self, id: &EntityUri) -> Option<String> {
        self.block(id).await.map(|block| block.content)
    }

    /// The lines of one page from top to bottom.
    async fn lines_of(&self, page: &EntityUri) -> Vec<EntityUri> {
        let authority = self.authority();
        let mut lines = Vec::new();
        let mut open = vec![page.clone()];
        while let Some(id) = open.pop() {
            let children = authority.children(&id).await.expect("the lines");
            open.extend(children.into_iter().rev());
            if id != *page {
                lines.push(id);
            }
        }
        lines
    }

    async fn lines(&self) -> Vec<EntityUri> {
        let mut lines = self.lines_of(&self.pages[0]).await;
        lines.extend(self.lines_of(&self.pages[1]).await);
        lines
    }

    /// Commit `intent` and keep its answer.
    async fn send(&mut self, door: Door, intent: OperationIntent) {
        let op = intent.op_name.clone();
        let line = self.place.clone().expect("a key goes to a line");
        let at_start = intent.params.get("position").and_then(|v| v.as_i64()) == Some(0);
        let before = self.lines().await;
        let mut first = false;
        for page in &self.pages {
            first |= self.lines_of(page).await.first() == Some(&line);
        }
        let reactive = self.app.reactive();
        let hold = self.app.engine().dispatch_hold().clone();
        hold.hold_next_committed("block", &op);
        let mut answer: Answer = match door {
            Door::Sync => {
                let run = reactive.dispatch_intent_sync(intent);
                Box::pin(async { run.await.map_err(|e| format!("{e:#}")) })
            }
            Door::Awaitable => {
                let run = reactive.dispatch_intent_awaitable(intent);
                Box::pin(async { run.await.map(drop).map_err(|e| format!("{e:#}")) })
            }
            Door::AwaitingResult => {
                let run = reactive.dispatch_intent_awaiting_result(intent);
                Box::pin(async { run.await.map(drop).map_err(|e| format!("{e:#}")) })
            }
        };
        let committed = async {
            while hold.parked() == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        let refused = tokio::time::timeout(LIMIT, async {
            tokio::select! {
                biased;
                done = &mut answer => Some(done.expect_err("a committed operation is held")),
                () = committed => None,
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{op} is neither committed nor refused within {LIMIT:?}"));
        // The run goes on only when its future is polled again.
        hold.release(usize::from(refused.is_none()), LIMIT)
            .await
            .expect("release the hold");
        self.sent += 1;
        if let Some(why) = refused {
            eprintln!("[late-answer]   {op} on {line} is refused: {why}");
            return;
        }
        let after = self.lines().await;
        let gone = before.iter().position(|id| !after.contains(id));
        let new = after.iter().find(|id| !before.contains(id));
        if op == "delete" {
            assert_eq!(
                gone.map(|gone| &before[gone]),
                Some(&line),
                "a delete takes its line"
            );
            self.deleted.push(line.clone());
        }
        let clears =
            (op == "delete" && !matches!(door, Door::AwaitingResult)).then(|| line.clone());
        let target = match op.as_str() {
            // The id goes with the text.
            "split_block" if at_start => Some(line),
            "split_block" => Some(new.expect("Enter makes a line").clone()),
            "join_block" => match gone {
                Some(gone) => {
                    assert_eq!(before[gone], line, "a join takes its own line away");
                    Some(before[gone - 1].clone())
                }
                None => {
                    assert!(first, "a join takes {line} away");
                    None
                }
            },
            _ => None,
        };
        self.held.push(Held {
            answer,
            op,
            sent: self.sent,
            moves: self.moves,
            target,
            clears,
        });
    }

    async fn answer(&mut self, n: u8) {
        if self.held.is_empty() {
            return;
        }
        let held = self.held.remove(n as usize % self.held.len());
        held.answer.await.expect("a committed operation succeeds");
        if held.clears.is_some() && held.clears == self.place {
            self.place = None;
        }
        let Some(target) = held.target else { return };
        let stayed = self.moves == held.moves && self.answered < held.sent;
        let line_is_gone = match &self.place {
            Some(place) => !self.unborn && !is_slot(place) && self.block(place).await.is_none(),
            None => false,
        };
        eprintln!(
            "[late-answer]   the answer to {} {} is {target}, stayed {stayed}, gone {line_is_gone}",
            held.op, held.sent
        );
        if stayed || line_is_gone {
            self.place = Some(target);
            self.answered = self.answered.max(held.sent);
        }
    }

    fn click(&mut self, line: EntityUri) {
        self.app.reactive().set_focus(Some(line.clone()));
        self.place = Some(line);
        self.moves += 1;
    }

    async fn navigate(&mut self, op: &str, to: Option<&EntityUri>) {
        let mut params = HashMap::from([("region".to_string(), Value::String("main".into()))]);
        if let Some(to) = to {
            params.insert("block_id".into(), Value::String(to.to_string()));
        }
        let intent = OperationIntent::new(EntityName::new("navigation"), op.into(), params);
        self.app
            .reactive()
            .dispatch_intent_awaitable(intent)
            .await
            .expect("navigate");
        self.moves += 1;
    }

    /// The caret once nothing that names `task` is on its way.
    async fn caret_after(&self, task: &str) -> EntityUri {
        let reactive = self.app.reactive();
        let done = async {
            let owed = || reactive.ui_watermark().owed();
            while owed().iter().any(|what| what.contains(task)) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        };
        tokio::time::timeout(LIMIT, done)
            .await
            .unwrap_or_else(|_| panic!("{task} is not done within {LIMIT:?}"));
        reactive.ui_state().focused_block().expect("a caret")
    }

    /// Wait until the navigation has put the caret into `page`.
    async fn seated(&self, page: &EntityUri) -> Option<EntityUri> {
        let line = self.caret_after("caret seat").await;
        assert!(
            self.lines_of(page).await.contains(&line),
            "the caret is in {line}, which is not in {page}"
        );
        Some(line)
    }

    /// A line that can go: each page keeps its first line, so that a
    /// navigation finds one.
    async fn spare_line(&self, which: Pick) -> Option<EntityUri> {
        let mut spare = Vec::new();
        for page in &self.pages {
            spare.extend(self.lines_of(page).await.into_iter().skip(1));
        }
        match which {
            PersonsLine => self.place.clone().filter(|line| spare.contains(line)),
            Any(n) => (!spare.is_empty()).then(|| pick(&spare, n)),
        }
    }

    async fn by_agent(&self, intent: OperationIntent) {
        let origin = OpOrigin::Agent {
            session_id: "late-answer".into(),
            tool_call_id: "edit".into(),
        };
        let params = intent.params.into_iter().map(|(k, v)| (k.into(), v));
        self.app
            .engine()
            .execute_operation(
                &intent.entity_name,
                &intent.op_name,
                params.collect(),
                origin,
            )
            .await
            .unwrap_or_else(|e| panic!("an agent's {}: {e:#}", intent.op_name));
    }

    async fn step(&mut self, step: Step) {
        let block = match &self.place {
            Some(place) => self.block(place).await,
            None => None,
        };
        let on_page_name = block.as_ref().is_some_and(|block| block.is_page());
        let line = self
            .place
            .clone()
            .filter(|line| !on_page_name && !is_slot(line));
        let text = block.map(|block| block.content).unwrap_or_default();
        match (step, line) {
            (Enter { door, at }, Some(line)) => {
                let at = at as usize % (text.len() + 1);
                self.send(door, block_op("split_block", &line, Some(at)))
                    .await;
            }
            (EnterBehindTheEnd(door), Some(line)) => {
                let at = text.len() + 5;
                self.send(door, block_op("split_block", &line, Some(at)))
                    .await;
            }
            (Join(door), Some(line)) => {
                self.send(door, block_op("join_block", &line, Some(0)))
                    .await;
            }
            (Indent(door), Some(line)) => {
                self.send(door, block_op("indent", &line, None)).await;
            }
            (Delete(door), Some(line)) => {
                if self.spare_line(PersonsLine).await.is_some() {
                    self.send(door, block_op("delete", &line, None)).await;
                }
            }
            (ClickAwayAndBack(n), Some(line)) => {
                self.click(pick(&self.lines().await, n));
                self.click(line);
            }
            // No line has the caret, so no line takes the key.
            (
                Enter { .. }
                | EnterBehindTheEnd(_)
                | Join(_)
                | Indent(_)
                | Delete(_)
                | ClickAwayAndBack(_),
                None,
            ) => {}
            (Click(n), _) => self.click(pick(&self.lines().await, n)),
            (ClickSlot, _) => {
                let slot = RowOrigin::creation_placeholder_id(&self.pages[0]);
                self.click(EntityUri::parse(&slot).expect("the id of a slot"));
            }
            (LineFromSlot, _) => {
                let hold = self.app.engine().dispatch_hold().clone();
                hold.hold_next("block", "create");
                let slot = RowOrigin::creation_placeholder_id(&self.pages[0]);
                let params = HashMap::from([
                    ("region".to_string(), Value::String("main".into())),
                    ("block_id".to_string(), Value::String(slot)),
                ]);
                let click =
                    OperationIntent::new(EntityName::new("navigation"), "focus".into(), params);
                self.app.reactive().dispatch_intent(click);
                self.moves += 1;
                let line = self.app.reactive().ui_state().focused_block();
                assert!(self.block(line.as_ref().expect("a caret")).await.is_none());
                self.place = line;
                self.unborn = true;
                while !self.held.is_empty() {
                    self.answer(0).await;
                }
                hold.release(1, LIMIT).await.expect("the create is held");
                self.unborn = false;
                self.caret_after("dispatch block.create").await;
            }
            (GoHome, _) => {
                self.navigate("go_home", None).await;
                self.place = None;
            }
            (GoBack, _) => self.navigate("go_back", None).await,
            (OtherPage, _) => {
                let page = self.pages[1].clone();
                self.navigate("focus", Some(&page)).await;
                self.place = self.seated(&page).await;
            }
            (LinkToNewPage, _) => {
                let name = format!("{} {}", self.pages[0].id(), self.moves);
                self.app
                    .reactive()
                    .follow_dangling_link(name.clone(), "main".into());
                self.moves += 1;
                let page = self.caret_after("create_page_from_link").await;
                assert_eq!(self.text(&page).await, Some(name), "the new page is open");
                self.place = Some(page);
            }
            (AgentSplit { line, at }, _) => {
                let line = pick(&self.lines().await, line);
                let len = self.text(&line).await.expect("a line has text").len();
                self.by_agent(block_op(
                    "split_block",
                    &line,
                    Some(at as usize % (len + 1)),
                ))
                .await;
            }
            (AgentDelete(which), _) => {
                let Some(line) = self.spare_line(which).await else {
                    return;
                };
                let before = self.lines().await;
                self.by_agent(block_op("delete_subtree", &line, None)).await;
                let after = self.lines().await;
                assert!(!after.contains(&line), "the delete takes {line} away");
                self.deleted
                    .extend(before.into_iter().filter(|id| !after.contains(id)));
            }
            (FileDelete { reads_all }, _) => {
                let line = self.spare_line(PersonsLine).await.expect("a spare line");
                let mut page = &self.pages[0];
                if !self.lines_of(page).await.contains(&line) {
                    page = &self.pages[1];
                }
                let name = format!("{}.org", page.id());
                let lines = self.lines_of(page).await;
                // `delete_line_from_file` waits for the answers that are held
                // here.
                let read = async {
                    loop {
                        let files = self.app.vault_file_contents().await;
                        let (_, text) = files
                            .into_iter()
                            .find(|(path, _)| path.ends_with(&name))
                            .expect("the page has a file");
                        if !reads_all || lines.iter().all(|line| text.contains(line.id())) {
                            return text;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                };
                let text = tokio::time::timeout(LIMIT, read)
                    .await
                    .unwrap_or_else(|_| panic!("{name} lacks a line after {LIMIT:?}"));
                let (without, _) = holon_orgmode::subtree::cut_subtree(&text, line.id())
                    .expect("the file holds the line");
                self.app.save_vault_file(&name, &without).await;
                if self.block(&line).await.is_none() {
                    self.deleted.push(line);
                } else {
                    assert!(!reads_all, "the file takes {line}");
                    let told = self.app.degraded_bus().expect("a bus").current();
                    assert!(
                        told.iter().any(|c| matches!(
                            &c.reason,
                            ConditionKind::FileSync(notice)
                                if notice.kind == FileSyncKind::LinesStay
                                    && notice.detail.headline.contains(page.id())
                        )),
                        "{line} is back and no notice says so: {told:?}"
                    );
                }
            }
            (AgentMove(which), _) => {
                let Some(line) = self.spare_line(which).await else {
                    return;
                };
                let here = self.lines_of(&self.pages[0]).await.contains(&line);
                let to = self.pages[usize::from(here)].clone();
                let mut intent = block_op("move_block", &line, None);
                intent
                    .params
                    .insert("parent_id".into(), Value::String(to.to_string()));
                self.by_agent(intent).await;
                assert!(
                    self.lines_of(&to).await.contains(&line),
                    "{line} is in {to}"
                );
            }
            (Answer(n), _) => self.answer(n).await,
        }
    }

    fn judge(&self, when: &str) -> Result<(), String> {
        let caret = self.app.reactive().ui_state().focused_block();
        if caret == self.place {
            return Ok(());
        }
        Err(format!(
            "{when}: the caret is in {caret:?}, the person is in {:?}",
            self.place
        ))
    }

    /// The letters that the person types now stand in their line only.
    async fn type_letters(&self) -> Result<(), String> {
        let Some(line) = &self.place else {
            return Ok(());
        };
        if is_slot(line) || self.deleted.contains(line) {
            return Ok(());
        }
        let block = self.block(line).await;
        let block = block.ok_or_else(|| format!("the caret is in {line}, which is gone"))?;
        if block.is_page() {
            return Ok(());
        }
        self.app
            .driver_concrete()
            .seed_focused_editor(line)
            .await
            .expect("open the editor");
        self.app.apply_type_chars("ZQ").await;
        let mut with_letters = Vec::new();
        for id in self.lines().await {
            if self.text(&id).await.is_some_and(|text| text.contains("ZQ")) {
                with_letters.push(id);
            }
        }
        if with_letters == [line.clone()] {
            return Ok(());
        }
        Err(format!(
            "typed into {line} ({:?}): the letters stand in {with_letters:?}",
            block.content
        ))
    }

    async fn run(&mut self, steps: &[Step]) -> Result<(), String> {
        self.navigate("focus", Some(&self.pages[0].clone())).await;
        self.seated(&self.pages[0].clone()).await;
        self.click(self.lines_of(&self.pages[0]).await[1].clone());
        for (n, step) in steps.iter().enumerate() {
            eprintln!(
                "[late-answer] {n} {step:?}, the person is in {:?}",
                self.place
            );
            self.step(*step).await;
            self.judge(&format!("after step {n} {step:?}"))?;
        }
        while !self.held.is_empty() {
            self.answer(0).await;
            self.judge("after the last answers")?;
        }
        self.type_letters().await
    }
}

/// Each walk has two pages of its own.
fn check(walks: &[Vec<Step>]) -> Result<(), String> {
    let files: Vec<(String, String)> = (0..walks.len())
        .flat_map(|walk| ["here", "there"].map(|page| format!("late-{page}-{walk}")))
        .map(|page| {
            let lines: String = (0..LINES)
                .map(|n| format!("* line {n} abc\n:PROPERTIES:\n:ID: {page}-{n}\n:END:\n"))
                .collect();
            (format!("{page}.org"), format!("#+ID: {page}\n{lines}"))
        })
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(n, t)| (&**n, &**t)).collect();
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let app = HeadlessFrontendComponent::new_for_wiring(
            &files,
            Duration::from_millis(300),
            true,
            EditorLeg::Dispatch,
            keystone_boot_clock(),
            None,
            IntegrationConnectTiming::Instant,
            &BootFault::None,
            None,
        )
        .await;
        let mut wrong = Vec::new();
        for (n, steps) in walks.iter().enumerate() {
            let pages = ["here", "there"].map(|page| EntityUri::block(&format!("late-{page}-{n}")));
            let mut walk = Walk {
                app: &app,
                pages,
                place: None,
                moves: 0,
                sent: 0,
                answered: 0,
                held: Vec::new(),
                deleted: Vec::new(),
                unborn: false,
            };
            if let Err(e) = walk.run(steps).await {
                wrong.push(format!("walk {n} {steps:?}: {e}"));
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(format!("{} wrong:\n{}", wrong.len(), wrong.join("\n")))
        }
    })
}

fn fixed(steps: &[Step]) {
    check(&[steps.to_vec()]).unwrap_or_else(|e| panic!("{e}"));
}

const DOORS: [Door; 3] = [Door::Sync, Door::Awaitable, Door::AwaitingResult];
const ENTER: Step = Enter {
    door: Door::Awaitable,
    at: 4,
};

/// Every door, because each one takes the state at the send itself.
#[test]
fn an_answer_moves_the_caret_of_a_person_who_stayed_and_of_no_other() {
    for door in DOORS {
        let enter = Enter { door, at: 4 };
        let walks = [
            vec![enter, Answer(0)],
            vec![enter, Click(3), Answer(0)],
            vec![enter, ClickAwayAndBack(3), Answer(0)],
            vec![enter, GoHome, Answer(0)],
            vec![enter, GoBack, Answer(0)],
            vec![enter, OtherPage, Answer(0)],
            vec![enter, LinkToNewPage, Answer(0)],
            vec![Join(door), Answer(0)],
            vec![Join(door), Click(3), Answer(0)],
        ];
        check(&walks).unwrap_or_else(|e| panic!("{door:?} {e}"));
    }
}

#[test]
fn two_enters_end_on_the_second_new_line() {
    fixed(&[ENTER, ENTER, Answer(0), Answer(0)]);
}

#[test]
fn an_older_answer_after_a_newer_one_is_dropped() {
    fixed(&[ENTER, ENTER, Answer(1), Answer(0)]);
}

#[test]
fn a_join_takes_a_person_who_came_back_to_its_line_along() {
    fixed(&[Join(Door::Awaitable), ClickAwayAndBack(3), Answer(0)]);
}

#[test]
fn a_person_whose_line_an_agent_deletes_goes_to_the_new_line() {
    fixed(&[ENTER, Click(3), AgentDelete(PersonsLine), Answer(0)]);
}

#[test]
fn a_person_whose_line_goes_from_the_file_goes_to_the_new_line() {
    let delete = FileDelete { reads_all: true };
    fixed(&[ENTER, Click(3), delete, Answer(0)]);
}

/// The save meets Holon's write of the new line: the person's line is gone, or
/// it is back, a notice says so, and the person is still in it.
#[test]
fn a_person_whose_line_goes_from_the_file_beside_the_write_of_enter_is_told_if_it_is_back() {
    let delete = FileDelete { reads_all: false };
    fixed(&[ENTER, Click(3), delete, Answer(0)]);
}

/// The line is still there, only on another page.
#[test]
fn a_person_whose_line_an_agent_moves_stays_in_it() {
    fixed(&[ENTER, Click(3), AgentMove(PersonsLine), Answer(0)]);
}

#[test]
fn the_answer_to_a_delete_leaves_the_caret_that_a_split_took_along() {
    let delete = Delete(Door::Awaitable);
    fixed(&[ENTER, Click(3), delete, Answer(0), Answer(0)]);
}

#[test]
fn a_person_in_the_empty_row_under_a_page_stays_there() {
    fixed(&[ENTER, ClickSlot, Answer(0)]);
}

#[test]
fn a_person_whose_new_line_is_not_stored_yet_stays_in_it() {
    fixed(&[ENTER, LineFromSlot]);
}

#[test]
fn a_split_by_an_agent_leaves_the_caret() {
    fixed(&[
        AgentSplit { line: 1, at: 4 },
        AgentSplit { line: 0, at: 0 },
        ENTER,
        AgentSplit { line: 1, at: 2 },
        Answer(0),
    ]);
}

fn a_door() -> impl Strategy<Value = Door> {
    prop::sample::select(DOORS.to_vec())
}

fn a_line() -> impl Strategy<Value = Pick> {
    prop_oneof![Just(PersonsLine), any::<u8>().prop_map(Any)]
}

fn a_step() -> impl Strategy<Value = Step> {
    let door = a_door;
    prop_oneof![
        4 => (door(), any::<u8>()).prop_map(|(door, at)| Enter { door, at }),
        1 => door().prop_map(EnterBehindTheEnd),
        2 => door().prop_map(Join),
        1 => door().prop_map(Indent),
        2 => any::<u8>().prop_map(Click),
        2 => any::<u8>().prop_map(ClickAwayAndBack),
        1 => Just(GoHome),
        1 => Just(GoBack),
        1 => Just(OtherPage),
        1 => Just(LinkToNewPage),
        1 => Just(ClickSlot),
        1 => door().prop_map(Delete),
        1 => any::<[u8; 2]>().prop_map(|[line, at]| AgentSplit { line, at }),
        2 => a_line().prop_map(AgentDelete),
        1 => a_line().prop_map(AgentMove),
        5 => any::<u8>().prop_map(Answer),
    ]
}

/// Single steps, and now and then a pair that single steps seldom make: a
/// person back in the line that their join takes away, and two answers in
/// reverse.
fn some_steps() -> impl Strategy<Value = Vec<Step>> {
    prop_oneof![
        8 => a_step().prop_map(|step| vec![step]),
        1 => a_door().prop_map(|door| {
            let enter = Enter { door, at: 4 };
            vec![enter, enter, Answer(1), Answer(0)]
        }),
        1 => (a_door(), any::<u8>()).prop_map(|(door, n)| vec![Join(door), ClickAwayAndBack(n)]),
    ]
}

fn a_walk() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(some_steps(), 1..=12).prop_map(|parts| parts.concat())
}

/// Each case boots an app, so few cases with several walks each.
#[test]
fn drawn_moves_and_late_answers_leave_the_caret_where_the_person_is() {
    let config = ProptestConfig {
        cases: 12,
        max_shrink_iters: 60,
        max_shrink_time: 30_000,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(
        walks in prop::collection::vec(a_walk(), 1..=6),
    )| {
        check(&walks).map_err(TestCaseError::fail)?;
    });
}
