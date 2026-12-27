//! An agent below the trust level proposes a change. The trust gate writes a
//! block under the place of proposals, which is in no page, so no file may
//! show it.

use holon::api::DispatchingOperationEngine;
use holon::api::OperationDispatcher;
use holon::api::operation_engine::OperationEngine;
use holon::api::undo_persistence::SqlUndoStateReader;
use holon_api::OpOrigin;
use holon_api::PROPOSAL_PROPERTY;
use holon_profiles::TypeRegistry;
use holon_profiles::trust::TrustPolicy;

use super::*;

const PROPOSE: &str = "rules:\n  - origin: agent\n    decision: propose\n";

impl World {
    /// A new text for this line, or a new block without a page when there is
    /// no line. Gives the id of the proposal.
    pub(super) async fn propose(&mut self, page: usize, at: usize) -> String {
        self.stored.settled().await.expect("the edit before");
        let rows = self.rows().await;
        let pages: Vec<_> = rows.iter().filter(|row| row.is_page).collect();
        let page = pages.get(page % pages.len().max(1));
        let lines: Vec<_> = page
            .into_iter()
            .flat_map(|page| rows.iter().filter(|row| row.parent == page.id))
            .collect();
        self.next += 1;
        let text = format!("proposed{}", self.next);
        let (op, params) = match lines.get(at % lines.len().max(1)) {
            Some(line) => (
                "set_field",
                [
                    ("id", line.id.to_string()),
                    ("field", "content".to_string()),
                    ("value", text),
                ],
            ),
            None => (
                "create",
                [
                    ("id", format!("block:id-{text}")),
                    ("parent_id", EntityUri::no_parent().to_string()),
                    ("content", text),
                ],
            ),
        };
        let params = params.map(|(name, value)| (name.into(), value.into()));
        let dispatcher = OperationDispatcher::new(vec![self.stored.edits.clone()]);
        let reader = SqlUndoStateReader::new(
            self.db.clone(),
            self.stored.authority.clone(),
            BLOCK_WRITE_TABLE,
            Arc::new(TypeRegistry::new()),
        );
        let engine = DispatchingOperationEngine::new(Arc::new(dispatcher), Arc::new(SystemClock))
            .with_trust_policy(Arc::new(
                TrustPolicy::parse_yaml(PROPOSE).expect("a policy"),
            ))
            .with_state_reader(Arc::new(reader));
        let agent = OpOrigin::Agent {
            session_id: "session".to_string(),
            tool_call_id: "call".to_string(),
        };
        let entity = EntityName::new("block");
        let done = engine
            .execute_operation(&entity, op, StorageEntity::from(params), agent)
            .await
            .unwrap_or_else(|e| panic!("propose {op}: {e}"));
        let Some(Value::Object(answer)) = done.response else {
            panic!("the gate answers {:?}", done.response);
        };
        assert_eq!(answer["status"], Value::from("proposed".to_string()));
        self.stored.settled().await.expect("the proposal");
        let Value::String(id) = answer["proposal_id"].clone() else {
            panic!("the gate answers {answer:?}");
        };
        let rows = self.rows().await;
        let made = rows.iter().find(|row| row.id.as_str() == id);
        let place = made.expect("the proposal is in the store").parent.as_str();
        assert_eq!(place, "block:proposals");
        id
    }

    /// The files of the vault that show a proposal in their name or text.
    pub(super) fn files_with_a_proposal(&self) -> Vec<String> {
        let shows = |text: &str| text.contains("ropos");
        let files = files_below(&self.root()).into_iter();
        let shown = files.map(|file| {
            let text = std::fs::read(&file).expect("read a file of the vault");
            let text = String::from_utf8_lossy(&text).into_owned();
            format!("{}: {text}", file.display())
        });
        shown.filter(|file| shows(file)).collect()
    }

    async fn record_of(&self, id: &str) -> Option<Value> {
        let sql = format!("SELECT properties FROM {BLOCK_WRITE_TABLE} WHERE id = ?");
        let rows = self.db.query_positional(&sql, vec![id.to_string().into()]);
        let rows = rows.await.expect("read the proposal");
        let row = rows.first().expect("the proposal is there");
        let Some(Value::Object(all)) = row.get("properties") else {
            panic!("the properties are {:?}", row.get("properties"));
        };
        all.get(PROPOSAL_PROPERTY).cloned()
    }
}

/// Fixed steps, nothing to draw: the user drags a proposal into a page. It is
/// a line of that page from then on. Its record lives in Holon only, and must
/// survive an edit of the file and a new start.
async fn moved_into_a_page(kind: StoreKind) {
    let mut world = two_pages(kind).await;
    let id = world.propose(0, 0).await;
    let record = world.record_of(&id).await.expect("the record");
    let rows = world.rows().await;
    let page = rows.iter().find(|row| row.is_page).expect("a page");
    let made = rows.iter().find(|row| row.id.as_str() == id);
    let made = made.expect("the proposal");
    let below = rows.iter().filter(|row| row.parent == page.id);
    let last = below.max_by(|a, b| a.sort_key.cmp(&b.sort_key));
    world.place(made, &page.id, last).await;
    world.stored.settled().await.expect("the move");
    let line = Line {
        words: words(&made.text),
        under: String::new(),
    };
    let lines = world.expected.get_mut(&page.text).expect("the page");
    lines.push(line);
    world.arrives().await.expect("it is a line of the page");
    eprintln!(
        "{kind:?} the files now: {:#?}",
        world.files_with_a_proposal()
    );
    assert_eq!(world.record_of(&id).await.as_ref(), Some(&record), "moved");

    let file = world.file(&page.text);
    let text = std::fs::read_to_string(&file).expect("read");
    let edited = text.replace(&made.text, &format!("{} outside", made.text));
    assert_ne!(edited, text, "the line is in the file");
    std::fs::write(&file, edited).expect("a program saves the file");
    let lines = world.expected.get_mut(&page.text).expect("the page");
    lines
        .last_mut()
        .expect("the line")
        .words
        .push("outside".to_string());
    world.arrives().await.expect("the edit of the file arrives");
    assert_eq!(world.record_of(&id).await.as_ref(), Some(&record), "edited");

    world.stop().await.expect("a stop");
    world.app = start_app(&world.root(), &world.db, &world.stored).await;
    world.edit_store(&[Edit::NewLine(1)]).await;
    world.arrives().await.expect("the other page still syncs");
    assert_eq!(
        world.record_of(&id).await.as_ref(),
        Some(&record),
        "started"
    );
    let told = world.app.told.current();
    assert!(told.is_empty(), "told {told:?}");
    world.stop().await.expect("a stop");
}

#[test]
fn a_proposal_that_the_user_moves_into_a_page_keeps_its_record_with_sql() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(moved_into_a_page(StoreKind::Sql));
}

#[test]
fn a_proposal_that_the_user_moves_into_a_page_keeps_its_record_with_loro() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(moved_into_a_page(StoreKind::Loro));
}
