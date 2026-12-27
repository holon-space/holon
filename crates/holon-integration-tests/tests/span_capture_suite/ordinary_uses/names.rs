//! A page in Holon gets a title whose file name another page of its folder
//! has. Both files stay, one notice names each page that waits, and the file
//! gets its name when the other page leaves it.

use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum NameAct {
    /// `page` gets the title that is the file name of `of`.
    Take { page: usize, of: usize },
    /// Only capitals of the title change. The file keeps its name.
    Capitals(usize),
}

fn same_path(one: &str, other: &str) -> bool {
    one.eq_ignore_ascii_case(other)
}

pub(super) fn stem(page: &Page) -> String {
    page.name().trim_end_matches(".org").to_string()
}

impl Vault {
    fn title(&self, page: &Page) -> String {
        let own = self.titles.get(&page.anchor).cloned();
        own.unwrap_or_else(|| stem(page))
    }

    /// The path that the titles in Holon give this page.
    pub(super) fn place(&self, page: &Page) -> String {
        let name = format!("{}.org", self.title(page));
        match page.dir() {
            Some(dir) => format!("{dir}/{name}"),
            None => name,
        }
    }

    /// Each page that waits for a name, and the page that has it.
    fn waiting(&self) -> Vec<(&Page, &Page)> {
        let holder = |page: &Page| {
            let place = self.place(page);
            let mut others = self.pages.iter().filter(|p| p.anchor != page.anchor);
            others.find(|other| same_path(&other.file, &place))
        };
        let pages = self.pages.iter();
        pages.filter_map(|p| Some((p, holder(p)?))).collect()
    }

    /// The names that got free go to the pages that wait for them.
    pub(super) fn give_free_names(&mut self) {
        let free = |vault: &Self| {
            vault.pages.iter().position(|page| {
                let place = vault.place(page);
                !vault.pages.iter().any(|p| same_path(&p.file, &place))
            })
        };
        while let Some(at) = free(self) {
            self.pages[at].file = self.place(&self.pages[at]);
            self.titles.remove(&self.pages[at].anchor);
        }
    }

    /// Takes the one notice of the pages that wait out of `notices`.
    pub(super) fn without_waiting_names(
        &self,
        notices: Vec<String>,
        faults: &mut Vec<String>,
    ) -> Vec<String> {
        let waiting = self.waiting();
        if waiting.is_empty() {
            return notices;
        }
        let (told, others): (Vec<_>, Vec<_>) = notices
            .into_iter()
            .partition(|notice| notice.contains("cannot get its file name"));
        let names_all = |notice: &String| {
            waiting.iter().all(|(page, holder)| {
                notice.contains(&page.file) && notice.contains(&self.title(holder))
            })
        };
        if !matches!(&told[..], [one] if names_all(one)) {
            faults.push(format!(
                "NOT ONE NOTICE of the names of {waiting:?}: {told:?}"
            ));
        }
        others
    }

    /// Quits. The text of a page that waits for a name is not in its file, so
    /// the quit names exactly these pages, and the notice still stands.
    pub(super) async fn stop(&mut self) -> Result<()> {
        self.went_running.clear();
        let waits: BTreeSet<String> = (self.waiting().into_iter())
            .map(|(page, holder)| {
                let by = self.title(holder);
                format!("{} (the page {by} has its file name)", page.file)
            })
            .collect();
        if waits.is_empty() {
            return self.app.stop_app().await;
        }
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let notices = bus.current().iter().map(|c| format!("{c:?}")).collect();
        let mut faults = Vec::new();
        self.without_waiting_names(notices, &mut faults);
        (self.broken).extend(
            faults
                .into_iter()
                .map(|fault| format!("{fault} at the quit")),
        );
        let Err(e) = self.app.stop_app().await else {
            self.broken
                .push(format!("THE QUIT DOES NOT NAME {waits:?}"));
            return Ok(());
        };
        let said = format!("{e:#}");
        let named = said.strip_prefix("stop_app: shutdown: the text of Holon is not in ");
        if named.is_some_and(|files| {
            files.split(", ").map(String::from).collect::<BTreeSet<_>>() == waits
        }) {
            return Ok(());
        }
        Err(e.context(format!("the quit names not exactly {waits:?}")))
    }

    pub(super) async fn name(
        &mut self,
        act: NameAct,
        in_holon: bool,
    ) -> Result<Option<Vec<usize>>> {
        let own = |nth: usize| 1 + nth % (self.pages.len() - 1);
        let (at, title) = match act {
            NameAct::Take { page, of } => (own(page), stem(&self.pages[own(of)])),
            NameAct::Capitals(page) => {
                let title = self.title(&self.pages[own(page)]);
                let upper = title.to_uppercase();
                let other = if upper == title {
                    title.to_lowercase()
                } else {
                    upper
                };
                (own(page), other)
            }
        };
        let page = self.pages[at].clone();
        let known = self.titles.insert(page.anchor.clone(), title);
        let place = self.place(&page);
        // Nothing says which one of two waiting pages gets the name.
        let wanted_twice = |p: &Page| p.anchor != page.anchor && same_path(&self.place(p), &place);
        let mut others = self.waiting().into_iter().map(|(page, _)| page);
        if !in_holon || others.any(wanted_twice) {
            match known {
                Some(title) => self.titles.insert(page.anchor, title),
                None => self.titles.remove(&page.anchor),
            };
            return Ok(None);
        }
        let store = self.store().await?;
        let stored = Self::stored_page(&store, &page).context("no such page")?;
        self.set_title(stored.id.as_str(), &self.title(&page))
            .await?;
        Ok(Some(vec![at]))
    }
}

fn steps(acts: &[(Act, bool)]) -> Vec<Case> {
    let step = |&(act, then_restart): &(Act, bool)| Step {
        act,
        side: Side::Holon,
        then_restart,
    };
    vec![Case {
        vault: Start::New(12),
        steps: acts.iter().map(step).collect(),
    }]
}

fn take(page: usize, of: usize) -> Act {
    Act::Name(NameAct::Take { page, of })
}

/// Both wait until one of them gets a third name.
pub(super) fn swap() -> Vec<Case> {
    steps(&[
        (take(2, 1), false),
        (take(1, 2), true),
        (Act::RenamePage(2), true),
    ])
}

pub(super) fn the_other_page_leaves() -> Vec<Case> {
    steps(&[(take(2, 1), true), (Act::RenamePage(1), true)])
}

pub(super) fn given_up() -> Vec<Case> {
    steps(&[(take(2, 1), false), (Act::RenamePage(2), true)])
}

/// The new title stays in Holon over a start and a save from outside.
pub(super) fn capitals() -> Vec<Case> {
    let mut cases = steps(&[
        (Act::Name(NameAct::Capitals(2)), true),
        (Act::Type(2, 0), true),
    ]);
    cases[0].steps[1].side = Side::Outside;
    cases
}

pub(super) fn the_folder_moves() -> Vec<Case> {
    steps(&[
        (Act::MovePage(2), false),
        (take(0, 2), false),
        (Act::RenameFolder, true),
        (Act::RenamePage(0), true),
    ])
}

/// In Holon only: a file outside cannot get a name that is taken.
pub(super) fn step() -> impl Strategy<Value = Step> {
    let act = prop_oneof![
        4 => (0..4usize, 0..4usize).prop_map(|(page, of)| take(page, of)),
        1 => (0..4usize).prop_map(|page| Act::Name(NameAct::Capitals(page))),
        2 => (0..4usize).prop_map(Act::RenamePage),
        1 => (0..4usize).prop_map(Act::MovePage),
        1 => Just(Act::RenameFolder),
        1 => (0..4usize, 0..4usize).prop_map(|(page, line)| Act::Type(page, line)),
    ];
    (act, prop::bool::weighted(0.3)).prop_map(|(act, then_restart)| Step {
        act,
        side: Side::Holon,
        then_restart,
    })
}
