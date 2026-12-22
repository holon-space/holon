//! Properties of the inline scanner over EVERY short string of tokens from an
//! alphabet of markup fragments. Exhaustive enumeration stands in for
//! a random generator: the space is small enough to cover in full.

use holon_api::EntityUri;
use holon_api::inline_mark::EntityRef;
use holon_api::inline_mark::InlineMark;
use holon_api::inline_mark::MarkSpan;
use holon_markdown::inline::InlineParse;
use holon_markdown::inline::scan_inline;
use holon_org_format::DrawerId;

use crate::documents::mark_name;

const TOKENS: &[&str] = &[
    "[[", "]]", "[", "]", "(", ")", "#", "*", "_", "`", "=", "~", "!", "|", "a", " ", "é", "((",
    "))", "1", ".",
];

/// Emphasis needs longer strings than the other markup before its rules meet.
const EMPHASIS_TOKENS: &[&str] = &["*", "**", "_", "a", " ", "."];

/// Inner texts of a block ref a URI cannot carry as an id.
const AUTHORED_INNERS: &[&str] = &["a b", "é", "a|b", "a%zz", "x\"y", "a{b}", "block:x"];

const MARKUP: &[char] = &['[', ']', '(', ')', '#', '*', '_', '`', '=', '~', '!', '|'];

fn every_string<'a>(tokens: &'a [&'a str], max_tokens: usize) -> impl Iterator<Item = String> + 'a {
    (0..=max_tokens).flat_map(move |len| {
        (0..tokens.len().pow(len as u32)).map(move |mut n| {
            let mut s = String::new();
            for _ in 0..len {
                s.push_str(tokens[n % tokens.len()]);
                n /= tokens.len();
            }
            s
        })
    })
}

fn every_input() -> impl Iterator<Item = String> {
    every_string(TOKENS, 4).chain(every_string(EMPHASIS_TOKENS, 7))
}

#[test]
fn marks_are_non_empty_ranges_inside_the_content() {
    for input in every_input() {
        let parsed = scan_inline(&input);
        let len = parsed.content.chars().count();
        for m in &parsed.marks {
            assert!(
                m.start < m.end && m.end <= len,
                "{input:?}: mark {}..{} outside content {:?} ({len} chars)",
                m.start,
                m.end,
                parsed.content
            );
        }
    }
}

#[test]
fn text_without_markup_is_kept_verbatim_and_unmarked() {
    for input in every_input().filter(|s| !s.contains(MARKUP)) {
        let parsed = scan_inline(&input);
        assert_eq!(parsed.content, input);
        assert!(
            parsed.marks.is_empty(),
            "{input:?}: {:?}",
            parsed.marks.len()
        );
        assert!(parsed.tags.is_empty(), "{input:?}: {:?}", parsed.tags);
    }
}

/// Text a block ref can hold that no markup rule reads: every string of up to
/// four of these between `((` and `))` either becomes a block link or stays
/// verbatim text.
const INNER_TOKENS: &[&str] = &["a", "1", "-", " ", "é", "|", "{", "\"", "%", "block:", ":"];

#[test]
fn a_block_ref_is_a_block_link_exactly_when_its_inner_is_a_block_id() {
    let statics = AUTHORED_INNERS.iter().map(|s| s.to_string());
    for inner in statics.chain(every_string(INNER_TOKENS, 4)) {
        let text = format!("(({inner}))");
        let parsed = scan_inline(&text);
        let trimmed = inner.trim();
        if trimmed.is_empty() {
            continue;
        }
        if DrawerId::parse(trimmed).is_ok() {
            assert_eq!(parsed.marks.len(), 1, "{text:?}");
            let InlineMark::Link { target, .. } = &parsed.marks[0].mark else {
                panic!("{text:?}: {:?}", parsed.marks[0].mark)
            };
            assert_eq!(
                *target,
                EntityRef::from_uri(&EntityUri::block(trimmed)),
                "{text:?}"
            );
        } else {
            assert_eq!(parsed.content, text, "an unusable id stays text");
            assert!(parsed.marks.is_empty(), "{text:?}");
        }
    }
}

/// Text, the content it must become, its marks and its tags.
type Example = (
    &'static str,
    &'static str,
    &'static [(usize, usize, &'static str)],
    &'static [&'static str],
);

const EXAMPLES: &[Example] = &[
    ("snake_case_name", "snake_case_name", &[], &[]),
    ("a_b_", "a_b_", &[], &[]),
    ("2 * 3 * 4", "2 * 3 * 4", &[], &[]),
    ("2*3*4", "234", &[(1, 2, "italic")], &[]),
    ("**[[L]]**", "L", &[(0, 1, "bold"), (0, 1, "link:L")], &[]),
    ("*#tag*", "#tag", &[(0, 4, "italic")], &["tag"]),
    ("***a***", "a", &[(0, 1, "bold"), (0, 1, "italic")], &[]),
    ("*a", "*a", &[], &[]),
    ("**", "**", &[], &[]),
    ("`*a*`", "*a*", &[(0, 3, "code")], &[]),
    ("`` a`b ``", " a`b ", &[(0, 5, "code")], &[]),
    ("`` a`", "`` a`", &[], &[]),
    (
        "~~a *b*~~",
        "a b",
        &[(0, 3, "strike"), (2, 3, "italic")],
        &[],
    ),
    ("==a==", "a", &[(0, 1, "underline")], &[]),
    ("a == b == c", "a == b == c", &[], &[]),
    ("~a~ ~~~b~~~", "~a~ ~~~b~~~", &[], &[]),
    (
        "\\*a* \\[[b]] \\#c \\`d`",
        "\\*a* \\[[b]] \\#c \\`d`",
        &[],
        &[],
    ),
    ("[](https://x)", "[](https://x)", &[], &[]),
    ("[a]()", "[a]()", &[], &[]),
    ("[[]]", "[[]]", &[], &[]),
    ("[[a|]]", "[[a|]]", &[], &[]),
    ("[[#H]]", "[[#H]]", &[], &[]),
    ("![alt](i.png)", "![alt](i.png)", &[], &[]),
    ("a ![[b*c*]] d", "a ![[b*c*]] d", &[], &[]),
    (
        "[[Page#Heading]]",
        "Page#Heading",
        &[(0, 12, "link:Page")],
        &[],
    ),
    ("[[a|b]]", "b", &[(0, 1, "link:a")], &[]),
    ("[[a#h|b]]", "b", &[(0, 1, "link:a")], &[]),
    ("[t](My%20Note.md)", "t", &[(0, 1, "link:My Note")], &[]),
    ("[t](caf%C3%A9.org)", "t", &[(0, 1, "link:café")], &[]),
    ("[t](a%zz.md)", "t", &[(0, 1, "link:a%zz")], &[]),
    ("[t](a%C3%20%)", "t", &[(0, 1, "link:a%C3 %")], &[]),
    ("[t](a.md.md)", "t", &[(0, 1, "link:a.md")], &[]),
    (
        "[t](https://x/a%20b)",
        "t",
        &[(0, 1, "link:https://x/a%20b")],
        &[],
    ),
    (
        "[t](app://x/a%20b)",
        "t",
        &[(0, 1, "link:app://x/a%20b")],
        &[],
    ),
    ("*a\n```\n*b*\n```\nc*", "*a\n```\n*b*\n```\nc*", &[], &[]),
    (
        "*a*\n~~~\n*b*\n~~~\n*c*",
        "a\n~~~\n*b*\n~~~\nc",
        &[(0, 1, "italic"), (14, 15, "italic")],
        &[],
    ),
];

fn marks_of(parsed: &InlineParse) -> Vec<(usize, usize, String)> {
    let marks = parsed.marks.iter();
    let mut marks: Vec<_> = marks
        .map(|m| (m.start, m.end, mark_name(&m.mark)))
        .collect();
    marks.sort();
    marks
}

/// Every example is checked, so a red run names every red one.
#[test]
fn authored_inline_text_becomes_its_marks_and_nothing_is_lost() {
    let mut red = 0;
    for (text, content, marks, tags) in EXAMPLES {
        let parsed = scan_inline(text);
        let is = (
            parsed.content.as_str(),
            marks_of(&parsed),
            parsed.tags.clone(),
        );
        let marks = marks.iter().map(|(a, b, name)| (*a, *b, name.to_string()));
        let should = (
            *content,
            marks.collect::<Vec<_>>(),
            tags.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        );
        if is != should {
            println!("RED {text:?}\n  {is:?}\n  wanted {should:?}");
            red += 1;
        }
    }
    assert_eq!(red, 0, "of {} examples", EXAMPLES.len());
}

/// The examples of CommonMark 0.31.2, section 6.2 (spec.commonmark.org), that
/// hold emphasis and code only. The backslash of an escape stays, unlike there.
#[rustfmt::skip]
const COMMONMARK: &[(&str, &str)] = &[
    ("*foo bar*", "<em>foo bar</em>"),
    ("a * foo bar*", "a * foo bar*"),
    ("a*\"foo\"*", "a*\"foo\"*"),
    ("* a *", "* a *"),
    ("foo*bar*", "foo<em>bar</em>"),
    ("5*6*78", "5<em>6</em>78"),
    ("_foo bar_", "<em>foo bar</em>"),
    ("_ foo bar_", "_ foo bar_"),
    ("a_\"foo\"_", "a_\"foo\"_"),
    ("foo_bar_", "foo_bar_"),
    ("5_6_78", "5_6_78"),
    ("пристаням_стремятся_", "пристаням_стремятся_"),
    ("aa_\"bb\"_cc", "aa_\"bb\"_cc"),
    ("foo-_(bar)_", "foo-<em>(bar)</em>"),
    ("_foo*", "_foo*"),
    ("*foo bar *", "*foo bar *"),
    ("*foo bar\n*", "*foo bar\n*"),
    ("*(*foo)", "*(*foo)"),
    ("*(*foo*)*", "<em>(<em>foo</em>)</em>"),
    ("*foo*bar", "<em>foo</em>bar"),
    ("_foo bar _", "_foo bar _"),
    ("_(_foo)", "_(_foo)"),
    ("_(_foo_)_", "<em>(<em>foo</em>)</em>"),
    ("_foo_bar", "_foo_bar"),
    ("_пристаням_стремятся", "_пристаням_стремятся"),
    ("_foo_bar_baz_", "<em>foo_bar_baz</em>"),
    ("_(bar)_.", "<em>(bar)</em>."),
    ("**foo bar**", "<strong>foo bar</strong>"),
    ("** foo bar**", "** foo bar**"),
    ("a**\"foo\"**", "a**\"foo\"**"),
    ("foo**bar**", "foo<strong>bar</strong>"),
    ("__foo bar__", "<strong>foo bar</strong>"),
    ("__ foo bar__", "__ foo bar__"),
    ("__\nfoo bar__", "__\nfoo bar__"),
    ("a__\"foo\"__", "a__\"foo\"__"),
    ("foo__bar__", "foo__bar__"),
    ("5__6__78", "5__6__78"),
    ("пристаням__стремятся__", "пристаням__стремятся__"),
    ("__foo, __bar__, baz__", "<strong>foo, <strong>bar</strong>, baz</strong>"),
    ("foo-__(bar)__", "foo-<strong>(bar)</strong>"),
    ("**foo bar **", "**foo bar **"),
    ("**(**foo)", "**(**foo)"),
    ("*(**foo**)*", "<em>(<strong>foo</strong>)</em>"),
    ("**Gomphocarpus (*Gomphocarpus physocarpus*, syn.\n*Asclepias physocarpa*)**", "<strong>Gomphocarpus (<em>Gomphocarpus physocarpus</em>, syn.\n<em>Asclepias physocarpa</em>)</strong>"),
    ("**foo \"*bar*\" foo**", "<strong>foo \"<em>bar</em>\" foo</strong>"),
    ("**foo**bar", "<strong>foo</strong>bar"),
    ("__foo bar __", "__foo bar __"),
    ("__(__foo)", "__(__foo)"),
    ("_(__foo__)_", "<em>(<strong>foo</strong>)</em>"),
    ("__foo__bar", "__foo__bar"),
    ("__пристаням__стремятся", "__пристаням__стремятся"),
    ("__foo__bar__baz__", "<strong>foo__bar__baz</strong>"),
    ("__(bar)__.", "<strong>(bar)</strong>."),
    ("*foo\nbar*", "<em>foo\nbar</em>"),
    ("_foo __bar__ baz_", "<em>foo <strong>bar</strong> baz</em>"),
    ("_foo _bar_ baz_", "<em>foo <em>bar</em> baz</em>"),
    ("__foo_ bar_", "<em><em>foo</em> bar</em>"),
    ("*foo *bar**", "<em>foo <em>bar</em></em>"),
    ("*foo **bar** baz*", "<em>foo <strong>bar</strong> baz</em>"),
    ("*foo**bar**baz*", "<em>foo<strong>bar</strong>baz</em>"),
    ("*foo**bar*", "<em>foo**bar</em>"),
    ("***foo** bar*", "<em><strong>foo</strong> bar</em>"),
    ("*foo **bar***", "<em>foo <strong>bar</strong></em>"),
    ("*foo**bar***", "<em>foo<strong>bar</strong></em>"),
    ("foo***bar***baz", "foo<em><strong>bar</strong></em>baz"),
    ("foo******bar*********baz", "foo<strong><strong><strong>bar</strong></strong></strong>***baz"),
    ("*foo **bar *baz* bim** bop*", "<em>foo <strong>bar <em>baz</em> bim</strong> bop</em>"),
    ("** is not an empty emphasis", "** is not an empty emphasis"),
    ("**** is not an empty strong emphasis", "**** is not an empty strong emphasis"),
    ("**foo\nbar**", "<strong>foo\nbar</strong>"),
    ("__foo _bar_ baz__", "<strong>foo <em>bar</em> baz</strong>"),
    ("__foo __bar__ baz__", "<strong>foo <strong>bar</strong> baz</strong>"),
    ("____foo__ bar__", "<strong><strong>foo</strong> bar</strong>"),
    ("**foo **bar****", "<strong>foo <strong>bar</strong></strong>"),
    ("**foo *bar* baz**", "<strong>foo <em>bar</em> baz</strong>"),
    ("**foo*bar*baz**", "<strong>foo<em>bar</em>baz</strong>"),
    ("***foo* bar**", "<strong><em>foo</em> bar</strong>"),
    ("**foo *bar***", "<strong>foo <em>bar</em></strong>"),
    ("**foo *bar **baz**\nbim* bop**", "<strong>foo <em>bar <strong>baz</strong>\nbim</em> bop</strong>"),
    ("__ is not an empty emphasis", "__ is not an empty emphasis"),
    ("____ is not an empty strong emphasis", "____ is not an empty strong emphasis"),
    ("foo ***", "foo ***"),
    ("foo *\\**", "foo <em>\\*</em>"),
    ("foo *_*", "foo <em>_</em>"),
    ("foo *****", "foo *****"),
    ("foo **\\***", "foo <strong>\\*</strong>"),
    ("foo **_**", "foo <strong>_</strong>"),
    ("**foo*", "*<em>foo</em>"),
    ("*foo**", "<em>foo</em>*"),
    ("***foo**", "*<strong>foo</strong>"),
    ("****foo*", "***<em>foo</em>"),
    ("**foo***", "<strong>foo</strong>*"),
    ("*foo****", "<em>foo</em>***"),
    ("foo ___", "foo ___"),
    ("foo _\\__", "foo <em>\\_</em>"),
    ("foo _*_", "foo <em>*</em>"),
    ("foo _____", "foo _____"),
    ("foo __\\___", "foo <strong>\\_</strong>"),
    ("foo __*__", "foo <strong>*</strong>"),
    ("__foo_", "_<em>foo</em>"),
    ("_foo__", "<em>foo</em>_"),
    ("___foo__", "_<strong>foo</strong>"),
    ("____foo_", "___<em>foo</em>"),
    ("__foo___", "<strong>foo</strong>_"),
    ("_foo____", "<em>foo</em>___"),
    ("**foo**", "<strong>foo</strong>"),
    ("*_foo_*", "<em><em>foo</em></em>"),
    ("__foo__", "<strong>foo</strong>"),
    ("_*foo*_", "<em><em>foo</em></em>"),
    ("****foo****", "<strong><strong>foo</strong></strong>"),
    ("____foo____", "<strong><strong>foo</strong></strong>"),
    ("******foo******", "<strong><strong><strong>foo</strong></strong></strong>"),
    ("***foo***", "<em><strong>foo</strong></em>"),
    ("_____foo_____", "<em><strong><strong>foo</strong></strong></em>"),
    ("*foo _bar* baz_", "<em>foo _bar</em> baz_"),
    ("*foo __bar *baz bim__ bam*", "<em>foo <strong>bar *baz bim</strong> bam</em>"),
    ("**foo **bar baz**", "**foo <strong>bar baz</strong>"),
    ("*foo *bar baz*", "*foo <em>bar baz</em>"),
    ("*a `*`*", "<em>a <code>*</code></em>"),
    ("_a `_`_", "<em>a <code>_</code></em>"),
];

/// Text and marks of the HTML of one example.
fn from_html(html: &str) -> (String, Vec<(usize, usize, String)>) {
    let (mut content, mut open, mut marks) = (String::new(), Vec::new(), Vec::new());
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        let at = content.chars().count();
        if c != '<' {
            content.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        let end = rest.find('>').expect("a tag has an end");
        match &rest[1..end] {
            "em" => open.push((at, "italic")),
            "strong" => open.push((at, "bold")),
            "code" => open.push((at, "code")),
            _ => {
                let (start, name) = open.pop().expect("the tag is open");
                marks.push((start, at, name.to_string()));
            }
        }
        rest = &rest[end + 1..];
    }
    marks.sort();
    (content, marks)
}

/// This is the test that emphasis is found at all; the enumeration below only
/// says that what is found is right.
#[test]
fn emphasis_is_the_one_of_commonmark() {
    let mut red = 0;
    for (text, html) in COMMONMARK {
        let parsed = scan_inline(text);
        let is = (parsed.content.clone(), marks_of(&parsed));
        if is != from_html(html) {
            println!("RED {text:?}\n  {is:?}\n  wanted {html:?}");
            red += 1;
        }
    }
    assert_eq!(red, 0, "of {} examples", COMMONMARK.len());
}

/// Explains a source text by its content and marks: each character is in the
/// content, or belongs to a delimiter of a mark at the place where the mark
/// starts or ends.
struct Explained<'a> {
    source: Vec<char>,
    content: Vec<char>,
    marks: &'a [MarkSpan],
}

impl Explained<'_> {
    fn source_has(&self, at: usize, text: &str) -> bool {
        text.chars()
            .enumerate()
            .all(|(n, c)| self.source.get(at + n) == Some(&c))
    }

    /// Whether the run of `delimiter` around `at` may start or end emphasis, by
    /// the characters beside it.
    fn flanks(&self, at: usize, delimiter: &str, starts: bool) -> bool {
        let c = delimiter.chars().next().expect("a delimiter");
        let run = |n: &usize| self.source.get(*n) == Some(&c);
        let first = (0..at).rev().take_while(run).last().unwrap_or(at);
        let end = (at..).find(|n| !run(n)).expect("the source ends");
        if matches!(c, '~' | '=') && end - first != 2 {
            return false;
        }
        let before = first.checked_sub(1).map(|n| self.source[n]);
        let after = self.source.get(end).copied();
        let space = |c: Option<char>| c.is_none_or(char::is_whitespace);
        let punctuation = |c: Option<char>| !space(c) && !c.is_some_and(char::is_alphanumeric);
        let beside =
            |near, far| !space(near) && (!punctuation(near) || space(far) || punctuation(far));
        let (left, right) = (beside(after, before), beside(before, after));
        match (starts, c == '_') {
            (true, false) => left,
            (false, false) => right,
            (true, true) => left && (!right || punctuation(before)),
            (false, true) => right && (!left || punctuation(after)),
        }
    }

    /// Where the source goes on after the whole of `mark`, if it is a link or
    /// a code span that is written at `at`.
    fn after_whole(&self, at: usize, mark: &MarkSpan) -> Option<usize> {
        let rest: String = self.source[at..].iter().collect();
        let shown: String = self.content[mark.start..mark.end].iter().collect();
        let end = |text: &str| Some(at + text.chars().count());
        let name = mark_name(&mark.mark);
        if name == "code" {
            let ticks: String = rest.chars().take_while(|c| *c == '`').collect();
            let inner = rest[ticks.len()..].strip_prefix(&shown)?;
            let closer = inner.chars().take_while(|c| *c == '`').count();
            return (!ticks.is_empty() && closer == ticks.len() && !shown.ends_with('`'))
                .then(|| at + 2 * ticks.len() + shown.chars().count());
        }
        let target = name.strip_prefix("link:")?;
        let InlineMark::Link { label, .. } = &mark.mark else {
            return None;
        };
        if *label != shown {
            return None;
        }
        if rest.starts_with("((") {
            let inner = shown.strip_prefix("((")?.strip_suffix("))")?;
            let is_block = target == EntityUri::block(inner.trim()).as_str();
            return (is_block && rest.starts_with(&shown)).then(|| end(&shown))?;
        }
        if let Some(inner) = rest.strip_prefix("[[") {
            let inner = &inner[..inner.find("]]")?];
            let (page, text) = inner.split_once('|').unwrap_or((inner, inner));
            // The heading of a link with an alias is the one text that is in
            // no field: a link target has no place for it.
            let page = page.split('#').next()?;
            return (page.trim() == target && text.trim() == shown)
                .then(|| end(&format!("[[{inner}]]")))?;
        }
        let whole = format!("[{shown}](");
        let url = rest.strip_prefix(&whole)?;
        let url = &url[..url.find(')')?];
        (url.trim() == target).then(|| end(&format!("{whole}{url})")))?
    }

    /// `open` holds the end and the delimiter of each open emphasis, `unused`
    /// the marks that have not started.
    fn holds(
        &self,
        s: usize,
        c: usize,
        open: &mut Vec<(usize, &'static str)>,
        unused: &[&MarkSpan],
    ) -> bool {
        if s == self.source.len() && c == self.content.len() {
            return open.is_empty() && unused.is_empty();
        }
        if let Some((end, delimiter)) = open.last().copied() {
            if end == c && self.source_has(s, delimiter) && self.flanks(s, delimiter, false) {
                open.pop();
                if self.holds(s + delimiter.len(), c, open, unused) {
                    return true;
                }
                open.push((end, delimiter));
            }
        }
        for (n, mark) in unused.iter().enumerate().filter(|(_, m)| m.start == c) {
            let others = [&unused[..n], &unused[n + 1..]].concat();
            let delimiters: &[&'static str] = match mark.mark {
                InlineMark::Bold => &["**", "__"],
                InlineMark::Italic => &["*", "_"],
                InlineMark::Strike => &["~~"],
                InlineMark::Underline => &["=="],
                _ => {
                    let after = self.after_whole(s, mark);
                    if after.is_some_and(|after| self.holds(after, mark.end, open, &others)) {
                        return true;
                    }
                    continue;
                }
            };
            for delimiter in delimiters {
                if self.source_has(s, delimiter) && self.flanks(s, delimiter, true) {
                    let depth = open.len();
                    open.push((mark.end, delimiter));
                    if self.holds(s + delimiter.len(), c, open, &others) {
                        return true;
                    }
                    open.truncate(depth);
                }
            }
        }
        let same = c < self.content.len() && self.source.get(s) == Some(&self.content[c]);
        same && open.iter().all(|(end, _)| *end > c)
            && unused.iter().all(|m| m.start > c)
            && self.holds(s + 1, c + 1, open, unused)
    }
}

#[test]
fn every_character_is_in_the_content_or_in_a_delimiter_of_a_mark() {
    let mut red = 0;
    let mut checked = 0;
    for input in every_input() {
        checked += 1;
        let parsed = scan_inline(&input);
        let explained = Explained {
            source: input.chars().collect(),
            content: parsed.content.chars().collect(),
            marks: &parsed.marks,
        };
        let unused: Vec<&MarkSpan> = explained.marks.iter().collect();
        if !explained.holds(0, 0, &mut Vec::new(), &unused) {
            if red < 20 {
                println!(
                    "RED {input:?}: {:?} {:?}",
                    parsed.content,
                    marks_of(&parsed)
                );
            }
            red += 1;
        }
        for tag in &parsed.tags {
            let shown = parsed.content.contains(&format!("#{tag}"))
                || parsed.content.contains("#[[") && parsed.content.contains(tag.as_str());
            assert!(shown, "{input:?}: the tag {tag:?} is not in the text");
        }
    }
    println!("{checked} strings");
    assert_eq!(red, 0, "strings with text that no mark explains");
}
