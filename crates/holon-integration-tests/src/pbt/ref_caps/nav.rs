//! `RefPins` / `RefPinsMut` / `RefNavHistory` / `RefNavHistoryMut` /
//! `RefArrowNav`.
//!
//! @pbt kind ref
//! @pbt covers navigation-history — models `navigation_history` rows: open
//!   pins per region, the AUTOINCREMENT `id` counter (`next_history_id`,
//!   bumped on INSERT not UPDATE), close-prior-then-insert focus contract, and
//!   arrow-nav target order. Row-id semantics are HAND-mirrored from SQLite.

use holon_api::Region;
use holon_api::entity_uri::EntityUri;
use holon_pbt_core::budget::CaretSeat;
use holon_pbt_core::budget::FocusRerender;
use holon_pbt_core::capabilities::RefNavHistory;
use holon_pbt_core::capabilities::RefNavHistoryMut;
use holon_pbt_core::capabilities::RefPins;
use holon_pbt_core::capabilities::RefPinsMut;

use super::super::reference_state::ReferenceState;
use super::super::ui_types::OpenPinEntry;

/// The layout block whose `:home:` names the Home page in the default layout.
pub(crate) const MAIN_PANEL_ID: &str = "default-main-panel";

impl ReferenceState {
    /// The page Go Home shows: the `:home:` property of the one root-layout
    /// child that carries it, naming a block that exists. `Err` says why there
    /// is none.
    pub(crate) fn home_target(&self) -> Result<EntityUri, String> {
        let root = holon_api::root_layout_block_uri();
        let named: Vec<&holon_api::Value> = self
            .domain
            .block_state
            .blocks
            .values()
            .filter(|b| b.parent_id == root)
            .filter_map(|b| b.properties.get("home"))
            .collect();
        let home = match named.as_slice() {
            [] => return Err("no layout block sets :home:".into()),
            [one] => EntityUri::block(
                one.as_string()
                    .ok_or_else(|| format!(":home: is not text: {one:?}"))?,
            ),
            many => return Err(format!(":home: is set on {} layout blocks", many.len())),
        };
        if !self.domain.block_state.blocks.contains_key(&home) {
            return Err(format!(":home: names {home}, which does not exist"));
        }
        Ok(home)
    }

    /// Go Home's store effect: focus the Home page like `nav_focus` (no row
    /// when it is already current), or disclose the missing Home and leave the
    /// history alone.
    pub(crate) fn go_home_in_ref(&mut self, region: Region) {
        use holon_conditions::ConditionKind;
        let home = match self.home_target() {
            Ok(home) => home,
            Err(_) => {
                self.conditions.raise(
                    holon_conditions::condition_bus::HOME_SUBJECT,
                    ConditionKind::HOME_NOT_SET,
                );
                return;
            }
        };
        self.conditions.clear(
            holon_conditions::condition_bus::HOME_SUBJECT,
            ConditionKind::HOME_NOT_SET,
        );
        if self.current_focus(region).as_ref() == Some(&home) {
            return;
        }
        let history = self.ui.tab.navigation_history.entry(region).or_default();
        history.entries.truncate(history.cursor + 1);
        history.entries.push(Some(home.clone()));
        history.cursor = history.entries.len() - 1;

        let history_id = self.ui.tab.next_history_id;
        self.ui.tab.next_history_id += 1;
        let added_ts_logical = self.ui.user.next_pin_ts;
        self.ui.user.next_pin_ts += 1;
        let pins = self.ui.user.open_pins.entry(region).or_default();
        pins.clear();
        pins.push(OpenPinEntry {
            history_id,
            block_id: Some(home),
            added_ts_logical,
        });
    }
}

impl RefPins for ReferenceState {
    fn open_pin_history_ids(&self) -> Vec<i64> {
        self.ui
            .user
            .open_pins
            .values()
            .flatten()
            .map(|p| p.history_id)
            .collect()
    }

    fn is_closeable_pin(&self, history_id: i64) -> bool {
        self.ui.user.open_pins.iter().any(|(region, pins)| {
            let focus = self.current_focus(*region);
            pins.iter()
                .any(|p| p.history_id == history_id && p.block_id.is_some() && p.block_id != focus)
        })
    }
}

impl RefPinsMut for ReferenceState {
    fn close_pin(&mut self, history_id: i64) {
        for pins in self.ui.user.open_pins.values_mut() {
            pins.retain(|p| p.history_id != history_id);
        }
    }

    fn upsert_open_pin(&mut self, region: Region, block_id: &EntityUri) {
        self.ui.tab.note_warm_focus_watchers();
        // Move-to-top dedup, mirroring `provider.rs::focus_pin`: SELECT
        // existing open `(region, block_id)`; UPDATE timestamp if found, else
        // INSERT. Bumping `next_pin_ts` (not `next_history_id`) on the UPDATE
        // path matches the no-INSERT path of `update_pin_timestamp.sql`.
        let added_ts_logical = self.ui.user.next_pin_ts;
        self.ui.user.next_pin_ts += 1;

        let pins = self.ui.user.open_pins.entry(region).or_default();
        if let Some(existing) = pins
            .iter_mut()
            .find(|p| p.block_id.as_ref() == Some(block_id))
        {
            existing.added_ts_logical = added_ts_logical;
        } else {
            let history_id = self.ui.tab.next_history_id;
            self.ui.tab.next_history_id += 1;
            self.ui
                .user
                .open_pins
                .entry(region)
                .or_default()
                .push(OpenPinEntry {
                    history_id,
                    block_id: Some(block_id.clone()),
                    added_ts_logical,
                });
        }
    }
}

// ─── RefNavHistory / RefNavHistoryMut ─────────────────────────────────

impl RefNavHistory for ReferenceState {
    fn can_go_back(&self, region: Region) -> bool {
        ReferenceState::can_go_back(self, region)
    }
    fn can_go_forward(&self, region: Region) -> bool {
        ReferenceState::can_go_forward(self, region)
    }
    fn predicts_navigation_focus(&self, block_id: &EntityUri, region: Region) -> bool {
        ReferenceState::predicts_navigation_focus(self, block_id, region)
    }
    fn predicted_sidebar_navigation_targets(&self) -> Vec<EntityUri> {
        ReferenceState::predicted_sidebar_navigation_targets(self)
    }
    fn drawer_is_open(&self, panel_id: &str) -> bool {
        holon_layout_testing::LayoutRefState::drawer_is_open(self, panel_id)
    }
    fn home_target(&self) -> Result<EntityUri, String> {
        ReferenceState::home_target(self)
    }
    fn last_transition(&self) -> Option<&'static str> {
        self.action.last_transition_kind
    }
}

impl ReferenceState {
    /// Mirror prod `go_back`/`go_forward`'s write-side reopen (ruled option
    /// (a)): the region's single open focus row becomes the back/forward
    /// target, so `expected_focus_root_ids` (derived from `open_pins`) tracks
    /// the page navigated to — not the departed page. Reopening flips the
    /// `closed_at` display flag on an EXISTING `navigation_history` row; it
    /// inserts nothing, so `next_history_id` is untouched. `target == None`
    /// models a home row (block_id NULL, filtered out of `focus_roots` → the
    /// panel falls through to its default render).
    fn sync_open_pin_to_back_forward_target(&mut self, region: Region, target: Option<EntityUri>) {
        // Precompute the defensive-fallback ids up front so the `open_pins`
        // borrow below never overlaps another `self.ui` field borrow. The
        // fallback branch only fires if `open_pins` is somehow empty — a
        // `can_go_back`/`can_go_forward`-gated call always has the one open
        // focus row `nav_focus` left behind.
        let pins_empty = self
            .ui
            .user
            .open_pins
            .get(&region)
            .map(|p| p.is_empty())
            .unwrap_or(true);
        let (fallback_history_id, fallback_ts) = if pins_empty {
            let ts = self.ui.user.next_pin_ts;
            self.ui.user.next_pin_ts += 1;
            (self.ui.tab.next_history_id.saturating_sub(1), ts)
        } else {
            (0, 0)
        };
        let pins = self.ui.user.open_pins.entry(region).or_default();
        match pins.last_mut() {
            // Back/forward retarget the row the cursor is on, which for a
            // nav_focus-built history is the last one; reopening only changes
            // which block that row points at.
            Some(pin) => pin.block_id = target,
            None => pins.push(OpenPinEntry {
                history_id: fallback_history_id,
                block_id: target,
                added_ts_logical: fallback_ts,
            }),
        }
    }
}

impl RefNavHistoryMut for ReferenceState {
    fn nav_step_back(&mut self, region: Region) {
        self.ui.tab.note_warm_focus_watchers();
        let target = self
            .ui
            .tab
            .navigation_history
            .get_mut(&region)
            .and_then(|history| {
                (history.cursor > 0).then(|| {
                    history.cursor -= 1;
                    history.entries.get(history.cursor).cloned().flatten()
                })
            });
        if let Some(target) = target {
            self.sync_open_pin_to_back_forward_target(region, target);
        }
        self.ui.tab.focused_entity_id.remove(&region);
        self.ui.tab.focused_cursor.remove(&region);
        // Blur on nav: clears `active_editor`, committing pending text only
        // under a real editor (mirrors prod's `on_blur`).
        self.blur_active_editor();
    }

    fn nav_step_forward(&mut self, region: Region) {
        self.ui.tab.note_warm_focus_watchers();
        let target = self
            .ui
            .tab
            .navigation_history
            .get_mut(&region)
            .and_then(|history| {
                (history.cursor < history.entries.len() - 1).then(|| {
                    history.cursor += 1;
                    history.entries.get(history.cursor).cloned().flatten()
                })
            });
        if let Some(target) = target {
            self.sync_open_pin_to_back_forward_target(region, target);
        }
        self.ui.tab.focused_entity_id.remove(&region);
        self.ui.tab.focused_cursor.remove(&region);
        self.blur_active_editor();
    }

    fn nav_set_home(&mut self, home: Option<&str>) {
        let panel = EntityUri::block(MAIN_PANEL_ID);
        let block = self
            .domain
            .block_state
            .blocks
            .get_mut(&panel)
            .unwrap_or_else(|| panic!("SetHome needs {panel} in the model"));
        match home {
            Some(raw) => {
                block.properties.insert(
                    "home".to_string(),
                    holon_api::Value::String(raw.to_string()),
                );
            }
            None => {
                block.properties.remove("home");
            }
        }
    }

    fn nav_go_home(&mut self, region: Region) {
        self.ui.tab.note_warm_focus_watchers();
        self.go_home_in_ref(region);
        self.ui.tab.focused_entity_id.remove(&region);
        self.ui.tab.focused_cursor.remove(&region);
        // Mirror prod: `maybe_mirror_navigation_focus` clears the global
        // `focused_block` on go_home regardless of which region triggered it.
        self.ui.tab.focused_block = None;
        self.blur_active_editor();
    }

    fn nav_focus(&mut self, region: Region, block_id: &EntityUri) {
        self.ui.tab.note_warm_focus_watchers();
        // Re-focusing the region's current target is idempotent in prod:
        // `navigation.focus` on the active target writes no new history row.
        let already_focused = self.current_focus(region).as_ref() == Some(block_id);

        // Budget model: the first navigation to a root creates its watch
        // matviews; recorded pre-insert because the budget invariant only sees
        // post-apply.
        self.ui.tab.last_navigate_first_visit =
            self.ui.tab.seen_focus_targets.insert(block_id.clone());

        if !already_focused {
            let history = self.ui.tab.navigation_history.entry(region).or_default();
            history.entries.truncate(history.cursor + 1);
            history.entries.push(Some(block_id.clone()));
            history.cursor = history.entries.len() - 1;

            // Mirror provider.rs `focus`: close all open rows in the region,
            // then insert a new open row. `next_history_id` follows
            // AUTOINCREMENT (INSERT only); a same-block re-focus inserts no
            // row, so the counter holds.
            let history_id = self.ui.tab.next_history_id;
            self.ui.tab.next_history_id += 1;
            let added_ts_logical = self.ui.user.next_pin_ts;
            self.ui.user.next_pin_ts += 1;
            let pins = self.ui.user.open_pins.entry(region).or_default();
            pins.clear();
            pins.push(OpenPinEntry {
                history_id,
                block_id: Some(block_id.clone()),
                added_ts_logical,
            });
        }

        self.ui.tab.focused_entity_id.remove(&region);
        self.ui.tab.focused_cursor.remove(&region);
        self.seat_caret_after_navigation(region, block_id);
        self.blur_active_editor();
    }

    fn nav_open_tab(&mut self, region: Region, block_id: &EntityUri) {
        // Cursor bookkeeping is identical to `nav_focus` — the tab the user
        // opened becomes the current one either way. What differs is the open
        // set: `focus` CLOSES the region's other rows, `open_tab` leaves them
        // open (`provider.rs::open_tab` inserts without a close sweep), so the
        // region accumulates background tabs.
        self.ui.tab.note_warm_focus_watchers();
        let previous = self.current_focus(region);
        let already_current = previous.as_ref() == Some(block_id);
        self.ui.tab.last_open_tab_rerenders = if already_current {
            (FocusRerender::None, FocusRerender::None)
        } else {
            (
                self.departing_rerender(region, previous.as_ref()),
                self.arriving_rerender(block_id),
            )
        };
        self.ui.tab.last_navigate_first_visit =
            self.ui.tab.seen_focus_targets.insert(block_id.clone());

        if !already_current {
            let history = self.ui.tab.navigation_history.entry(region).or_default();
            history.entries.truncate(history.cursor + 1);
            history.entries.push(Some(block_id.clone()));
            history.cursor = history.entries.len() - 1;
        }

        // Dedup mirrors `get_open_history_id.sql`: an open row for this
        // `(region, block_id)` means `open_tab` delegated to `activate` —
        // cursor-only, no INSERT, and NO reordering (no SQL moves open rows).
        let pins = self.ui.user.open_pins.entry(region).or_default();
        let already_open = pins.iter().any(|p| p.block_id.as_ref() == Some(block_id));
        // The two branches issue different SQL, so the budget needs to know
        // which one ran; post-apply the row is open either way.
        self.ui.tab.last_open_tab_activated = already_open;
        if !already_open {
            let history_id = self.ui.tab.next_history_id;
            self.ui.tab.next_history_id += 1;
            let added_ts_logical = self.ui.user.next_pin_ts;
            self.ui.user.next_pin_ts += 1;
            self.ui
                .user
                .open_pins
                .entry(region)
                .or_default()
                .push(OpenPinEntry {
                    history_id,
                    block_id: Some(block_id.clone()),
                    added_ts_logical,
                });
        }

        assert_eq!(
            region,
            Region::Main,
            "open_tab into {region:?}: the caret-seat budget models region main only"
        );
        self.ui.tab.last_open_tab_caret_seat = self.caret_seat_cost(block_id);
        self.ui.tab.focused_entity_id.remove(&region);
        self.ui.tab.focused_cursor.remove(&region);
        self.seat_caret_after_navigation(region, block_id);
        self.blur_active_editor();
    }
}

impl ReferenceState {
    /// The re-render of the block `region`'s cursor leaves: it stays a focus
    /// root iff another region's cursor rests on it too.
    fn departing_rerender(&self, region: Region, previous: Option<&EntityUri>) -> FocusRerender {
        let Some(previous) = previous else {
            return FocusRerender::None;
        };
        if !self.ui.tab.warm_focus_watchers.contains(previous) {
            return FocusRerender::None;
        }
        let root_elsewhere = self
            .ui
            .tab
            .navigation_history
            .iter()
            .any(|(r, h)| *r != region && h.current_focus().as_ref() == Some(previous));
        if root_elsewhere {
            FocusRerender::Root
        } else {
            FocusRerender::Leaf
        }
    }

    /// The re-render of the block `region`'s cursor moves to, which is no
    /// focus root of `region` yet.
    fn arriving_rerender(&self, target: &EntityUri) -> FocusRerender {
        if !self.ui.tab.warm_focus_watchers.contains(target) {
            return FocusRerender::None;
        }
        let root_elsewhere = self
            .ui
            .tab
            .navigation_history
            .values()
            .any(|h| h.current_focus().as_ref() == Some(target));
        if root_elsewhere {
            FocusRerender::Root
        } else {
            FocusRerender::Promoted
        }
    }

    /// Mirror of a first seat's reads: the editor's source, then the
    /// vocabulary walk (`SqlTaskVocabularySource`), one read per row up to the
    /// first page, a missing row, or a row without a parent.
    fn caret_seat_cost(&self, destination: &EntityUri) -> CaretSeat {
        let target = self.caret_seat_for_navigation(destination);
        if self.ui.tab.seated_caret_targets.contains(&target) {
            return CaretSeat::Reseat;
        }
        let mut walk_reads = 0;
        let mut cursor = Some(target.clone());
        while let Some(id) = cursor {
            walk_reads += 1;
            cursor = match self.domain.block_state.blocks.get(&id) {
                Some(block) if !block.is_page() && block.parent_id != EntityUri::no_parent() => {
                    Some(block.parent_id.clone())
                }
                _ => None,
            };
        }
        match walk_reads {
            1 => CaretSeat::Fresh,
            2 => CaretSeat::FreshUnderPage,
            n => panic!(
                "open_tab into {destination} seats the caret on {target}, whose vocabulary walk \
                 reads {n} rows — a seat cost the budget does not model"
            ),
        }
    }
}

impl ReferenceState {
    /// Mirror `ReactiveEngine::spawn_caret_seat` (D97.a): a navigation that
    /// carries a target INTO MAIN seats the caret inside the destination, not
    /// on the destination. `open_tab` seats identically — it is a page
    /// navigation that differs from `focus` only in the SQL layer.
    ///
    /// Only region `main` seats: a right-sidebar pin must not steal the caret
    /// out of the page the user is typing in (`seat_caret_for_navigation`
    /// returns `None` for every other region).
    fn seat_caret_after_navigation(&mut self, region: Region, destination: &EntityUri) {
        if region != Region::Main {
            return;
        }
        let target = self.caret_seat_for_navigation(destination);
        self.ui.tab.seated_caret_targets.insert(target.clone());
        self.ui.tab.focused_block = Some(target);
    }
}

impl holon_pbt_core::capabilities::RefArrowNav for ReferenceState {
    type Direction = holon_frontend::navigation::NavDirection;

    fn region_has_focus(&self, region: Region) -> bool {
        self.ui.tab.focused_entity_id.contains_key(&region)
    }

    fn apply_arrow_navigate(
        &mut self,
        region: Region,
        direction: holon_frontend::navigation::NavDirection,
        steps: u8,
    ) {
        use holon_frontend::navigation::Boundary;
        use holon_frontend::navigation::CursorHint;
        use holon_frontend::navigation::NavDirection;

        use super::super::ui_types::CursorPosition;

        let mut current_id = self
            .ui
            .tab
            .focused_entity_id
            .get(&region)
            .expect("ArrowNavigate requires focused entity")
            .clone();
        let mut cursor = self
            .ui
            .tab
            .focused_cursor
            .get(&region)
            .copied()
            .unwrap_or(CursorPosition::start());

        let navigator = self.build_reference_navigator(region);

        for _ in 0..steps {
            let content = self
                .domain
                .block_state
                .blocks
                .get(&current_id)
                .map(|b| b.content.as_str())
                .unwrap_or("");
            let line_count = if content.is_empty() {
                1
            } else {
                content.split('\n').count()
            };
            let last_line = line_count.saturating_sub(1);

            let crosses_block = match direction {
                NavDirection::Up => cursor.line == 0,
                NavDirection::Down => cursor.line >= last_line,
                NavDirection::Left => cursor.line == 0 && cursor.column == 0,
                NavDirection::Right => {
                    let line_len = content
                        .split('\n')
                        .nth(cursor.line)
                        .map(|l| l.len())
                        .unwrap_or(0);
                    cursor.line >= last_line && cursor.column >= line_len
                }
            };

            if crosses_block {
                if let Some(ref nav) = navigator {
                    let boundary = match direction {
                        NavDirection::Up => Boundary::Top,
                        NavDirection::Down => Boundary::Bottom,
                        NavDirection::Left => Boundary::Left,
                        NavDirection::Right => Boundary::Right,
                    };
                    let hint = CursorHint {
                        column: cursor.column,
                        boundary,
                    };
                    if let Some(target) = nav.navigate(&current_id, direction, &hint) {
                        current_id = target.block_id.clone();
                        let target_content = self
                            .domain
                            .block_state
                            .blocks
                            .get(&current_id)
                            .map(|b| b.content.as_str())
                            .unwrap_or("");
                        let offset = holon_frontend::navigation::placement_to_offset(
                            target_content,
                            target.placement,
                        );
                        let (line, col) =
                            holon_frontend::navigation::offset_to_line_col(target_content, offset);
                        cursor = CursorPosition { line, column: col };
                    }
                }
            } else {
                match direction {
                    NavDirection::Up => {
                        cursor.line = cursor.line.saturating_sub(1);
                    }
                    NavDirection::Down => {
                        cursor.line = (cursor.line + 1).min(last_line);
                    }
                    NavDirection::Left => {
                        if cursor.column > 0 {
                            cursor.column -= 1;
                        } else if cursor.line > 0 {
                            cursor.line -= 1;
                            let prev_line_len = content
                                .split('\n')
                                .nth(cursor.line)
                                .map(|l| l.len())
                                .unwrap_or(0);
                            cursor.column = prev_line_len;
                        }
                    }
                    NavDirection::Right => {
                        let line_len = content
                            .split('\n')
                            .nth(cursor.line)
                            .map(|l| l.len())
                            .unwrap_or(0);
                        if cursor.column < line_len {
                            cursor.column += 1;
                        } else if cursor.line < last_line {
                            cursor.line += 1;
                            cursor.column = 0;
                        }
                    }
                }
            }
        }

        self.ui.tab.focused_block = Some(current_id.clone());
        self.ui.tab.focused_entity_id.insert(region, current_id);
        self.ui.tab.focused_cursor.insert(region, cursor);
    }
}
