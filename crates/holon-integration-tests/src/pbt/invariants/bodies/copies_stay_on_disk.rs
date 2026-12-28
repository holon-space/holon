//! `inv-copies-stay-on-disk` — a heading and its pasted copy both stay on disk.
//!
//! @pbt oracle model-equivalence — for every pair the model has, the headline
//!   of the original has the model's text and marks, and the file of the copy
//!   holds the copy under its own id with the model's text and marks and not
//!   the id of the original
//! @pbt covers move-block-between-files — both headings of a paste, with later
//!   edits and deletions of either
//! @pbt slips-if-removed an id that stands in two files, or a copy that a
//!   later write-back drops

use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::SutEditorSaves;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvCopiesStayOnDisk;

impl InvCopiesStayOnDisk {
    pub const ID: InvariantId = InvariantId("inv-copies-stay-on-disk");
}

/// Whether the headline of `section` has the words and marks of the title of
/// `block`. The org writer only says how the title is spelled; the reader must
/// get the model's words and marks back from that spelling, so a writer that
/// loses one is red.
fn headline_shows(section: &str, block: &holon_api::Block) -> bool {
    use holon_orgmode::inline_marks::expected_reparse;
    use holon_orgmode::inline_marks::extract_inline_marks;
    use holon_orgmode::inline_marks::split_block_marks;
    use holon_orgmode::models::RenderFidelity;

    let (written, fidelity) = holon_orgmode::models::render_block_content_checked(block);
    let spelled = first_line(&written).trim_end_matches([' ', '\t']);
    let headline = first_line(section);
    let on_disk = headline.match_indices(spelled).any(|(at, _)| {
        headline[..at].ends_with(char::is_whitespace)
            && headline[at + spelled.len()..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
    });

    let title = first_line(&block.content);
    let marks = match block.content.split_once('\n') {
        Some(_) => {
            split_block_marks(&block.content, block.marks.as_deref().unwrap_or_default()).title
        }
        None => block.marks.clone().unwrap_or_default(),
    };
    let (words, read) = extract_inline_marks(spelled);
    let words_stay = words.trim() == expected_reparse(title, &marks).trim();
    // A link that org adopts moves the letters, and a spelling that the writer
    // reports as degraded has fewer marks.
    let marks_are_due = words.trim_end() == title.trim_end() && fidelity == RenderFidelity::Exact;
    let marks_stay = title.chars().enumerate().all(|(at, letter)| {
        letter.is_whitespace()
            || marks
                .iter()
                .filter(|m| (m.start..m.end).contains(&at))
                .all(|m| {
                    read.iter().any(|r| {
                        (r.start..r.end).contains(&at)
                            && std::mem::discriminant(&r.mark) == std::mem::discriminant(&m.mark)
                    })
                })
    });
    on_disk && words_stay && (marks_stay || !marks_are_due)
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvCopiesStayOnDisk
where
    R: RefCopies,
    S: SutEditorSaves,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &R, sut: &S) -> InvariantResult {
        use holon_orgmode::subtree::cut_subtree;

        let mut failures = Vec::new();
        for pair in reference.model_copies() {
            let target = sut.on_disk(&pair.copy_doc).await.unwrap_or_default();
            let mut lines = vec![(
                &pair.copy_file,
                target.clone(),
                &pair.copy_bare,
                &pair.copy_line,
            )];
            if let Some((file, doc, line)) = &pair.source {
                let source = sut.on_disk(doc).await.unwrap_or_default();
                lines.push((file, source, &pair.block_bare, line));
            }
            for (file, disk, bare, block) in lines {
                match cut_subtree(&disk, bare) {
                    Some((_, section)) if headline_shows(&section, block) => {}
                    found => failures.push(format!(
                        "{file} does not hold {bare} with the text {:?} and the marks {:?}: \
                         {found:?}",
                        block.content, block.marks
                    )),
                }
            }
            let original_is_there = pair
                .source
                .as_ref()
                .is_some_and(|(_, doc, _)| *doc == pair.copy_doc);
            if !original_is_there && cut_subtree(&target, &pair.block_bare).is_some() {
                failures.push(format!(
                    "{} still has the id {} of the original",
                    pair.copy_file, pair.block_bare
                ));
            }
        }
        if failures.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(failures.join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use holon_api::Block;
    use holon_api::EntityUri;
    use holon_api::InlineMark;
    use holon_api::MarkSpan;
    use holon_pbt_core::capabilities::ModelCopy;
    use holon_pbt_core::capabilities::WriteHeld;
    use proptest::prelude::*;

    use super::*;

    /// The original and its copy.
    struct Model(Block, Block);

    impl RefCopies for Model {
        fn model_copies(&self) -> Vec<ModelCopy> {
            vec![ModelCopy {
                block_bare: "original".into(),
                source: Some(("a.org".into(), EntityUri::block("a"), self.0.clone())),
                copy_bare: "copy".into(),
                copy_line: self.1.clone(),
                copy_doc: EntityUri::block("b"),
                copy_file: "b.org".into(),
            }]
        }
        fn write_held(&self) -> WriteHeld {
            WriteHeld::default()
        }
        fn crash_restore_copies(&self) -> BTreeMap<String, Vec<Vec<String>>> {
            BTreeMap::new()
        }
    }

    struct Files(BTreeMap<EntityUri, String>);

    #[async_trait::async_trait(?Send)]
    impl SutEditorSaves for Files {
        async fn on_disk(&self, doc: &EntityUri) -> Option<String> {
            self.0.get(doc).cloned()
        }
        async fn conflict_copies(&self) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Wrong {
        Nothing,
        /// The last word has one letter more.
        Word,
        MarksLost,
        MarksAdded,
        LineMissing,
        FileMissing,
    }

    fn line(id: &str, head: &str, title: &str, tail: &str, below: &str) -> String {
        format!("{head} {title}{tail}\n:PROPERTIES:\n:ID: {id}\n:END:\n{below}")
    }

    fn check(model: &Model, files: Files) -> InvariantResult {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(InvCopiesStayOnDisk.check(model, &files))
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

        /// The files are spelled here by hand. The body of each heading holds
        /// the right title too, which must not stand in for its headline.
        #[test]
        fn a_line_is_on_disk_only_with_its_words_and_its_marks(
            first in "[a-z]{1,6}",
            last in "[a-z]{1,6}",
            bold in any::<bool>(),
            italic in any::<bool>(),
            head in prop_oneof![Just("*"), Just("**"), Just("* TODO"), Just("*** [#A]")],
            tail in prop_oneof![Just(""), Just(" :tag:"), Just(" ")],
            wrong in prop_oneof![
                Just(Wrong::Nothing), Just(Wrong::Word), Just(Wrong::MarksLost),
                Just(Wrong::MarksAdded), Just(Wrong::LineMissing), Just(Wrong::FileMissing),
            ],
            in_the_copy in any::<bool>(),
        ) {
            prop_assume!(wrong != Wrong::MarksLost || bold || italic);
            prop_assume!(wrong != Wrong::MarksAdded || !(bold && italic));
            let spell = |last: &str, bold: bool, italic: bool| {
                let first = if bold { format!("*{first}*") } else { first.clone() };
                let last = if italic { format!("/{last}/") } else { last.to_string() };
                format!("{first} {last}")
            };
            let split = first.len() + 1;
            let mut marks = Vec::new();
            if bold {
                marks.push(MarkSpan::new(0, first.len(), InlineMark::Bold));
            }
            if italic {
                marks.push(MarkSpan::new(split, split + last.len(), InlineMark::Italic));
            }
            let block = |id: &str| Block {
                marks: (!marks.is_empty()).then(|| marks.clone()),
                ..Block::new_text(
                    EntityUri::block(id),
                    EntityUri::block("page"),
                    format!("{first} {last}"),
                )
            };
            let model = Model(block("original"), block("copy"));

            let right = spell(&last, bold, italic);
            let below = format!("{right}\n");
            let longer = format!("{last}x");
            let bad = match wrong {
                Wrong::Nothing => Some(line("ID", head, &right, tail, &below)),
                Wrong::Word => Some(line("ID", head, &spell(&longer, bold, italic), tail, &below)),
                Wrong::MarksLost => Some(line("ID", head, &spell(&last, false, false), tail, &below)),
                Wrong::MarksAdded => Some(line("ID", head, &spell(&last, true, true), tail, &below)),
                Wrong::LineMissing => Some(line("other", head, &right, tail, &below)),
                Wrong::FileMissing => None,
            };
            let mut files = BTreeMap::new();
            for (doc, id, is_bad) in [("a", "original", !in_the_copy), ("b", "copy", in_the_copy)] {
                let text = if is_bad {
                    bad.as_ref().map(|text| text.replace(":ID: ID", &format!(":ID: {id}")))
                } else {
                    Some(line(id, head, &right, tail, &below))
                };
                if let Some(text) = text {
                    files.insert(EntityUri::block(doc), text);
                }
            }
            let shown = format!("{files:?}");
            let ok = matches!(check(&model, Files(files)), InvariantResult::Ok);
            prop_assert_eq!(ok, wrong == Wrong::Nothing, "{:?}: {}", wrong, shown);
        }
    }
}
