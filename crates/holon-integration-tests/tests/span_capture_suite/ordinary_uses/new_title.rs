//! A page with pages below it gets a new title in Holon. The files of all pages
//! below it are in the new folder, and a picture of the user goes along.

use super::*;

const PICTURE: &str = "picture.png";
const PICTURE_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\0\xff";
const INNER: usize = 0;

#[derive(Clone, Copy, Debug)]
pub(super) enum TitleAct {
    /// The user puts a picture into the folder.
    Picture,
    /// Two headings at the end of a page, the second below the first, each with
    /// a line below it.
    TwoHeadings(usize),
    /// Both headings become pages, and at once a page above gets a new title.
    PagesThenTitle { page: usize, of: Titled, when: When },
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Titled {
    /// The page of the first heading.
    FirstHeading,
    /// The page of the folder, above the page with the headings.
    Folder,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum When {
    AtOnce,
    /// As soon as the file of the lower page is there.
    WithTheFile,
}

impl Vault {
    /// The picture is in the folder and nowhere else.
    pub(super) fn picture_fault(&self) -> Result<Option<String>> {
        let mut dirs = vec![self.app.org_root().to_path_buf()];
        let mut found = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.ends_with(PICTURE) {
                    let is_same = std::fs::read(&path)? == PICTURE_BYTES;
                    let name = path.strip_prefix(self.app.org_root())?;
                    found.push((name.to_string_lossy().into_owned(), is_same));
                }
            }
        }
        let place = (format!("{}/{PICTURE}", self.folder), true);
        let wanted: Vec<_> = self.picture.then_some(place).into_iter().collect();
        Ok((found != wanted).then(|| format!("THE PICTURE IS {found:?}, not {wanted:?}")))
    }

    async fn page_with(&self, word: &str) -> Result<EntityUri> {
        let start = tokio::time::Instant::now();
        loop {
            let store = self.store().await?;
            let mut lines = store.iter_blocks();
            let line = lines.find(|line| words(&line.content).any(|w| w == word));
            let above = line.and_then(|line| store.block_by_id(&line.parent_id));
            if let Some(page) = above.filter(Block::is_page) {
                return Ok(page.id);
            }
            anyhow::ensure!(start.elapsed() < LATE, "no page holds {word}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    pub(super) async fn new_title(&mut self, act: TitleAct) -> Result<Option<Vec<usize>>> {
        let text = |s: &str| Value::String(s.to_string());
        let count = self.pages.len();
        let own = |nth: usize| 1 + nth % (count - 1);
        let root = self.app.org_root().to_path_buf();
        match act {
            TitleAct::Picture => {
                std::fs::write(root.join(&self.folder).join(PICTURE), PICTURE_BYTES)?;
                self.picture = true;
                Ok(Some(Vec::new()))
            }
            TitleAct::TwoHeadings(nth) => {
                let at = own(nth);
                let mut parent = self.page_with(&self.pages[at].anchor).await?.to_string();
                for _ in 0..2 {
                    let word = self.word();
                    let id = format!("block:own-part-{}", self.made);
                    let params = [
                        ("id", text(&id)),
                        ("parent_id", text(&parent)),
                        ("content", text(&format!("Part {}", self.made))),
                        ("content_type", text("text")),
                    ];
                    self.op("create", &params).await?;
                    self.new_line(&id, &word).await?;
                    self.pages[at].words.push(word);
                    parent = id;
                }
                Ok(Some(vec![at]))
            }
            TitleAct::PagesThenTitle { page, of, when } => {
                let at = own(page);
                let from = self.pages[at].words.len() - 2;
                let moved = self.pages[at].words.split_off(from);
                let mut above = self.pages[at].file.trim_end_matches(".org").to_string();
                for word in moved {
                    let number = word.trim_start_matches("word");
                    let heading = format!("block:own-part-{number}");
                    self.op("convert_block_to_page", &[("target", text(&heading))])
                        .await?;
                    above = format!("{above}/Part {number}");
                    self.pages.push(Page {
                        anchor: word.clone(),
                        file: format!("{above}.org"),
                        words: vec![word],
                    });
                }
                if let When::WithTheFile = when {
                    let lower = root.join(&self.pages[count + 1].file);
                    let start = tokio::time::Instant::now();
                    while !lower.exists() {
                        anyhow::ensure!(start.elapsed() < LATE, "no file {lower:?}");
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                let files_now: Vec<_> = (self.files()?.into_keys())
                    .filter(|name| name.contains('/'))
                    .collect();
                println!("[new title] files before the new title: {files_now:?}");
                match of {
                    Titled::Folder => {
                        Box::pin(self.act(Act::RenameFolder, true)).await?;
                    }
                    Titled::FirstHeading => {
                        self.made += 1;
                        let title = format!("Moved {}", self.made);
                        let first = self.page_with(&self.pages[count].anchor).await?;
                        self.set_title(first.as_str(), &title).await?;
                        let old = format!("/{}", names::stem(&self.pages[count]));
                        for page in &mut self.pages[count..] {
                            page.file = page.file.replacen(&old, &format!("/{title}"), 1);
                        }
                    }
                }
                Ok(Some(vec![0, at, count, count + 1]))
            }
        }
    }
}

fn steps(acts: &[Act]) -> Vec<Case> {
    let mut steps: Vec<_> = (acts.iter())
        .map(|act| Step {
            act: *act,
            side: Side::Holon,
            then_restart: false,
        })
        .collect();
    steps.last_mut().expect("a step").then_restart = true;
    vec![Case {
        vault: Start::New(12),
        steps,
    }]
}

pub(super) fn one_level() -> Vec<Case> {
    steps(&[Act::Title(TitleAct::Picture), Act::RenameFolder])
}

pub(super) fn two_levels() -> Vec<Case> {
    steps(&[
        Act::Title(TitleAct::Picture),
        Act::Heading(INNER),
        Act::HeadingToPage(INNER),
        Act::RenameFolder,
    ])
}

/// The page that gets the title is one of the new ones.
pub(super) fn of_a_new_page(when: When) -> Vec<Case> {
    steps(&[
        Act::Title(TitleAct::TwoHeadings(NOTES)),
        Act::Title(TitleAct::PagesThenTitle {
            page: NOTES,
            of: Titled::FirstHeading,
            when,
        }),
    ])
}

/// The folder with the page of the headings gets the title.
pub(super) fn above_new_pages(when: When) -> Vec<Case> {
    steps(&[
        Act::Title(TitleAct::Picture),
        Act::Title(TitleAct::TwoHeadings(INNER)),
        Act::Title(TitleAct::PagesThenTitle {
            page: INNER,
            of: Titled::Folder,
            when,
        }),
    ])
}

/// The folder has its new title and the file of the page below is in the old
/// folder: the judge says so.
#[test]
fn the_judge_refuses_a_page_file_in_the_old_folder() {
    let rt = runtime();
    let faults = rt.block_on(async {
        let mut vault = Vault::open(&rt, true, 12).await?;
        vault.app.start_app(true).await?;
        let files = vault.rest("the first start").await?;
        let step = one_level()[0].steps[1];
        vault.one_act(step, files).await?;
        anyhow::ensure!(vault.broken.is_empty(), "{:#?}", vault.broken);
        let root = vault.app.org_root().to_path_buf();
        std::fs::create_dir(root.join("Folder"))?;
        let at = root.join(&vault.pages[1].file);
        std::fs::rename(at, root.join("Folder/Inner page.org"))?;
        let faults = vault.faults().await?;
        vault.app.stop_app().await?;
        Ok(faults)
    });
    let faults: Vec<String> = faults.expect("the vault runs");
    let wanted = r#""Binder 1/Inner page.org" IS IN {"Folder/Inner page.org"}"#;
    assert!(faults.iter().any(|fault| fault == wanted), "{faults:#?}");
}
