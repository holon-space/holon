//! Holon stamps each line of a shared page with the id of the share. The stamp
//! is derived, so no file has it.

/// The text of the page in Holon as its file has to be: without the line of
/// this share in each drawer, and without a drawer that is empty then.
pub(super) fn without_share_mark(in_holon: &str, share: &str) -> String {
    let mark = format!(":shared-tree-id: {share}\n");
    let mut text = String::new();
    let mut drawer: Option<Vec<&str>> = None;
    for line in in_holon.split_inclusive('\n') {
        match (&mut drawer, line) {
            (None, ":PROPERTIES:\n") => drawer = Some(vec![line]),
            (None, _) => text.push_str(line),
            (Some(lines), _) => {
                lines.push(line);
                if line.trim_end() == ":END:" {
                    let mut lines = drawer.take().expect("an open drawer");
                    if let Some(at) = lines.iter().position(|line| *line == mark) {
                        lines.remove(at);
                        if lines.len() == 2 {
                            lines.clear();
                        }
                    }
                    text.push_str(&lines.concat());
                }
            }
        }
    }
    text.push_str(&drawer.unwrap_or_default().concat());
    text
}

/// The file, the text in Holon, and whether they are equal for share "s1".
const ROWS: [(&str, &str, bool); 13] = [
    ("* a\n", "* a\n", true),
    // The drawer keeps its other lines, or goes when it is empty.
    (
        "* a\n:PROPERTIES:\n:ID: a\n:END:\n",
        "* a\n:PROPERTIES:\n:ID: a\n:shared-tree-id: s1\n:END:\n",
        true,
    ),
    (
        "* a\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:END:\n",
        true,
    ),
    ("* a\n", "* a\n:PROPERTIES:\n:END:\n", false),
    // Each line of the page has its own mark.
    (
        "* a\n:PROPERTIES:\n:ID: a\n:END:\n* b\n:PROPERTIES:\n:ID: b\n:END:\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:ID: a\n:END:\n* b\n:PROPERTIES:\n:ID: b\n:shared-tree-id: s1\n:END:\n",
        true,
    ),
    // Another share, and the mark twice.
    (
        "* a\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s2\n:END:\n",
        false,
    ),
    (
        "* a\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s12\n:END:\n",
        false,
    ),
    (
        "* a\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:shared-tree-id: s1\n:END:\n",
        false,
    ),
    // Text of the user outside of a drawer.
    ("* a\n", "* a\n:shared-tree-id: s1\n", false),
    // The file has a mark.
    (
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:END:\n",
        "* a\n",
        false,
    ),
    (
        "* a\n:PROPERTIES:\n:shared-tree-id: s2\n:END:\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:END:\n",
        false,
    ),
    // Another difference below the mark: a property, and the place of a line.
    (
        "* a\n:PROPERTIES:\n:ID: a\n:END:\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:ID: a\n:owner: Ada\n:END:\n",
        false,
    ),
    (
        "* a\n* c\n* b\n",
        "* a\n:PROPERTIES:\n:shared-tree-id: s1\n:END:\n* b\n* c\n",
        false,
    ),
];

#[test]
fn a_share_mark_is_taken_only_out_of_the_text_in_holon() {
    for (file, in_holon, equal) in ROWS {
        let found = without_share_mark(in_holon, "s1") == file;
        assert_eq!(found, equal, "{file:?}, {in_holon:?}");
    }
}

/// Planted faults: a rule that takes less or more breaks a row.
#[test]
fn a_wrong_rule_for_the_share_mark_is_found() {
    let lines_without = |text: &str, wrong: &dyn Fn(&str) -> bool| -> String {
        let left = text.split_inclusive('\n').filter(|line| !wrong(line));
        (left.collect::<String>()).replace(":PROPERTIES:\n:END:\n", "")
    };
    let mark = |line: &str| line == ":shared-tree-id: s1\n";
    let any_share = |line: &str| line.starts_with(":shared-tree-id:");
    let any_property = |line: &str| line.starts_with(':') && line != ":ID: a\n";
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    let rules: [(&str, &dyn Fn(&str, &str) -> bool); 5] = [
        ("takes nothing", &|file, holon| file == holon),
        ("anywhere in the text", &|file, holon| {
            file == lines_without(holon, &mark)
        }),
        ("each share", &|file, holon| {
            file == lines_without(holon, &any_share)
        }),
        ("each property", &|file, holon| {
            file == lines_without(holon, &any_property)
        }),
        ("out of the file too", &|file, holon| {
            without_share_mark(file, "s1") == without_share_mark(holon, "s1")
        }),
    ];
    for (name, rule) in rules {
        let wrong = (ROWS.iter()).filter(|(file, holon, equal)| rule(file, holon) != *equal);
        assert!(wrong.count() > 0, "no row finds the rule: {name}");
    }
}
