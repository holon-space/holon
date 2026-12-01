//! Does painted text stay inside the window? The shared invariant and the
//! generator of long disclosure texts (banners, notes, toasts) at phone width.

use holon_frontend::geometry::ElementInfo;
use proptest::prelude::*;

/// Texts as the phone painted them past its right edge, kept as explicit
/// states so a change to the generator cannot turn them into other cases.
pub const DISCLOSURE_TEXT_EXAMPLES: &[&str] = &[
    // The device-key banner body on the phone (#1585 d5 main-screen.png); the
    // screenshot cuts the id after `8dae2`, the rest is a 32-hex id.
    "the keychain failed to load space.holon.device-key/device/8dae27c41b9e4f06a1d35c7e90b2f4a8: \
     Android Keystore entry could not be decrypted",
    // The cause `UnavailableKeychainStore` gives on Android, behind the
    // Settings note (#1585 d5 settings.png).
    "keychain is not implemented on android yet (op: load): no keychain backend is compiled in \
     for this platform; refusing to keep the secret in the clear instead",
    // One unbreakable 32-hex id that is wider than nothing else around it.
    "device 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef is not paired",
];

/// Words of 1-40 chars plus one unbreakable token of 40-120 chars, at least
/// 90 chars in all: at 12 px that is wider than any phone window.
pub fn disclosure_text() -> BoxedStrategy<String> {
    (
        prop::collection::vec("[a-zA-Z0-9,:()]{1,40}", 2..=16),
        "[a-z0-9./_-]{40,120}",
        any::<prop::sample::Index>(),
    )
        .prop_map(|(mut words, token, at)| {
            let at = at.index(words.len() + 1);
            words.insert(at, token);
            words.join(" ")
        })
        .prop_filter("one line must be wider than a phone window", |t| {
            t.chars().count() >= 90
        })
        .boxed()
}

/// Every element's LAYOUT box lies inside `[0, window_w]` and is not empty.
/// `ElementInfo`'s own rect is already cut at the window edge, so it cannot
/// show text that runs past it. Returns one line per element that does not
/// fit, so the caller asserts after teardown.
pub fn text_outside_window(lines: &[(String, ElementInfo)], window_w: f32) -> Vec<String> {
    lines
        .iter()
        .filter(|(_, i)| {
            let r = i.clip.layout;
            !(r.width > 0.0 && r.x >= 0.0 && r.x + r.width <= window_w)
        })
        .map(|(id, i)| {
            let r = i.clip.layout;
            format!(
                "{id} layout x={} w={} right={} > {window_w}: {:?}",
                r.x,
                r.width,
                r.x + r.width,
                i.displayed_text
            )
        })
        .collect()
}

/// Panics with every element of `lines` that ends past the window's right
/// edge, starts before its left edge, or paints nothing.
pub fn assert_text_inside_window(lines: &[(String, ElementInfo)], window_w: f32, context: &str) {
    let outside = text_outside_window(lines, window_w);
    assert!(
        outside.is_empty(),
        "{context}: text runs out of the {window_w} px window:\n{}",
        outside.join("\n")
    );
}
