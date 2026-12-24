//! The file for typed text that the store did not take before the quit.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use holon_frontend::typed_writes::UnsavedText;

/// Beside the database: the store has just refused this text.
pub fn unsaved_text_file(db_path: &Path) -> PathBuf {
    db_path.with_extension("unsaved-text.jsonl")
}

/// Add `texts` to `file`, one JSON object per line. What is in the file stays:
/// the person may not have seen the text of an earlier quit.
pub fn keep(file: &Path, texts: &[UnsavedText]) -> std::io::Result<()> {
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)?;
    let mut lines = String::new();
    // An earlier write that stopped in a line must not take this text with it.
    if out.metadata()?.len() > 0 {
        lines.push('\n');
    }
    for text in texts {
        lines.push_str(&serde_json::to_string(text)?);
        lines.push('\n');
    }
    out.write_all(lines.as_bytes())?;
    out.sync_all()
}
