//! What the app is currently disclosing, as text an agent can read.
//!
//! The `conditions_list` MCP tool's whole body, factored out so it is testable
//! without standing up a server: the tool resolves the bus and calls
//! [`report`].
//!
//! Read-only by construction — it takes a snapshot and formats it. Raising or
//! clearing a condition is the app's business, never an agent's.

use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncNotice;
use holon_conditions::condition_source::placement_name;
use holon_conditions::condition_source::severity_name;

/// The report for a wired bus, or the reason there is none.
///
/// A missing bus reports itself rather than returning an empty list. The two
/// are opposite facts — "nothing is degraded" and "nobody can tell you whether
/// anything is degraded" — and an agent that cannot distinguish them will read
/// a mute harness as a healthy app.
pub fn report(bus: Option<&ConditionBus>) -> String {
    let Some(bus) = bus else {
        return "[no condition bus is wired into this server — it cannot tell you whether \
                anything is degraded. This is a headless/unwired run, NOT an all-clear.]"
            .to_string();
    };

    let conditions = bus.current();
    if conditions.is_empty() {
        return format!(
            "No conditions in effect. ({} subscriber(s) listening.)",
            bus.subscriber_count()
        );
    }

    let mut out = format!(
        "{} condition(s) in effect, oldest first. ({} subscriber(s) listening.)\n",
        conditions.len(),
        bus.subscriber_count()
    );
    for condition in &conditions {
        let profile = condition.reason.profile();
        let detail = condition.reason.detail(&condition.subject);
        out.push_str(&format!(
            "\n- [{}] {} — {}\n  subject: {}\n  kind: {}\n  placement: {}\n",
            severity_name(profile.severity()),
            profile.label(),
            detail.headline,
            condition.subject,
            condition.reason.condition_kind(),
            placement_name(profile.placement()),
        ));
        for line in &detail.body {
            out.push_str(&format!("  | {line}\n"));
        }
        if let ConditionKind::FileSync(notice) = &condition.reason {
            out.push_str(&file_sync_ways_out(notice));
        }
        if let ConditionKind::VaultIngestFailed(refusals) = &condition.reason {
            out.push_str(&format!(
                "  every refused file: refused_files(format: \"{}\")\n",
                refusals.format()
            ));
        }
    }
    out
}

/// The operations that answer or close `notice`. The dispatcher takes them only
/// from the user, so an agent can name them and not run them.
fn file_sync_ways_out(notice: &FileSyncNotice) -> String {
    let mut out = String::new();
    if let Some(question) = &notice.question {
        for choice in &question.choices {
            let op = choice.op();
            out.push_str(&format!(
                "  only the user can run: {}.{}(subject, saw: \"{}\")\n",
                op.entity(),
                op.op(),
                question.saw,
            ));
        }
    }
    out
}

/// Every file `format`'s adapter refuses, with its reason — the full list
/// behind that format's `vault-ingest-failed` condition, which names only the
/// first few.
pub fn refused_files_report(bus: Option<&ConditionBus>, format: &str) -> String {
    let Some(bus) = bus else {
        return "[no condition bus is wired into this server — it cannot tell you which files \
                are refused. This is a headless/unwired run, NOT an all-clear.]"
            .to_string();
    };
    let files = bus.refused_files(format);
    if files.is_empty() {
        return format!("No {format} files are refused.");
    }
    let mut out = format!("{} {format} file(s) refused, by path:\n", files.len());
    for file in &files {
        out.push_str(&format!("\n- {}\n  | {}\n", file.path, file.reason));
    }
    out
}

#[cfg(test)]
mod tests {
    use holon_conditions::Condition;
    use holon_conditions::RefusedFile;

    use super::*;

    fn emptied_file(subject: &str) -> Condition {
        Condition {
            subject: subject.to_string(),
            reason: ConditionKind::VaultFileEmptied { seen: "0".into() },
        }
    }

    fn refuse(bus: &ConditionBus, format: &str, path: &str) {
        bus.vault_ingest_refused(
            format,
            RefusedFile {
                path: path.to_string(),
                reason: "unreadable".to_string(),
            },
        );
    }

    #[test]
    fn an_unwired_server_says_so_instead_of_reporting_all_clear() {
        let text = report(None);
        assert!(text.contains("no condition bus is wired"), "text={text}");
        assert!(
            text.contains("NOT an all-clear"),
            "an agent must not read a mute harness as a healthy app: text={text}"
        );
    }

    #[test]
    fn an_empty_bus_is_distinguishable_from_an_unwired_one() {
        let text = report(Some(&ConditionBus::new()));
        assert!(text.starts_with("No conditions in effect."), "text={text}");
    }

    #[test]
    fn a_raised_condition_reads_back_with_its_profile_and_detail() {
        let bus = ConditionBus::new();
        refuse(&bus, "org", "notes.org");

        let text = report(Some(&bus));
        assert!(text.contains("[error]"), "severity: text={text}");
        assert!(
            text.contains("File sync degraded (bad vault file)"),
            "the profile's label: text={text}"
        );
        assert!(
            text.contains("notes.org") && text.contains("unreadable"),
            "the instance detail: text={text}"
        );
        assert!(
            text.contains("kind: vault-ingest-failed"),
            "the stable kind: text={text}"
        );
        assert!(text.contains("placement: toast"), "text={text}");
        assert!(
            text.contains("refused_files(format: \"org\")"),
            "the condition points at its full list: text={text}"
        );
    }

    #[test]
    fn refused_files_lists_every_file_of_the_format_past_the_examples() {
        let bus = ConditionBus::new();
        let paths: Vec<String> = (0..holon_conditions::IngestRefusals::EXAMPLES + 2)
            .map(|i| format!("/vault/r{i}.cook"))
            .collect();
        for path in &paths {
            refuse(&bus, "cooklang", path);
        }
        refuse(&bus, "org", "/vault/notes.org");

        let text = refused_files_report(Some(&bus), "cooklang");
        assert!(
            text.starts_with(&format!("{} cooklang file(s) refused", paths.len())),
            "text={text}"
        );
        for path in &paths {
            assert!(
                text.contains(&format!("- {path}\n")),
                "{path} is listed: text={text}"
            );
        }
        assert!(
            !text.contains("notes.org"),
            "only the asked format: text={text}"
        );
        assert_eq!(
            refused_files_report(Some(&bus), "markdown"),
            "No markdown files are refused."
        );
        assert!(refused_files_report(None, "org").contains("NOT an all-clear"));
    }

    #[test]
    fn body_lines_survive_whole() {
        let bus = ConditionBus::new();
        bus.emit(Condition {
            subject: "todoist".to_string(),
            reason: ConditionKind::IntegrationConnectionEnded {
                integration: "todoist".to_string(),
                reason: "https://example.invalid/authorize?token=abcdef".to_string(),
            },
        });

        let text = report(Some(&bus));
        assert!(
            text.contains("| https://example.invalid/authorize?token=abcdef"),
            "a body line is never truncated: text={text}"
        );
    }

    /// The report of a notice names each way out, and no other one. Exhaustive
    /// over the kinds and the sets of choices, so not a PBT.
    #[test]
    fn a_file_sync_notice_names_its_ways_out() {
        use holon_conditions::FileSyncChoice;
        use holon_conditions::FileSyncKind;
        use holon_conditions::FileSyncQuestion;
        let all = FileSyncChoice::ALL;
        for kind in FileSyncKind::ALL {
            for choices in [&all[..0], &all[..1], &all[1..2], &all[..2], &all[2..]] {
                let bus = ConditionBus::new();
                let question = (!choices.is_empty()).then(|| FileSyncQuestion {
                    choices: choices.to_vec(),
                    saw: "aa/none".to_string(),
                });
                bus.emit(Condition {
                    subject: "notes/a.org".to_string(),
                    reason: ConditionKind::FileSync(FileSyncNotice {
                        kind: *kind,
                        detail: holon_conditions::condition_detail::ConditionDetail::prose("text"),
                        question,
                    }),
                });
                let text = report(Some(&bus));
                for choice in all {
                    let line = format!("writeback.{}(subject, saw: \"aa/none\")", choice.op().op());
                    assert_eq!(text.contains(&line), choices.contains(&choice), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_cleared_condition_leaves_the_report() {
        let bus = ConditionBus::new();
        let condition = emptied_file("notes.org");
        bus.emit(condition.clone());
        bus.clear(&condition.condition_key());

        let text = report(Some(&bus));
        assert!(text.starts_with("No conditions in effect."), "text={text}");
    }

    #[test]
    fn the_report_lists_conditions_in_raise_order() {
        let bus = ConditionBus::new();
        bus.emit(emptied_file("zeta.org"));
        bus.emit(emptied_file("alpha.org"));

        let text = report(Some(&bus));
        let zeta = text.find("zeta.org").expect("zeta is listed");
        let alpha = text.find("alpha.org").expect("alpha is listed");
        assert!(
            zeta < alpha,
            "oldest first, not alphabetical by subject: text={text}"
        );
    }
}
