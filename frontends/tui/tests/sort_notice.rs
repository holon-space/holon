//! The terminal draws the notice of a view whose query left out its sort
//! column above the lines of the view.

use std::sync::Arc;

use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::sort_notice::every_layout_draws_its_notice;
use holon_tui::render::RenderCtx;
use holon_tui::render::RenderRegistry;
use holon_tui::render::render_view_model;
use r3bl_tui::RenderOpCommon;
use r3bl_tui::RenderOpIR;
use r3bl_tui::RenderOpIRVec;

/// The text that `ops` paint, one line per row of the terminal.
fn screen(ops: &RenderOpIRVec) -> String {
    let mut rows: Vec<Vec<char>> = Vec::new();
    let (mut row, mut col) = (0, 0);
    for op in ops.iter() {
        match op {
            RenderOpIR::Common(RenderOpCommon::MoveCursorPositionAbs(pos)) => {
                (row, col) = (pos.row_index.as_usize(), pos.col_index.as_usize());
            }
            RenderOpIR::PaintTextWithAttributes(text, _) => {
                if rows.len() <= row {
                    rows.resize(row + 1, Vec::new());
                }
                for c in text.chars() {
                    if rows[row].len() <= col {
                        rows[row].resize(col + 1, ' ');
                    }
                    rows[row][col] = c;
                    col += 1;
                }
            }
            _ => {}
        }
    }
    let rows: Vec<String> = rows.into_iter().map(String::from_iter).collect();
    rows.join("\n")
}

#[test]
fn the_notice_stands_above_the_lines_in_every_layout() {
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("runtime of the engine"));
    runtime.clone().block_on(async move {
        let env = TestEnvironment::new_running(runtime)
            .await
            .expect("start a running environment");
        let engine = env.reactive_engine.get().expect("a running engine").clone();
        every_layout_draws_its_notice(&engine, |model: Arc<ReactiveViewModel>, width| {
            let mut registry = RenderRegistry::default();
            let mut ctx = RenderCtx::new(&engine, &mut registry, None);
            let mut ops = RenderOpIRVec::new();
            render_view_model(&model, &mut ctx, &mut ops, 0, 0, width);
            screen(&ops)
        })
        .await;
    });
}
