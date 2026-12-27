//! A section is cut in the file of one page and pasted in the file of another.
//! The paste has the ids of the file, or those of its headlines, or none.
//! The shapes are few, so each one runs instead of a drawn part of them.

use super::*;

/// The second file is saved at the latest then, also when Holon still holds the
/// first one back.
const SECOND_SAVE: Duration = Duration::from_secs(10);

/// Longer than `ARRIVES`: the wait is for all pages of all shapes together.
const ALL_ARRIVE: Duration = Duration::from_secs(240);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    AtOnce,
    GoalFirst,
    GoalWrittenBack,
    SourceFirst,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ids {
    Every,
    OfHeadlines,
    No,
}

#[derive(Debug, Clone, Copy)]
struct Shape {
    ids: Ids,
    blocks: &'static [Block],
    children: bool,
    /// One more section, with an image, is moved in the same save.
    second: bool,
    /// Pasted before the first headline of the page, else before its last one.
    first: bool,
}

#[derive(Debug, Clone, Copy)]
enum Block {
    Code,
    CodeWithoutLanguage,
    Image,
}

fn shapes() -> Vec<Shape> {
    use self::Block::*;
    let blocks: [&[Block]; 5] = [
        &[],
        &[Code],
        &[CodeWithoutLanguage],
        &[Image],
        &[Code, Image],
    ];
    let mut all = Vec::new();
    for blocks in blocks {
        for first in [true, false] {
            for (ids, children, second) in [
                (Ids::OfHeadlines, true, false),
                (Ids::OfHeadlines, false, false),
                (Ids::OfHeadlines, false, true),
                (Ids::OfHeadlines, true, true),
                (Ids::No, true, false),
                (Ids::No, false, false),
                (Ids::No, false, true),
                (Ids::Every, true, true),
            ] {
                all.push(Shape {
                    ids,
                    blocks,
                    children,
                    second,
                    first,
                });
            }
        }
    }
    all
}

/// The lines of an outline: depth and text, blocks as Holon holds them.
type Outline = Vec<(usize, String)>;

struct Move {
    shape: Shape,
    source: String,
    goal: String,
}

impl Move {
    /// The first words of the headlines that are cut and pasted.
    fn headlines(&self) -> &'static [&'static str] {
        if self.shape.second {
            &["moved", "next"]
        } else {
            &["moved"]
        }
    }

    /// The section as typed, and its outline.
    fn section(&self) -> (String, Outline) {
        let n = &self.source;
        let mut text = format!("* moved {n}\nplain {n}\n");
        let mut outline = vec![(1, format!("moved {n}\nplain {n}"))];
        for block in self.shape.blocks {
            let (lines, held) = match block {
                Block::Code => (
                    format!("#+begin_src python\ncode {n}\n#+end_src\n"),
                    format!("code {n}"),
                ),
                Block::CodeWithoutLanguage => (
                    format!("#+begin_src\nbare {n}\n#+end_src\n"),
                    format!("bare {n}"),
                ),
                Block::Image => (format!("[[file:{n}.png]]\n"), format!("{n}.png")),
            };
            text += lines.as_str();
            outline.push((2, held));
        }
        if self.shape.children {
            text += format!("** child {n}\nbelow {n}\n*** deep {n}\n").as_str();
            outline.push((2, format!("child {n}\nbelow {n}")));
            outline.push((3, format!("deep {n}")));
        }
        if self.shape.second {
            text += format!("* next {n}\n[[file:{n}-next.png]]\n").as_str();
            outline.push((1, format!("next {n}")));
            outline.push((2, format!("{n}-next.png")));
        }
        (text, outline)
    }

    /// Both pages after the move, each as its text without ids and its outline.
    fn wanted(&self) -> [(&str, String, Outline); 2] {
        let (section, below) = self.section();
        let (source, goal) = (&self.source, &self.goal);
        let of = |word: &str, page: &str| (1, format!("{word} {page}"));
        let at = usize::from(!self.shape.first);
        let mut outline = vec![of("top", goal), of("last", goal), of("saved", goal)];
        outline.splice(at..at, below);
        let text = if self.shape.first {
            format!("{section}* top {goal}\n* last {goal}\n* saved {goal}\n")
        } else {
            format!("* top {goal}\n{section}* last {goal}\n* saved {goal}\n")
        };
        [
            (
                source,
                format!("* top {source}\n* last {source}\n* saved {source}\n"),
                vec![of("top", source), of("last", source), of("saved", source)],
            ),
            (goal, text, outline),
        ]
    }
}

/// A file without its ids.
fn as_typed(text: &str) -> String {
    let mut typed = String::new();
    let mut in_drawer = false;
    for line in text.lines() {
        let low = line.to_ascii_lowercase();
        in_drawer |= low == ":properties:";
        if !in_drawer && !low.starts_with("#+id:") {
            let begin = low.starts_with("#+begin_src");
            let id = line.find(" :id ").filter(|_| begin).unwrap_or(line.len());
            typed += &line[..id];
            typed += "\n";
        }
        in_drawer &= low != ":end:";
    }
    typed
}

fn outline_below(rows: &[Row], parent: &EntityUri, depth: usize, out: &mut Outline) {
    let mut below: Vec<&Row> = rows
        .iter()
        .filter(|row| row.parent == *parent && !row.is_page)
        .collect();
    below.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    for row in below {
        out.push((depth, row.text.trim_end().to_string()));
        outline_below(rows, &row.id, depth + 1, out);
    }
}

fn first_id(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix(":ID: "))
}

/// The headline has another id than its paste, in the file or in the store.
fn new_id(one: &Move, word: &str, section: &str, goal: &str, rows: &[Row]) -> Option<String> {
    let id_in = |text: &str| -> Option<String> {
        let (_, below) = text.split_once(&format!("* {word} "))?;
        first_id(below).map(String::from)
    };
    let id = id_in(section).expect("the id of the headline");
    let in_file = id_in(goal);
    let is_moved = |row: &&Row| row.text.starts_with(&format!("{word} {}", one.source));
    let in_store: Vec<&EntityUri> = rows.iter().filter(is_moved).map(|row| &row.id).collect();
    let stays = in_file.as_ref() == Some(&id) && in_store == [&EntityUri::block(&id)];
    (one.shape.ids != Ids::No && !stays).then(|| {
        format!(
            "{:?}: {word} {} was pasted with the id {id}, the file has {in_file:?}, Holon {in_store:?}",
            one.shape, one.source
        )
    })
}

/// The lines that the whole store has not exactly once, on whatever page.
fn not_once(one: &Move, rows: &[Row]) -> Vec<String> {
    let wanted = one.wanted();
    let lines = wanted
        .iter()
        .flat_map(|(_, _, outline)| outline.iter().flat_map(|(_, text)| text.lines()));
    let count = |line: &str| -> usize { rows.iter().map(|r| r.text.matches(line).count()).sum() };
    lines
        .map(|line| (line, count(line)))
        .filter(|(_, times)| *times != 1)
        .map(|(line, times)| format!("{:?}: Holon has {line:?} {times} times", one.shape))
        .collect()
}

/// What differs from the wanted pages, in the files and in the store.
async fn wrong(world: &World, moves: &[Move], sections: &[String]) -> Vec<String> {
    let rows = world.rows().await;
    let mut all = Vec::new();
    for (one, section) in moves.iter().zip(sections) {
        let goal = std::fs::read_to_string(world.file(&one.goal)).expect("the file");
        for word in one.headlines() {
            all.extend(new_id(one, word, section, &goal, &rows));
        }
        all.extend(not_once(one, &rows));
        for (page, text, outline) in one.wanted() {
            let file = as_typed(&std::fs::read_to_string(world.file(page)).expect("the file"));
            if file != text {
                all.push(format!(
                    "{:?}: the file of {page} is {file:?}, not {text:?}",
                    one.shape
                ));
            }
            let row = rows.iter().find(|row| row.is_page && row.text == page);
            let mut held = Outline::new();
            outline_below(&rows, &row.expect("the page").id, 1, &mut held);
            if held != outline {
                all.push(format!(
                    "{:?}: Holon has {page} as {held:?}, not {outline:?}",
                    one.shape
                ));
            }
        }
    }
    all
}

/// The files of the paste that Holon changed to another order or text.
fn torn_files(world: &World, moves: &[Move]) -> Vec<String> {
    let torn = |one: &Move| {
        let [_, (page, text, _)] = one.wanted();
        let file = as_typed(&std::fs::read_to_string(world.file(page)).expect("the file"));
        let shape = one.shape;
        (file != text).then(|| {
            format!("{shape:?}: before the cut the file of {page} is {file:?}, not {text:?}")
        })
    };
    moves.iter().filter_map(torn).collect()
}

/// Each headline has its id in the file.
fn ids_are_written(text: &str) -> bool {
    let headlines = text.lines().filter(|line| line.starts_with('*')).count();
    text.lines().filter(|line| line.starts_with(":ID:")).count() == headlines
}

/// Holon took the text in and wrote its ids back: each headline has an id, and
/// the store has each of these ids. A headline that waits for its cut is still
/// on its old page there. The place of a line does not count.
fn is_written_back(text: &str, rows: &[Row]) -> bool {
    let mut ids = text.lines().filter_map(|line| line.strip_prefix(":ID: "));
    ids_are_written(text) && ids.all(|id| rows.iter().any(|row| row.id == EntityUri::block(id)))
}

/// Waits until the store has each text, at most `limit`. Returns those it
/// lacks.
async fn lacks(world: &World, texts: &[String], limit: Duration) -> Vec<String> {
    let end = Instant::now() + limit;
    loop {
        let rows = world.rows().await;
        let is_there = |text: &String| rows.iter().any(|row| row.text == *text);
        let lacks: Vec<String> = texts.iter().filter(|t| !is_there(t)).cloned().collect();
        if lacks.is_empty() || Instant::now() >= end {
            return lacks;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn all_stay_whole(kind: StoreKind, order: Order) {
    let mut world = World::new(kind).await;
    let moves: Vec<Move> = shapes()
        .into_iter()
        .enumerate()
        .map(|(n, shape)| Move {
            shape,
            source: format!("source{n:02}"),
            goal: format!("goal{n:02}"),
        })
        .collect();
    let read = |page: &str| std::fs::read_to_string(world.file(page)).expect("the file");
    let write = |page: &str, text: String| std::fs::write(world.file(page), text).expect("save");
    for one in &moves {
        let (source, goal) = (&one.source, &one.goal);
        write(
            source,
            format!("* top {source}\n{}* last {source}\n", one.section().0),
        );
        write(goal, format!("* top {goal}\n* last {goal}\n"));
    }
    let pages = || moves.iter().flat_map(|one| [&one.source, &one.goal]);
    let known = || pages().all(|page| ids_are_written(&read(page)));
    let start = Instant::now();
    super::page_and_file_both_go::until_in(ALL_ARRIVE, &world, "known with all ids", known).await;
    eprintln!("KNOWN WITH ALL IDS after {:?}", start.elapsed());

    let section_of = |one: &Move| {
        let old = read(&one.source);
        let from = old.find("* moved").expect("the section");
        let to = old.find("* last").expect("the last headline");
        old[from..to].to_string()
    };
    let sections: Vec<String> = moves.iter().map(section_of).collect();
    // A new line at the end of each saved page shows that the store took it.
    let cut = |one: &Move, section: &str| {
        let rest = read(&one.source).replacen(section, "", 1);
        write(&one.source, format!("{rest}* saved {}\n", one.source));
    };
    let paste = |one: &Move, section: &str| {
        let old = read(&one.goal);
        let at = old
            .find(if one.shape.first { "* top" } else { "* last" })
            .expect("the place");
        let mut text = match one.shape.ids {
            Ids::Every => section.to_string(),
            Ids::OfHeadlines | Ids::No => one.section().0,
        };
        let of_headlines = one.shape.ids == Ids::OfHeadlines;
        for word in one.headlines().iter().filter(|_| of_headlines) {
            let headline = format!("* {word} {}\n", one.source);
            let from = section.find(&headline).expect("the headline");
            let end = ":END:\n";
            let to = from + section[from..].find(end).expect("its id") + end.len();
            text = text.replacen(&headline, &section[from..to], 1);
        }
        write(
            &one.goal,
            format!("{}{text}{}* saved {}\n", &old[..at], &old[at..], one.goal),
        );
    };
    let saved = |of: fn(&Move) -> &String| -> Vec<String> {
        moves
            .iter()
            .map(|one| format!("saved {}", of(one)))
            .collect()
    };
    let paste_all = || {
        moves
            .iter()
            .zip(&sections)
            .for_each(|(one, section)| paste(one, section))
    };
    let cut_all = || {
        moves
            .iter()
            .zip(&sections)
            .for_each(|(one, section)| cut(one, section))
    };
    let mut torn: Vec<String> = Vec::new();
    let not_in_order = match order {
        Order::AtOnce => {
            for (one, section) in moves.iter().zip(&sections) {
                cut(one, section);
                paste(one, section);
            }
            0
        }
        Order::GoalFirst => {
            paste_all();
            let late = lacks(&world, &saved(|one| &one.goal), SECOND_SAVE).await;
            eprintln!("SECOND SAVE with {} pages not yet pasted", late.len());
            cut_all();
            late.len()
        }
        Order::GoalWrittenBack => {
            paste_all();
            let start = Instant::now();
            let mut waiting: Vec<(&Move, &String)> = moves.iter().zip(&sections).collect();
            while !waiting.is_empty() {
                let rows = world.rows().await;
                waiting.retain(|(one, section)| {
                    let goal = read(&one.goal);
                    if !is_written_back(&goal, &rows) {
                        return true;
                    }
                    for word in one.headlines() {
                        let copy = new_id(one, word, section, &goal, &rows);
                        assert!(copy.is_none(), "a copy before the cut: {copy:?}");
                    }
                    torn.extend(torn_files(&world, std::slice::from_ref(*one)));
                    cut(one, section);
                    false
                });
                let goals: Vec<&String> = waiting.iter().map(|(one, _)| &one.goal).collect();
                assert!(
                    goals.is_empty() || start.elapsed() < ALL_ARRIVE,
                    "before the cut: the paste is not in Holon with its ids written back: {goals:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            eprintln!(
                "WRITTEN BACK before the cut: all {} pages, the last after {:?}",
                moves.len(),
                start.elapsed()
            );
            0
        }
        Order::SourceFirst => {
            cut_all();
            let late = lacks(&world, &saved(|one| &one.source), SECOND_SAVE).await;
            eprintln!("SECOND SAVE with {} pages not yet cut", late.len());
            paste_all();
            late.len()
        }
    };
    let start = Instant::now();
    let late = lacks(&world, &saved(|one| &one.source), ALL_ARRIVE).await;
    eprintln!("ALL CUT after {:?}", start.elapsed());
    assert!(late.is_empty(), "not cut: {late:?}");
    let start = Instant::now();
    let late = lacks(&world, &saved(|one| &one.goal), ALL_ARRIVE).await;
    eprintln!("ALL PASTED after {:?}", start.elapsed());
    assert!(late.is_empty(), "not pasted: {late:?}");
    let told = world.app.told.current();
    for time in ["after the quit", "after one more start"] {
        world.stop().await.expect("a stop");
        let mut wrong = wrong(&world, &moves, &sections).await;
        wrong.append(&mut torn);
        assert!(
            wrong.is_empty(),
            "{order:?} {kind:?}, {} wrong {time}:\n{}",
            wrong.len(),
            wrong.join("\n")
        );
        world.app = start_app(&world.root(), &world.db, &world.stored).await;
    }
    assert!(told.is_empty(), "nobody has to hear of a move: {told:?}");
    assert!(
        not_in_order * 3 <= moves.len(),
        "{order:?} {kind:?}: {not_in_order} of {} pages had no first save in Holon before the \
         second one, so they tested the same as AtOnce",
        moves.len()
    );
    world.stop().await.expect("a stop");
}

fn run(kind: StoreKind, order: Order) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(all_stay_whole(kind, order));
}

/// A fixed case, because it tests the judge and not Holon: a right store has no
/// finding, a new id and a copy on a third page have one each.
#[test]
fn a_new_id_and_a_copy_elsewhere_are_seen() {
    let one = Move {
        shape: Shape {
            ids: Ids::OfHeadlines,
            blocks: &[],
            children: false,
            second: false,
            first: false,
        },
        source: "source00".into(),
        goal: "goal00".into(),
    };
    let row = |id: &str, text: &str| Row {
        id: EntityUri::block(id),
        parent: EntityUri::block("page"),
        text: text.into(),
        is_page: false,
        sort_key: String::new(),
    };
    let section = "* moved source00\n:PROPERTIES:\n:ID: old\n:END:\nplain source00\n";
    let mut rows = vec![row("old", "moved source00\nplain source00")];
    for word in ["top", "last", "saved"] {
        rows.push(row(&format!("{word}-a"), &format!("{word} source00")));
        rows.push(row(&format!("{word}-b"), &format!("{word} goal00")));
    }
    assert_eq!(new_id(&one, "moved", section, section, &rows), None);
    assert_eq!(not_once(&one, &rows), Vec::<String>::new());

    let renamed = section.replace(":ID: old", ":ID: new");
    assert!(new_id(&one, "moved", section, &renamed, &rows).is_some());
    rows[0].id = EntityUri::block("new");
    assert!(new_id(&one, "moved", section, section, &rows).is_some());
    rows.push(row("copy", "plain source00"));
    assert_eq!(not_once(&one, &rows).len(), 1);
}

macro_rules! orders {
    ($($name:ident $order:ident),* $(,)?) => {
        mod sql {
            $(#[test] fn $name() { super::run(super::StoreKind::Sql, super::Order::$order); })*
        }
        mod loro {
            $(#[test] fn $name() { super::run(super::StoreKind::Loro, super::Order::$order); })*
        }
    };
}

orders! {
    both_files_are_saved_at_once AtOnce,
    the_file_with_the_paste_is_saved_first GoalFirst,
    the_file_with_the_paste_is_written_back_before_the_cut GoalWrittenBack,
    the_file_with_the_cut_is_saved_first SourceFirst,
}
