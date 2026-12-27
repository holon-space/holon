//! The user changes a line in Holon, and another program saves the same line
//! before either side has the change of the other.

use super::*;

/// "long9 plain", with no line below it.
const LINE: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Both {
    OtherWords,
    SameWord,
    /// Holon changes a word of it.
    DeletedInFile,
    /// The program changes a word of it.
    DeletedInHolon,
}

impl Vault {
    async fn line_9(&self, page: &Page) -> Result<Option<Block>> {
        let store = self.store().await?;
        let page = Self::stored_page(&store, page).context("no such page")?;
        let mut lines = Self::lines_below(&store, &page.id).into_iter();
        Ok(lines.find(|line| line.id == EntityUri::block("own-long-9")))
    }

    pub(super) async fn both_sides(&mut self, both: Both, first: Side) -> Result<Files> {
        let after = format!("{both:?}, first {first:?}");
        let at = (self.pages.iter())
            .position(|page| page.file == "Long page.org")
            .expect("the long page");
        let path = self.app.org_root().join(&self.pages[at].file);
        let [one, two, three, in_holon, in_file] = [(); 5].map(|()| self.word());
        let text = std::fs::read_to_string(&path)?;
        let line = format!("long9 {one} {two} {three} plain");
        std::fs::write(&path, text.replacen("long9 plain", &line, 1))?;
        self.pages[at].words = typed(&std::fs::read_to_string(&path)?);
        let before = self.rest(&format!("three words before {after}")).await?;

        let base = before[&self.pages[at].file].text.clone();
        assert_eq!(base.matches(&line).count(), 1, "{base}");
        let old = self.line_9(&self.pages[at]).await?.context("no line 9")?;
        let replaced_in_holon = match both {
            Both::OtherWords => Some(&one),
            Both::SameWord | Both::DeletedInFile => Some(&two),
            Both::DeletedInHolon => None,
        };
        let holons = replaced_in_holon.map(|word| line.replacen(word.as_str(), &in_holon, 1));
        let replaced_in_file = match both {
            Both::OtherWords => Some(&three),
            Both::SameWord | Both::DeletedInHolon => Some(&two),
            Both::DeletedInFile => None,
        };
        let saved = match replaced_in_file {
            Some(word) => base.replacen(&line, &line.replacen(word.as_str(), &in_file, 1), 1),
            None => cut(&base, LINE).0,
        };
        let expected = match both {
            Both::OtherWords => format!("long9 {in_holon} {two} {in_file} plain"),
            Both::SameWord | Both::DeletedInFile => holons.clone().expect("a change in Holon"),
            Both::DeletedInHolon => format!("long9 {one} {in_file} {three} plain"),
        };

        let gate = self.app.watch_gate.clone();
        let mut held = None;
        if let Side::Outside = first {
            held = Some(gate.context("no gate")?.lock_owned().await);
            std::fs::write(&path, &saved)?;
            let now = self.line_9(&self.pages[at]).await?;
            anyhow::ensure!(
                now.is_some_and(|now| now.content == old.content),
                "TEST: Holon took the save in before the change in Holon"
            );
        }
        match &holons {
            Some(text) => self.set_title(old.id.as_str(), text).await?,
            None => {
                let id = Value::String(old.id.to_string());
                self.op("delete_subtree", &[("id", id)]).await?;
            }
        }
        drop(held);
        if let Side::Holon = first {
            anyhow::ensure!(
                std::fs::read_to_string(&path)? == base,
                "TEST: Holon wrote its change before the program saved"
            );
            std::fs::write(&path, &saved)?;
        }

        self.gone.extend(replaced_in_holon.cloned());
        self.gone.extend(replaced_in_file.cloned());
        let mut whole = self.pages[at].clone();
        whole.words = typed(&base.replacen(&line, &expected, 1));
        let files = match both {
            Both::OtherWords | Both::SameWord => {
                self.pages[at] = whole;
                if both == Both::SameWord {
                    self.may_be_kept.push(typed(&saved));
                }
                let files = self.rest(&after).await?;
                let kept = Self::copies(&files);
                if both == Both::SameWord && !kept.values().any(|copy| *copy == typed(&saved)) {
                    self.broken.push(format!(
                        "NO COPY OF THE FILE'S TEXT: {kept:?} after {after}"
                    ));
                }
                self.restart(&files, &after).await?
            }
            Both::DeletedInFile | Both::DeletedInHolon => {
                self.pages[at].words = typed(&cut(&base, LINE).0);
                self.a_deleted_line_is_back(at, whole, both == Both::DeletedInFile, &after)
                    .await?
            }
        };
        let [then, now] = [&before, &files].map(|files| {
            let mut files = files.clone();
            files.remove(&self.pages[at].file);
            files
        });
        self.same_files(&then, &now, &after);
        Ok(files)
    }

    /// The page has all words of `whole`, though one side deleted the line, and
    /// one notice says that it is back.
    async fn a_deleted_line_is_back(
        &mut self,
        at: usize,
        whole: Page,
        in_the_file: bool,
        after: &str,
    ) -> Result<Files> {
        let mut was = self.pages.clone();
        was[at] = whole;
        let mut told = BTreeSet::new();
        let mut faults = self.faults_of_a_move(&was, in_the_file, &mut told).await?;
        let mut files = self.files()?;
        if told.len() != 1 {
            faults.push(format!("NOT ONE NOTICE that the line is back: {told:?}"));
        }
        self.stop().await?;
        self.same_files(&files, &self.files()?, &format!("{after}, at the stop"));
        self.app.start_app(true).await?;
        let later = self.faults_of_a_move(&was, in_the_file, &mut told).await?;
        faults.extend(later.into_iter().map(|f| format!("{f}, restart")));
        tokio::time::sleep(QUIET).await;
        let now = self.files()?;
        self.same_files(&files, &now, &format!("{after}, at the start"));
        files = now;
        self.broken
            .extend(faults.into_iter().map(|f| format!("{f} after {after}")));
        Ok(files)
    }
}
