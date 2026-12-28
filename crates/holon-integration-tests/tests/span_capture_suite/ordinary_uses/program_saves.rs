//! A program saves one page again and again, each time with a little more text
//! in its own line, while the person types on other lines of the page in Holon.
//! Each save comes in, and at rest the last one stands in Holon and in the file
//! together with the person's words.
//!
//! Or it writes a whole file in several steps, each time with more of the
//! lines.

use super::*;

/// What a save adds to the text of the program.
#[derive(Clone, Copy, Debug)]
enum More {
    Plain,
    Bold,
    Link,
    /// Two slashes that org reads as italics.
    Path,
    Tag,
    Line,
    LineAfterEmptyLine,
    Blank,
    Tab,
}

#[derive(Clone, Copy, Debug)]
enum Pause {
    /// Until the text stands on both sides and nothing changes any more.
    Rest,
    Millis(u64),
}

/// In Holon, on a line that is not the program's.
#[derive(Clone, Copy, Debug)]
enum Typing {
    AtTheEndOf(usize),
    /// The person stops after the blank, and a save comes.
    BlankAtTheEndOf(usize),
    NewLine,
}

#[derive(Clone, Copy, Debug)]
struct Save {
    more: More,
    /// The keyword, the title and the drawer change too.
    head: bool,
    by_rename: bool,
    pause: Pause,
    then_types: Option<(Typing, Pause)>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Series {
    page: usize,
    /// The text of the program is a code block.
    code: bool,
    /// The program reads the page before each save and changes only its own
    /// line. Else it writes the other lines as they were before its first save.
    reads: bool,
    count: usize,
    saves: [Save; 6],
    /// One more save, that changes only a blank inside the program's text.
    then_a_blank: bool,
}

/// What comes after a step that is not the last.
#[derive(Clone, Copy, Debug)]
pub(super) enum Between {
    /// The next step comes at once.
    Nothing,
    /// So many seconds.
    Awake(u64),
    AStopAndAStart,
}

/// First one or two texts that are too short, then the whole text.
#[derive(Clone, Copy, Debug)]
pub(super) struct Steps {
    /// For each of [`SHORT`], if the program writes it.
    short: [Option<Between>; 3],
    by_rename: bool,
}

#[derive(Clone, Copy, Debug)]
enum Short {
    IdAndTitle,
    FirstLine,
    Half,
}

const SHORT: [Short; 3] = [Short::IdAndTitle, Short::FirstLine, Short::Half];

#[derive(Clone, Copy, Debug)]
pub(super) enum FileOf {
    NewPage,
    NewPageInTheFolder,
    /// The program puts one line below the lines of this page.
    Page(usize),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct InSteps {
    file: FileOf,
    steps: Steps,
}

impl Steps {
    pub(super) fn title_then_half(between: Between) -> Self {
        Self {
            short: [Some(between), None, Some(between)],
            by_rename: false,
        }
    }
}

pub(super) fn steps() -> impl Strategy<Value = Steps> {
    let which = prop::sample::select(vec![
        [true, false, false],
        [false, true, false],
        [false, false, true],
        [true, true, false],
        [true, false, true],
        [false, true, true],
    ]);
    let between = prop::sample::select(vec![
        Between::Nothing,
        Between::Awake(5),
        Between::Awake(60),
        Between::AStopAndAStart,
    ]);
    (which, prop::array::uniform3(between), any::<bool>()).prop_map(
        |(which, between, by_rename)| Steps {
            short: std::array::from_fn(|nth| which[nth].then_some(between[nth])),
            by_rename,
        },
    )
}

fn act_in_steps() -> impl Strategy<Value = Act> {
    let file = prop_oneof![
        1 => Just(FileOf::NewPage),
        1 => Just(FileOf::NewPageInTheFolder),
        2 => any::<usize>().prop_map(FileOf::Page),
    ];
    prop_oneof![
        4 => (file, steps()).prop_map(|(file, steps)| Act::WritesInSteps(InSteps { file, steps })),
        1 => own_page_file::drawn_old_file_in_steps(),
    ]
}

/// Among all other acts.
pub(super) fn step_in_steps() -> impl Strategy<Value = Step> {
    prop_oneof![
        1 => super::step(),
        1 => (act_in_steps(), any::<bool>()).prop_map(|(act, then_restart)| Step {
            act,
            side: Side::Outside,
            then_restart,
        }),
    ]
}

fn pause() -> impl Strategy<Value = Pause> {
    prop_oneof![
        2 => Just(Pause::Rest),
        2 => (0..50u64).prop_map(Pause::Millis),
        2 => (50..2000u64).prop_map(Pause::Millis),
    ]
}

fn save() -> impl Strategy<Value = Save> {
    let more = prop::sample::select(vec![
        More::Plain,
        More::Bold,
        More::Link,
        More::Path,
        More::Tag,
        More::Line,
        More::LineAfterEmptyLine,
        More::Blank,
        More::Tab,
    ]);
    let typing = prop_oneof![
        2 => any::<usize>().prop_map(Typing::AtTheEndOf),
        1 => Just(Typing::NewLine),
    ];
    let then_types = prop::option::of((typing, pause()));
    (more, any::<bool>(), any::<bool>(), pause(), then_types).prop_map(
        |(more, head, by_rename, pause, then_types)| Save {
            more,
            head,
            by_rename,
            pause,
            then_types,
        },
    )
}

pub(super) fn series() -> impl Strategy<Value = Series> {
    let saves = prop::array::uniform6(save());
    let code = prop::bool::weighted(0.2);
    (any::<usize>(), code, 2..=6usize, saves, any::<bool>()).prop_map(
        |(page, code, count, saves, then_a_blank)| Series {
            page,
            code,
            reads: true,
            count,
            saves,
            then_a_blank,
        },
    )
}

/// The line of the program.
struct Own {
    first: String,
    code: bool,
    heads: usize,
    text: String,
}

impl Own {
    fn add(&mut self, more: More, word: &str) {
        let blank = match more {
            More::Blank => "  ",
            More::Tab => "\t",
            _ => "",
        };
        let piece = match more {
            _ if self.code => format!("\n  {word} = 1{blank}"),
            More::Plain => format!(" {word}"),
            More::Bold => format!(" *{word}* and on"),
            More::Link => format!(" see [[https://example.org][{word}]]"),
            More::Path => format!(" {word} from=\"uds:/run/socks/a.sock\" name"),
            More::Tag => format!(" {word} <note> <id>x</id>"),
            More::Line => format!("\n{word} on a line"),
            More::LineAfterEmptyLine => format!("\n\n{word} on a line"),
            More::Blank | More::Tab => format!(" {word} cut{blank}"),
        };
        self.text.push_str(&piece);
    }

    fn wider(&mut self) {
        let (one, two) = if self.code {
            ("\n  ", "\n    ")
        } else {
            (" ", "  ")
        };
        self.text = self.text.replacen(one, two, 1);
    }

    fn org(&self, text: &str) -> String {
        let Self { first, heads, .. } = self;
        let keyword = ["", "TODO ", "DONE "][heads % 3];
        let text = match self.code {
            true => {
                let id = first.trim_start_matches("word");
                format!("#+BEGIN_SRC python :id own-code-{id}\n{text}\n#+END_SRC")
            }
            false => text.to_string(),
        };
        format!(
            "* {keyword}{first} saved {heads}\n:PROPERTIES:\n:ID: own-line-{first}\n\
             :stamp: {heads}\n:END:\n{text}\n"
        )
    }
}

fn write(path: &std::path::Path, text: &str, by_rename: bool) -> Result<()> {
    if by_rename {
        let temporary = path.with_extension("org.tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, path)?;
    } else {
        std::fs::write(path, text)?;
    }
    Ok(())
}

/// The text before the first headline, and the rest.
fn at_first_headline(text: &str) -> (&str, &str) {
    let lines = text.split_inclusive('\n');
    let before = lines.take_while(|line| depth(line).is_none()).map(str::len);
    text.split_at(before.sum())
}

/// The lines below the first headline with its text.
fn after_first_line(text: &str) -> &str {
    let (_, lines) = at_first_headline(text);
    let (_, below) = lines.split_once('\n').expect("a headline");
    at_first_headline(below).1
}

/// The text before the first headline and so many headlines with their text.
fn up_to(text: &str, headlines: usize) -> String {
    let mut seen = 0;
    let until = |line: &&str| {
        seen += usize::from(depth(line).is_some());
        seen <= headlines
    };
    text.split_inclusive('\n').take_while(until).collect()
}

fn short_text(short: Short, whole: &str) -> String {
    let headlines = whole.lines().filter(|line| depth(line).is_some()).count();
    up_to(
        whole,
        match short {
            Short::IdAndTitle => 0,
            Short::FirstLine => 1,
            Short::Half => headlines.div_ceil(2),
        },
    )
}

/// The ids of the lines, without the one of the page.
fn line_ids(text: &str) -> Vec<&str> {
    let ids = text.lines().filter_map(|line| line.strip_prefix(":ID: "));
    ids.map(str::trim).collect()
}

/// `holon`: the page's lines in Holon, each with its id and its text.
fn not_the_last_text(whole: &str, file: &str, holon: &[(String, String)]) -> Vec<String> {
    let mut faults = Vec::new();
    if file != whole {
        faults.push(format!("NOT THE LAST TEXT: {file:?}, not {whole:?}"));
    }
    for id in line_ids(whole) {
        let in_file = line_ids(file).iter().filter(|other| **other == id).count();
        let stored = holon.iter().filter(|(other, _)| other == id).count();
        if (in_file, stored) != (1, 1) {
            faults.push(format!(
                "THE LINE {id:?} STANDS {in_file} times in the file, {stored} times in Holon"
            ));
        }
    }
    let in_holon: Vec<_> = holon.iter().flat_map(|(_, text)| typed(text)).collect();
    if in_holon != typed(whole) {
        faults.push(format!(
            "HOLON HAS {in_holon:?}, not the words of the last text"
        ));
    }
    faults
}

#[test]
fn a_line_lost_between_the_steps_is_a_fault() {
    let line = |n: usize| own_page_file::headline(1, &format!("word{n}"), "");
    let head = "#+ID: own-page\n#+TITLE: Made 1\n";
    let whole = format!("{head}{}{}{}{}", line(1), line(2), line(3), line(4));
    let stored = |numbers: &[usize]| -> Vec<(String, String)> {
        let line = |n: &usize| (format!("own-new-word{n}"), format!("word{n} new"));
        numbers.iter().map(line).collect()
    };
    let all = stored(&[1, 2, 3, 4]);
    let faults = |file: &str, holon: &[(String, String)]| not_the_last_text(&whole, file, holon);
    assert_eq!(faults(&whole, &all), Vec::<String>::new());
    assert_eq!(faults(&whole, &stored(&[1, 2, 4])).len(), 2, "not in Holon");
    assert_eq!(faults(&whole, &stored(&[1, 2, 3, 3, 4])).len(), 2, "twice");
    assert_eq!(faults(&whole, &stored(&[2, 1, 3, 4])).len(), 1, "the order");
    let mut new_id = all.clone();
    new_id[2].0 = "another-id".to_string();
    assert_eq!(faults(&whole, &new_id).len(), 1, "a new id");
    let without = format!("{head}{}{}{}", line(1), line(2), line(4));
    assert_eq!(faults(&without, &all).len(), 2, "not in the file");
    let everywhere = faults(&without, &stored(&[1, 2, 4]));
    assert_eq!(everywhere.len(), 3, "lost on both sides");

    let shorts = SHORT.map(|short| short_text(short, &whole));
    let expected = [
        head.to_string(),
        format!("{head}{}", line(1)),
        format!("{head}{}{}", line(1), line(2)),
    ];
    assert_eq!(shorts, expected);
}

impl Vault {
    pub(super) async fn writes_in_steps(&mut self, act: InSteps, before: Files) -> Result<Files> {
        let count = self.pages.len();
        let at = match act.file {
            FileOf::NewPage | FileOf::NewPageInTheFolder => count,
            FileOf::Page(_) if count == 1 => {
                self.idle_steps += 1;
                return Ok(before);
            }
            FileOf::Page(nth) => 1 + nth % (count - 1),
        };
        if at < count {
            let word = self.word();
            let mut whole = before[&self.pages[at].file].text.clone();
            whole.push_str(&own_page_file::headline(1, &word, ""));
            return self.write_in_steps(at, &whole, act.steps).await;
        }
        self.made += 1;
        let title = format!("Made {}", self.made);
        let mut whole = format!("#+ID: own-steps-{}\n#+TITLE: {title}\n", self.made);
        for depth in [1, 2, 1, 1] {
            let word = self.word();
            whole.push_str(&own_page_file::headline(depth, &word, ""));
        }
        let mut file = format!("{title}.org");
        if let FileOf::NewPageInTheFolder = act.file {
            std::fs::create_dir_all(self.app.org_root().join(&self.folder))?;
            file = format!("{}/{file}", self.folder);
        }
        self.pages.push(Page {
            anchor: typed(&whole).remove(0),
            file,
            words: Vec::new(),
        });
        self.write_in_steps(at, &whole, act.steps).await
    }

    /// A short text in the page's home deletes the lines that it leaves out,
    /// for Holon cannot tell that more comes (#2082). Without any line Holon
    /// asks first. The whole text brings all lines back.
    pub(super) async fn write_in_steps(
        &mut self,
        at: usize,
        whole: &str,
        steps: Steps,
    ) -> Result<Files> {
        const ONLY_IN_HOLON: &str = "_only_in_holon";
        let before = self.files()?;
        let Page {
            anchor,
            file,
            words: known,
        } = self.pages[at].clone();
        let title = self.pages[at].name().trim_end_matches(".org").to_string();
        let path = self.app.org_root().join(&file);
        let id = whole.lines().find_map(|line| line.strip_prefix("#+ID: "));
        let id = EntityUri::from_raw(&format!("block:{}", id.context("a page without an id")?));
        let old_ids = before.get(&file).map(|file| line_ids(&file.text));
        let last_ids = line_ids(whole);
        let old_ids: Vec<_> = (old_ids.iter().flatten())
            .filter(|id| last_ids.contains(id))
            .map(|id| id.to_string())
            .collect();
        for line in &old_ids {
            let text = |s: &str| Value::String(s.to_string());
            let params = [
                ("id", text(&format!("block:{line}"))),
                ("field", text(ONLY_IN_HOLON)),
                ("value", text("here")),
            ];
            self.op("set_field", &params).await?;
        }
        self.app.settle().await;
        let steps_left = SHORT.into_iter().zip(steps.short);
        for (short, between) in steps_left.filter_map(|(short, b)| Some((short, b?))) {
            let text = short_text(short, whole);
            write(&path, &text, steps.by_rename)?;
            let words = typed(&text);
            let asks = words.is_empty() && !known.is_empty();
            self.asks =
                asks.then(|| own_page_file::Asks::of_a_page(&file, id.clone(), known.clone()));
            let page = &mut self.pages[at];
            page.anchor = words.first().unwrap_or(&title).clone();
            page.words = words;
            let after = format!("{short:?} of {file:?}, {steps:?}");
            let files = match between {
                Between::Nothing => continue,
                Between::Awake(seconds) => {
                    self.right(&after).await?;
                    self.time_goes_by(Duration::from_secs(seconds));
                    self.right(&format!("{after}, the wait")).await?
                }
                Between::AStopAndAStart => {
                    let files = self.right(&after).await?;
                    self.restart(&files, &after).await?
                }
            };
            if files.get(&file).map(|file| &file.text) != Some(&text) {
                self.broken.push(format!(
                    "HOLON WROTE THE FILE BETWEEN THE STEPS after {after}"
                ));
            }
        }
        write(&path, whole, steps.by_rename)?;
        self.asks = None;
        let page = &mut self.pages[at];
        page.anchor = anchor;
        page.words = typed(whole);
        let after = format!("the whole of {file:?}, {steps:?}");
        let files = self.right(&after).await?;
        self.time_goes_by(Duration::from_secs(60));
        let now = self.right(&format!("{after}, the wait")).await?;
        self.same_files(&files, &now, &format!("{after}, the wait"));

        let store = self.store().await?;
        let lines = Self::lines_below(&store, &id);
        let holon: Vec<_> = (lines.iter())
            .map(|line| {
                (
                    line.id.as_str().replacen("block:", "", 1),
                    line.content.clone(),
                )
            })
            .collect();
        let in_file = now.get(&file).map_or("", |file| file.text.as_str());
        let faults = not_the_last_text(whole, in_file, &holon);
        self.broken.extend(
            faults
                .into_iter()
                .map(|fault| format!("{fault} after {after}")),
        );
        let has = |line: &&String| {
            let block = store.block_by_id(&EntityUri::from_raw(&format!("block:{line}")));
            block.is_some_and(|block| block.get_property(ONLY_IN_HOLON).is_some())
        };
        println!(
            "[only in Holon] {} of {} properties went after {after}",
            old_ids.len() - old_ids.iter().filter(has).count(),
            old_ids.len()
        );
        let [then, others] = [&before, &now].map(|files| {
            let mut files = files.clone();
            files.remove(&file);
            files
        });
        self.same_files(&then, &others, &after);
        Ok(now)
    }

    pub(super) async fn program_saves(&mut self, series: Series, before: Files) -> Result<Files> {
        let count = self.pages.len();
        if count == 1 {
            self.idle_steps += 1;
            return Ok(before);
        }
        let at = 1 + series.page % (count - 1);
        let page = self.pages[at].clone();
        let path = self.app.org_root().join(&page.file);
        let (head, others) = at_first_headline(&before[&page.file].text);
        let first = self.word();
        self.pages[at]
            .words
            .insert(typed(head).len(), first.clone());
        let mut own_words = vec![first.clone()];
        let mut own = Own {
            first,
            code: series.code,
            heads: 0,
            text: "Text".to_string(),
        };
        let mut typed_words = Vec::new();
        let mut lines_typed_in = 0;
        let mut blank_at_the_end_of = None;
        // Holon cannot tell that the program never saw them (#2082).
        let mut unseen = BTreeSet::new();
        for (nth, save) in series.saves[..series.count].iter().enumerate() {
            let word = self.word();
            own.add(save.more, &word);
            own.heads += usize::from(save.head);
            let words = &mut self.pages[at].words;
            let last = words.iter().position(|w| Some(w) == own_words.last());
            words.insert(last.expect("the program's word") + 1, word.clone());
            own_words.push(word);
            let now = std::fs::read_to_string(&path)?;
            let others = match (series.reads, nth) {
                (true, 1..) => after_first_line(&now),
                _ => others,
            };
            let text = format!("{head}{}{others}", own.org(&own.text));
            write(&path, &text, save.by_rename)?;
            if !series.reads {
                unseen.extend(typed_words.iter().cloned());
            }
            self.pause(save.pause, &own_words, &format!("save {nth} of {series:?}"))
                .await?;
            if let Some(id) = blank_at_the_end_of.take() {
                let store = self.store().await?;
                store.block_by_id(&id).context("the line is gone")?;
            }
            if let Some((typing, pause)) = save.then_types {
                match typing {
                    Typing::BlankAtTheEndOf(line) => {
                        let line = self.line_beside(at, line).await?;
                        self.set_title(line.id.as_str(), &format!("{} ", line.content))
                            .await?;
                        blank_at_the_end_of = Some(line.id);
                        lines_typed_in += 1;
                        self.pause(pause, &own_words, "the blank").await?;
                        continue;
                    }
                    Typing::NewLine => {
                        self.act(Act::NewLine(series.page), true).await?;
                    }
                    Typing::AtTheEndOf(line) => {
                        self.type_beside(at, line).await?;
                        lines_typed_in += 1;
                    }
                }
                let word = format!("word{}", self.made);
                let after = format!("the word after save {nth} of {series:?}");
                self.pause(pause, std::slice::from_ref(&word), &after)
                    .await?;
                typed_words.push(word);
            }
        }
        let after = format!("{series:?}");
        if !unseen.is_empty() {
            let gone = self.gone_on_both_sides(&unseen).await?;
            println!("[own text] {} of {} words went", gone.len(), unseen.len());
            self.pages[at].words.retain(|word| !gone.contains(word));
        }
        if series.then_a_blank {
            own.wider();
            let now = std::fs::read_to_string(&path)?;
            let others = after_first_line(&now);
            write(
                &path,
                &format!("{head}{}{others}", own.org(&own.text)),
                true,
            )?;
        }
        let files = self.rest(&after).await?;
        let Some(now) = files.get(&page.file) else {
            return Ok(files); // `rest` said it.
        };
        // A blank at the end of a text may go.
        let saved = [own.text.as_str(), own.text.trim_end()].map(|text| own.org(text));
        if !saved
            .iter()
            .any(|own| now.text.starts_with(&format!("{head}{own}")))
        {
            self.broken
                .push(format!("NOT THE LAST SAVE: {:?} after {after}", now.text));
        }
        let here: BTreeSet<_> = now.text.lines().collect();
        let lost: Vec<_> = others.lines().filter(|line| !here.contains(line)).collect();
        if lost.len() > lines_typed_in {
            self.broken
                .push(format!("OTHER LINES CHANGED: {lost:?} after {after}"));
        }
        let [then, now] = [&before, &files].map(|files| {
            let mut files = files.clone();
            files.remove(&page.file);
            files
        });
        self.same_files(&then, &now, &after);
        Ok(files)
    }

    async fn pause(&mut self, pause: Pause, words: &[String], after: &str) -> Result<()> {
        let ms = match pause {
            Pause::Millis(ms) => ms,
            Pause::Rest => {
                let start = tokio::time::Instant::now();
                loop {
                    self.app.settle().await;
                    let sides = self.held().await?;
                    let there = |word| sides.iter().all(|side| side.contains(word));
                    if words.iter().all(there) {
                        break;
                    }
                    if start.elapsed() > LATE {
                        self.broken.push(format!("NOT ON BOTH SIDES: {after}"));
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                QUIET.as_millis() as u64
            }
        };
        tokio::time::sleep(Duration::from_millis(ms)).await;
        Ok(())
    }

    /// A line that no program wrote.
    async fn line_beside(&self, at: usize, line: usize) -> Result<Block> {
        let store = self.store().await?;
        let page = Self::stored_page(&store, &self.pages[at]).context("no such page")?;
        let mut lines = Self::lines_below(&store, &page.id);
        lines.retain(|line| {
            let id = line.id.as_str();
            !id.contains("own-line-") && !id.contains("own-code-")
        });
        Ok(lines.swap_remove(line % lines.len()))
    }

    /// Types a word in Holon at the end of a line that no program wrote.
    async fn type_beside(&mut self, at: usize, line: usize) -> Result<()> {
        let word = self.word();
        let line = self.line_beside(at, line).await?;
        let last = typed(&line.content).pop().expect("a typed word");
        let words = &mut self.pages[at].words;
        let place = words.iter().position(|word| *word == last);
        words.insert(place.expect("a word of the page") + 1, word.clone());
        self.set_title(line.id.as_str(), &format!("{} {word}", line.content))
            .await
    }

    /// Those of the words that neither side has once both sides agree on each.
    pub(super) async fn gone_on_both_sides(&self, words: &BTreeSet<String>) -> Result<Vec<String>> {
        let start = tokio::time::Instant::now();
        loop {
            self.app.settle().await;
            let [files, store] = self.held().await?;
            let agree = |word: &String| files.contains(word) == store.contains(word);
            // `rest` tells of a difference that stays.
            if words.iter().all(agree) || start.elapsed() > LATE {
                let gone = |word: &&String| !files.contains(*word) && !store.contains(*word);
                return Ok(words.iter().filter(gone).cloned().collect());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn case(series: Series) -> Case {
    Case {
        vault: Start::New(12),
        steps: vec![Step {
            act: Act::ProgramSaves(series),
            side: Side::Outside,
            then_restart: true,
        }],
    }
}

pub(super) fn in_steps(file: FileOf, between: Between) -> Vec<Case> {
    let steps = Steps::title_then_half(between);
    alone(Side::Outside, Act::WritesInSteps(InSteps { file, steps }))
}

pub(super) fn drawn_in_steps(seed: u8) -> Vec<Case> {
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[seed; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let act = act_in_steps().new_tree(&mut runner);
    alone(Side::Outside, act.expect("draw an act").current())
}

/// Six saves of the long page, the person types after each second one.
fn six(more: [More; 6], pause: Pause) -> Series {
    let mut nth = 0;
    let saves = more.map(|more| {
        nth += 1;
        Save {
            more,
            head: nth % 2 == 1,
            by_rename: nth % 3 != 0,
            pause,
            then_types: match nth {
                2 => Some((Typing::AtTheEndOf(1), pause)),
                4 => Some((Typing::NewLine, pause)),
                6 => Some((Typing::AtTheEndOf(2), pause)),
                _ => None,
            },
        }
    });
    Series {
        page: 1,
        code: false,
        reads: true,
        count: 6,
        saves,
        then_a_blank: false,
    }
}

const TEXTS: [More; 6] = [
    More::Plain,
    More::Blank,
    More::Bold,
    More::Path,
    More::Tab,
    More::Link,
];

const ENDS_WITH_A_BLANK: [More; 6] = [
    More::Tag,
    More::Line,
    More::LineAfterEmptyLine,
    More::Blank,
    More::Plain,
    More::Blank,
];

pub(super) fn far_apart() -> Vec<Case> {
    vec![case(six(TEXTS, Pause::Rest))]
}

pub(super) fn a_blank_at_the_end() -> Vec<Case> {
    vec![case(six(ENDS_WITH_A_BLANK, Pause::Rest))]
}

/// The next save or word comes while Holon takes in or writes the one before.
pub(super) fn every(ms: u64) -> Vec<Case> {
    vec![case(six(TEXTS, Pause::Millis(ms)))]
}

pub(super) fn code() -> Vec<Case> {
    vec![case(Series {
        code: true,
        ..six(TEXTS, Pause::Rest)
    })]
}

/// The program never reads the page again.
pub(super) fn own_text() -> Vec<Case> {
    vec![case(Series {
        reads: false,
        ..six(TEXTS, Pause::Rest)
    })]
}

pub(super) fn only_a_blank(code: bool) -> Vec<Case> {
    vec![case(Series {
        code,
        then_a_blank: true,
        ..six(TEXTS, Pause::Rest)
    })]
}

/// A person stops after a blank, and a program saves another line.
pub(super) fn typed_blank() -> Vec<Case> {
    let mut series = six(TEXTS, Pause::Rest);
    for (nth, pause) in [(0, Pause::Rest), (2, Pause::Millis(0))] {
        series.saves[nth].then_types = Some((Typing::BlankAtTheEndOf(2), pause));
    }
    vec![case(series)]
}
