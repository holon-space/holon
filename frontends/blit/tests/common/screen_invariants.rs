//! Invariants over the text a blit frame puts on screen.

use holon_blit::render::supported_widget_names;

/// A widget the frontend claims to support never renders as the
/// `[<name> missing]` placeholder.
pub fn assert_no_supported_placeholder(screen: &str) {
    let shown: Vec<&str> = supported_widget_names()
        .into_iter()
        .filter(|name| screen.contains(&format!("[{name} missing]")))
        .collect();
    assert!(
        shown.is_empty(),
        "supported widget(s) {shown:?} rendered as a missing placeholder; screen:\n{screen}"
    );
}

/// A frame painted from the live-block cache shows the same text as a frame
/// that interprets every live block again from the same state.
pub fn assert_cached_frame_matches_uncached(cached: &str, uncached: &str) {
    assert!(
        cached == uncached,
        "the cached frame differs from the uncached frame of the same state\n\
         --- cached ---\n{cached}\n--- uncached ---\n{uncached}"
    );
}
