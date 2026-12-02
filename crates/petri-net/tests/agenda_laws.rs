use petri_net::MemStore;
use petri_net::testkit::TestKinds;
use petri_net::testkit::arb_net_case;
use petri_net::testkit::arb_write_cost_case;
use petri_net::testkit::check_agenda_matches_full_scan;
use petri_net::testkit::check_write_cost;
use proptest::prelude::*;

fn mem(places: &[(u8, petri_net::Discipline)]) -> MemStore<TestKinds> {
    MemStore::new(places.iter().copied(), 13)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn a_write_calls_the_binds_of_the_keys_it_touched_only(case in arb_write_cost_case()) {
        check_write_cost(mem, &case)?;
    }

    #[test]
    fn the_agenda_names_the_pair_a_full_scan_names(case in arb_net_case()) {
        check_agenda_matches_full_scan(mem, &case)?;
    }
}
