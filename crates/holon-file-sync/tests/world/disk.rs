//! The simulated disk: names point to files (inodes), so a program that holds
//! a file open writes into it wherever its name went.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::Failure;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::GoneProof;
use holon_file_sync::file_port::KeptCopy;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::Listed;
use holon_file_sync::file_port::ListedKind;
use holon_file_sync::file_port::Listing;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::SlotSeen;
use holon_file_sync::file_port::UnreadableFolder;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::LostSlot;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;

use super::calls::Call;
use super::calls::Reply;
use super::oracle::Ledger;
use super::oracle::Side;
use super::oracle::words_in;

pub const SLOT_FOLDER: &str = ".holon/slots";
/// Behind the name of a slot while its removal runs.
const GOING: &str = ".going";

#[derive(Debug, Clone)]
pub struct Node {
    pub text: String,
    pub modified_ns: i128,
    /// The file ends in the middle of a letter; `text` goes up to the last
    /// whole one.
    pub cut: bool,
    /// Only the first part of a write of Holon is there.
    pub part: bool,
    /// The text with the letter that a cut write did not finish.
    pub whole: String,
    /// The text at the time when the file came off the page.
    pub came_off: Option<String>,
}

/// How a port call ends when the world draws a fault for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    None,
    /// The call fails, and nothing was done.
    Before,
    /// The call did its work, and its end is not known.
    After,
    /// No try works until the user changes something.
    Never,
    /// The call did its work, and its end never comes.
    Hang,
    /// The call is parked; the world ends it later, without a fault.
    Late,
}

/// How far a write on a disk without an exchange of names is.
#[derive(Debug, Clone)]
pub enum Stage {
    /// The page came off; nothing is at its path.
    Off { came_off: Option<Shown> },
    /// The path holds the first part of the new text.
    Part {
        came_off: Option<Shown>,
        inode: u64,
        part: String,
    },
    /// A renamed file is there under both names.
    Twice,
}

#[derive(Debug, Clone, Default)]
pub struct SimDisk {
    pub inodes: BTreeMap<u64, Node>,
    /// Vault paths and slot names.
    pub names: BTreeMap<String, u64>,
    next_inode: u64,
    pub clock_ns: i128,
    next_slot: u64,
    pub folder_gone: bool,
    /// The slots whose last look hangs.
    pub hung_looks: BTreeSet<String>,
    /// The disk cannot exchange two names in one step.
    pub no_swap: bool,
    /// The next write of a program into its open file ends in the middle of a
    /// letter.
    pub cut_next: bool,
    /// Another name leads to each file that came off.
    pub second_name: bool,
    /// A folder changes while it is listed.
    pub not_still: bool,
    /// The folder of the page cannot be listed.
    pub part_unreadable: bool,
    /// The file of the page cannot be read.
    pub page_unreadable: bool,
    /// These files are not on this disk; a placeholder stands for each.
    pub placeholders: BTreeSet<String>,
    /// The slots with a file that nobody can read. A look still shows its time.
    pub unread_slots: BTreeSet<String>,
    /// Nobody can list these folders or read a file in them.
    pub closed: BTreeSet<String>,
    /// No listing shows this file. `false`: a look does not show it either,
    /// only a write meets it.
    pub unlisted: Option<(&'static str, bool)>,
    /// A program still has the page open at the next exchange.
    pub page_open: bool,
    /// Where the first part of a page ends: behind this text in this line.
    /// Else in the middle of the text.
    pub part_ends: Option<(usize, &'static str)>,
    /// The first part of a page, also of a new one, has so many bytes.
    pub part_bytes: Option<usize>,
    /// The words that a cut write into a file that is no slot lost, until a
    /// later write of such a file has them.
    pub cut_lost: BTreeSet<String>,
    /// The path and the text of the page that a write took off it, until a
    /// file is there again. It stands when the write breaks off or its process
    /// ends.
    off: Option<(String, String)>,
    /// All spellings of a name (letter case, Unicode form) are one file, as on
    /// a Mac.
    pub folds: bool,
    /// The file of [`super::second`]. It is no part of `names`, so no rule
    /// about the page of the case sees it.
    pub second: Option<(FileKey, Shown)>,
}

/// No disk of a Mac or of Linux takes a longer name.
const LONGEST_NAME: usize = 255;

pub fn is_too_long(path: &str) -> bool {
    path.split('/').any(|part| part.len() > LONGEST_NAME)
}

impl SimDisk {
    fn tick(&mut self) -> i128 {
        self.clock_ns += 1_000_000;
        self.clock_ns
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        self.names
            .get(name)
            .map(|inode| self.inodes[inode].text.as_str())
    }

    /// The text that a write took off this path, while nothing is there yet.
    pub fn page_off(&self, path: &str) -> Option<&str> {
        self.off
            .as_ref()
            .filter(|(of, _)| of == path)
            .map(|(_, text)| text.as_str())
    }

    /// The name on the disk of the file that a program gets under this name.
    pub fn spelled(&self, name: &str) -> String {
        if !self.folds || self.names.contains_key(name) {
            return name.into();
        }
        let key = holon_api::caseless_fold(name);
        let is = |there: &&String| holon_api::caseless_fold(there) == key;
        self.names.keys().find(is).cloned().unwrap_or(name.into())
    }

    fn is_taken(&self, name: &str) -> bool {
        self.names.contains_key(&self.spelled(name))
    }

    /// Another file than the one at `path` has the name `to`.
    fn is_of_another(&self, to: &str, path: &str) -> bool {
        self.is_taken(to) && (to == path || self.spelled(to) != path)
    }

    pub fn inode_of(&self, name: &str) -> Option<u64> {
        self.names.get(name).copied()
    }

    pub fn shown(&self, name: &str) -> Option<Shown> {
        let inode = *self.names.get(name)?;
        let node = &self.inodes[&inode];
        Some(Shown {
            text: Arc::from(node.text.as_str()),
            stamp: Stamp {
                modified_ns: node.modified_ns,
                size: node.text.len() as u64,
                inode,
            },
        })
    }

    /// Gives the file under `name` the number of a file that is gone.
    pub fn take_number(&mut self, name: &str, freed: u64) {
        assert!(
            !self.names.values().any(|i| *i == freed),
            "the number {freed} is in use"
        );
        let node = self.inodes.remove(&self.names[name]).unwrap();
        self.inodes.insert(freed, node);
        self.names.insert(name.to_string(), freed);
    }

    /// A new file under `name`, over whatever was there (a rename over it).
    pub fn create(&mut self, name: &str, text: &str) -> u64 {
        self.next_inode += 1;
        let modified_ns = self.tick();
        self.inodes.insert(
            self.next_inode,
            Node {
                text: text.to_string(),
                modified_ns,
                cut: false,
                part: false,
                whole: text.to_string(),
                came_off: None,
            },
        );
        self.names.insert(name.to_string(), self.next_inode);
        self.off.take_if(|(path, _)| path == name);
        self.next_inode
    }

    /// Writes into the file that `name` names now; makes it when it is not
    /// there.
    pub fn write_in_place(&mut self, name: &str, text: &str) {
        match self.names.get(name).copied() {
            Some(inode) => {
                self.write_inode(inode, text);
            }
            None => {
                self.create(name, text);
            }
        }
    }

    /// Writes through an open file. `false`: the file has no name any more,
    /// so nobody can see the text.
    pub fn write_inode(&mut self, inode: u64, text: &str) -> bool {
        let modified_ns = self.tick();
        let node = self
            .inodes
            .get_mut(&inode)
            .expect("a write into a file that was never made");
        node.text = text.to_string();
        node.whole = text.to_string();
        node.modified_ns = modified_ns;
        node.cut = std::mem::take(&mut self.cut_next) && !text.is_empty();
        node.part = false;
        if node.cut {
            node.text.pop();
        }
        let slot = |(name, i): (&String, &u64)| *i == inode && name.starts_with('.');
        if !self.names.iter().any(slot) {
            let kept = words_in(&node.text);
            self.cut_lost.retain(|w| !kept.contains(w));
            self.cut_lost
                .extend(words_in(text).into_iter().filter(|w| !kept.contains(w)));
        }
        self.names.values().any(|i| *i == inode)
    }

    /// A file with this text ended in the middle of a letter when it came off
    /// the page.
    pub fn came_off_cut(&self, text: &str) -> bool {
        let off = |n: &Node| n.cut && n.came_off.as_deref() == Some(text);
        self.inodes.values().any(off)
    }

    pub fn is_cut(&self, name: &str) -> bool {
        self.names.get(name).is_some_and(|i| self.inodes[i].cut)
    }

    pub fn is_part(&self, name: &str) -> bool {
        self.names.get(name).is_some_and(|i| self.inodes[i].part)
    }

    /// The page goes to its slot.
    fn comes_off(&mut self, path: &str, slot: &SlotName) {
        if let Some(inode) = self.names.remove(path) {
            let node = self.inodes.get_mut(&inode).unwrap();
            node.came_off = Some(node.text.clone());
            self.names.insert(slot.0.clone(), inode);
        }
    }

    pub fn remove(&mut self, name: &str) {
        self.names.remove(name);
    }

    /// The program that wrote last gives the file its older time again.
    pub fn set_time(&mut self, inode: u64, modified_ns: i128) {
        self.inodes.get_mut(&inode).unwrap().modified_ns = modified_ns;
    }

    /// The first step of the removal of a slot: the decided text goes off its
    /// name. A program that has it open can still write into it.
    pub fn slot_goes(&mut self, slot: &SlotName, decided: &(Stamp, TextHash)) -> bool {
        let as_decided = |s: &Shown| {
            s.stamp == decided.0
                && planted_faults::fault!(
                    "holon-file-sync::world-a-removal-of-a-slot-compares-only-the-stamp",
                    TextHash::of(&s.text) == decided.1,
                    true
                )
        };
        if self.folder_gone || !self.shown(&slot.0).as_ref().is_some_and(as_decided) {
            return false;
        }
        let inode = self.names.remove(&slot.0).unwrap();
        self.names
            .insert(format!("{}{GOING}", slot.0), inode)
            .is_none()
    }

    /// The process ended inside a removal: the first look after the start puts
    /// the text back at its slot.
    pub fn removals_stop(&mut self) {
        for (slot, _) in self.left_aside() {
            let inode = self.names.remove(&format!("{}{GOING}", slot.0)).unwrap();
            assert!(
                self.names.insert(slot.0, inode).is_none(),
                "a text came into a slot while its removal ran"
            );
        }
    }

    /// A removal took this file off its slot and did not end.
    pub fn is_aside(&self, inode: u64) -> bool {
        self.names
            .iter()
            .any(|(name, i)| *i == inode && name.ends_with(GOING))
    }

    /// The texts that a removal took off a slot and did not put back.
    pub fn left_aside(&self) -> Vec<(SlotName, String)> {
        let going = |(name, inode): (&String, &u64)| {
            let slot = name.strip_suffix(GOING)?;
            Some((SlotName(slot.into()), self.inodes[inode].text.clone()))
        };
        self.names.iter().filter_map(going).collect()
    }

    /// The words in the files of the slot folder that a standing notice names
    /// as a text that waits.
    pub fn waiting_words(&self, notices: &[Notice]) -> BTreeSet<String> {
        let text = |n: &Notice| match &n.what {
            What::TextWaitsInSlot(slot) => self.text(&slot.0).map(words_in),
            _ => None,
        };
        notices.iter().filter_map(text).flatten().collect()
    }

    pub fn words_behind_a_hang(&self, notices: &[Notice]) -> BTreeSet<String> {
        self.texts_behind_a_hang(notices)
            .into_iter()
            .flat_map(words_in)
            .collect()
    }

    /// The texts of the slots whose look hangs, when a notice says so.
    pub fn texts_behind_a_hang(&self, notices: &[Notice]) -> Vec<&str> {
        if !notices
            .iter()
            .any(|n| matches!(&n.what, What::CannotRead(why) if why.0 == "LookSlot hangs"))
        {
            return Vec::new();
        }
        self.hung_looks
            .iter()
            .filter_map(|slot| self.text(slot))
            .collect()
    }

    pub fn slots(&self) -> Vec<SlotName> {
        self.names
            .keys()
            .filter(|name| name.starts_with(SLOT_FOLDER) && !name.ends_with(GOING))
            .map(|name| SlotName(name.clone()))
            .collect()
    }

    /// The files of the slot folder as the load of the records reads them.
    pub fn slot_texts(&self) -> Vec<LostSlot> {
        let read = |name: SlotName| LostSlot {
            now: self.read(&name.0, SLOT_FOLDER),
            name,
        };
        self.slots().into_iter().map(read).collect()
    }

    /// The vault content: no part of the path begins with a dot.
    pub fn vault_files(&self) -> Vec<String> {
        self.names
            .keys()
            .filter(|name| !name.split('/').any(|part| part.starts_with('.')))
            .cloned()
            .collect()
    }

    pub fn is_closed(&self, name: &str) -> bool {
        self.closed.iter().any(|folder| {
            name.strip_prefix(folder.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// A name that the disk spells in another way is not there.
    fn read(&self, name: &str, folder: &str) -> DiskSeen {
        let spelled = planted_faults::fault!(
            "holon-file-sync::world-a-look-finds-another-spelling-of-the-name",
            name.to_string(),
            self.spelled(name)
        );
        let name = spelled.as_str();
        if self.folder_gone {
            return DiskSeen::FolderNotPresent;
        }
        if let Some((_, shown)) = self.second.as_ref().filter(|(at, _)| at.as_str() == name) {
            return DiskSeen::Text(shown.clone());
        }
        if self.is_closed(name) || self.unread_slots.contains(name) {
            return DiskSeen::Unreadable(Reason("no permission".into()));
        }
        if self.placeholders.contains(name) {
            return DiskSeen::Gone(GoneProof {
                folder: folder.to_string(),
            });
        }
        if self.page_unreadable && !name.starts_with('.') {
            return DiskSeen::Unreadable(Reason("no permission".into()));
        }
        match self
            .shown(name)
            .filter(|_| self.unlisted != Some((name, false)))
        {
            Some(shown) if self.is_cut(name) => DiskSeen::CutInLetter(shown),
            Some(shown) => DiskSeen::Text(shown),
            None => DiskSeen::Gone(GoneProof {
                folder: folder.to_string(),
            }),
        }
    }

    pub fn look(&self, file: &FileKey) -> DiskSeen {
        self.read(file.as_str(), file.folder())
    }

    fn list(&self, scope: &Scope) -> Result<Listing, ListError> {
        if self.folder_gone {
            return Err(ListError::FolderNotPresent);
        }
        if self.part_unreadable {
            return Ok(Listing {
                files: vec![],
                still: !self.not_still,
                unreadable: vec![UnreadableFolder {
                    folder: String::new(),
                    reason: Reason("no permission".into()),
                }],
            });
        }
        let mut files = Vec::new();
        for name in self.vault_files() {
            if self.is_closed(&name) {
                continue;
            }
            if self.unlisted.is_some_and(|(unlisted, _)| unlisted == name) {
                continue;
            }
            let file = FileKey::parse(&name).expect("the world makes only vault paths");
            if let Scope::Folders(folders) = scope
                && !folders.iter().any(|f| f == file.folder())
            {
                continue;
            }
            let kind = if name.contains(".kept-") {
                ListedKind::KeptCopy
            } else if name.contains(".sync-conflict-") {
                ListedKind::SyncConflict
            } else if self.placeholders.contains(&name) {
                ListedKind::Placeholder
            } else {
                ListedKind::Page
            };
            files.push(Listed {
                stamp: self.shown(&name).unwrap().stamp,
                file,
                kind,
            });
        }
        let in_scope = |file: &FileKey| match scope {
            Scope::Folders(folders) => folders.iter().any(|f| f == file.folder()),
            _ => true,
        };
        let second = self.second.iter().filter(|(file, _)| in_scope(file));
        files.extend(second.map(|(file, shown)| Listed {
            file: file.clone(),
            stamp: shown.stamp,
            kind: ListedKind::Page,
        }));
        Ok(Listing {
            files,
            still: !self.not_still,
            unreadable: (self.closed.iter())
                .map(|folder| UnreadableFolder {
                    folder: folder.clone(),
                    reason: Reason("no permission".into()),
                })
                .collect(),
        })
    }

    fn change(&mut self, change: &FileChange, slot: &SlotName, fault: Fault) -> FileEnd {
        match fault {
            Fault::Before => {
                return FileEnd::NotStarted(Failure::Now(Reason("the disk is full".into())));
            }
            Fault::Never => {
                return FileEnd::NotStarted(Failure::Never(Reason("the path is read-only".into())));
            }
            Fault::None | Fault::After | Fault::Hang | Fault::Late => {}
        }
        if self.folder_gone {
            return FileEnd::NotStarted(Failure::Now(Reason(
                "the vault folder is not there".into(),
            )));
        }
        if self.names.contains_key(&slot.0) {
            return FileEnd::NotStarted(Failure::Never(Reason(format!(
                "the slot {} is taken",
                slot.0
            ))));
        }
        let path = planted_faults::fault!(
            "holon-file-sync::world-a-look-finds-another-spelling-of-the-name",
            change.path().as_str().to_string(),
            self.spelled(change.path().as_str())
        );
        let new_name = match change {
            FileChange::New { .. } => Some(path.as_str()),
            FileChange::Move { to, .. } => Some(to.as_str()),
            FileChange::Exchange { .. } | FileChange::Remove { .. } => None,
        };
        if new_name.is_some_and(is_too_long) {
            return FileEnd::NotStarted(Failure::Never(Reason("the name is too long".into())));
        }
        if self.is_closed(&path) {
            return FileEnd::NotStarted(Failure::Never(Reason("no permission".into())));
        }
        if self.placeholders.contains(&path) {
            return match change {
                FileChange::New { .. } | FileChange::Exchange { .. } => FileEnd::NotNew,
                FileChange::Remove { .. } | FileChange::Move { .. } => {
                    FileEnd::NotStarted(Failure::Never(Reason("a placeholder".into())))
                }
            };
        }
        let came_off = self.shown(&path);
        let now = match change {
            FileChange::New { text, .. } => {
                if self.is_taken(&path) {
                    return FileEnd::NotNew;
                }
                self.create(&path, text);
                Some(DiskSeen::Text(self.shown(&path).unwrap()))
            }
            FileChange::Exchange { text, .. } => {
                if came_off.is_none() {
                    return FileEnd::NotNew;
                }
                self.comes_off(&path, slot);
                self.create(&path, text);
                Some(DiskSeen::Text(self.shown(&path).unwrap()))
            }
            FileChange::Remove { path: key, .. } => {
                self.comes_off(&path, slot);
                let now = self.read(&path, key.folder());
                if let Some(shown) = &came_off
                    && planted_faults::fault!(
                        "holon-file-sync::world-a-removal-leaves-the-file",
                        false,
                        true
                    )
                {
                    self.create(&path, &shown.text);
                }
                Some(now)
            }
            FileChange::Move { to, .. } => {
                if self.is_of_another(to.as_str(), &path) || came_off.is_none() {
                    return FileEnd::NotNew;
                }
                self.folder_moves(&path, to.as_str());
                let inode = self.names.remove(&path).expect("the file is there");
                self.names.insert(to.as_str().to_string(), inode);
                let now = self.read(to.as_str(), to.folder());
                return match fault {
                    Fault::After => FileEnd::NotKnown(Reason("the disk did not answer".into())),
                    _ => FileEnd::Changed {
                        came_off: None,
                        now: Some(now),
                    },
                };
            }
        };
        if fault == Fault::After {
            return FileEnd::NotKnown(Reason("the disk did not answer".into()));
        }
        let now = now.filter(|_| !std::mem::take(&mut self.page_open));
        FileEnd::Changed { came_off, now }
    }

    /// The pages below a page lie in the folder of its name. A folder that is
    /// there stays, and so do the files below.
    fn folder_moves(&mut self, from: &str, to: &str) {
        let folder = |path: &str| format!("{}/", path.rsplit_once('.').map_or(path, |p| p.0));
        let (from, to) = (folder(from), folder(to));
        if self.names.keys().any(|name| name.starts_with(&to)) {
            return;
        }
        let below: Vec<String> = (self.names.keys())
            .filter(|name| name.starts_with(&from))
            .cloned()
            .collect();
        for name in below {
            let inode = self.names.remove(&name).expect("just listed");
            let new = format!("{to}{}", &name[from.len()..]);
            if self.placeholders.remove(&name) {
                self.placeholders.insert(new.clone());
            }
            self.names.insert(new, inode);
        }
    }

    /// [`FileChange::Move`] on a disk without a rename that never replaces.
    fn move_step(
        &mut self,
        path: &FileKey,
        to: &FileKey,
        slot: &SlotName,
        stage: Option<Stage>,
    ) -> Result<FileEnd, Stage> {
        let Some(shown) = self.shown(path.as_str()) else {
            return Ok(match stage {
                None => FileEnd::NotNew,
                Some(_) => FileEnd::Changed {
                    came_off: None,
                    now: Some(self.read(to.as_str(), to.folder())),
                },
            });
        };
        if stage.is_none() {
            if self.is_of_another(to.as_str(), path.as_str()) {
                return Ok(FileEnd::NotNew);
            }
            self.folder_moves(path.as_str(), to.as_str());
            // Two spellings of one name never stand beside each other.
            if self.is_taken(to.as_str()) {
                let inode = self.names.remove(path.as_str()).expect("just shown");
                self.names.insert(to.as_str().to_string(), inode);
                return Ok(FileEnd::Changed {
                    came_off: None,
                    now: Some(self.read(to.as_str(), to.folder())),
                });
            }
            self.create(to.as_str(), &shown.text);
            return Err(Stage::Twice);
        }
        self.comes_off(path.as_str(), slot);
        Ok(FileEnd::Changed {
            came_off: Some(shown),
            now: Some(self.read(to.as_str(), to.folder())),
        })
    }

    /// One step of a change. `Err`: the change goes on at a later step.
    pub fn change_step(
        &mut self,
        change: &FileChange,
        slot: &SlotName,
        fault: Fault,
        stage: Option<Stage>,
    ) -> Result<FileEnd, Stage> {
        if let FileChange::Move { path, to, .. } = change
            && self.no_swap
            && fault == Fault::None
        {
            return self.move_step(path, to, slot, stage);
        }
        let (path, text) = match change {
            FileChange::Exchange { path, text, .. } => (path, text),
            FileChange::New { path, text, .. } if self.part_bytes.is_some() => (path, text),
            _ => return Ok(self.change(change, slot, fault)),
        };
        let broke = || FileEnd::NotKnown(Reason("the write broke off".into()));
        let read_back = |disk: &Self| Some(disk.read(path.as_str(), path.folder()));
        match stage {
            None if !self.no_swap
                || fault != Fault::None
                || self.folder_gone
                || self.names.contains_key(&slot.0)
                || is_too_long(path.as_str())
                || (matches!(change, FileChange::New { .. }) && self.is_taken(path.as_str()))
                || (matches!(change, FileChange::Exchange { .. })
                    && !self.names.contains_key(path.as_str())) =>
            {
                Ok(self.change(change, slot, fault))
            }
            None => {
                let came_off = self.shown(path.as_str());
                self.comes_off(path.as_str(), slot);
                self.off = came_off
                    .as_ref()
                    .map(|shown| (path.as_str().to_string(), shown.text.to_string()));
                Err(Stage::Off { came_off })
            }
            Some(_) if fault != Fault::None => Ok(broke()),
            Some(Stage::Twice) => unreachable!("only a move has a file twice"),
            Some(Stage::Off { came_off }) => {
                if self.names.contains_key(path.as_str()) {
                    return Ok(FileEnd::Changed {
                        came_off,
                        now: read_back(self),
                    });
                }
                let ends = self.part_ends.map_or(text.len() / 2, |(line, behind)| {
                    let from: usize = text.split_inclusive('\n').take(line).map(str::len).sum();
                    let at = text[from..]
                        .find(behind)
                        .expect("the page has the text of the cut");
                    from + at + behind.len()
                });
                let end = self.part_bytes.map_or(ends, |n| n.min(text.len()));
                let whole = text.floor_char_boundary(end);
                let inode = self.create(path.as_str(), &text[..whole]);
                let node = self.inodes.get_mut(&inode).unwrap();
                node.cut = whole < end;
                node.part = true;
                let part = self.inodes[&inode].text.clone();
                Err(Stage::Part {
                    came_off,
                    inode,
                    part,
                })
            }
            Some(Stage::Part {
                came_off,
                inode,
                part,
            }) => {
                if self.names.get(path.as_str()) == Some(&inode) && self.inodes[&inode].text == part
                {
                    let of_a_program = std::mem::take(&mut self.cut_next);
                    self.write_inode(inode, text);
                    self.cut_next = of_a_program;
                }
                Ok(FileEnd::Changed {
                    came_off,
                    now: read_back(self),
                })
            }
        }
    }

    fn keep(&mut self, copy: &KeptCopy) -> Result<FileKey, Reason> {
        let hash: String = TextHash::of(&copy.text).0[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let name = match &copy.beside {
            Some(file) => {
                let stem = file
                    .as_str()
                    .strip_suffix(".outline")
                    .unwrap_or(file.as_str());
                format!("{stem}.kept-{hash}.outline")
            }
            None => format!("{}.kept-{hash}.outline", copy.page.id()),
        };
        if self.text(&name) != Some(&*copy.text) {
            self.create(&name, &copy.text);
        }
        FileKey::parse(&name).map_err(|e| Reason(e.to_string()))
    }

    /// Ends one file call of the core.
    pub fn answer(&mut self, call: &Call, fault: Fault) -> Reply {
        let failed = |what: &str| Reason(format!("{what} failed"));
        match call {
            Call::Read(file) => Reply::Read(match fault {
                Fault::None => self.read(file.as_str(), file.folder()),
                _ => DiskSeen::Unreadable(failed("the read")),
            }),
            Call::List(scope) => Reply::List(match fault {
                Fault::None => self.list(scope),
                _ => Err(ListError::Unreadable(failed("the listing"))),
            }),
            Call::Change(change, slot) => Reply::Change(self.change(change, slot, fault)),
            Call::FreeSlot(_) => Reply::FreeSlot(match fault {
                Fault::None | Fault::After | Fault::Hang | Fault::Late => {
                    self.next_slot += 1;
                    Ok(SlotName(format!("{SLOT_FOLDER}/s{}", self.next_slot)))
                }
                Fault::Before => Err(Failure::Now(failed("the slot folder"))),
                Fault::Never => Err(Failure::Never(failed("the slot folder"))),
            }),
            Call::LookAtSlot(slot) => Reply::LookAtSlot(match (fault, self.shown(&slot.0)) {
                _ if self.folder_gone => SlotSeen::Unreadable(failed("the look at the slot")),
                (Fault::None, Some(shown)) if self.second_name => SlotSeen::SecondName(shown.stamp),
                (Fault::None, Some(shown)) => SlotSeen::Stamp(shown.stamp),
                (Fault::None, None) => SlotSeen::Empty,
                _ => SlotSeen::Unreadable(failed("the look at the slot")),
            }),
            Call::ReadSlot(slot) => Reply::ReadSlot(match fault {
                Fault::None => self.read(&slot.0, SLOT_FOLDER),
                _ => DiskSeen::Unreadable(failed("the read of the slot")),
            }),
            Call::RemoveSlot(slot, decided)
                if self.names.contains_key(&format!("{}{GOING}", slot.0)) =>
            {
                let going = format!("{}{GOING}", slot.0);
                let shown = self.shown(&going).unwrap();
                Reply::RemoveSlot(if shown.stamp == decided.0 {
                    self.names.remove(&going);
                    match fault {
                        Fault::None => SlotEnd::Removed,
                        _ => SlotEnd::Failed(failed("the removal of the slot")),
                    }
                } else if fault == Fault::None && !self.folder_gone {
                    let inode = self.names.remove(&going).unwrap();
                    let was = self.names.insert(slot.0.clone(), inode);
                    assert!(
                        was.is_none(),
                        "another text came into {slot:?} while its removal ran"
                    );
                    SlotEnd::Changed(shown.stamp)
                } else {
                    SlotEnd::Failed(failed(&format!(
                        "the way back of {going}, a text that a program wrote,"
                    )))
                })
            }
            Call::RemoveSlot(slot, decided) => {
                // The port compares with what a read of the slot gives.
                let shown = match self.read(&slot.0, SLOT_FOLDER) {
                    DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => Some(shown),
                    _ => None,
                };
                let end = match (fault, shown) {
                    (fault, _)
                        if self.folder_gone || matches!(fault, Fault::Before | Fault::Never) =>
                    {
                        return Reply::RemoveSlot(SlotEnd::Failed(failed(
                            "the removal of the slot",
                        )));
                    }
                    (_, None) => SlotEnd::Removed,
                    (_, Some(shown))
                        if shown.stamp == decided.0 && TextHash::of(&shown.text) == decided.1 =>
                    {
                        self.remove(&slot.0);
                        SlotEnd::Removed
                    }
                    (_, Some(shown)) => SlotEnd::Changed(shown.stamp),
                };
                Reply::RemoveSlot(match fault {
                    Fault::After => SlotEnd::Failed(failed("the removal of the slot")),
                    _ => end,
                })
            }
            Call::Keep(copy) => Reply::Keep(match fault {
                Fault::None => self.keep(copy),
                Fault::After => self.keep(copy).and(Err(failed("the copy"))),
                Fault::Before | Fault::Never | Fault::Hang | Fault::Late => Err(failed("the copy")),
            }),
            _ => panic!("not a call of the file port"),
        }
    }
}

/// An old text at a free path is excused only for the words of the page that a
/// write took off, that its program neither read nor saves. The forms are the
/// whole input space: how far the write came, what happened at the path since,
/// and what the program knows.
#[test]
fn a_page_is_off_its_path_until_a_file_is_there_again() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Since {
        Nothing,
        ASave,
        ASaveAndItsDeletion,
        AnotherPage,
    }
    let path = "page.outline";
    let since = [
        Since::Nothing,
        Since::ASave,
        Since::ASaveAndItsDeletion,
        Since::AnotherPage,
    ];
    for end in [None, Some(Fault::Before), Some(Fault::After)] {
        for since in since {
            for form in 0..4 {
                let [read, saved] = [1, 2].map(|bit| form & bit != 0);
                let mut ledger = Ledger::default();
                let [shown, new] = [0, 1].map(|_| ledger.type_word(Side::Holon, false));
                ledger.entered([&shown, &new]);
                let mut disk = SimDisk {
                    no_swap: true,
                    ..SimDisk::default()
                };
                disk.create(path, &shown);
                assert_eq!(disk.page_off(path), None, "the page is at its path");
                let change = FileChange::Exchange {
                    path: FileKey::parse(path).unwrap(),
                    expect: disk.shown(path).unwrap(),
                    text: Arc::from(new.as_str()),
                };
                let slot = SlotName("s1".into());
                let off = disk.change_step(&change, &slot, Fault::None, None);
                let stage = off.expect_err("the first step leaves the path free");
                if let Some(fault) = end {
                    let broke = disk.change_step(&change, &slot, fault, Some(stage));
                    assert!(matches!(broke, Ok(FileEnd::NotKnown(_))));
                }
                match since {
                    Since::Nothing => {}
                    Since::ASave => {
                        disk.create(path, "");
                    }
                    Since::ASaveAndItsDeletion => {
                        disk.create(path, "");
                        disk.remove(path);
                    }
                    Since::AnotherPage => {
                        disk.create("other.outline", "");
                    }
                }
                let unread = Vec::from_iter(words_in(disk.page_off(path).unwrap_or_default()));
                let text = |has: bool| if has { shown.as_str() } else { "" };
                ledger.overwritten(&unread, text(read), text(saved));
                let still_off = matches!(since, Since::Nothing | Since::AnotherPage);
                assert_eq!(
                    ledger.words[&shown].excused.is_some(),
                    still_off && !read && !saved,
                    "{end:?}, {since:?}, form {form}"
                );
                assert_eq!(ledger.words[&new].excused, None, "only in the new text");
            }
        }
    }
}

/// The two kinds of a disk are the whole input space.
#[test]
fn an_exchange_without_a_file_at_its_path_changes_nothing() {
    for no_swap in [false, true] {
        let mut disk = SimDisk {
            no_swap,
            ..SimDisk::default()
        };
        disk.create("page.outline", "old");
        let expect = disk.shown("page.outline").unwrap();
        disk.remove("page.outline");
        let change = FileChange::Exchange {
            path: FileKey::parse("page.outline").unwrap(),
            expect,
            text: Arc::from("new"),
        };
        let slot = SlotName("s1".into());
        let end = disk.change_step(&change, &slot, Fault::None, None);
        assert_eq!(end.unwrap(), FileEnd::NotNew);
        assert_eq!(disk.vault_files(), [""; 0]);
        assert_eq!(disk.slots(), []);
    }
}

#[test]
fn a_cut_text_came_off_only_when_its_file_left_the_page() {
    for form in 0..8 {
        let [cut, off, same] = [1, 2, 4].map(|bit| form & bit != 0);
        let mut disk = SimDisk::default();
        disk.create("page.outline", "old");
        disk.cut_next = cut;
        disk.write_in_place("page.outline", "text");
        if off {
            disk.comes_off("page.outline", &SlotName("s1".into()));
        }
        let asked = if same { "tex" } else { "old" };
        assert_eq!(disk.came_off_cut(asked), cut && off && same, "{form:03b}");
    }
}
