//! A stopped sync names its reason, with both sizes or with the time.
//! Fixed cases: the sizes are the smallest and the largest that are refused,
//! and the text is one sentence for each reason.

use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_conditions::SyncStop;

const LIMIT: u64 = 1 << 30;

#[test]
fn a_stopped_sync_names_its_reason_and_its_peer() {
    let too_large = |bytes| SyncStop::UpdateTooLarge {
        bytes,
        limit: LIMIT,
    };
    for (reason, words) in [
        (too_large(LIMIT + 1), ["too large", "1025 MiB", "1024 MiB"]),
        (
            too_large(u64::MAX),
            ["too large", "17592186044416 MiB", "1024 MiB"],
        ),
        (
            SyncStop::NoAnswer {
                waited: Duration::from_secs(300),
            },
            ["the other device", "did not answer in time", "300 s"],
        ),
    ] {
        let peer = "peer-a".to_string();
        let text = ConditionKind::SyncStopped { peer, reason }
            .detail("share-a")
            .headline;
        for word in words.into_iter().chain(["peer-a"]) {
            assert!(text.contains(word), "no {word:?} in: {text}");
        }
    }
}
