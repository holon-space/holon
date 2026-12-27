//! The copies that Holon keeps of a text that no page shows.

use std::path::Path;
use std::path::PathBuf;

use holon_core::conflict_copy::is_conflict_copy;

/// The path below the vault and the text of each copy, also of those beside the
/// page files. The scan of the vault skips the folder of the kept copies.
pub fn kept_copies(root: &Path) -> Vec<(PathBuf, String)> {
    let mut folders = vec![root.to_path_buf()];
    let mut copies = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("list a folder of the vault") {
            let path = entry.expect("an entry of the vault").path();
            if path.is_dir() {
                folders.push(path);
            } else if is_conflict_copy(&path) {
                let name = path
                    .strip_prefix(root)
                    .expect("below the vault")
                    .to_path_buf();
                copies.push((name, std::fs::read_to_string(&path).expect("read a copy")));
            }
        }
    }
    copies.sort();
    copies
}
