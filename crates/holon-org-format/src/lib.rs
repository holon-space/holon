//! @c4 component
//! @c4 layer Adapters
//! Pattern: Adapter
//! @c4 uses holon-api "shared value & operation types" "Rust"
//!
//! Org-mode format: pure parsing and rendering.
//!
//! This crate contains the format-level concerns for org-mode files:
//! - **Parsing**: `parse_org_file` converts `&str` content into typed `Block`
//!   entities.
//! - **Rendering**: `OrgRenderer` serializes `Block` entities back to org text.
//!
//! No disk I/O, no file watching, no DI wiring. Depends only on `holon-api`
//! types and pure format libraries (`orgize`, `chrono`, `uuid`).
//!
//! The disk I/O and sync layer lives in `holon-orgmode`, which re-exports //
//! ALLOW(compatibility): see holon-orgmode crate header everything from this
//! crate so older import paths keep resolving.

mod comma_escape;
pub mod decision_block;
pub mod dense;
pub mod drawer;
mod encodable;
pub mod inline_marks;
pub mod link_parser;
pub mod models;
pub mod org_renderer;
mod page_keywords;
pub mod parser;
pub mod subtree;
pub mod task_keyword;

// Flat re-exports — mirrors what holon-orgmode used to export directly

pub use comma_escape::is_headline;
pub use comma_escape::is_page_id_keyword;
pub use dense::Alias;
pub use dense::AliasTable;
pub use dense::DenseBlock;
pub use dense::DenseParse;
pub use dense::KeptCarriers;
pub use dense::ParsedCarrier;
pub use dense::dense_rows;
pub use dense::parse_dense;
pub use dense::parse_dense_with;
pub use dense::render_dense;
pub use dense::row_alias;
pub use dense::row_lines;
pub use drawer::AuthoredKey;
pub use drawer::DrawerId;
pub use drawer::DrawerKey;
pub use drawer::TypedDrawerKey;
pub use drawer::UnrepresentableId;
pub use drawer::UnrepresentableKey;
pub use drawer::ValueCarrier;
pub use inline_marks::SourceContentOffsets;
pub use inline_marks::expected_reparse;
pub use inline_marks::extract_block_marks;
pub use inline_marks::extract_block_marks_with;
pub use inline_marks::extract_inline_marks;
pub use inline_marks::extract_inline_marks_with;
pub use inline_marks::render_inline_marks;
pub use inline_marks::render_lossless;
pub use inline_marks::source_content_offsets;
pub use inline_marks::source_content_offsets_with;
pub use models::BlockResolver;
pub use models::HashMapBlockResolver;
pub use models::OrgBlockExt;
pub use models::OrgDocumentExt;
pub use models::ParsedSectionContent;
pub use models::RenderFidelity;
pub use models::SourceBlock;
pub use models::ToOrg;
pub use models::UnreadableCarrier;
pub use models::find_document_id;
pub use models::forget_minted_id;
pub use models::get_block_file_path;
pub use models::org_props;
pub use models::render_block_content;
pub use models::render_block_content_checked;
pub use models::render_document_header;
pub use org_renderer::OrgRenderer;
pub use org_renderer::drawer_key_order;
pub use page_keywords::FileKeyword;
pub use page_keywords::declares_page_keyword;
pub use parser::HeadlineRefused;
pub use parser::OrgLine;
pub use parser::OrgLines;
pub use parser::ParseResult;
pub use parser::parse_org_file;
pub use parser::parse_org_file_with;
pub use parser::parse_org_lines;
pub use task_keyword::ProjectionRefusal;
pub use task_keyword::Promotion;
pub use task_keyword::QUESTION_KEYWORD;
pub use task_keyword::SourceProjection;
pub use task_keyword::TaskKeywordVocabulary;
pub use task_keyword::asks_nothing;
pub use task_keyword::converge_keyword_headed;
pub use task_keyword::could_converge;
pub use task_keyword::keyword_headed;
pub use task_keyword::source_channel_commit;
pub use task_keyword::source_projection;
