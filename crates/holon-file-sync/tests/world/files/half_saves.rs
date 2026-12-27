//! A program saves a page in place in parts. While the last lines are missing,
//! nobody can say if the person deleted them.
//!
//! All cases, not drawn ones: each place where a text of this size can be cut.

use super::*;

const PAGE: &str = "b.outline";

fn start(org: bool) -> (Files, u64, String, Outline) {
    let mut files = Files::new(org, &[0]);
    files.start();
    files.rest().expect("the two sides meet");
    let inode = files.disk.inode_of(PAGE).unwrap();
    let old = files.disk.text(PAGE).unwrap().to_string();
    let lines = files.outline(PAGE).unwrap();
    assert!(lines.lines.len() > 2, "{old}");
    (files, inode, old, lines)
}

fn write(files: &mut Files, inode: u64, text: &str) {
    assert!(files.disk.write_inode(inode, text));
    files.touched.push(path(PAGE));
}

fn write_all(files: &mut Files, inode: u64, text: &str, before: &View) {
    write(files, inode, text);
    files.ledger.did(Side::Outside, before, &files.files_view());
}

fn deleted(files: &Files, page: &Outline) -> Vec<String> {
    let ids = page.lines.iter().map(|line| line.id.clone().unwrap());
    ids.filter(|id| files.store.mem.deleted.contains_key(&EntityUri::block(id)))
        .collect()
}

/// `None` when nothing is deleted in this time.
fn first_deletion(files: &mut Files, page: &Outline, ms: u64) -> Option<(u64, Vec<String>)> {
    (1..=ms / 10).find_map(|n| {
        files.pass(Duration::from_millis(10));
        let gone = deleted(files, page);
        (!gone.is_empty()).then_some((n * 10, gone))
    })
}

#[test]
fn a_save_in_two_parts_deletes_no_line() {
    let (mut wrong, mut cuts) = (Vec::new(), 0);
    for org in [false, true] {
        for moved in [false, true] {
            let (first, _, old, page) = start(org);
            let word = first.ledger.next_word();
            let mut new = page.clone();
            if moved {
                let line = new.lines.remove(1);
                new.lines.insert(0, OutlineLine { depth: 0, ..line });
            } else {
                new.lines[0].text.push_str(&format!(" {word}"));
            }
            let whole = text_with(&old, &new);
            for at in (1..whole.len()).filter(|at| whole.is_char_boundary(*at)) {
                let (mut files, inode, ..) = start(org);
                if !moved {
                    assert_eq!(files.ledger.new_word(), word);
                }
                let before = files.files_view();
                write(&mut files, inode, &whole[..at]);
                let mut gone = first_deletion(&mut files, &page, 300);
                // What came about the first part was true then. A notice that
                // stays after the whole text is red at the rest.
                files.without_reason.clear();
                write_all(&mut files, inode, &whole, &before);
                gone = gone.or(first_deletion(&mut files, &page, 300));
                if let Err(e) = files.rest() {
                    if wrong.is_empty() {
                        println!("{}", files.trace.join("\n"));
                    }
                    wrong.push(format!("org {org}, moved {moved}, cut at {at}: {e:?}"));
                }
                if let Some(gone) = gone {
                    wrong.push(format!("org {org}, moved {moved}, cut at {at}: {gone:?}"));
                }
                cuts += 1;
            }
        }
    }
    assert!(cuts > 100, "{cuts}");
    assert!(
        wrong.is_empty(),
        "{} of {cuts}:\n{}",
        wrong.len(),
        wrong[..wrong.len().min(12)].join("\n")
    );
}

#[test]
fn a_deletion_of_the_last_lines_comes_after_one_second_without_a_new_save() {
    for org in [false, true] {
        for last in [true, false] {
            let (mut files, inode, old, page) = start(org);
            let mut new = page.clone();
            // The last line has no line below it, and `leaf` neither.
            let leaf =
                (0..new.lines.len() - 1).find(|&n| new.lines[n + 1].depth <= new.lines[n].depth);
            let at = if last {
                new.lines.len() - 1
            } else {
                leaf.expect("a leaf")
            };
            let id = new.lines.remove(at).id.unwrap();
            let before = files.files_view();
            write_all(&mut files, inode, &text_with(&old, &new), &before);
            let gone = first_deletion(&mut files, &page, 3_000);
            let (ms, gone) = gone.unwrap_or_else(|| panic!("org {org}, last {last}: it stays"));
            assert_eq!(gone, [id], "org {org}, last {last}");
            let right = if last { 1_000..=1_500 } else { 0..=500 };
            assert!(right.contains(&ms), "org {org}, last {last}: {ms} ms");
            files.rest().expect("the two sides meet");
        }
    }
}

#[test]
fn a_program_that_writes_again_and_again_holds_the_deletion_for_five_seconds() {
    for org in [false, true] {
        let (mut files, inode, old, page) = start(org);
        let mut new = page.clone();
        new.lines.pop();
        let mut at = None;
        for n in 0..30 {
            new.lines[0].text = format!("w{}", 900 + n);
            write(&mut files, inode, &text_with(&old, &new));
            if let Some((ms, _)) = first_deletion(&mut files, &page, 300) {
                at = Some(n * 300 + ms);
                break;
            }
        }
        let at = at.unwrap_or_else(|| panic!("org {org}: no deletion in 9 s"));
        assert!((4_500..=6_000).contains(&at), "org {org}: {at} ms");
    }
}

// Example, not a PBT: the two rows are the whole input, a file that shows its
// old lines or none of them.
#[test]
fn another_page_in_a_file_waits_one_second_only_without_a_line_of_the_last_sync() {
    for org in [false, true] {
        for shows_old_lines in [true, false] {
            let (mut files, inode, old, page) = start(org);
            let mut new = page.clone();
            new.page = Some("p9".into());
            if !shows_old_lines {
                new.lines.truncate(1);
                new.lines[0].id = Some("l90".into());
            }
            write(&mut files, inode, &text_with(&old, &new));
            let came = (1..=300).find(|_| {
                files.pass(Duration::from_millis(10));
                files.store_view().contains_key("p9")
            });
            let ms = 10 * came.unwrap_or_else(|| panic!("org {org}, {shows_old_lines}: no page"));
            let right = if shows_old_lines {
                0..=500
            } else {
                1_000..=1_500
            };
            assert!(right.contains(&ms), "org {org}, {shows_old_lines}: {ms} ms");
        }
    }
}
