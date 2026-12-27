//! Each file that Holon writes, not only the last one, holds its lines in an
//! order that the store had. A line that the store does not have yet, or no
//! longer, stands where the text that this write replaces has it.

use super::*;

const NEVER_HAD: &str = "Holon wrote an order of lines that the store never had: ";

/// KNOWN GAP, card "A new line and a pasted copy change places when the line
/// above them becomes a page".
pub(super) const BEHIND_A_PASTE: &str =
    "a typed line fell behind a pasted copy, and the line above them became a page";

/// Of each page, each order of its lines that the store had, as a file of this
/// format can show it, and the newest one.
#[derive(Default)]
pub(super) struct Orders {
    held: BTreeMap<String, (BTreeSet<Vec<String>>, Vec<String>)>,
    /// Of each page, the blocks that a person put above its first headline in
    /// Holon or moved there, and how many of each.
    tops: BTreeMap<String, BTreeMap<String, usize>>,
    /// KNOWN GAP, card 90: the page and the one block that Holon may write to
    /// its top without a person. Its test judges the end.
    pub open_top: Option<(String, String)>,
}

/// The blocks above the first headline.
fn tops(lines: &[Line]) -> Vec<String> {
    let blocks = lines.iter().take_while(|line| is_block_text(&line.text));
    blocks.map(|line| line.text.clone()).collect()
}

fn count(row: &[String], text: &String) -> usize {
    row.iter().filter(|other| *other == text).count()
}

fn ids(lines: &[Line]) -> Vec<String> {
    lines.iter().filter_map(|line| line.id.clone()).collect()
}

/// If `part` is `all` without some of its lines.
fn is_part_of(part: &[&String], all: &[String]) -> bool {
    let mut all = all.iter();
    part.iter().all(|id| all.any(|other| other == *id))
}

/// For each line of `wrote`, its number in `base`. A line that got its id with
/// this write is found by its text.
fn places_in(base: &[Line], wrote: &[Line]) -> Vec<Option<usize>> {
    let same: [fn(&Line, &Line) -> bool; 3] = [
        |a, b| a.id.is_some() && a.id == b.id && a.text == b.text,
        |a, b| a.id.is_some() && a.id == b.id,
        |a, b| a.text == b.text,
    ];
    let mut free = BTreeSet::from_iter(0..base.len());
    let mut places = vec![None; wrote.len()];
    for same in same {
        for (line, place) in wrote.iter().zip(&mut places) {
            if place.is_none() {
                *place = free.iter().copied().find(|n| same(line, &base[*n]));
                if let Some(n) = place {
                    free.remove(n);
                }
            }
        }
    }
    places
}

/// If the line at `at` has the same line before it or behind it as in the text
/// with these `places`. Lines that only one of the two texts has do not count.
fn stands_as_in_base(places: &[Option<usize>], at: usize) -> bool {
    let Some(place) = places[at] else {
        return false;
    };
    let row = Vec::from_iter(places.iter().flatten().copied());
    let of_base = BTreeSet::from_iter(row.iter().copied());
    let now = row
        .iter()
        .position(|n| *n == place)
        .expect("it is in the row");
    let before = now.checked_sub(1).map(|n| row[n]);
    before == of_base.range(..place).next_back().copied()
        || row.get(now + 1).copied() == of_base.range(place + 1..).next().copied()
}

/// The lines that the store had stand as in one of its orders `had`, of those
/// with the most lines of the file; each other line stands as in `base`.
fn is_right(had: &BTreeSet<Vec<String>>, base: &[Line], wrote: &[Line]) -> bool {
    let all = ids(wrote);
    let known = |order: &Vec<String>| Vec::from_iter(all.iter().filter(|id| order.contains(id)));
    let most = had.iter().map(|order| known(order).len()).max();
    let places = places_in(base, wrote);
    had.iter().any(|order| {
        let known = known(order);
        Some(known.len()) == most
            && is_part_of(&known, order)
            && (wrote.iter().enumerate()).all(|(at, line)| {
                let is_known = line.id.as_ref().is_none_or(|id| order.contains(id));
                is_known || stands_as_in_base(&places, at)
            })
    })
}

/// The id of the line directly above the one at `at`.
fn parent(lines: &[Line], at: usize) -> Option<&String> {
    let above = lines[..at].iter().rfind(|l| l.depth < lines[at].depth)?;
    above.id.as_ref()
}

/// The lines that the store has `now` stand in its order. The others stand as
/// in `base`, and in its order. One of them is a line that the store has, below
/// a line that waits in the file: Holon leaves it there.
fn is_right_beside_lines_that_left(now: &[String], base: &[Line], wrote: &[Line]) -> bool {
    let places = places_in(base, wrote);
    let below_waiting = |at: usize| {
        let above = parent(wrote, at).filter(|id| !now.contains(id));
        above.is_some()
            && places[at].is_some_and(|place| parent(base, place) == above)
            && stands_as_in_base(&places, at)
    };
    let has = |at: &usize| {
        let in_store = wrote[*at].id.as_ref().is_none_or(|id| now.contains(id));
        in_store && !below_waiting(*at)
    };
    let (known, others): (Vec<_>, Vec<_>) = (0..wrote.len()).partition(has);
    let known = Vec::from_iter(known.iter().filter_map(|at| wrote[*at].id.as_ref()));
    is_part_of(&known, now)
        && others.iter().all(|at| stands_as_in_base(&places, *at))
        && others.is_sorted_by_key(|at| places[*at])
}

/// Only one typed line and the pasted copy behind it changed places. The line
/// above them in `base` is a page now, and the store has the id of the copy on
/// another page.
fn fell_behind_a_paste(
    now: &[String],
    base: &[Line],
    wrote: &[Line],
    is_page: &dyn Fn(&str) -> bool,
    is_elsewhere: &dyn Fn(&str) -> bool,
) -> bool {
    let places = places_in(base, wrote);
    (1..wrote.len()).any(|at| {
        let (Some(typed), Some(copy)) = (places[at], places[at - 1]) else {
            return false;
        };
        let above = base[..typed]
            .iter()
            .rfind(|line| line.depth < base[typed].depth);
        let mut other = wrote.to_vec();
        other.swap(at - 1, at);
        copy == typed + 1
            && base[typed].id.is_none()
            && wrote[at].id.as_ref().is_some_and(|id| now.contains(id))
            && base[copy].id.as_deref().is_some_and(is_elsewhere)
            && above
                .and_then(|line| line.id.as_deref())
                .is_some_and(is_page)
            && is_right_beside_lines_that_left(now, base, &other)
    })
}

impl Orders {
    pub fn held(&mut self, store: &View) {
        for (page, lines) in store {
            let order = if is_org() {
                ids(&judge::blocks_first(lines))
            } else {
                ids(lines)
            };
            let (had, now) = self.held.entry(page.clone()).or_default();
            had.insert(order.clone());
            *now = order;
        }
    }

    /// A person changed the store from `before` to `after`.
    pub fn changed_by_a_person(&mut self, before: &View, after: &View) {
        for (page, lines) in after {
            let old = before.get(page).map_or(Vec::new(), |old| tops(old));
            let new = tops(lines);
            let was_there = |top: &String| count(&new, top) <= count(&old, top);
            let kept = Vec::from_iter(new.iter().filter(|top| was_there(top)));
            let is_moved = !is_part_of(&kept, &old);
            let by_person = new.iter().filter(|top| is_moved || !was_there(top));
            let by_person = by_person.map(|top| (top.clone(), count(&new, top)));
            self.tops.entry(page.clone()).or_default().extend(by_person);
        }
    }

    /// Panics when a block stands at the top without a person, see
    /// [`tops_are_known`]. `Ok(Some(_))`: the order is wrong in the way of this
    /// known gap.
    pub fn judge(
        &self,
        change: &FileChange,
        store: &StoreState,
    ) -> Result<Option<&'static str>, String> {
        // A text that nobody can read has no lines.
        let lines_of = |text: &str| read_outline(text).map_or(Vec::new(), |o| view_lines(&o.lines));
        let (path, base, text) = match change {
            FileChange::New { path, text } => (path, Vec::new(), text),
            FileChange::Exchange { path, expect, text } => (path, lines_of(&expect.text), text),
            _ => return Ok(None),
        };
        let outline = read_outline(text).expect("Holon writes a text that can be read");
        let page = outline.page.expect("Holon writes only pages");
        let wrote = view_lines(&outline.lines);
        let is_known = |wrote: &[Line]| tops_are_known(&base, self.tops.get(&page), wrote);
        let is_open = || {
            let open = self.open_top.as_ref().filter(|(on, _)| *on == page);
            let at = open.and_then(|(_, top)| wrote.iter().position(|l| l.text == *top));
            at.is_some_and(|at| is_known(&[&wrote[..at], &wrote[at + 1..]].concat()))
        };
        assert!(
            !is_org() || is_known(&wrote) || is_open(),
            "Holon wrote a block above the first headline of {page}: {path:?} has {wrote:?}, \
             the text before had {base:?}"
        );
        let held = self.held.get(&page);
        if let Some((had, now)) = held {
            if is_right(had, &base, &wrote) || is_right_beside_lines_that_left(now, &base, &wrote) {
                return Ok(None);
            }
            let is_page = |id: &str| {
                let block = store.blocks.get(&EntityUri::block(id));
                block.is_some_and(|block| block.is_page())
            };
            let is_elsewhere = |id: &str| {
                let there = store.page_of(&EntityUri::block(id));
                there.is_some_and(|there| there != EntityUri::block(&page))
            };
            if fell_behind_a_paste(now, &base, &wrote, &is_page, &is_elsewhere) {
                return Ok(Some(BEHIND_A_PASTE));
            }
        }
        let [base, wrote] = [&base, &wrote].map(|lines| ids(lines));
        Err(format!(
            "{NEVER_HAD}{path:?} of {page} has {wrote:?}, the store had {held:?}, \
             the text before had {base:?}"
        ))
    }
}

/// Only a person puts a block above the first headline: each such block of
/// `wrote` was one in `base`, or one that a person put there in Holon. None is
/// there more often, and the source blocks and the images each keep the order
/// of `base`; the store puts all source blocks before the images.
/// A new file has no `base`: it is refused with a block that a person had put
/// into the old file of the page.
fn tops_are_known(
    base: &[Line],
    in_holon: Option<&BTreeMap<String, usize>>,
    wrote: &[Line],
) -> bool {
    let [base, wrote] = [base, wrote].map(tops);
    let by_person = |top: &String| in_holon.and_then(|tops| tops.get(top)).copied();
    let keeps_order = |kind: &str| {
        let of_kind = |top: &&String| top.starts_with(kind) && by_person(top).is_none();
        is_part_of(&Vec::from_iter(wrote.iter().filter(of_kind)), &base)
    };
    let known = |top| count(&base, top).max(by_person(top).unwrap_or(0));
    wrote.iter().all(|top| count(&wrote, top) <= known(top))
        && [SOURCE, IMAGE].into_iter().all(keeps_order)
}

/// Assures that a block goes to the top of a file only by a person, once and in
/// its order.
// Fixed cases, not a PBT: each is one way in which a block is at the top or not.
#[test]
fn files_the_judge_of_a_block_at_the_top_says_yes_and_no() {
    // `i` and `j` are images, `s` is a source block, `h` is a headline.
    let lines = |row: &str| {
        let line = |word: char| Line {
            id: None,
            depth: 0,
            text: match word {
                'h' => "h".to_string(),
                's' => format!("{SOURCE}s"),
                image => format!("{IMAGE}{image}.png]]"),
            },
        };
        Vec::from_iter(row.chars().map(line))
    };
    // A person changed the page in Holon from the first row to the second.
    for (base, in_holon, wrote, is_right) in [
        ("ih", None, "ih", true),
        ("ih", None, "hi", true),
        ("hi", None, "ih", false),
        ("hi", Some(("hi", "ih")), "ih", true),
        ("ih", Some(("h", "ih")), "jih", false),
        ("ih", Some(("ih", "jih")), "jih", true),
        // A block is there twice.
        ("ih", None, "iih", false),
        ("iih", None, "iih", true),
        ("hi", Some(("hi", "ih")), "iih", false),
        ("ih", Some(("ih", "iih")), "iih", true),
        // Two blocks change places.
        ("ijh", None, "jih", false),
        ("ijh", None, "jh", true),
        ("ish", None, "sih", true),
        ("ijh", Some(("ijh", "jih")), "jih", true),
    ] {
        let mut orders = Orders::default();
        if let Some(rows) = in_holon {
            let [before, after] =
                [rows.0, rows.1].map(|row| View::from([("p".to_string(), lines(row))]));
            orders.changed_by_a_person(&before, &after);
        }
        let is = tops_are_known(&lines(base), orders.tops.get("p"), &lines(wrote));
        assert_eq!(is, is_right, "{base} {in_holon:?} -> {wrote}");
    }
}

/// Assures that the judge itself says no to a wrong order of lines that the
/// store does not have yet: no planted fault turns such lines round.
// Fixed cases, not a PBT: they are the shapes that the random world showed.
#[test]
fn files_the_judge_of_written_orders_says_yes_and_no() {
    // `?` is a line without an id; its text is its letter. Each `>` is a step
    // below.
    let lines = |row: &str| {
        let line = |word: &str| {
            let text = word.trim_start_matches('>');
            Line {
                id: (!text.starts_with('?')).then(|| text.into()),
                depth: word.len() - text.len(),
                text: text.trim_start_matches('?').into(),
            }
        };
        Vec::from_iter(row.split_whitespace().map(line))
    };
    // The last order is the one of now.
    for (had, base, wrote, want) in [
        // A person pasted c, which has its id, and d and e, which had none.
        ("a b", "a b c ?d ?e", "a b c d e", true),
        ("a b|a b d", "a b c ?d ?e", "a b c d e", true),
        ("a b", "a b c ?d ?e", "a c b d e", false),
        ("a b", "a b c ?d ?e", "a b d c e", false),
        ("a b", "a b c", "b a c", false),
        // Holon moved c, put n behind b and took a out.
        ("a b c|c a b", "a b x c", "c a b x", true),
        ("a b c|c a b", "a b x c", "c x a b", false),
        ("a b|a b n", "a b x", "a b n x", true),
        ("a b|b", "a x b", "x b", true),
        // A short old order does not make a wrong one right.
        ("a|a b c d", "a b c d", "c d a b", false),
        ("a b", "a b", "a b x", false),
        // Holon moved c up, and b left the page; then a left it and u came.
        ("a b c|a c|c a", "a b c", "c a b", true),
        ("a b c|a c|c a", "a b c", "a c b", false),
        ("a b c|a c|c a", "a b c", "b c a", true),
        ("a b c d|a c d", "a b c d", "a c d b", false),
        ("a b|u", "a b", "a b u", true),
        ("a b|u", "a b", "b a u", false),
        // The person moved c up, and c waits.
        ("a b|a b c|a b x c|a b", "x c a b", "c a b", true),
        ("a b|a b c|a b x c|a b", "x c a b", "c b a", false),
        ("a b c d|a", "a b c d", "c d a b", false),
        // The store has e, and the pasted a above it waits.
        ("b c d f|d b c f e", "b c d a >e f", "d a >e b c f", true),
        ("b c d f|d b c f e", "b c d a e f", "d a >e b c f", false),
        // A typed line fell behind a pasted one.
        ("|a b c|c|w", "a >b >?w >d", "a >b >d w", false),
    ] {
        let rows = Vec::from_iter(had.split('|').map(|row| ids(&lines(row))));
        let (had, now) = (rows.iter().cloned().collect(), rows.last().unwrap());
        let [base, wrote] = [base, wrote].map(lines);
        let is =
            is_right(&had, &base, &wrote) || is_right_beside_lines_that_left(now, &base, &wrote);
        assert_eq!(is, want, "{rows:?}, {base:?} -> {wrote:?}");
    }
    // The known gap: only with all of its facts.
    for (now, base, wrote, pages, elsewhere, want) in [
        ("w", "a >b >?w >d", "a >b >d w", "a", "d", true),
        ("w", "a >b >?w >d", "a >b >d w", "", "d", false),
        ("w", "a >b >?w >d", "a >b >d w", "b", "d", false),
        ("w", "a >b >?w >d", "a >b >d w", "a", "", false),
        // The line was not new, the copy stood before it, or more lines moved.
        ("w", "a >b >w >d", "a >b >d w", "a", "d", false),
        ("w", "a >b >d >?w", "a >b w >d", "a", "d", false),
        ("w", "a >b >?w >d", "b a >d w", "a", "d", false),
        ("w", "a >?w >b >d", "a >b >d w", "a", "b d", false),
    ] {
        let among = |row: &'static str| move |id: &str| row.split(' ').any(|other| other == id);
        let (base, wrote) = (lines(base), lines(wrote));
        let is = fell_behind_a_paste(
            &ids(&lines(now)),
            &base,
            &wrote,
            &among(pages),
            &among(elsewhere),
        );
        assert_eq!(
            is, want,
            "{base:?} -> {wrote:?}, pages {pages}, elsewhere {elsewhere}"
        );
    }
}

/// Assures that the known gap still comes: with its repair this test turns red,
/// and `BEHIND_A_PASTE` goes.
// A fixed case, not a PBT: the random world found it.
#[test]
fn files_a_typed_line_falls_behind_a_pasted_copy_below_a_new_page() {
    use super::Step::*;
    let carry = |from, at, to, to_at, what, paste_first, between, typed| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what,
            paste_first,
            between,
            typed,
        })
    };
    let typed = Some(Typed::AfterTheSaves(10));
    let mut stats = super::check::Stats::default();
    stats.case(&super::check::Case {
        org: true,
        merges: false,
        orders: vec![vec![6, 99, 99, 1, 99, 99, 1]],
        steps: vec![
            NoHidden,
            carry("#0", 2, "*0", 6, CarryWhat::CutWithAllBelow, false, 7, None),
            Name("@0", "a"),
            Rename("#2", "U\u{308}ber.outline"),
            Edit("#0", Op::Add, 3),
            Holon("@1", Op::Add, 3),
            Rename("#1", "B.outline"),
            ToPage("@0", 3),
            carry("#2", 4, "*1", 2, CarryWhat::Copy, true, 0, typed),
            Rest,
            Under("@2", "@0"),
            ToPage("@0", 4),
        ],
    });
    stats.report();
    assert!(stats.excused.get(BEHIND_A_PASTE).is_some_and(|n| *n > 0));
}

/// `text` with its first two neighbours that stand alone in the other order.
pub(super) fn turned(text: &str) -> String {
    let mut outline = read_outline(text).expect("Holon writes a text that can be read");
    let lines = &mut outline.lines;
    let at = (1..lines.len()).find(|n| {
        let depth = lines[*n].depth;
        lines[n - 1].depth == depth
            && lines.get(n + 1).is_none_or(|next| next.depth <= depth)
            && [n - 1, *n].iter().all(|n| lines[*n].id.is_some())
    });
    if let Some(at) = at {
        lines.swap(at - 1, at);
    }
    text_with(text, &outline)
}
