//! The checks read the base of the saved record of the core. They are right
//! only while this base is a text that stood in the file.

use std::collections::BTreeSet;

use holon_file_sync::record::Base;

/// Each text that the file of the page ever had.
#[derive(Default)]
pub struct Bases {
    stood: BTreeSet<String>,
}

impl Bases {
    pub fn saw(&mut self, text: Option<&str>) {
        if let Some(text) = text
            && !self.stood.contains(text)
        {
            self.stood.insert(text.to_string());
        }
    }

    /// `new` is saved over `had`.
    pub fn check(&self, new: &Base, had: Option<&Base>) -> Result<(), String> {
        match new {
            Base::Known { text, .. }
                if !self.stood.contains(&**text)
                    && !matches!(had, Some(Base::Known { text: had, .. }) if had == text) =>
            {
                Err(format!(
                    "BASE: a saved record has a base that never stood in the file: {text:?}"
                ))
            }
            _ => Ok(()),
        }
    }
}

/// These rows are the whole input space of the check.
#[test]
fn a_base_is_a_text_that_stood_in_the_file_or_the_base_before() {
    let base = |text: &str| Base::Known {
        text: text.into(),
        stamp: None,
    };
    let mut bases = Bases::default();
    bases.saw(Some("stood"));
    bases.saw(None);
    for (new, had, good) in [
        (base("stood"), None, true),
        (base("stood"), Some(base("before")), true),
        (base("before"), Some(base("before")), true),
        (base("other"), Some(base("before")), false),
        (base("other"), Some(Base::None), false),
        (base("other"), None, false),
        (Base::None, Some(base("before")), true),
    ] {
        let result = bases.check(&new, had.as_ref());
        assert_eq!(result.is_ok(), good, "{new:?} over {had:?}");
    }
}
