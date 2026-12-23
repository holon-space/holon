//! What a view says when its query left out a column the view sorts by.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

use holon_api::ProfileCache;
use holon_api::render_eval::SortColumn;
use holon_api::widget_spec::DataRow;

use crate::reactive_view_model::ReactiveViewModel;

/// The notice to draw above the lines of `widget`, when a sort column that the
/// type of a row declares is not in the query. `source` names that query, where
/// the view knows it.
///
/// A column that no type declares and no row has gets no notice, as a property
/// that is not set looks the same. It is logged once per view.
pub(crate) fn sort_notice(
    widget: &str,
    columns: &BTreeSet<String>,
    source: Option<&str>,
    rows: &[Arc<DataRow>],
    profiles: &ProfileCache,
) -> Option<Arc<ReactiveViewModel>> {
    let mut left_out = Vec::new();
    for column in columns {
        match SortColumn::judge(column, rows, profiles) {
            SortColumn::Usable => {}
            SortColumn::LeftOut => left_out.push(format!("`{column}`")),
            SortColumn::Unknown => warn_unknown_column(widget, column, source),
        }
    }
    if left_out.is_empty() {
        return None;
    }
    let mut message = format!(
        "{widget}: the lines are not in the order asked for, because the query does not give {}",
        left_out.join(" and ")
    );
    if let Some(source) = source {
        message.push_str(&format!(". The query: {source}"));
    }
    Some(Arc::new(ReactiveViewModel::error(widget, message)))
}

/// A view is judged at each change of its rows, so the warning is deduplicated.
fn warn_unknown_column(widget: &str, column: &str, source: Option<&str>) {
    static SEEN: OnceLock<Mutex<HashSet<(String, String, String)>>> = OnceLock::new();
    let source = source.unwrap_or("a snapshot of rows");
    let key = (widget.to_string(), column.to_string(), source.to_string());
    let seen = SEEN.get_or_init(Default::default);
    if seen.lock().unwrap().insert(key) {
        tracing::warn!(
            widget,
            column,
            source,
            "the view sorts by a column that no row has and no type declares"
        );
    }
}
