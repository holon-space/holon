//! The store on which the core is tested, with small stand-ins for the parts of
//! its world that it names.

#[path = "../../../holon-file-sync/tests/world/calls.rs"]
pub mod calls;
#[path = "../../../holon-file-sync/tests/world/store.rs"]
pub mod store;

pub mod disk {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Fault {
        None,
        Before,
        After,
        Never,
        Hang,
        Late,
    }
}

mod format {
    use holon_api::EntityUri;

    pub const STATE: &str = "task_state";

    pub fn root() -> EntityUri {
        EntityUri::no_parent()
    }

    pub fn is_org() -> bool {
        false
    }
}

mod org {
    use holon_api::BlockWriteField;
    use holon_api::Value;
    use holon_api::block::Block;

    pub fn set_org_field(_: &mut Block, _: &BlockWriteField, _: Option<&Value>) -> bool {
        unreachable!("the format of these tests is not org")
    }
}

mod oracle {
    pub fn typed_words(_: &str) -> Vec<String> {
        Vec::new()
    }
}

mod last_save {
    use holon_api::EntityUri;
    use holon_api::block::Block;

    use super::format::root;
    use super::store::SimStore;

    pub fn store_of_lines(title: &str, lines: &[&str]) -> SimStore {
        let mut store = SimStore::default();
        let page = EntityUri::block("p1");
        let mut add = |block: Block| {
            let siblings = store.mem.children.entry(block.parent_id.clone());
            siblings.or_default().push(block.id.clone());
            store.mem.blocks.insert(block.id.clone(), block);
        };
        add(Block::new_text(page.clone(), root(), title));
        for (n, text) in lines.iter().enumerate() {
            let id = EntityUri::block(&format!("l{n}"));
            add(Block::new_text(id, page.clone(), *text));
        }
        store
    }
}
