//! Edit engine: every edit mode's parsing, matching, in-memory application,
//! and diff generation, plus a streaming [`session::Session`] that turns raw
//! tool-call argument deltas into progressive previews and a final atomic
//! apply through a host-owned writer.
//!
//! # Architecture
//! ```text
//! raw arg deltas ──> stream_json::ArgStream ──> ArgSnapshot
//!                                                  │
//!                     ┌────────────────────────────┴───────────────┐
//!                     ▼                                            ▼
//!            ModeEngine::preview (streaming)              ModeEngine::stage
//!                     │                                            │
//!                     ▼                                            ▼
//!            PreviewBatch (to TUI)              StagedFile[] ──> EditWriter (host)
//! ```
//! Engines are pure over [`files::FileSource`] (a read-through cache honoring
//! [`path_policy::PathPolicy`]) and [`store::EditStore`] (snapshots,
//! clipboard, no-op guard). Error strings are byte-identical to the
//! TypeScript implementation they replace; models are trained on them.

pub mod ast;
pub mod diff;
pub mod diff_string;
pub mod engine;
pub mod error;
pub mod files;
pub mod fuzzy;
pub mod modes;
pub mod notebook;
pub mod path_policy;
mod scan;
pub mod session;
pub mod store;
pub mod stream_json;
pub mod text;
pub mod xfs;

pub use engine::{
    EditMode, FileOp, FileOpIntent, HeaderKind, Inspection, Location, ModeEngine, PreviewFile,
    Resolved, StagedFile,
};
pub use error::{EditError, EditResult, Rejection};
pub use path_policy::{PathPolicy, UrlAnswer};
pub use session::{
    ApplyOutcome, ApplyRequest, EditWriter, FileOutcome, PreviewBatch, Session, SessionConfig,
    WriteRequest, WriteResponse,
};
pub use store::EditStore;
pub use stream_json::{ArgSnapshot, ArgStream, EditEntry};

/// Prompt text for a mode (the tool description).
pub const fn description(mode: EditMode) -> &'static str {
    match mode {
        EditMode::Replace => include_str!("prompts/replace.md"),
        EditMode::Patch => include_str!("prompts/patch.md"),
        EditMode::ApplyPatch => include_str!("prompts/apply_patch.md"),
        EditMode::Hashline => include_str!("prompts/hashline.md"),
        EditMode::Sloppy => include_str!("prompts/sloppy.md"),
    }
}

/// Lark grammar for modes that expose a custom (non-JSON) wire format.
pub const fn grammar(mode: EditMode) -> Option<&'static str> {
    match mode {
        EditMode::ApplyPatch => Some(include_str!("grammars/apply_patch.lark")),
        EditMode::Hashline => Some(include_str!("grammars/hashline.lark")),
        EditMode::Sloppy => Some(include_str!("grammars/sloppy.lark")),
        EditMode::Replace | EditMode::Patch => None,
    }
}

/// The tool name the provider sees: the `apply_patch` mode renames the tool,
/// every other mode keeps `edit`.
pub const fn wire_name(mode: EditMode) -> &'static str {
    match mode {
        EditMode::ApplyPatch => "apply_patch",
        _ => "edit",
    }
}

/// Tool definition for one mode: wire name, the mode prompt as description,
/// and the mode's parameter schema.
pub fn definition(mode: EditMode) -> crate::types::ToolDefinition {
    use crate::types::{
        EditInputArgs, EditPatchArgs, EditReplaceArgs, ToolDefinition, ToolPermission,
    };
    let name = wire_name(mode);
    let description = description(mode);
    match mode {
        EditMode::Replace => {
            ToolDefinition::new::<EditReplaceArgs>(name, description, ToolPermission::Edit)
        }
        EditMode::Patch => {
            ToolDefinition::new::<EditPatchArgs>(name, description, ToolPermission::Edit)
        }
        EditMode::ApplyPatch | EditMode::Hashline | EditMode::Sloppy => {
            ToolDefinition::new::<EditInputArgs>(name, description, ToolPermission::Edit)
        }
    }
}
