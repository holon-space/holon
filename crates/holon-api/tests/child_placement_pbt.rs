//! A deleted line comes back between its neighbours, whatever another writer
//! did to the other lines in between.

use holon_api::ChildPlacement;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use proptest::prelude::*;

proptest! {
    #[test]
    fn a_line_comes_back_between_the_neighbours_that_are_left(
        stays in proptest::collection::vec(any::<bool>(), 1..7),
        line in any::<prop::sample::Index>(),
        new in proptest::collection::vec(any::<prop::sample::Index>(), 0..3),
    ) {
        let page: Vec<EntityUri> = (0..stays.len())
            .map(|n| EntityUri::block(&format!("line-{n}")))
            .collect();
        let at = line.index(page.len());
        let id = page[at].clone();
        let params: StorageEntity = ChildPlacement::neighbour_params(&page, &id)
            .expect("the line is in the page")
            .into_iter()
            .map(|(key, value)| (key.into(), value))
            .collect();

        let left = |n: &usize| *n != at && stays[*n];
        let mut now: Vec<EntityUri> =
            (0..page.len()).filter(left).map(|n| page[n].clone()).collect();
        for (n, place) in new.iter().enumerate() {
            let place = place.index(now.len() + 1);
            now.insert(place, EntityUri::block(&format!("new-{n}")));
        }
        let others = now.clone();
        ChildPlacement::of_create(&params)
            .expect("a placement")
            .place(&mut now, id.clone())
            .expect("a place");

        let kept: Vec<_> = now.iter().filter(|other| **other != id).cloned().collect();
        prop_assert_eq!(kept, others, "the other lines stay in their order");

        let above = at.checked_sub(1);
        let below = (at + 1 < page.len()).then_some(at + 1);
        let gone = |n: Option<usize>| n.is_some_and(|n| !stays[n]);
        let lost = gone(above) && gone(below);
        let old: Vec<_> = now.iter().filter(|other| page.contains(other)).cloned().collect();
        let mut expected: Vec<_> = (0..page.len())
            .filter(|n| *n == at || (left(n) && !(lost && *n > at)))
            .map(|n| page[n].clone())
            .collect();
        if lost {
            let behind = (at + 1..page.len()).filter(left).map(|n| page[n].clone());
            expected.pop();
            expected.extend(behind);
            expected.push(id);
        }
        prop_assert_eq!(old, expected);
    }
}
