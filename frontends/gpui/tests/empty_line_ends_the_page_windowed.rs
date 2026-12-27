//! A page that takes new lines shows one empty line. It is the last line of the
//! page, on the first level, and what the person writes there stays there.
//!
//! Each case stores a page whose blocks have drawn ids, opens it in a phone or
//! desktop window, and reads the painted bullets: their y gives the order,
//! their x the level. Then it writes a letter into the empty line and reads the
//! bullets again.
//!
//! Run: `cargo nextest run -p holon-gpui --test main
//! empty_line_ends_the_page_windowed:: --features holon-gpui/pbt`

use std::cell::Cell;
use std::cell::RefCell;

use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::Value;
use holon_frontend::block_bullet_id_for;
use holon_frontend::row_origin::RowOrigin;
use holon_pbt_core::capabilities::RenderedElement;
use proptest::prelude::*;

use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::painted;
use crate::pbt_harness::window::run_part;

const PHONE_W: f32 = 360.0;
const DESKTOP_W: f32 = 1200.0;
const WINDOW_H: f32 = 800.0;
/// Layout px from taffy floats: 1 px covers rounding, nothing else.
const TOLERANCE: f32 = 1.0;
const CASES: u32 = 12;

/// `lines` hold the drawn part of each id and the pick of the parent among the
/// page and the lines before. The rows reach the view in the order of the ids.
/// `opened` picks what the panel shows: the page (0) or one of its lines.
#[derive(Clone, Debug)]
struct Page {
    phone: bool,
    id: u32,
    lines: Vec<(u32, usize)>,
    opened: usize,
}

fn pages() -> impl Strategy<Value = Page> {
    (
        any::<bool>(),
        any::<u32>(),
        proptest::collection::vec((any::<u32>(), 0..64usize), 0..7),
        prop_oneof![Just(0), 1..64usize],
    )
        .prop_map(|(phone, id, lines, opened)| Page {
            phone,
            id,
            lines,
            opened,
        })
}

/// `(id, parent)` of the page and its lines, in the order they are stored.
type Stored = Vec<(String, String)>;

/// The stored lines below `parent`, as the page lists them.
fn listed(stored: &Stored, parent: &str, out: &mut Vec<String>) {
    for (id, _) in stored.iter().filter(|(_, p)| p == parent) {
        out.push(id.clone());
        listed(stored, id, out);
    }
}

struct Pages<'a> {
    win: Win<'a>,
    counts: &'a Counts,
    opened: Cell<u32>,
}

impl Pages<'_> {
    fn store(&self, page: &Page) -> Stored {
        let nth = self.opened.replace(self.opened.get() + 1);
        let root = format!("{:08x}-page-{nth}", page.id);
        let text = |s: &str| Value::String(s.to_string());
        self.execute(
            "block",
            "create",
            [
                ("id", text(EntityUri::block(&root).as_str())),
                ("parent_id", text(EntityUri::no_parent().as_str())),
                ("content", text(&root)),
                ("content_type", ContentType::Text.into()),
                ("tags", Value::Array(vec![text(PAGE_TAG)])),
            ],
        );
        let mut stored: Stored = vec![(root, String::new())];
        for (i, (drawn, parent)) in page.lines.iter().enumerate() {
            let id = format!("{drawn:08x}-line-{nth}-{i}");
            let parent = stored[parent % stored.len()].0.clone();
            self.win
                .runtime
                .block_on(self.win.env.create_block(&id, &parent, &id))
                .unwrap_or_else(|e| panic!("store {id} below {parent}: {e:#}"));
            stored.push((id, parent));
        }
        stored
    }

    fn execute<const N: usize>(&self, entity: &str, op: &str, params: [(&str, Value); N]) {
        let params: holon_api::StorageEntity =
            params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let context = format!("{entity}.{op} {params:?}");
        self.win
            .runtime
            .block_on(self.win.env.test_ctx().execute_op(entity, op, params))
            .unwrap_or_else(|e| panic!("{context}: {e:#}"));
    }

    fn open(&self, page: &str) {
        let page = Value::String(EntityUri::block(page).to_string());
        let main = Value::from(holon_api::Region::Main);
        self.execute(
            "navigation",
            "focus",
            [("region", main), ("block_id", page)],
        );
        self.win.settle();
    }

    fn press(&self, key: &str) {
        let key = gpui::Keystroke::parse(key).expect("a key name");
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| window.dispatch_keystroke(key, cx))
                .expect("the window is alive for a key")
        });
        self.win.settle();
    }

    /// Waits for the bullets of the stored lines; the empty line has to be
    /// there with them.
    fn read(&self, stored: &Stored, page: &str) -> Result<Vec<RenderedElement>, TestCaseError> {
        let bullet = |id: &str| block_bullet_id_for(EntityUri::block(id).as_str());
        let mut wanted = Vec::new();
        listed(stored, page, &mut wanted);
        let mut wanted: Vec<String> = wanted.iter().map(|id| bullet(id)).collect();
        let elements = self.win.frame_until(
            || format!("{page} does not paint all of {wanted:?}"),
            |els| wanted.iter().all(|w| els.iter().any(|e| &e.el_id == w)),
        );
        wanted.push(block_bullet_id_for(self.empty_line(page).as_str()));

        let mut drawn: Vec<&RenderedElement> = elements
            .iter()
            .filter(|e| wanted.contains(&e.el_id) || e.el_id.contains("__virtual"))
            .filter(|e| e.el_id.starts_with("block_bullet::"))
            .collect();
        drawn.sort_by(|a, b| a.y.total_cmp(&b.y));
        let order: Vec<&String> = drawn.iter().map(|e| &e.el_id).collect();
        prop_assert_eq!(
            order,
            wanted.iter().collect::<Vec<_>>(),
            "the lines of {} from top to bottom",
            page
        );
        let empty = drawn.last().expect("the empty line is one of them").x;
        for (id, _) in stored.iter().filter(|(_, parent)| parent == page) {
            let line = drawn
                .iter()
                .find(|e| e.el_id == bullet(id))
                .expect("compared above");
            prop_assert!(
                (line.x - empty).abs() <= TOLERANCE,
                "the empty line of {page} starts at {empty}px, its first level at {}px",
                line.x
            );
        }
        Ok(elements)
    }

    fn empty_line(&self, page: &str) -> EntityUri {
        EntityUri::parse(&RowOrigin::creation_placeholder_id(&EntityUri::block(page)))
            .expect("the id of an empty line is a URI")
    }

    fn check(&self, page: &Page) -> Result<(), TestCaseError> {
        let width = if page.phone { PHONE_W } else { DESKTOP_W };
        self.win.blur();
        self.win.resize(width, WINDOW_H);
        let mut stored = self.store(page);
        let root = stored[page.opened % stored.len()].0.clone();
        let zoomed = root != stored[0].0;
        self.open(&root);
        let elements = self.read(&stored, &root)?;

        // The empty line is an editor while the caret is in it, else a button.
        let empty = self.empty_line(&root);
        let target = painted(&elements, &empty, "editable_text")
            .or_else(|| painted(&elements, &empty, "selectable"))
            .unwrap_or_else(|| panic!("{empty} paints nothing to click on"));
        let place = self.win.layout(target);
        self.win
            .click(place.x + place.width / 2.0, place.y + place.height / 2.0);
        self.press("n");
        let written = self
            .win
            .focused()
            .expect("the caret is in the line that was written");
        stored.push((written.id().to_string(), root.clone()));
        self.read(&stored, &root)?;

        self.counts
            .hit(if page.phone { "phone" } else { "desktop" });
        if page.lines.is_empty() {
            self.counts.hit("page without lines");
        }
        if zoomed {
            self.counts.hit("zoomed line");
        }
        Ok(())
    }
}

#[test]
fn the_empty_line_ends_each_page_and_takes_the_new_line() {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot("Holon-Empty-Line", true);
    let counts = Counts::new(&["phone", "desktop", "page without lines", "zoomed line"]);
    let pages_in_the_window = Pages {
        win: Win {
            app: RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        },
        counts: &counts,
        opened: Cell::new(0),
    };
    let fixed = [true, false].into_iter().flat_map(|phone| {
        [
            Page {
                phone,
                id: 1,
                lines: vec![],
                opened: 0,
            },
            // The first row by id is a line that has a line below it.
            Page {
                phone,
                id: 9,
                lines: vec![(1, 0), (5, 1), (6, 0)],
                opened: 0,
            },
            Page {
                phone,
                id: 9,
                lines: vec![(8, 0), (1, 1), (5, 2), (6, 1)],
                opened: 1,
            },
        ]
    });
    run_part(
        "empty line",
        fixed.collect(),
        pages(),
        CASES,
        &counts,
        |page| pages_in_the_window.check(page),
    );

    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}
