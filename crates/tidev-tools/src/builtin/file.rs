use anyhow::{Context, Result, bail};
use diffy::DiffOptions;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use super::edit::{
    ApplyRequest, EditError, EditMode, EditResult, EditStore, EditWriter, FileOp, PathPolicy,
    Session, SessionConfig, WriteRequest, WriteResponse,
};
use super::utils::{
    display_workspace_relative, read_existing_document, read_existing_text, resolve_workspace_path,
};
use crate::builtin::utils::decode_tool_args;
use crate::types::{
    EditInputArgs, EditPatchArgs, EditReplaceArgs, ReadArgs, ToolDefinition, ToolPermission,
    WriteArgs,
};
use tidev_instructions::resolve_nearby_instructions;
use tidev_llm::message::{FileChangeInfo, MessageAttachment, ToolExecutionResult, ToolMetadata};

const MAX_LINE_LENGTH: usize = 2000;
const MAX_LINE_SUFFIX: &str = "... (line truncated to 2000 chars)";

pub fn definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition::new::<ReadArgs>(
            "read",
            "Read a file or directory (relative to workspace root, or absolute). Accessing files outside the workspace requires user confirmation. Supports text files (with pagination), images (as attachments), and directory listing.",
            ToolPermission::Read,
        ),
        ToolDefinition::new::<WriteArgs>(
            "write",
            "Write a text file (relative to workspace root, or absolute). Accessing files outside the workspace requires user confirmation. If this is an existing file, you MUST use the Read tool first to read the file's contents. This tool will fail if you did not read the file first.",
            ToolPermission::Write,
        ),
    ]
}

#[allow(clippy::too_many_arguments)]
pub fn execute_tool_call(
    workspace_root: &Path,
    config_dir: &Path,
    tool_name: &str,
    arguments: Value,
    _max_output_bytes: usize,
    allow_outside: bool,
    sensitive_file_approved: bool,
    instruction_sources: Option<Arc<Mutex<Vec<String>>>>,
    edit_store: &Arc<Mutex<EditStore>>,
) -> Result<tidev_llm::message::ToolExecutionResult> {
    match tidev_utils::tool_name::canonical_tool_name(tool_name) {
        Some("read") => {
            let args = decode_tool_args::<ReadArgs>(tool_name, arguments)?;
            read_path(
                workspace_root,
                config_dir,
                args.path,
                args.offset,
                args.limit,
                allow_outside,
                sensitive_file_approved,
                instruction_sources,
                edit_store,
            )
        }
        Some("write") => {
            let args = decode_tool_args::<WriteArgs>(tool_name, arguments)?;
            let absolute_path =
                resolve_workspace_path(workspace_root, Path::new(&args.path), allow_outside)?;
            let original_exists = absolute_path.exists();
            let old_content = if original_exists {
                read_existing_text(&absolute_path).unwrap_or_default()
            } else {
                String::new()
            };

            write_file(workspace_root, &args.path, &args.content, allow_outside)?;
            Ok(file_change_output(
                workspace_root,
                &absolute_path,
                &old_content,
                &args.content,
                "Wrote",
                original_exists,
            ))
        }
        Some(other) => bail!("unsupported file tool '{}'", other),
        None => bail!("unknown tool '{}'", tool_name),
    }
}

/// Execute an edit-tool call through the mode session engine.
pub async fn execute_edit_call(
    workspace_root: &Path,
    tool_name: &str,
    arguments: Value,
    edit_mode: EditMode,
    edit_store: &Arc<Mutex<EditStore>>,
    allow_outside: bool,
    read_only: bool,
) -> Result<tidev_llm::message::ToolExecutionResult> {
    let raw_input = matches!(
        edit_mode,
        EditMode::ApplyPatch | EditMode::Hashline | EditMode::Sloppy
    );
    let payload = if raw_input {
        // Raw modes feed the wire payload verbatim into the session buffer.
        decode_tool_args::<EditInputArgs>(tool_name, arguments)?.input
    } else {
        match edit_mode {
            EditMode::Replace => {
                serde_json::to_string(&decode_tool_args::<EditReplaceArgs>(tool_name, arguments)?)?
            }
            _ => serde_json::to_string(&decode_tool_args::<EditPatchArgs>(tool_name, arguments)?)?,
        }
    };
    let home_dir = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let mut session = Session::new(
        SessionConfig {
            mode: edit_mode,
            policy: PathPolicy {
                cwd: workspace_root.to_path_buf(),
                home_dir,
                url_schemes: Vec::new(),
                url_alias_schemes: Vec::new(),
                plan_writable_roots: Vec::new(),
                plan_active: read_only,
                block_auto_generated: true,
            },
            allow_fuzzy: true,
            fuzzy_threshold: 0.9,
            enforce_seen_lines: true,
            max_columns: 0,
            raw_input,
        },
        edit_store.lock().expect("edit store lock").fork(),
    );
    session.set_args_json(&payload);
    session.finish();
    match session
        .apply(
            ApplyRequest::default(),
            &DiskWriter {
                workspace_root,
                allow_outside,
            },
        )
        .await
    {
        Ok(outcome) => {
            let mut result = tidev_llm::message::ToolExecutionResult::new(outcome.text);
            // Structured per-file changes drive front-end diff rendering;
            // the model-facing output stays the plain `ApplyOutcome.text`.
            result.metadata.file_changes = outcome
                .files
                .iter()
                .filter(|file| !file.diff.is_empty())
                .map(|file| FileChangeInfo {
                    path: file.display.clone(),
                    diff: Some(file.diff.clone()),
                    operation: match file.op {
                        FileOp::Create => "A",
                        FileOp::Delete => "D",
                        FileOp::Update | FileOp::Noop => "M",
                    }
                    .to_string(),
                })
                .collect();
            Ok(result)
        }
        Err(error) => Ok(tidev_llm::message::ToolExecutionResult::new(format!(
            "Error: {error}"
        ))),
    }
}

/// Host writer for edit sessions: persists staged payloads with std fs.
struct DiskWriter<'a> {
    workspace_root: &'a Path,
    allow_outside: bool,
}

#[async_trait::async_trait]
impl EditWriter for DiskWriter<'_> {
    async fn write(&self, request: WriteRequest) -> EditResult<WriteResponse> {
        if !self.allow_outside && !request.absolute.starts_with(self.workspace_root) {
            return Err(EditError::apply(format!(
                "{} is outside the workspace",
                request.display
            )));
        }
        if request.op == FileOp::Delete {
            std::fs::remove_file(&request.absolute).map_err(|e| {
                EditError::apply(format!("failed to delete {}: {e}", request.display))
            })?;
            return Ok(WriteResponse::default());
        }
        let target = request.move_to.as_ref().unwrap_or(&request.absolute);
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| EditError::apply(format!("failed to create directory: {e}")))?;
        }
        if let Some(content) = &request.content {
            std::fs::write(target, content).map_err(|e| {
                EditError::apply(format!("failed to write {}: {e}", request.display))
            })?;
        }
        if request.move_to.is_some() {
            std::fs::remove_file(&request.absolute)
                .map_err(|e| EditError::apply(format!("failed to remove old path: {e}")))?;
        }
        Ok(WriteResponse {
            written: request.content.clone().unwrap_or_default(),
            diagnostics_json: None,
        })
    }
}

fn truncate_line_to_limit(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_LENGTH {
        line.to_string()
    } else {
        line.chars().take(MAX_LINE_LENGTH).collect::<String>() + MAX_LINE_SUFFIX
    }
}

/// Generates diff and returns a ToolExecutionResult with diff in metadata.
/// The output message is kept short for the LLM, while the full diff is stored in metadata.
fn file_change_output(
    workspace_root: &Path,
    absolute_path: &Path,
    old_content: &str,
    new_content: &str,
    action: &str,
    original_exists: bool,
) -> ToolExecutionResult {
    let relative = display_workspace_relative(workspace_root, absolute_path);
    let mut options = DiffOptions::new();
    if !original_exists {
        options.set_context_len(0);
    }
    options.set_original_filename(if original_exists {
        format!("a/{relative}")
    } else {
        String::new()
    });
    options.set_modified_filename(format!("b/{relative}"));
    let patch = options.create_patch(old_content, new_content);

    let mut metadata = ToolMetadata {
        filepath: Some(relative.clone()),
        exists: Some(original_exists),
        ..Default::default()
    };

    let output = if patch.hunks().is_empty() {
        String::from("No content changes")
    } else {
        metadata.diff = Some(patch.to_string());
        format!("{action} {relative}")
    };

    ToolExecutionResult {
        output,
        attachments: Vec::new(),
        metadata,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_path(
    workspace_root: &Path,
    config_dir: &Path,
    relative_path: impl AsRef<Path>,
    offset: Option<i64>,
    limit: Option<i64>,
    allow_outside: bool,
    sensitive_file_approved: bool,
    instruction_sources: Option<Arc<Mutex<Vec<String>>>>,
    edit_store: &Arc<Mutex<EditStore>>,
) -> Result<ToolExecutionResult> {
    let path = resolve_workspace_path(workspace_root, relative_path.as_ref(), allow_outside)?;

    // Backend safety net: reject reads of sensitive files unless the user
    // has explicitly approved via the TUI dialog (sensitive_file_approved).
    if !sensitive_file_approved {
        let patterns = super::sensitive::load_sensitive_patterns(workspace_root);
        if super::sensitive::is_path_sensitive(workspace_root, &path, &patterns) {
            bail!(
                "Reading sensitive file '{}' requires user confirmation. \
                 The file is listed in {}.",
                super::utils::display_workspace_relative(workspace_root, &path),
                ".tidev/sensitive.txt"
            );
        }
    }

    if !path.exists() {
        let suggestions = find_fuzzy_suggestions(workspace_root, relative_path.as_ref())?;
        if suggestions.is_empty() {
            bail!(
                "failed to read {}: file not found",
                display_workspace_relative(workspace_root, &path)
            );
        } else {
            bail!(
                "failed to read {}: file not found. Did you mean one of these?\n{}",
                display_workspace_relative(workspace_root, &path),
                suggestions.join("\n")
            );
        }
    }

    // Load nearby instruction files (for all read types: dir, image, text)
    let instructions = resolve_nearby_instructions(workspace_root, config_dir, &path)?;

    if path.is_dir() {
        let output = list_dir(workspace_root, &relative_path, allow_outside)?;
        let mut result = ToolExecutionResult::new(output);
        result
            .attachments
            .push(MessageAttachment::DirectoryReference {
                path: display_workspace_relative(workspace_root, &path),
                tree: std::sync::Arc::new("".to_string()),
            });
        attach_instructions(&mut result, instructions, instruction_sources.as_ref());
        return Ok(result);
    }

    // Treat as potential image (but SVG is XML text, not a bitmap)
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let mime_str = mime.to_string();

    if mime_str.starts_with("image/") && mime_str != "image/svg+xml" {
        let content = fs::read(&path).with_context(|| {
            format!(
                "failed to read image {}",
                display_workspace_relative(workspace_root, &path)
            )
        })?;
        let file_size = content.len() as u64;

        let mut result = ToolExecutionResult::new("Image read successfully.");
        result.attachments.push(MessageAttachment::Image {
            filename: path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default(),
            mime: mime_str,
            data: content,
            file_size,
        });
        attach_instructions(&mut result, instructions, instruction_sources.as_ref());
        return Ok(result);
    }

    // Detect if binary but not an image
    if is_binary_file(&path)? {
        bail!(
            "Cannot read binary file: {}",
            display_workspace_relative(workspace_root, &path)
        );
    }

    // Treat as text file
    let bytes = fs::read(&path).with_context(|| {
        format!(
            "failed to read {}",
            display_workspace_relative(workspace_root, &path)
        )
    })?;
    let document = tidev_utils::encoding::decode_text(&bytes).with_context(|| {
        format!(
            "failed to decode {}",
            display_workspace_relative(workspace_root, &path)
        )
    })?;
    // Register a snapshot so hashline edits can anchor and tag this read.
    let read_tag = edit_store
        .lock()
        .expect("edit store lock")
        .record_file(&path, None);

    let has_requested_range = offset.is_some() || limit.is_some();
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(2000);
    if offset < 0 {
        bail!("offset must be greater than or equal to 0");
    }
    if limit < 1 {
        bail!("limit must be greater than or equal to 1");
    }

    let mut lines = Vec::new();
    let mut total_lines = 0;
    let mut bytes = 0;
    let mut cut = false;
    let mut more = false;
    let all_lines: Vec<&str> = if document.text().is_empty() {
        Vec::new()
    } else {
        document.text().split_inclusive('\n').collect()
    };

    for (index, raw_line) in all_lines.iter().enumerate() {
        total_lines = index + 1;
        if index < offset as usize {
            continue;
        }

        if lines.len() >= limit as usize {
            more = true;
            continue;
        }

        let trimmed = raw_line.trim_end_matches(&['\r', '\n'][..]);
        let text = truncate_line_to_limit(trimmed);
        let size = text.len() + if lines.is_empty() { 0 } else { 1 };
        if bytes + size > 50 * 1024 {
            cut = true;
            more = true;
            break;
        }

        bytes += size;
        lines.push(text);
    }

    // After the loop: if cut was triggered, use the decoded line count for an accurate total.
    if cut {
        total_lines = all_lines.len();
    }

    if offset as usize > total_lines {
        bail!(
            "Offset {} is out of range for this file ({} lines)",
            offset,
            total_lines,
        );
    }

    let start = offset as usize + 1;
    let last = start + lines.len().saturating_sub(1);
    let next_offset = offset + lines.len() as i64;
    let mut content_str = lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| format!("{}: {}", start + i, line))
        .collect::<Vec<_>>()
        .join("\n");

    if cut {
        content_str.push_str(&format!(
            "\n\n(Output capped at 50 KB. Showing lines {}-{}. Use offset={} to continue.)",
            start, last, next_offset
        ));
    } else if more {
        content_str.push_str(&format!(
            "\n\n(Showing lines {}-{} of {}. Use offset={} to continue.)",
            start, last, total_lines, next_offset
        ));
    } else {
        content_str.push_str(&format!("\n\n(End of file - total {} lines)", total_lines));
    }

    // Build XML-style output with metadata
    let truncated_by = if cut {
        Some("size")
    } else if more && !has_requested_range {
        Some("lines")
    } else {
        None
    };
    let mut metadata = format!("<line_range>{}-{}</line_range>\n", start, last);
    if has_requested_range {
        let requested_end = offset + limit;
        metadata.push_str(&format!(
            "<requested_range>{}-{}</requested_range>\n",
            start, requested_end
        ));
    }
    if let Some(reason) = truncated_by {
        metadata.push_str(&format!("<truncated_by>{}</truncated_by>\n", reason));
    }
    metadata.push_str(&format!(
        "<file_total>{}</file_total>\n<content>\n{}\n</content>",
        total_lines, content_str
    ));
    let relative = display_workspace_relative(workspace_root, &path);
    let path_display = match &read_tag {
        Some(tag) => format!("{relative}#{tag}"),
        None => relative,
    };
    let output = format!(
        "<path>{path_display}</path>\n<type>file</type>\n{}",
        metadata
    );

    let mut result = ToolExecutionResult::new(output);
    attach_instructions(&mut result, instructions, instruction_sources.as_ref());

    Ok(result)
}

/// Attach nearby instruction files to a tool execution result as `<system-reminder>` blocks.
/// The instructions are appended to the result's output text so they reach the LLM context.
fn attach_instructions(
    result: &mut ToolExecutionResult,
    instructions: Vec<(PathBuf, String)>,
    instruction_sources: Option<&Arc<Mutex<Vec<String>>>>,
) {
    if instructions.is_empty() {
        return;
    }
    let mut source_names = Vec::new();
    let mut reminders = Vec::new();
    for (path, content) in instructions {
        source_names.push(path.to_string_lossy().to_string());
        reminders.push(content);
    }
    result.output.push_str(&format!(
        "\n\n<system-reminder>\n{}\n</system-reminder>",
        reminders.join("\n\n")
    ));
    if let Some(sink) = instruction_sources
        && let Ok(mut sources) = sink.lock()
    {
        sources.extend(source_names.iter().cloned());
    }
}

fn is_binary_file(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut buf = [0u8; 1024];
    let n = f.read(&mut buf)?;
    Ok(buf[..n].contains(&0))
}

fn find_fuzzy_suggestions(workspace_root: &Path, relative_path: &Path) -> Result<Vec<String>> {
    let parent = relative_path.parent().unwrap_or(Path::new("."));
    // Suggestions only inspect directory entries inside the workspace. An
    // approved external read must not implicitly enumerate its parent.
    let absolute_parent = match resolve_workspace_path(workspace_root, parent, false) {
        Ok(path) => path,
        Err(_) => return Ok(vec![]),
    };
    if !absolute_parent.exists() || !absolute_parent.is_dir() {
        return Ok(vec![]);
    }

    let target_name = relative_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if target_name.is_empty() {
        return Ok(vec![]);
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(absolute_parent)? {
        let entry = entry?;
        entries.push(entry.file_name().to_string_lossy().to_string());
    }

    let mut suggestions: Vec<(f64, String)> = entries
        .into_iter()
        .map(|name| (strsim::jaro_winkler(&target_name, &name), name))
        .filter(|(sim, _)| *sim > 0.8)
        .collect();

    suggestions.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
    Ok(suggestions
        .into_iter()
        .take(3)
        .map(|(_, name)| {
            let mut p = parent.to_path_buf();
            p.push(name);
            p.to_string_lossy().replace('\\', "/")
        })
        .collect())
}

pub(super) fn write_file(
    workspace_root: &Path,
    relative_path: impl AsRef<Path>,
    content: &str,
    allow_outside: bool,
) -> Result<()> {
    let path = resolve_workspace_path(workspace_root, relative_path.as_ref(), allow_outside)?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create directory {}",
                display_workspace_relative(workspace_root, parent)
            )
        })?;
    }

    let encoded = match read_existing_document(&path)? {
        Some(document) => document.encode_updated(content)?,
        None => content.as_bytes().to_vec(),
    };
    fs::write(&path, encoded).with_context(|| {
        format!(
            "failed to write {}",
            display_workspace_relative(workspace_root, &path)
        )
    })?;
    Ok(())
}

pub(super) fn list_dir(
    workspace_root: &Path,
    relative_path: impl AsRef<Path>,
    allow_outside: bool,
) -> Result<String> {
    let path = resolve_workspace_path(workspace_root, relative_path.as_ref(), allow_outside)?;

    if !path.is_dir() {
        bail!(
            "{} is not a directory",
            display_workspace_relative(workspace_root, &path)
        );
    }

    let mut entries = Vec::new();
    for entry in fs::read_dir(&path).with_context(|| {
        format!(
            "failed to read {}",
            display_workspace_relative(workspace_root, &path)
        )
    })? {
        let entry = entry.with_context(|| {
            format!(
                "failed to read entry in {}",
                display_workspace_relative(workspace_root, &path)
            )
        })?;
        let file_type = entry.file_type().with_context(|| {
            format!(
                "failed to inspect {}",
                display_workspace_relative(workspace_root, &entry.path())
            )
        })?;
        let mut name = entry.file_name().to_string_lossy().to_string();
        if file_type.is_dir() {
            name.push('/');
        }
        entries.push(name);
    }

    entries.sort();

    if entries.is_empty() {
        Ok("(empty)".to_string())
    } else {
        Ok(format!(
            "{}/\n{}",
            display_workspace_relative(workspace_root, &path),
            entries.join("\n")
        ))
    }
}

pub fn read_file_for_at_reference(
    workspace_root: &Path,
    relative_path: &str,
    allow_outside: bool,
) -> Result<(String, bool)> {
    let path = resolve_workspace_path(workspace_root, Path::new(relative_path), allow_outside)?;

    if !path.exists() {
        bail!(
            "File not found: {}",
            display_workspace_relative(workspace_root, &path)
        );
    }

    if path.is_dir() {
        let output = list_dir(workspace_root, relative_path, allow_outside)?;
        return Ok((output, false));
    }

    // Treat as potential image (but SVG is XML text, not a bitmap)
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let mime_str = mime.to_string();

    if mime_str.starts_with("image/") && mime_str != "image/svg+xml" {
        let _content = fs::read(&path).with_context(|| {
            format!(
                "failed to read image {}",
                display_workspace_relative(workspace_root, &path)
            )
        })?;
        let output = format!("Image read successfully.\n\n[Binary content: {}]", mime_str);
        return Ok((output, false));
    }

    // Detect if binary but not an image
    if is_binary_file(&path)? {
        bail!(
            "Cannot read binary file: {}",
            display_workspace_relative(workspace_root, &path)
        );
    }

    // Treat as text file with truncation
    let bytes = fs::read(&path).with_context(|| {
        format!(
            "failed to read {}",
            display_workspace_relative(workspace_root, &path)
        )
    })?;
    let document = tidev_utils::encoding::decode_text(&bytes).with_context(|| {
        format!(
            "failed to decode {}",
            display_workspace_relative(workspace_root, &path)
        )
    })?;

    const DEFAULT_READ_LIMIT: i64 = 2000;
    const MAX_BYTES: usize = 50 * 1024;

    let offset = 1i64;
    let limit = DEFAULT_READ_LIMIT;

    let mut lines = Vec::new();
    let mut total_lines = 0;
    let mut bytes = 0;
    let mut cut = false;
    let mut more = false;
    let all_lines: Vec<&str> = if document.text().is_empty() {
        Vec::new()
    } else {
        document.text().split_inclusive('\n').collect()
    };

    for (index, raw_line) in all_lines.iter().enumerate() {
        total_lines = index + 1;
        if total_lines < offset as usize {
            continue;
        }

        if lines.len() >= limit as usize {
            more = true;
            continue;
        }

        let trimmed = raw_line.trim_end_matches(&['\r', '\n'][..]);
        let text = truncate_line_to_limit(trimmed);
        let size = text.len() + if lines.is_empty() { 0 } else { 1 };
        if bytes + size > MAX_BYTES {
            cut = true;
            more = true;
            break;
        }

        bytes += size;
        lines.push(text);
    }

    // After the loop: if cut was triggered, use the decoded line count for an accurate total.
    if cut {
        total_lines = all_lines.len();
    }

    let start = offset as usize;
    let last = start + lines.len().saturating_sub(1);
    let next_offset = start as i64 + lines.len() as i64;
    let mut content_str = lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| format!("{}: {}", start + i, line))
        .collect::<Vec<_>>()
        .join("\n");

    if cut {
        content_str.push_str(&format!(
            "\n\n(Output capped at 50 KB. Showing lines {}-{}. Use offset={} to continue.)",
            start, last, next_offset
        ));
    } else if more {
        content_str.push_str(&format!(
            "\n\n(Showing lines {}-{} of {}. Use offset={} to continue.)",
            start, last, total_lines, next_offset
        ));
    } else {
        content_str.push_str(&format!("\n\n(End of file - total {} lines)", total_lines));
    }

    let output = format!(
        "<path>{}</path>\n<type>file</type>\n<content>\n{}\n</content>",
        display_workspace_relative(workspace_root, &path),
        content_str
    );

    Ok((output, cut || more))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_dir_with_nearby_instructions() -> Result<()> {
        let workspace = tempfile::TempDir::new()?;
        let config_dir = tempfile::TempDir::new()?;
        let ws_path = workspace.path();
        let cf_path = config_dir.path();

        // Create: ws/subdir/AGENTS.md, ws/subdir/nested/
        // AGENTS.md is NOT at workspace root, so it won't be scooped up
        // by find_project_instruction into system_set.
        let subdir = ws_path.join("subdir");
        std::fs::create_dir(&subdir)?;
        std::fs::write(subdir.join("AGENTS.md"), "# Subdir Guide")?;
        let nested = subdir.join("nested");
        std::fs::create_dir(&nested)?;

        // Read the nested directory — upward traversal finds subdir/AGENTS.md
        let sources = Arc::new(Mutex::new(Vec::new()));
        let edit_store = Arc::new(Mutex::new(EditStore::new()));
        let result = read_path(
            ws_path,
            cf_path,
            "subdir/nested",
            None,
            None,
            false,
            false,
            Some(sources.clone()),
            &edit_store,
        )?;
        let sources = sources.lock().unwrap();

        assert!(
            !sources.is_empty(),
            "should discover AGENTS.md when reading a directory"
        );
        assert!(
            sources[0].ends_with("AGENTS.md"),
            "instruction source should reference AGENTS.md: got {}",
            sources[0]
        );
        assert!(
            result.output.contains("<system-reminder>"),
            "output should embed instructions as system-reminder"
        );
        assert!(
            result.output.contains("Instructions from:"),
            "output should reference instruction source"
        );
        assert!(
            result.output.contains("(empty)"),
            "output should contain directory listing"
        );
        Ok(())
    }

    /// Reads a text file while an AGENTS.md exists in a parent directory.
    /// Regression test: the text file path should still discover instructions
    /// after refactoring.
    #[test]
    fn test_read_file_with_nearby_instructions() -> Result<()> {
        let workspace = tempfile::TempDir::new()?;
        let config_dir = tempfile::TempDir::new()?;
        let ws_path = workspace.path();
        let cf_path = config_dir.path();

        // Same directory structure as above
        let subdir = ws_path.join("subdir");
        std::fs::create_dir(&subdir)?;
        std::fs::write(subdir.join("AGENTS.md"), "# Subdir Guide")?;
        let nested = subdir.join("nested");
        std::fs::create_dir(&nested)?;
        std::fs::write(nested.join("file.txt"), "hello world")?;

        // Read the text file — upward traversal finds subdir/AGENTS.md
        let sources = Arc::new(Mutex::new(Vec::new()));
        let edit_store = Arc::new(Mutex::new(EditStore::new()));
        let result = read_path(
            ws_path,
            cf_path,
            "subdir/nested/file.txt",
            None,
            None,
            false,
            false,
            Some(sources.clone()),
            &edit_store,
        )?;
        let sources = sources.lock().unwrap();

        assert!(
            !sources.is_empty(),
            "should discover AGENTS.md when reading a file"
        );
        assert!(
            sources[0].ends_with("AGENTS.md"),
            "instruction source should reference AGENTS.md: got {}",
            sources[0]
        );
        assert!(
            result.output.contains("<system-reminder>"),
            "output should embed instructions as system-reminder"
        );
        Ok(())
    }

    #[test]
    fn read_uses_zero_based_offset_and_continuation() -> Result<()> {
        let workspace = tempfile::TempDir::new()?;
        let config_dir = tempfile::TempDir::new()?;
        std::fs::write(
            workspace.path().join("sample.txt"),
            "first\nsecond\nthird\nfourth\n",
        )?;
        let edit_store = Arc::new(Mutex::new(EditStore::new()));

        let first_page = read_path(
            workspace.path(),
            config_dir.path(),
            "sample.txt",
            Some(0),
            Some(2),
            false,
            false,
            None,
            &edit_store,
        )?;
        assert!(first_page.output.contains("<line_range>1-2</line_range>"));
        assert!(
            first_page
                .output
                .contains("<requested_range>1-2</requested_range>")
        );
        assert!(first_page.output.contains("1: first\n2: second"));
        assert!(first_page.output.contains("Use offset=2 to continue."));

        let second_page = read_path(
            workspace.path(),
            config_dir.path(),
            "sample.txt",
            Some(2),
            Some(2),
            false,
            false,
            None,
            &edit_store,
        )?;
        assert!(second_page.output.contains("<line_range>3-4</line_range>"));
        assert!(
            second_page
                .output
                .contains("<requested_range>3-4</requested_range>")
        );
        assert!(second_page.output.contains("3: third\n4: fourth"));
        Ok(())
    }

    #[test]
    fn test_read_missing_file_in_workspace_includes_fuzzy_suggestions() -> Result<()> {
        let workspace = tempfile::TempDir::new()?;
        let config_dir = tempfile::TempDir::new()?;
        let src = workspace.path().join("src");
        std::fs::create_dir(&src)?;
        std::fs::write(src.join("main.rs"), "fn main() {}")?;
        let edit_store = Arc::new(Mutex::new(EditStore::new()));

        let result = read_path(
            workspace.path(),
            config_dir.path(),
            "src/mian.rs",
            None,
            None,
            false,
            false,
            None,
            &edit_store,
        );

        let error = result.expect_err("missing file should return an error");
        assert!(error.to_string().contains("file not found"));
        assert!(error.to_string().contains("src/main.rs"));
        Ok(())
    }

    #[test]
    fn test_read_missing_external_file_does_not_enumerate_external_parent() -> Result<()> {
        let temp_root = tempfile::TempDir::new()?;
        let workspace = temp_root.path().join("workspace");
        let external = temp_root.path().join("external");
        std::fs::create_dir(&workspace)?;
        std::fs::create_dir(&external)?;
        std::fs::write(external.join("main.rs"), "fn main() {}")?;

        let missing = external.join("mian.rs");
        let edit_store = Arc::new(Mutex::new(EditStore::new()));
        let result = read_path(
            &workspace,
            temp_root.path(),
            &missing,
            None,
            None,
            true,
            false,
            None,
            &edit_store,
        );

        let error = result.expect_err("missing external file should return an error");
        let message = error.to_string();
        assert!(message.contains("file not found"));
        assert!(
            !message.contains("Did you mean") && !message.contains("main.rs"),
            "external parent entries must not be exposed: {message}"
        );
        Ok(())
    }
}
