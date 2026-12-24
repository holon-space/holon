//! [`parse_org_lines`] gives each line of a file with its depth and the id that
//! the file writes, also when one id stands at two lines or is the page's.

use std::path::Path;

use holon_api::EntityUri;
use holon_api::block::Block;
use holon_api::link_parser::LinkTargetClassifier;
use holon_org_format::OrgLine;
use holon_org_format::parse_org_file;
use holon_org_format::parse_org_lines;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const PAGE: usize = 0;

/// A headline and the source blocks of its section.
#[derive(Debug, Clone)]
struct Drawn {
    stars: usize,
    id: Option<usize>,
    note: bool,
    sources: Vec<Option<usize>>,
}

fn drawn() -> impl Strategy<Value = Vec<Drawn>> {
    prop_oneof![Just(5usize), Just(100_000)].prop_flat_map(|ids| {
        let id = move || prop::option::weighted(0.8, PAGE..ids);
        let line = (
            1..5usize,
            id(),
            any::<bool>(),
            prop::collection::vec(id(), 0..3),
        )
            .prop_map(|(stars, id, note, sources)| Drawn {
                stars,
                id,
                note,
                sources,
            });
        prop::collection::vec(line, 0..8)
    })
}

fn name(id: usize) -> String {
    format!("i{id}")
}

fn write(lines: &[Drawn]) -> String {
    let mut text = format!("#+ID: {}\n", name(PAGE));
    for (n, line) in lines.iter().enumerate() {
        text += &format!("{} line {n}\n", "*".repeat(line.stars));
        if line.id.is_some() || line.note {
            text += ":PROPERTIES:\n";
            if let Some(id) = line.id {
                text += &format!(":ID: {}\n", name(id));
            }
            if line.note {
                text += &format!(":note: {n}\n");
            }
            text += ":END:\n";
        }
        for (m, id) in line.sources.iter().enumerate() {
            let id = id
                .map(|id| format!(" :id {}", name(id)))
                .unwrap_or_default();
            text += &format!("#+BEGIN_SRC sh{id}\nsource {n} {m}\n#+END_SRC\n");
        }
    }
    text
}

type Line = (usize, Option<String>, String, Vec<(String, String)>);

fn want(lines: &[Drawn]) -> Vec<Line> {
    let mut above: Vec<usize> = Vec::new();
    let mut want = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        above.retain(|stars| *stars < line.stars);
        above.push(line.stars);
        let note = line.note.then(|| ("note".to_string(), n.to_string()));
        want.push((
            above.len(),
            line.id.map(name),
            format!("line {n}"),
            note.into_iter().collect(),
        ));
        for (m, id) in line.sources.iter().enumerate() {
            let text = format!("source {n} {m}");
            want.push((above.len() + 1, id.map(name), text, Vec::new()));
        }
    }
    want
}

/// The block without the moment of the parse and the ids that the parse made.
fn comparable(block: &Block, made: &[String]) -> String {
    let mut block = block.clone();
    block.created_at = 0;
    block.updated_at = 0;
    let mut properties: Vec<_> = std::mem::take(&mut block.properties).into_iter().collect();
    properties.sort_by(|a, b| a.0.cmp(&b.0));
    let mut text = format!("{block:?} {properties:?}");
    for (n, id) in made.iter().enumerate() {
        text = text.replace(id, &format!("made-{n}"));
    }
    text
}

fn check(drawn: &[Drawn]) -> Result<bool, String> {
    let text = write(drawn);
    let (path, root) = (Path::new("/vault/p.org"), Path::new("/vault"));
    let no_parent = EntityUri::no_parent();
    let read = parse_org_lines(
        path,
        &text,
        &no_parent,
        root,
        &LinkTargetClassifier::default(),
    )
    .map_err(|e| format!("no lines: {e:#}\n{text}"))?;
    let got: Vec<Line> = read
        .lines
        .iter()
        .map(|line| {
            let id = line.has_id.then(|| line.block.id.id().to_string());
            let content = line.block.content.trim_end().to_string();
            (line.depth, id, content, line.drawer.clone())
        })
        .collect();
    let want = want(drawn);
    if got != want {
        return Err(format!("got {got:?}\nwant {want:?}\n{text}"));
    }

    let mut ids: Vec<String> = want.into_iter().filter_map(|line| line.1).collect();
    ids.push(name(PAGE));
    let written = ids.len();
    ids.sort();
    ids.dedup();
    let doubled = ids.len() < written;
    let file = parse_org_file(path, &text, &no_parent, root);
    let file = match (doubled, file) {
        (true, Ok(_)) => return Err(format!("parse_org_file took a doubled id\n{text}")),
        (true, Err(_)) => return Ok(true),
        (false, file) => file.map_err(|e| format!("no file: {e:#}\n{text}"))?,
    };
    let heads_without_id = |lines: &[OrgLine]| -> Vec<String> {
        lines
            .iter()
            .filter(|line| !line.has_id && line.block.content_type.is_heading())
            .map(|line| line.block.id.id().to_string())
            .collect()
    };
    let made = heads_without_id(&read.lines);
    let lines: Vec<String> = std::iter::once(&read.document)
        .chain(read.lines.iter().map(|line| &line.block))
        .map(|block| comparable(block, &made))
        .collect();
    let blocks: Vec<String> = std::iter::once(&file.document)
        .chain(&file.blocks)
        .map(|block| comparable(block, &file.headlines_needing_ids))
        .collect();
    if lines != blocks {
        return Err(format!("lines {lines:?}\nblocks {blocks:?}\n{text}"));
    }
    for (line, block) in read.lines.iter().zip(&file.blocks) {
        let drawer = file.headline_drawers.get(&block.id);
        if drawer.map_or(&[][..], Vec::as_slice) != line.drawer {
            return Err(format!("drawer {drawer:?} of {}\n{text}", block.id));
        }
    }
    Ok(false)
}

fn line(stars: usize, id: usize) -> Drawn {
    Drawn {
        stars,
        id: Some(id),
        note: true,
        sources: Vec::new(),
    }
}

/// Assures that a doubled id costs no line of the file and moves none below
/// another parent, and that all else reads as [`parse_org_file`] reads it.
#[test]
fn each_line_keeps_its_depth_and_its_written_id() {
    let fixed = [
        ("a line with the id of its page", vec![line(1, PAGE)]),
        (
            "a copy next to its original",
            vec![line(1, 1), line(2, 2), line(1, 1), line(2, 2)],
        ),
        (
            "a copy inside its original, then a child of the original",
            vec![line(1, 1), line(2, 1), line(3, 2), line(2, 3)],
        ),
    ];
    for (name, lines) in fixed {
        assert_eq!(check(&lines), Ok(true), "{name}");
    }
    let seen = std::cell::Cell::new([0usize; 2]);
    TestRunner::new(Config {
        failure_persistence: None,
        ..Config::default()
    })
    .run(&drawn(), |lines| {
        let doubled = check(&lines).map_err(TestCaseError::fail)?;
        let mut count = seen.get();
        count[usize::from(doubled)] += 1;
        seen.set(count);
        Ok(())
    })
    .unwrap_or_else(|e| panic!("{e}"));
    let [single, doubled] = seen.get();
    assert!(single > 20 && doubled > 20, "{single} {doubled}");
}
