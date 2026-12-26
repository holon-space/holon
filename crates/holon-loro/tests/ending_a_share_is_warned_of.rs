//! Each message that tells a person to end a share warns that this deletes a
//! guest's copy, whatever words the message has for ending it.

use holon_conditions::ConditionKind;
use holon_conditions::condition_detail::UNSHARING_DELETES_GUEST_COPY;
use holon_loro::shared_tree::NestedShareRefusal;
use proptest::prelude::*;

fn condition(reason: ConditionKind, subject: &str) -> String {
    let detail = reason.detail(subject);
    format!("{}\n{}", detail.headline, detail.body.join("\n"))
}

fn message_that_speaks_of_ending_a_share() -> impl Strategy<Value = String> {
    let id = "[a-z]{1,8}";
    prop_oneof![
        (id, id).prop_map(|(share, mount)| condition(
            ConditionKind::NestedShareLoaded { mount },
            &share
        )),
        (id, id)
            .prop_map(|(id, mount)| NestedShareRefusal::ContainsShare { id, mount }.to_string()),
        (id, id).prop_map(|(share, peer)| condition(
            ConditionKind::BearerTicketEnrollment { peer },
            &share
        )),
        (id, id, id).prop_map(|(share, canonical, other)| condition(
            ConditionKind::DuplicateMount {
                canonical,
                duplicates: vec![other]
            },
            &share
        )),
    ]
}

fn warns(message: &str) -> Result<(), TestCaseError> {
    prop_assert!(
        message.contains(UNSHARING_DELETES_GUEST_COPY),
        "no warning: {message}"
    );
    Ok(())
}

#[test]
fn a_loaded_nested_share_warns() {
    let mount = "m".to_string();
    warns(&condition(ConditionKind::NestedShareLoaded { mount }, "s")).unwrap();
}

#[test]
fn a_refused_nested_share_warns() {
    let (id, mount) = ("b".to_string(), "m".to_string());
    warns(&NestedShareRefusal::ContainsShare { id, mount }.to_string()).unwrap();
}

#[test]
fn a_share_in_two_places_warns() {
    let (canonical, duplicates) = ("m".to_string(), vec!["n".to_string()]);
    let reason = ConditionKind::DuplicateMount {
        canonical,
        duplicates,
    };
    let message = condition(reason, "s");
    warns(&message).unwrap();
    assert!(message.contains("Keep all of them"), "{message}");
}

proptest! {
    #[test]
    fn each_message_that_speaks_of_ending_a_share_warns(
        message in message_that_speaks_of_ending_a_share()
    ) {
        warns(&message)?;
    }
}
