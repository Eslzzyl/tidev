//! Edit mode resolution — a port of omp's `resolveEditMode`.
//!
//! Resolution order: env pin (`TIDEV_EDIT_MODE`) → settings
//! `edit.model_variants` (longest pattern wins) → settings `edit.mode` →
//! hashline compatibility fallback (models that handle line-anchored ops
//! poorly fall back to `replace`). `none` removes the edit tool.

use tidev_config::EditConfig;
use tidev_config::auth::ActiveModel;
use tidev_tools::builtin::edit::EditMode;

/// Environment variable pinning the edit mode exactly.
pub const EDIT_MODE_ENV: &str = "TIDEV_EDIT_MODE";

/// Resolve the edit tool mode for `model`. `None` means the tool is removed
/// (`edit.mode = none`).
pub fn resolve_edit_mode(config: &EditConfig, model: &ActiveModel) -> Option<EditMode> {
    if let Ok(pinned) = std::env::var(EDIT_MODE_ENV)
        && let Some(mode) = EditMode::parse(&pinned)
    {
        return Some(mode);
    }
    if config.mode == "none" {
        return None;
    }
    let model_string = model_string(model);
    let lowered = model_string.to_ascii_lowercase();

    // `edit.modelVariants`: longest pattern occurring in the model string.
    let mut best: Option<(usize, EditMode)> = None;
    for (pattern, variant) in &config.model_variants {
        let Some(mode) = EditMode::parse(variant) else {
            continue;
        };
        let needle = pattern.to_ascii_lowercase();
        if needle.is_empty() || !lowered.contains(&needle) {
            continue;
        }
        if best.is_none_or(|(len, _)| pattern.len() > len) {
            best = Some((pattern.len(), mode));
        }
    }
    if let Some((_, mode)) = best {
        return Some(mode);
    }

    let configured = EditMode::parse(&config.mode).unwrap_or(EditMode::Hashline);
    if configured == EditMode::Hashline && hashline_fallback_model(&lowered) {
        return Some(EditMode::Replace);
    }
    Some(configured)
}

/// Models whose hashline line-anchored edits perform poorly; omp's
/// compatibility list falls them back to `replace`.
fn hashline_fallback_model(lowered_model: &str) -> bool {
    lowered_model.contains("kimi")
        || lowered_model.contains("mimo")
        || lowered_model.contains("minimax")
        || lowered_model.contains("deepseek")
        || lowered_model.contains("stepfun")
        || lowered_model.contains("codex-spark")
        || (lowered_model.contains("glm")
            && lowered_model.contains("flash")
            && lowered_model.contains("5.3"))
        || (lowered_model.contains("qwen") && lowered_model.contains("3.8"))
}

fn model_string(model: &ActiveModel) -> String {
    if model.request_model_id.trim().is_empty() {
        model.model_id.clone()
    } else {
        model.request_model_id.clone()
    }
}

pub use tidev_tools::builtin::edit::wire_name;
