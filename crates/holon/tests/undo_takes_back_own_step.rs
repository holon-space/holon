//! The person's undo over the SQL block store: `holon::testing::person_undo`.

use holon::testing::person_undo::*;
use proptest::prelude::*;

use crate::undo_move_block_e2e::block_engine;
use crate::undo_move_block_e2e::cases;
use crate::undo_move_block_e2e::create_block;
use crate::undo_move_block_e2e::runtime;

fn run(steps: &[Step]) -> Result<(), TestCaseError> {
    runtime().block_on(async {
        let engine = block_engine().await;
        create_block(&engine, BLOCK, "sentinel:no_parent", FIRST_TEXT).await;
        undo_takes_back_own_steps(
            &engine,
            async || projected(&engine).await.expect("the row"),
            steps,
        )
        .await
    })
}

#[test]
fn one_undo_takes_back_the_last_step_of_the_person() {
    let red: Vec<String> = examples()
        .iter()
        .filter_map(|(name, steps)| Some(format!("{name}: {}", run(steps).err()?)))
        .collect();
    assert!(red.is_empty(), "{}", red.join("\n"));
    proptest!(cases(64), |(steps in steps())| {
        run(&steps)?;
    });
}
