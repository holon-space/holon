//! Advice-rule discovery — the entity-profile pattern (ADR 0022 Context).
//!
//! Rules are vault blocks with `source_language = 'holon_advice_rule_yaml'`,
//! discovered by the exact `content_type = 'source'` scan that
//! `get_profiles.sql` uses for entity profiles. This module owns the SQL
//! asset; [`crate::parse_advice_rule`] parses what it finds.

/// `source_language` marker that identifies an advice-rule block.
pub const ADVICE_RULE_SOURCE_LANGUAGE: &str = "holon_advice_rule_yaml";

/// The discovery scan (clone of `crates/holon/sql/profiles/get_profiles.sql`).
/// Selects `(id, content)` for every advice-rule source block.
pub const GET_ADVICE_RULES_SQL: &str = include_str!("../sql/get_advice_rules.sql");

/// True if a block's `source_language` marks it an advice rule.
pub fn is_advice_rule_block(source_language: Option<&str>) -> bool {
    source_language == Some(ADVICE_RULE_SOURCE_LANGUAGE)
}
