//! The notice about a peer that joined with the ticket reaches the owner, whose
//! unshare deletes the page: it warns, and names no step that the app has no
//! command for.
//! One fixed text whose only input is the peer's name.

use holon_conditions::ConditionKind;

#[test]
fn a_ticket_enrollment_warns_before_unsharing() {
    let detail = ConditionKind::BearerTicketEnrollment {
        peer: "peer-a".to_string(),
    }
    .detail("share-a");
    let text = format!("{}\n{}", detail.headline, detail.body.join("\n"));
    assert!(
        text.contains("peer-a")
            && text.contains("Unsharing deletes")
            && text.contains("copy")
            && !text.contains("unshare")
            && !text.contains("revoke"),
        "{text}"
    );
}
