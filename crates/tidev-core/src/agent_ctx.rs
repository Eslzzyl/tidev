//! Core agent context — implements the [`AgentContext`] trait for tidev.
//!
//! This module ties together all the components built in the other modules:
//! LLM calls, tool execution, message persistence, context compaction, and
//! permission approvals.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Instant;

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agent_type::AgentType;
use crate::backend_event::{BackendEvent, CoreEventBus};
use tidev_agent::{
    AgentContext, AgentDefinition, AgentEvent, AgentEventSender, AgentLoopConfig,
    CompactionRequest, ContextManager, RequestPreparation, StreamEndStatus, SubagentEventSink,
    SubagentExecution, SubagentExecutor, ToolCallExecutor, execute_subagent_calls,
    execute_tool_calls, order_tool_results, stream_turn,
};
use tidev_codemode::CodeModeHost;
use tidev_config::auth::ActiveModel;
use tidev_config::{AppConfig, AuthStore};
use tidev_llm::message::{AssistantTurn, Message, MessageRole, ToolCall, ToolExecutionResult};
use tidev_llm::reasoning::ThinkingLevelType;
use tidev_tools::types::ToolDefinition;
use tidev_utils::path::{
    extract_boundary_violation_path, extract_sensitive_file_path, load_sensitive_patterns,
};

use tidev_llm::error::{ProviderError, classify_anyhow_error};
use tidev_llm::{LlmClient, LlmProviderConfig};
use tidev_snapshot::SnapshotService;
use tidev_storage::{InterruptionData, InterruptionReason, MessageAppData, ProviderErrorData};

use crate::approval::{
    ApprovalBroker, ApprovedTool, FrontendRequestKind, FrontendResponse, ToolCallWithViolations,
};
use crate::message_buf::CoreMessageBuffer;
use crate::mode::Mode;
use crate::registry::{
    CODE_MODE_CALL_TOOL_NAME, CODE_MODE_SEARCH_TOOL_NAME, CODE_MODE_TOOL_NAME, ToolRegistry,
};
use crate::runtime::PendingPromptStore;
use crate::session::SessionManager;
use crate::tool_def::to_llm_tool_def;

// ---------------------------------------------------------------------------
// System prompt composition
// ---------------------------------------------------------------------------

/// Compose the complete system prompt for a session.
///
/// Assembled once at session creation and stored in `AgentLoopConfig.system_prompt`.
/// Includes: environment info + the skill catalog section.
/// The catalog is frozen here for the session lifetime (persisted with the
/// session and never rebuilt), so the bytes stay stable for prompt caching;
/// the live catalog remains queryable through the `skill` tool's list mode.
/// Instruction and mode reminders are materialized in user messages before
/// those messages are persisted.
pub fn compose_system_prompt(
    workspace_root: &std::path::Path,
    skills: &tidev_tools::SkillCatalog,
) -> String {
    // The environment is detected once and frozen for the session lifetime.
    let system_info = crate::system_info::SystemInfo::detect();
    let working_dir = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let is_git = crate::system_info::is_git_repo(workspace_root);
    let mut prompt = format!(
        "You are tidev, a helpful assistant.\n\n\
         Here is some useful information about the environment:\n\
         <env>\n  \
         Working directory: {}\n  \
         Workspace root folder: {}\n  \
         Is directory a git repo: {}\n  \
         {}\n  \
         Shell: {}\n  \
         Shell path: {}\n\
         </env>",
        working_dir,
        workspace_root.display(),
        if is_git { "yes" } else { "no" },
        system_info.format_env(),
        tidev_tools::shell::get().display_name,
        tidev_tools::shell::get().program,
    );

    prompt.push_str("\n\n");
    prompt.push_str(&skills.catalog_section());

    prompt
}

/// Build the instruction prefix and source list for one newly persisted user
/// message. Sources already recorded for the session are not repeated.
pub(crate) fn instruction_reminder_for_new_message(
    workspace_root: &std::path::Path,
    config_dir: &std::path::Path,
    configured_instructions: &[String],
    recorded_sources: &[String],
) -> Result<(Option<String>, Vec<String>)> {
    let sections = tidev_instructions::instruction_sections(
        workspace_root,
        config_dir,
        configured_instructions,
    )?;
    let new_sections: Vec<(String, String)> = sections
        .into_iter()
        .filter(|(source, _)| !recorded_sources.contains(source))
        .collect();
    if new_sections.is_empty() {
        return Ok((None, Vec::new()));
    }

    let sources = new_sections
        .iter()
        .map(|(source, _)| source.clone())
        .collect();
    let sections = new_sections
        .into_iter()
        .map(|(source, content)| format!("Instructions from: {source}\n{content}"))
        .collect::<Vec<_>>();
    Ok((
        Some(format!(
            "<system-reminder>\n{}\n</system-reminder>",
            sections.join("\n\n")
        )),
        sources,
    ))
}

pub(crate) fn instruction_loaded_notice(
    workspace_root: &std::path::Path,
    sources: &[String],
) -> Option<Message> {
    if sources.is_empty() {
        return None;
    }
    let display: Vec<String> = sources
        .iter()
        .map(|source| {
            std::path::Path::new(source)
                .strip_prefix(workspace_root)
                .unwrap_or_else(|_| std::path::Path::new(source))
                .display()
                .to_string()
        })
        .collect();
    let content = if display.len() == 1 {
        format!("Loaded instructions from {}", display[0])
    } else {
        format!(
            "Loaded {} instruction files: {}",
            display.len(),
            display.join(", ")
        )
    };
    Some(Message::new(MessageRole::System, content))
}

// ---------------------------------------------------------------------------
// Tools that are safe to run in parallel.
// ---------------------------------------------------------------------------

/// Whether a tool call is read-only (and may thus run in parallel with others).
fn is_read_only(name: &str) -> bool {
    matches!(
        tidev_utils::tool_name::canonical_tool_name(name).unwrap_or(name),
        "read" | "glob" | "grep" | "websearch" | "webfetch" | "mcp_list" | "mcp_search"
    )
}

fn mark_full_tool_result(tool_call: &ToolCall, result: &mut ToolExecutionResult) {
    if tidev_utils::tool_name::canonical_tool_name(&tool_call.name) == Some("task") {
        result.metadata.preserve_full_output = true;
    }
}

/// Recover a subagent association from the assistant tool call that produced
/// a result. The association is application data and must never enter the
/// protocol-level tool result.
fn child_session_id_for_tool_call(buffer: &CoreMessageBuffer, tool_call_id: &str) -> Option<Uuid> {
    buffer
        .load()
        .iter()
        .rev()
        .find(|message| {
            message.role == MessageRole::Assistant
                && message
                    .tool_calls
                    .iter()
                    .any(|tool_call| tool_call.id == tool_call_id)
        })
        .and_then(|message| buffer.app_data(message.id))
        .and_then(|data| data.child_session_id)
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

/// Build an [`LlmProviderConfig`] from a resolved [`ActiveModel`].
pub fn to_llm_provider_config(model: &ActiveModel, fast_mode: bool) -> LlmProviderConfig {
    let extra_body = if fast_mode
        && model.is_gpt()
        && matches!(
            model.api_type,
            tidev_llm::ApiType::OpenAiChatCompletions
                | tidev_llm::ApiType::OpenAiResponses
                | tidev_llm::ApiType::OpenAiCodexResponses
        ) {
        let mut extra_body = model
            .extra_body
            .clone()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        extra_body.insert(
            "service_tier".to_string(),
            serde_json::Value::String("priority".to_string()),
        );
        Some(serde_json::Value::Object(extra_body))
    } else {
        model.extra_body.clone()
    };

    LlmProviderConfig {
        provider_id: model.provider_id.clone(),
        api_type: model.api_type,
        api_key: model.api_key.clone(),
        base_url: model.base_url.clone(),
        user_agent: model.user_agent.clone(),
        headers: model.headers.clone(),
        session_header: model.session_header.clone(),
        model_id: model.model_id.clone(),
        request_model_id: Some(model.request_model_id.clone()),
        system_prompt: Some(model.system_prompt.clone()),
        thinking_level: model.thinking_level.clone(),
        extra_body,
        max_output_tokens: model.max_output_tokens,
        context_window: model.context_window,
        temperature: model.temperature,
        supports_images: model.supports_images,
        supports_parallel_tool_calls: model.supports_parallel_tool_calls,
    }
}

// ---------------------------------------------------------------------------
// CancelPersistGuard
// ---------------------------------------------------------------------------

/// Ensures "User cancelled" tool results are persisted even when the agent
/// loop task is force-aborted via [`JoinHandle::abort`].
///
/// When the task is aborted, all local variables are destroyed by running
/// their destructors. This guard's [`Drop`] implementation persists synthetic
/// cancellation results to the database and in-memory buffer, guaranteeing
/// the parent agent sees the cancellation signal on the next turn.
struct CancelPersistGuard {
    session_manager: SessionManager,
    buffer: Arc<RwLock<CoreMessageBuffer>>,
    session_id: Uuid,
    /// The tool calls that were pending when the guard was created.
    tool_calls: Vec<ToolCall>,
    /// When `true`, [`Drop`] skips persistence (normal path handled it).
    disarmed: bool,
}

impl Drop for CancelPersistGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }

        // Task was aborted — persist "User cancelled" for every task tool
        // call, retaining any child-session association established before
        // the child was aborted.
        let child_session_ids: HashMap<String, Option<Uuid>> = self
            .buffer
            .try_read()
            .ok()
            .map(|buffer| {
                self.tool_calls
                    .iter()
                    .map(|tc| {
                        let child_session_id = buffer
                            .load()
                            .iter()
                            .rev()
                            .find(|message| {
                                message.role == MessageRole::Assistant
                                    && message
                                        .tool_calls
                                        .iter()
                                        .any(|tool_call| tool_call.id == tc.id)
                            })
                            .and_then(|message| buffer.app_data(message.id))
                            .and_then(|data| data.child_session_id);
                        (tc.id.clone(), child_session_id)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut messages = Vec::with_capacity(self.tool_calls.len());
        let mut app_data = HashMap::with_capacity(self.tool_calls.len());
        for tc in &self.tool_calls {
            let result = ToolExecutionResult::new("User cancelled the request");
            let msg = Message::tool_result(&tc.id, &tc.name, result);
            app_data.insert(
                msg.id,
                MessageAppData {
                    child_session_id: child_session_ids.get(&tc.id).copied().flatten(),
                    ..MessageAppData::default()
                },
            );
            messages.push(msg);
        }

        let _ = self.session_manager.append_messages_with_app_data(
            self.session_id,
            &messages,
            &app_data,
        );
        if let Ok(mut buf) = self.buffer.try_write() {
            for msg in messages {
                let data = app_data.get(&msg.id).cloned().unwrap_or_default();
                buf.append_with_app_data(msg, data);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CoreContext
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct StreamDraft {
    request_id: u64,
    user_message_id: Option<Uuid>,
    message: Message,
    assistant_completed: bool,
}

/// Serialises the durable lifecycle of the assistant message currently being
/// streamed by one CoreContext. The draft is marked `streaming`, which keeps
/// it out of all future provider requests while still making it recoverable by
/// every frontend.
struct StreamRecorder {
    session_id: Uuid,
    session_manager: SessionManager,
    buffer: Arc<RwLock<CoreMessageBuffer>>,
    active: Mutex<Option<StreamDraft>>,
}

impl StreamRecorder {
    fn new(
        session_id: Uuid,
        session_manager: SessionManager,
        buffer: Arc<RwLock<CoreMessageBuffer>>,
    ) -> Self {
        Self {
            session_id,
            session_manager,
            buffer,
            active: Mutex::new(None),
        }
    }

    fn app_data(draft: &StreamDraft, reason: Option<InterruptionReason>) -> MessageAppData {
        MessageAppData {
            reasoning_started_at: draft.message.reasoning_started_at,
            reasoning_completed_at: draft.message.reasoning_completed_at,
            interruption: reason.map(|reason| InterruptionData {
                reason,
                request_id: draft.request_id,
                user_message_id: draft.user_message_id,
            }),
            ..MessageAppData::default()
        }
    }

    async fn append_draft(&self, draft: &StreamDraft) -> Result<()> {
        let app_data = Self::app_data(draft, None);
        let app_data_by_id = [(draft.message.id, app_data.clone())].into_iter().collect();
        self.session_manager.append_messages_with_app_data(
            self.session_id,
            std::slice::from_ref(&draft.message),
            &app_data_by_id,
        )?;
        self.buffer
            .write()
            .await
            .append_with_app_data(draft.message.clone(), app_data);
        Ok(())
    }

    async fn persist_draft(
        &self,
        draft: &StreamDraft,
        interruption: Option<InterruptionReason>,
    ) -> Result<()> {
        let app_data = Self::app_data(draft, interruption);
        self.session_manager.store().replace_message_with_app_data(
            self.session_id,
            draft.message.id,
            &draft.message,
            &app_data,
        )?;
        let replaced = self.buffer.write().await.replace_with_app_data(
            draft.message.id,
            draft.message.clone(),
            app_data,
        );
        if !replaced {
            anyhow::bail!("streaming draft missing from the core message buffer")
        }
        Ok(())
    }

    async fn record(&self, mut event: AgentEvent) -> Result<AgentEvent> {
        match &mut event {
            AgentEvent::TurnStarting {
                request_id,
                user_message_id,
                assistant_message_id,
            } => {
                let mut active = self.active.lock().await;
                if active.is_some() {
                    anyhow::bail!("attempted to start a stream before the prior draft was terminal")
                }
                let message = Message::streaming(MessageRole::Assistant, String::new());
                let draft = StreamDraft {
                    request_id: *request_id,
                    user_message_id: *user_message_id,
                    message,
                    assistant_completed: false,
                };
                self.append_draft(&draft).await?;
                *assistant_message_id = Some(draft.message.id);
                *active = Some(draft);
            }
            AgentEvent::Delta {
                request_id,
                content,
                ..
            } => {
                let mut active = self.active.lock().await;
                let Some(draft) = active
                    .as_mut()
                    .filter(|draft| draft.request_id == *request_id)
                else {
                    return Ok(event);
                };
                draft.message.content.push_str(content);
                if draft.message.reasoning_started_at.is_some()
                    && draft.message.reasoning_completed_at.is_none()
                {
                    draft.message.reasoning_completed_at = Some(Utc::now());
                }
                self.persist_draft(draft, None).await?;
            }
            AgentEvent::ReasoningDelta {
                request_id,
                content,
                ..
            }
            | AgentEvent::ReasoningSummaryDelta {
                request_id,
                content,
                ..
            } => {
                let mut active = self.active.lock().await;
                let Some(draft) = active
                    .as_mut()
                    .filter(|draft| draft.request_id == *request_id)
                else {
                    return Ok(event);
                };
                draft.message.reasoning.push_str(content);
                if draft.message.reasoning_started_at.is_none() {
                    draft.message.reasoning_started_at = Some(Utc::now());
                }
                self.persist_draft(draft, None).await?;
            }
            AgentEvent::ToolCallUpdated {
                request_id,
                tool_call,
            } => {
                let mut active = self.active.lock().await;
                let Some(draft) = active
                    .as_mut()
                    .filter(|draft| draft.request_id == *request_id)
                else {
                    return Ok(event);
                };
                if let Some(existing) = draft
                    .message
                    .tool_calls
                    .iter_mut()
                    .find(|existing| existing.id == tool_call.id)
                {
                    *existing = tool_call.clone();
                } else {
                    draft.message.tool_calls.push(tool_call.clone());
                }
                if draft.message.reasoning_started_at.is_some()
                    && draft.message.reasoning_completed_at.is_none()
                {
                    draft.message.reasoning_completed_at = Some(Utc::now());
                }
                self.persist_draft(draft, None).await?;
            }
            AgentEvent::UsageStats {
                request_id,
                input_tokens,
                output_tokens,
                total_tokens,
                cache_read_tokens,
                cache_write_tokens,
                model_id,
                duration_ms,
            } => {
                let mut active = self.active.lock().await;
                let Some(draft) = active
                    .as_mut()
                    .filter(|draft| draft.request_id == *request_id)
                else {
                    return Ok(event);
                };
                draft.message.input_tokens = Some(*input_tokens);
                draft.message.output_tokens = Some(*output_tokens);
                draft.message.total_tokens = Some(*total_tokens);
                draft.message.cache_read_tokens = Some(*cache_read_tokens);
                draft.message.cache_write_tokens = Some(*cache_write_tokens);
                draft.message.model_id = Some(model_id.clone());
                draft.message.tokens_per_second = duration_ms
                    .filter(|duration| *duration > 0)
                    .map(|duration| *output_tokens as f32 / (duration as f32 / 1000.0));
                self.persist_draft(draft, None).await?;
            }
            AgentEvent::StreamEnd {
                request_id, status, ..
            } => {
                let mut active = self.active.lock().await;
                let Some(draft) = active
                    .as_mut()
                    .filter(|draft| draft.request_id == *request_id)
                else {
                    return Ok(event);
                };
                if *status == StreamEndStatus::Completed {
                    active.take();
                    return Ok(event);
                }
                let now = Utc::now();
                draft.message.completed_at.get_or_insert(now);
                if draft.message.reasoning_started_at.is_some() {
                    draft.message.reasoning_completed_at.get_or_insert(now);
                }
                let reason = match status {
                    StreamEndStatus::Cancelled => InterruptionReason::UserCancelled,
                    StreamEndStatus::Failed => InterruptionReason::ProviderFailed,
                    StreamEndStatus::Completed => unreachable!("guarded above"),
                };
                if reason == InterruptionReason::UserCancelled {
                    let mut notice =
                        Message::new(MessageRole::Error, "Request interrupted by user");
                    notice.completed_at = Some(now);
                    let interruption = Self::app_data(draft, Some(reason));
                    let notice_data = interruption.clone();
                    if draft.assistant_completed {
                        let app_data_by_id =
                            [(notice.id, notice_data.clone())].into_iter().collect();
                        self.session_manager.append_messages_with_app_data(
                            self.session_id,
                            std::slice::from_ref(&notice),
                            &app_data_by_id,
                        )?;
                        self.buffer
                            .write()
                            .await
                            .append_with_app_data(notice, notice_data);
                    } else {
                        let keep_draft = self.session_manager.store().finalize_interrupted_stream(
                            self.session_id,
                            &draft.message,
                            &interruption,
                            &notice,
                            &notice_data,
                        )?;
                        let mut buffer = self.buffer.write().await;
                        if keep_draft {
                            buffer.replace_with_app_data(
                                draft.message.id,
                                draft.message.clone(),
                                interruption,
                            );
                        } else {
                            buffer.remove(draft.message.id);
                        }
                        buffer.append_with_app_data(notice, notice_data);
                    }
                } else {
                    if !draft.assistant_completed {
                        self.persist_draft(draft, Some(reason)).await?;
                    }
                }
                active.take();
            }
            _ => {}
        }
        Ok(event)
    }

    async fn complete_assistant(&self, messages: &[Message]) -> Result<Option<Uuid>> {
        let Some(assistant) = messages
            .iter()
            .find(|message| message.role == MessageRole::Assistant)
        else {
            return Ok(None);
        };
        let mut active = self.active.lock().await;
        let Some(draft) = active.as_mut() else {
            return Ok(None);
        };
        if draft.assistant_completed {
            return Ok(None);
        }
        self.session_manager.store().replace_message_with_app_data(
            self.session_id,
            draft.message.id,
            assistant,
            &MessageAppData::default(),
        )?;
        let replaced = self.buffer.write().await.replace_with_app_data(
            draft.message.id,
            assistant.clone(),
            MessageAppData::default(),
        );
        if !replaced {
            anyhow::bail!("completed stream draft missing from the core message buffer")
        }
        draft.message = assistant.clone();
        draft.assistant_completed = true;
        Ok(Some(assistant.id))
    }
}

/// The concrete implementation of [`AgentContext`] for tidev.
pub struct CoreContext {
    /// LLM client for streaming chat turns.
    llm: LlmClient,
    /// Session persistence (SQLite).
    session_manager: SessionManager,
    /// Tool registry for execution.
    tool_registry: Arc<ToolRegistry>,
    /// Context compaction state.
    context_manager: Arc<Mutex<ContextManager>>,
    /// Per-session message buffer (the in-memory cache / single source of truth).
    buffer: Arc<RwLock<CoreMessageBuffer>>,
    /// Ordered event bus for this session.
    event_bus: CoreEventBus,
    /// Frontend-neutral approval broker.
    approval_broker: ApprovalBroker,
    /// This loop's session ID.
    session_id: Uuid,
    /// Initial session mode, used as a fallback for legacy messages without
    /// persisted mode metadata.
    mode: Mode,
    /// Mode used by the request currently being prepared or executed.
    /// Updated from the latest user message in `load_messages`.
    request_mode: StdRwLock<Mode>,
    /// Pre-composed system prompt (session-scoped, immutable after creation).
    system_prompt: String,
    /// Resolved model config for the LLM call.
    model_config: LlmProviderConfig,
    /// Co-operative cancellation token.
    cancel: CancellationToken,
    /// Tools available to this session.
    tools: Vec<ToolDefinition>,
    /// Host tools available to Code Mode for this session.
    code_mode_tools: Vec<tidev_codemode::CodeModeTool>,
    /// Workspace root (used for tool execution and child contexts).
    workspace_root: PathBuf,
    /// Resolved active model (for subagents / provider info).
    active_model: ActiveModel,
    /// Workspace snapshot service for undo/redo.
    snapshot: Option<SnapshotService>,
    /// Pre-round snapshot hash, captured when the assistant message with
    /// tool calls is saved. Consumed when tool results are saved, to compute
    /// the diff of files changed in this round.
    pre_round_hash: Arc<Mutex<Option<String>>>,
    /// Session-start snapshot hash, captured on the very first snapshot
    /// of the session. Never updated afterwards. Used to compute cumulative
    /// sidebar diffs that match `git diff` from session start.
    session_start_hash: Arc<Mutex<Option<String>>>,
    /// Application config (shared, hot-reloadable).
    config: Arc<StdRwLock<AppConfig>>,
    /// Auth store (shared, hot-reloadable).
    auth: Arc<StdRwLock<AuthStore>>,
    /// Config directory path (for instruction file lookup).
    config_dir: PathBuf,
    /// Instruction sources discovered during tool execution. They are held
    /// until the corresponding tool results can be committed with the source
    /// ledger in one transaction.
    pending_instruction_sources: Arc<Mutex<Vec<String>>>,
    /// Durable draft recorder for this context's streamed assistant messages.
    stream_recorder: StreamRecorder,
    /// Prompts submitted while the session is busy. They are materialized at
    /// the next request boundary after any automatic compaction completes.
    pending_prompts: Option<PendingPromptStore>,
}

/// Executes already-approved, non-task calls through tidev's host registry.
/// Authorization and subagent dispatch remain outside this adapter.
struct CoreToolExecutor {
    registry: Arc<ToolRegistry>,
    session_id: Uuid,
    request_id: u64,
    mode: Mode,
    cancel: CancellationToken,
    event_tx: AgentEventSender,
    permissions: HashMap<String, (bool, bool)>,
    model: ActiveModel,
}

struct CoreCodeModeHost {
    registry: Arc<ToolRegistry>,
    workspace_root: PathBuf,
    config: Arc<StdRwLock<AppConfig>>,
    approval_broker: ApprovalBroker,
    session_id: Uuid,
    request_id: u64,
    mode: Mode,
    cancel: CancellationToken,
    active_model: ActiveModel,
    call_prefix: String,
    allowed_tools: HashSet<String>,
    next_call_id: AtomicU64,
}

#[async_trait]
impl CodeModeHost for CoreCodeModeHost {
    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        let canonical = tidev_utils::tool_name::canonical_tool_name(name).unwrap_or(name);
        if matches!(canonical, "task" | "question" | CODE_MODE_TOOL_NAME) {
            anyhow::bail!("tool '{name}' is unavailable inside Code Mode");
        }
        if !self.allowed_tools.contains(name) {
            anyhow::bail!("tool '{name}' is unavailable in this Code Mode session");
        }

        if name == CODE_MODE_SEARCH_TOOL_NAME {
            return self
                .registry
                .search_code_mode_tools(&self.active_model, self.mode, arguments);
        }

        if name != CODE_MODE_CALL_TOOL_NAME {
            anyhow::bail!("tool '{name}' is unavailable in this Code Mode session");
        }

        let mut tool_call =
            self.registry
                .prepare_code_mode_call(&self.active_model, self.mode, arguments)?;
        tool_call.id = format!(
            "{}-{}",
            self.call_prefix,
            self.next_call_id.fetch_add(1, Ordering::Relaxed)
        );
        let tool_call = tool_call;
        let approved = request_tool_approval_impl(
            self.registry.clone(),
            self.workspace_root.clone(),
            self.config.clone(),
            self.approval_broker.clone(),
            self.session_id,
            self.cancel.clone(),
            std::slice::from_ref(&tool_call),
            self.mode,
            true,
        )
        .await?
        .into_iter()
        .find(|approved| approved.tool_call.id == tool_call.id)
        .unwrap_or(ApprovedTool {
            tool_call: tool_call.clone(),
            rejection: Some(ToolExecutionResult::new("Tool approval was not granted.")),
            child_session_id: None,
            allow_outside: false,
            sensitive_file_approved: false,
            user_reason: None,
        });

        if let Some(rejection) = approved.rejection {
            return Ok(serde_json::json!({
                "status": "rejected",
                "output": rejection.output,
            }));
        }

        let result = self
            .registry
            .execute_via_agent(
                &tool_call,
                self.session_id,
                self.request_id,
                self.mode,
                approved.allow_outside,
                approved.sensitive_file_approved,
                &self.active_model,
                &self.cancel,
                None,
                false,
            )
            .await;
        Ok(serde_json::json!({
            "status": "completed",
            "output": result.output,
            "metadata": result.metadata,
        }))
    }
}

/// Executes tidev task calls through the generic subagent scheduler.
struct CoreSubagentExecutor {
    spawners: StdMutex<HashMap<String, SubagentSpawner>>,
    parent_session_id: Uuid,
    parent_request_id: u64,
}

#[async_trait]
impl SubagentExecutor for CoreSubagentExecutor {
    async fn execute(
        &self,
        tool_call: ToolCall,
        child_session_id: Option<Uuid>,
        cancel: CancellationToken,
    ) -> Result<SubagentExecution> {
        let spawner = self
            .spawners
            .lock()
            .map_err(|_| anyhow::anyhow!("subagent spawner map is poisoned"))?
            .remove(&tool_call.id)
            .context("subagent spawner was not prepared")?;
        let (result, child_session_id) = execute_task_tool(
            spawner,
            SubagentConfig {
                tool_call,
                child_session_id,
                parent_session_id: self.parent_session_id,
                parent_request_id: self.parent_request_id,
                cancel_token: cancel,
            },
        )
        .await?;
        Ok(SubagentExecution {
            result,
            child_session_id: Some(child_session_id),
        })
    }
}

/// Preserve tidev's child-session metadata while the generic scheduler owns
/// task cancellation and completion ordering.
struct CoreSubagentEventSink {
    event_bus: CoreEventBus,
    session_id: Uuid,
}

impl SubagentEventSink for CoreSubagentEventSink {
    fn tool_completed(
        &self,
        request_id: u64,
        tool_call: &ToolCall,
        result: &ToolExecutionResult,
        child_session_id: Option<Uuid>,
    ) {
        self.event_bus.send_backend(BackendEvent::ToolCompleted {
            session_id: self.session_id,
            request_id,
            tool_call: tool_call.clone(),
            result: Box::new(result.clone()),
            child_session_id,
        });
    }
}

#[async_trait]
impl ToolCallExecutor for CoreToolExecutor {
    fn is_read_only(&self, tool_call: &ToolCall) -> bool {
        is_read_only(&tool_call.name)
    }

    async fn execute(&self, tool_call: ToolCall) -> Result<ToolExecutionResult> {
        let (allow_outside, sensitive_file_approved) = self
            .permissions
            .get(&tool_call.id)
            .copied()
            .unwrap_or((false, false));
        let started_at = Instant::now();
        let mut result = self
            .registry
            .execute_via_agent(
                &tool_call,
                self.session_id,
                self.request_id,
                self.mode,
                allow_outside,
                sensitive_file_approved,
                &self.model,
                &self.cancel,
                Some(self.event_tx.clone()),
                !is_read_only(&tool_call.name),
            )
            .await;
        if tidev_utils::tool_name::canonical_tool_name(&tool_call.name) == Some("shell") {
            let duration_ms = started_at.elapsed().as_millis().max(1);
            result.metadata.duration_ms = Some(u64::try_from(duration_ms).unwrap_or(u64::MAX));
        }
        Ok(result)
    }
}

impl CoreContext {
    /// Create a new CoreContext with all required resources.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        llm: LlmClient,
        session_manager: SessionManager,
        tool_registry: Arc<ToolRegistry>,
        context_manager: Arc<Mutex<ContextManager>>,
        buffer: Arc<RwLock<CoreMessageBuffer>>,
        event_bus: CoreEventBus,
        approval_broker: ApprovalBroker,
        session_id: Uuid,
        mode: Mode,
        system_prompt: String,
        model_config: LlmProviderConfig,
        cancel: CancellationToken,
        tools: Vec<ToolDefinition>,
        code_mode_tools: Vec<tidev_codemode::CodeModeTool>,
        workspace_root: PathBuf,
        active_model: ActiveModel,
        snapshot: Option<SnapshotService>,
        config: Arc<StdRwLock<AppConfig>>,
        auth: Arc<StdRwLock<AuthStore>>,
        session_start_hash: Option<String>,
        config_dir: PathBuf,
        pending_prompts: Option<PendingPromptStore>,
    ) -> Self {
        let stream_recorder =
            StreamRecorder::new(session_id, session_manager.clone(), buffer.clone());
        Self {
            llm,
            session_manager,
            tool_registry,
            context_manager,
            buffer,
            event_bus,
            approval_broker,
            session_id,
            mode,
            request_mode: StdRwLock::new(mode),
            system_prompt,
            model_config,
            cancel,
            tools,
            code_mode_tools,
            workspace_root,
            active_model,
            snapshot,
            pre_round_hash: Arc::new(Mutex::new(None)),
            session_start_hash: Arc::new(Mutex::new(session_start_hash)),
            config,
            auth,
            config_dir,
            pending_instruction_sources: Arc::new(Mutex::new(Vec::new())),
            stream_recorder,
            pending_prompts,
        }
    }

    /// Helper: emit an event; logging the error is sufficient (UI may have gone away).
    fn emit(&self, event: BackendEvent) {
        let _ = self.event_bus.send_backend(event);
    }

    fn request_mode(&self) -> Mode {
        *self.request_mode.read().unwrap()
    }

    /// Persist a provider failure as application metadata plus an `error`
    /// protocol message. Error messages are excluded from model context by
    /// [`ContextManager`], so this does not change subsequent request bytes.
    async fn persist_provider_error(
        &self,
        messages: &[Message],
        request_id: u64,
        error: &ProviderError,
    ) -> Result<()> {
        let user_message_id = messages
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User && !message.is_compaction())
            .map(|message| message.id);
        let message = Message::new(MessageRole::Error, &error.message);
        let app_data = MessageAppData {
            provider_error: Some(ProviderErrorData {
                message: error.message.clone(),
                retryable: error.retryable,
                request_id,
                user_message_id,
            }),
            ..Default::default()
        };

        self.session_manager.append_messages_with_app_data(
            self.session_id,
            std::slice::from_ref(&message),
            &[(message.id, app_data.clone())].into_iter().collect(),
        )?;
        self.buffer
            .write()
            .await
            .append_with_app_data(message, app_data.clone());
        Ok(())
    }

    /// Stage newly discovered instruction sources until their tool results are
    /// persisted.
    async fn collect_instruction_sources(&self, session_id: Uuid) -> Result<()> {
        let sources = self.tool_registry.take_instruction_sources(session_id);
        if sources.is_empty() {
            return Ok(());
        }

        let already_injected = self
            .session_manager
            .store()
            .load_instruction_sources(session_id)?;
        let mut unique = sources;
        unique.sort();
        unique.dedup();
        let new_sources: Vec<String> = unique
            .into_iter()
            .filter(|source| !already_injected.contains(source))
            .collect();
        if !new_sources.is_empty() {
            self.pending_instruction_sources
                .lock()
                .await
                .extend(new_sources);
        }
        Ok(())
    }

    async fn finish_tool_execution(
        &self,
        session_id: Uuid,
        tool_calls: &[ToolCall],
        mut results: Vec<(ToolCall, ToolExecutionResult)>,
    ) -> Result<Vec<(ToolCall, ToolExecutionResult)>> {
        self.collect_instruction_sources(session_id).await?;
        for (tool_call, result) in &mut results {
            mark_full_tool_result(tool_call, result);
            crate::image::normalize_attachments(&mut result.attachments);
        }
        Ok(order_tool_results(tool_calls, results))
    }

    async fn request_tool_approval(
        &self,
        tool_calls: &[ToolCall],
        mode: Mode,
    ) -> Result<Vec<ApprovedTool>> {
        request_tool_approval_impl(
            self.tool_registry.clone(),
            self.workspace_root.clone(),
            self.config.clone(),
            self.approval_broker.clone(),
            self.session_id,
            self.cancel.clone(),
            tool_calls,
            mode,
            false,
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn request_tool_approval_impl(
    tool_registry: Arc<ToolRegistry>,
    workspace_root: PathBuf,
    config: Arc<StdRwLock<AppConfig>>,
    approval_broker: ApprovalBroker,
    session_id: Uuid,
    cancel: CancellationToken,
    tool_calls: &[ToolCall],
    mode: Mode,
    allow_code_mode_tools: bool,
) -> Result<Vec<ApprovedTool>> {
    let sensitive_patterns = load_sensitive_patterns(&workspace_root);
    let access_control = {
        let cfg = config.read().unwrap();
        cfg.access_control.clone()
    };

    let mut approved = Vec::with_capacity(tool_calls.len());
    let mut pending = Vec::new();
    for tc in tool_calls {
        let can_execute = match if allow_code_mode_tools {
            tool_registry.can_execute_code_mode_call(tc, mode)
        } else {
            tool_registry.can_execute_call(tc, mode)
        } {
            Ok(can_execute) => can_execute,
            Err(error) => {
                approved.push(ApprovedTool {
                    tool_call: tc.clone(),
                    rejection: Some(ToolExecutionResult::new(format!(
                        "Tool '{}' has invalid arguments: {error:#}",
                        tc.name,
                    ))),
                    child_session_id: None,
                    allow_outside: false,
                    sensitive_file_approved: false,
                    user_reason: None,
                });
                continue;
            }
        };
        if !can_execute {
            approved.push(ApprovedTool {
                tool_call: tc.clone(),
                rejection: Some(ToolExecutionResult::new(format!(
                    "Tool '{}' is disabled in {} mode.",
                    tc.name,
                    mode.as_str(),
                ))),
                child_session_id: None,
                allow_outside: false,
                sensitive_file_approved: false,
                user_reason: None,
            });
            continue;
        }

        let arguments: Value = serde_json::from_str(&tc.arguments).unwrap_or(Value::Null);
        let boundary_violation = if access_control.allow_outside_workspace_access {
            None
        } else {
            extract_boundary_violation_path(&workspace_root, &tc.name, &arguments)
        };
        let sensitive_violation = if access_control.allow_sensitive_file_access {
            None
        } else {
            extract_sensitive_file_path(&workspace_root, &tc.name, &arguments, &sensitive_patterns)
        };

        if tidev_utils::tool_name::canonical_tool_name(&tc.name) == Some("question") {
            pending.push(ToolCallWithViolations {
                tool_call: tc.clone(),
                workspace_boundary_violation: None,
                sensitive_file_violation: None,
            });
            continue;
        }

        if boundary_violation.is_none() && sensitive_violation.is_none() {
            approved.push(ApprovedTool {
                tool_call: tc.clone(),
                rejection: None,
                child_session_id: None,
                allow_outside: access_control.allow_outside_workspace_access,
                sensitive_file_approved: access_control.allow_sensitive_file_access,
                user_reason: None,
            });
        } else {
            pending.push(ToolCallWithViolations {
                tool_call: tc.clone(),
                workspace_boundary_violation: boundary_violation,
                sensitive_file_violation: sensitive_violation,
            });
        }
    }

    if pending.is_empty() {
        return Ok(approved);
    }

    let user_approved = match approval_broker
        .request(
            session_id,
            FrontendRequestKind::ToolApproval(pending),
            &cancel,
        )
        .await
    {
        Ok(FrontendResponse::ToolApproval(tools)) => tools,
        Err(_) => Vec::new(),
    };
    approved.extend(user_approved);
    Ok(approved)
}

impl CoreContext {
    async fn materialize_pending_prompts(&self) -> Result<()> {
        let Some(store) = self.pending_prompts.as_ref() else {
            return Ok(());
        };
        let mut pending = store
            .lock()
            .expect("pending prompt mutex poisoned")
            .remove(&self.session_id)
            .unwrap_or_default();
        if pending.is_empty() {
            return Ok(());
        }

        while let Some(prompt) = pending.pop_front() {
            let mut message = Message::new(MessageRole::User, prompt.content.clone());
            message.id = prompt.message_id;
            let message_id = message.id;
            message.attachments = prompt.attachments.clone();
            message.thinking_level = prompt.thinking_level.clone();
            let app_data = MessageAppData {
                mode: Some(prompt.mode.as_str().to_string()),
                ..Default::default()
            };
            let mut messages = vec![message.clone()];
            if let Some(notice) =
                instruction_loaded_notice(&self.workspace_root, &prompt.instruction_sources)
            {
                messages.push(notice);
            }
            let app_data_by_message = [(message.id, app_data.clone())].into_iter().collect();
            if let Err(error) = self
                .session_manager
                .append_messages_with_app_data_and_instruction_sources(
                    self.session_id,
                    &messages,
                    &app_data_by_message,
                    &prompt.instruction_sources,
                )
            {
                let mut store = store.lock().expect("pending prompt mutex poisoned");
                let remaining = store.entry(self.session_id).or_default();
                remaining.push_front(prompt);
                remaining.append(&mut pending);
                return Err(error);
            }

            {
                let mut buffer = self.buffer.write().await;
                for message in messages {
                    let data = if message.id == message_id {
                        app_data.clone()
                    } else {
                        MessageAppData::default()
                    };
                    buffer.append_with_app_data(message, data);
                }
            }
            if !prompt.instruction_sources.is_empty() {
                self.emit(BackendEvent::InstructionsLoaded {
                    session_id: self.session_id,
                    sources: prompt.instruction_sources,
                });
            }
        }
        Ok(())
    }

    async fn execute_code_mode(
        &self,
        tool_call: &ToolCall,
        request_id: u64,
    ) -> Result<ToolExecutionResult> {
        let arguments: Value = match serde_json::from_str(&tool_call.arguments) {
            Ok(arguments) => arguments,
            Err(error) => {
                return Ok(ToolExecutionResult::new(format!(
                    "Error: invalid Code Mode arguments: {error}"
                )));
            }
        };
        let Some(code) = arguments.get("code").and_then(Value::as_str) else {
            return Ok(ToolExecutionResult::new(
                "Error: Code Mode requires a string field named 'code'.",
            ));
        };

        let started_at = Instant::now();
        let allowed_tools = self
            .code_mode_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let host = CoreCodeModeHost {
            registry: self.tool_registry.clone(),
            workspace_root: self.workspace_root.clone(),
            config: self.config.clone(),
            approval_broker: self.approval_broker.clone(),
            session_id: self.session_id,
            request_id,
            mode: self.request_mode(),
            cancel: self.cancel.clone(),
            active_model: self.active_model.clone(),
            call_prefix: format!("codemode-{}-{}", request_id, tool_call.id),
            allowed_tools,
            next_call_id: AtomicU64::new(0),
        };
        let runtime = self.tool_registry.code_mode_runtime();
        let execution = tokio::select! {
            _ = self.cancel.cancelled() => {
                return Ok(ToolExecutionResult::new("User cancelled the request"));
            }
            result = runtime.execute(code, &self.code_mode_tools, &host) => result,
        };

        let mut result = match execution {
            Ok(execution) => ToolExecutionResult::new(execution.output),
            Err(error) => {
                ToolExecutionResult::new(format!("Error: Code Mode unavailable: {error:#}"))
            }
        };
        result.metadata.duration_ms =
            Some(u64::try_from(started_at.elapsed().as_millis().max(1)).unwrap_or(u64::MAX));
        result.metadata.preserve_full_output = true;
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// AgentContext trait implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl AgentContext for CoreContext {
    // -----------------------------------------------------------------------
    fn tools(&self) -> Vec<tidev_llm::ToolDefinition> {
        self.tools.iter().map(to_llm_tool_def).collect()
    }

    fn event_tx(&self) -> AgentEventSender {
        self.event_bus.agent_sender()
    }

    async fn emit_stream_event(&self, event: AgentEvent) -> Result<()> {
        let event = self.stream_recorder.record(event).await?;
        // The durable write above is authoritative. Frontends may reconnect
        // and reload it, so event delivery remains best-effort.
        let _ = self.event_bus.agent_sender().send(event);
        Ok(())
    }

    fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }

    // -----------------------------------------------------------------------
    async fn stream_turn(
        &self,
        messages: &[Message],
        system_prompt: &str,
        thinking_level: &ThinkingLevelType,
        session_id: Uuid,
        request_id: u64,
    ) -> Result<AssistantTurn> {
        let result = stream_turn(
            &self.llm,
            self.model_config.clone(),
            messages,
            &self.tools.iter().map(to_llm_tool_def).collect::<Vec<_>>(),
            system_prompt,
            thinking_level,
            session_id,
            request_id,
            self,
            &self.cancel,
        )
        .await;

        match result {
            Ok(turn) => Ok(turn),
            Err(error) if self.cancel.is_cancelled() => Err(error),
            Err(error) => {
                let provider_error = ProviderError::from(classify_anyhow_error(error));
                if let Err(persist_error) = self
                    .persist_provider_error(messages, request_id, &provider_error)
                    .await
                {
                    log::error!(
                        "failed to persist provider error for session {}: {persist_error:#}",
                        self.session_id
                    );
                }
                Err(provider_error.into())
            }
        }
    }

    // -----------------------------------------------------------------------
    async fn execute_tools(
        &self,
        tool_calls: &[ToolCall],
        session_id: Uuid,
        request_id: u64,
    ) -> Result<Vec<(ToolCall, ToolExecutionResult)>> {
        let mode = self.request_mode();
        let approved_tools = self.request_tool_approval(tool_calls, mode).await?;

        let mut results: Vec<(ToolCall, ToolExecutionResult)> = Vec::new();
        for approved in &approved_tools {
            if let Some(rejection) = &approved.rejection {
                self.emit(BackendEvent::ToolCompleted {
                    session_id,
                    request_id,
                    tool_call: approved.tool_call.clone(),
                    result: Box::new(rejection.clone()),
                    child_session_id: None,
                });
                results.push((approved.tool_call.clone(), rejection.clone()));
            }
        }

        // Separate approved calls into task calls and ordinary calls. The
        // generic agent scheduler handles ordinary read/write execution.
        let mut task_calls: Vec<(ToolCall, Option<Uuid>)> = Vec::new();
        let mut ordinary_calls = Vec::new();
        let mut code_mode_calls = Vec::new();
        let mut permissions = HashMap::new();

        for approved in approved_tools {
            if approved.rejection.is_some() {
                continue;
            }

            let tc = approved.tool_call.clone();

            if tidev_utils::tool_name::canonical_tool_name(&tc.name) == Some("task") {
                task_calls.push((tc, approved.child_session_id));
            } else if tc.name == CODE_MODE_TOOL_NAME {
                code_mode_calls.push(tc);
            } else {
                permissions.insert(
                    tc.id.clone(),
                    (approved.allow_outside, approved.sensitive_file_approved),
                );
                ordinary_calls.push(tc);
            }
        }

        let executor = Arc::new(CoreToolExecutor {
            registry: self.tool_registry.clone(),
            session_id,
            request_id,
            mode,
            cancel: self.cancel.clone(),
            event_tx: self.event_bus.agent_sender(),
            permissions,
            model: self.active_model.clone(),
        });
        let ordinary_results = execute_tool_calls(
            executor,
            &ordinary_calls,
            &self.event_bus.agent_sender(),
            &self.cancel,
            request_id,
        )
        .await?;
        results.extend(ordinary_results);

        for tool_call in code_mode_calls {
            if self.cancel.is_cancelled() {
                let result = ToolExecutionResult::new("User cancelled the request");
                self.emit(BackendEvent::ToolCompleted {
                    session_id,
                    request_id,
                    tool_call: tool_call.clone(),
                    result: Box::new(result.clone()),
                    child_session_id: None,
                });
                results.push((tool_call, result));
                continue;
            }

            self.emit(BackendEvent::ToolStarting {
                session_id,
                request_id,
                tool_call: tool_call.clone(),
            });
            let result = self.execute_code_mode(&tool_call, request_id).await?;
            self.emit(BackendEvent::ToolCompleted {
                session_id,
                request_id,
                tool_call: tool_call.clone(),
                result: Box::new(result.clone()),
                child_session_id: None,
            });
            results.push((tool_call, result));
        }

        // --- Task tools (subagents): parallel with immediate cancellation ---
        // When subagent is disabled by config, return an error instead of spawning.
        if !task_calls.is_empty() && !self.config.read().unwrap().subagent.enabled {
            for (tc, child_session_id) in task_calls.drain(..) {
                let result = ToolExecutionResult::new(
                    "User has temporarily disabled the subagent (task) tool.",
                );
                self.emit(BackendEvent::ToolCompleted {
                    session_id,
                    request_id,
                    tool_call: tc.clone(),
                    result: Box::new(result.clone()),
                    child_session_id,
                });
                results.push((tc, result));
            }
        }

        if !task_calls.is_empty() {
            // Drop guard persists "User cancelled" if h.abort() kills this task.
            let mut cancel_guard = CancelPersistGuard {
                session_manager: self.session_manager.clone(),
                buffer: self.buffer.clone(),
                session_id,
                tool_calls: task_calls.iter().map(|(tc, _)| tc.clone()).collect(),
                disarmed: false,
            };
            let mut spawners = HashMap::with_capacity(task_calls.len());
            for (tc, _) in &task_calls {
                let spawner = SubagentSpawner {
                    session_manager: self.session_manager.clone(),
                    tool_registry: self.tool_registry.clone(),
                    llm: self.llm.clone(),
                    active_model: self.active_model.clone(),
                    workspace_root: self.workspace_root.clone(),
                    config_dir: self.config_dir.clone(),
                    event_bus: self.event_bus.clone(),
                    mode,
                    snapshot: self.snapshot.clone(),
                    config: self.config.clone(),
                    auth: self.auth.clone(),
                    session_start_hash: self.session_start_hash.lock().await.clone(),
                    buffer: self.buffer.clone(),
                };
                spawners.insert(tc.id.clone(), spawner);
            }

            let executor = Arc::new(CoreSubagentExecutor {
                spawners: StdMutex::new(spawners),
                parent_session_id: session_id,
                parent_request_id: request_id,
            });
            let event_sink = Arc::new(CoreSubagentEventSink {
                event_bus: self.event_bus.clone(),
                session_id,
            });

            let subagent_results =
                execute_subagent_calls(executor, &task_calls, event_sink, &self.cancel, request_id)
                    .await;
            cancel_guard.disarmed = true;
            results.extend(subagent_results?);
            cancel_guard.disarmed = true;
        }

        self.finish_tool_execution(session_id, tool_calls, results)
            .await
    }

    // -----------------------------------------------------------------------
    async fn save_messages(&self, session_id: Uuid, messages: &[Message]) -> Result<()> {
        let mut normalized_messages = messages.to_vec();
        for message in &mut normalized_messages {
            crate::image::normalize_attachments(&mut message.attachments);
        }
        let messages = normalized_messages.as_slice();

        // ── Phase 1: Round-level snapshot tracking ──────────────────────
        //
        // When the assistant message with tool calls is saved, a round is
        // starting — capture the pre-round workspace snapshot.
        let has_tool_calls = messages
            .iter()
            .any(|m| m.role == MessageRole::Assistant && !m.tool_calls.is_empty());

        // If every tool in this round is read-only no files can change,
        // so snapshot tracking is unnecessary.
        let all_read_only = has_tool_calls
            && messages
                .iter()
                .filter(|m| m.role == MessageRole::Assistant)
                .flat_map(|m| &m.tool_calls)
                .all(|tc| is_read_only(&tc.name));

        if has_tool_calls
            && !all_read_only
            && let Some(ref snap) = self.snapshot
            && let Ok(Some(hash)) = snap.track()
        {
            *self.pre_round_hash.lock().await = Some(hash.clone());
            // Initialize session_start_hash on the very first snapshot.
            let mut ssh = self.session_start_hash.lock().await;
            if ssh.is_none() {
                let persist_hash = hash.clone();
                *ssh = Some(hash);
                // Persist to DB so restored sessions retain the correct baseline.
                let _ = self
                    .session_manager
                    .update_session_start_hash(session_id, &persist_hash);
            }
        } else if has_tool_calls && all_read_only {
            // Read-only round: clear any stale pre-round hash so the
            // post-round diff branch below does not run an unnecessary
            // git diff against an old snapshot.
            *self.pre_round_hash.lock().await = None;
        }

        // When tool result messages are saved, the round has finished —
        // capture the post-round snapshot and diff against pre-round.
        let has_tool_results = messages.iter().any(|m| m.role == MessageRole::Tool);
        let mut enriched = messages.to_vec();

        // If any tool message has large output, archive full output and truncate message content
        if has_tool_results {
            for msg in &mut enriched {
                if msg.role == MessageRole::Tool && should_truncate_tool_output(&msg.content) {
                    let output_id = format!("out-{}", &Uuid::new_v4().to_string()[..8]);
                    if let Err(e) = self.session_manager.store().save_tool_output(
                        &output_id,
                        session_id,
                        msg.id,
                        msg.tool_call_id.as_deref().unwrap_or(""),
                        msg.tool_name.as_deref().unwrap_or("tool"),
                        &msg.content,
                    ) {
                        log::warn!("failed to archive large tool output {output_id}: {e}");
                    }
                    msg.content = truncate_and_archive_tool_output(&output_id, &msg.content);
                }
            }
        }

        let mut app_data: HashMap<Uuid, MessageAppData> = enriched
            .iter()
            .map(|message| (message.id, MessageAppData::default()))
            .collect();
        if messages
            .iter()
            .any(|message| message.role == MessageRole::Tool)
        {
            let buffer = self.buffer.read().await;
            for message in messages {
                if message.role != MessageRole::Tool {
                    continue;
                }
                let Some(tool_call_id) = message.tool_call_id.as_deref() else {
                    continue;
                };
                if let Some(child_session_id) =
                    child_session_id_for_tool_call(&buffer, tool_call_id)
                    && let Some(data) = app_data.get_mut(&message.id)
                {
                    data.child_session_id = Some(child_session_id);
                }
            }
        }
        if has_tool_results {
            let pre = { self.pre_round_hash.lock().await.clone() };
            if let Some(ref pre) = pre
                && let Some(ref snap) = self.snapshot
                && let Ok(Some(post_hash)) = snap.track()
                && let Ok(diffs) = snap.diff_lightweight(pre, &post_hash).await
            {
                let files: Vec<String> = diffs
                    .iter()
                    .map(|d| {
                        self.workspace_root
                            .join(&d.file)
                            .to_string_lossy()
                            .replace('\\', "/")
                    })
                    .collect();
                if !files.is_empty() {
                    *self.pre_round_hash.lock().await = Some(post_hash.clone());
                    let step_patch = serde_json::json!([{
                        "hash": pre,
                        "files": files,
                        "step": 1,
                    }]);
                    if let Some(last) = enriched.last_mut() {
                        let data = app_data.entry(last.id).or_default();
                        data.snapshot_hash = Some(post_hash.clone());
                        data.patch_files = Some(step_patch.to_string());
                        // Serialize lightweight diffs for sidebar display.
                        // Use session_start_hash as baseline so the diff
                        // matches `git diff` from session start.
                        let start = { self.session_start_hash.lock().await.clone() };
                        let baseline = start.as_ref().unwrap_or(pre);
                        if let Ok(cumulative_diffs) =
                            snap.diff_lightweight(baseline, &post_hash).await
                            && let Ok(diffs_json) = serde_json::to_string(&cumulative_diffs)
                        {
                            data.file_diffs = Some(diffs_json.clone());
                            self.emit(BackendEvent::SidebarSnapshotReady {
                                session_id,
                                request_id: 0,
                                tool_call_id: last.tool_call_id.clone().unwrap_or_default(),
                                snapshot_hash: post_hash,
                                file_diffs_json: diffs_json,
                            });
                        }
                    }
                }
            }
        }

        // ── Phase 2: Write to buffer + DB ───────────────────────────────
        let completed_stream_message_id =
            self.stream_recorder.complete_assistant(&enriched).await?;
        let new_messages: Vec<Message> = enriched
            .iter()
            .filter(|message| Some(message.id) != completed_stream_message_id)
            .cloned()
            .collect();
        let instruction_sources = if has_tool_results {
            let mut pending = self.pending_instruction_sources.lock().await;
            std::mem::take(&mut *pending)
        } else {
            Vec::new()
        };
        let mut persisted_messages = new_messages.clone();
        if let Some(notice) = instruction_loaded_notice(&self.workspace_root, &instruction_sources)
        {
            persisted_messages.push(notice);
        }
        if !persisted_messages.is_empty()
            && let Err(error) = self
                .session_manager
                .append_messages_with_app_data_and_instruction_sources(
                    session_id,
                    &persisted_messages,
                    &app_data,
                    &instruction_sources,
                )
        {
            if !instruction_sources.is_empty() {
                self.pending_instruction_sources
                    .lock()
                    .await
                    .extend(instruction_sources);
            }
            return Err(error);
        }
        {
            let mut buf = self.buffer.write().await;
            for msg in &persisted_messages {
                let data = app_data.get(&msg.id).cloned().unwrap_or_default();
                buf.append_with_app_data(msg.clone(), data);
            }
        }
        if !instruction_sources.is_empty() {
            self.emit(BackendEvent::InstructionsLoaded {
                session_id,
                sources: instruction_sources,
            });
        }
        Ok(())
    }

    async fn prepare_request(&self, session_id: Uuid) -> Result<RequestPreparation> {
        if session_id != self.session_id {
            anyhow::bail!(
                "agent context is bound to session {}, got {}",
                self.session_id,
                session_id
            );
        }
        let tools: Vec<tidev_llm::ToolDefinition> =
            self.tools.iter().map(to_llm_tool_def).collect();
        let mut compact_model = self.model_config.clone();
        compact_model.system_prompt = Some(self.system_prompt.clone());

        let mut preparation = RequestPreparation::default();
        {
            let mut buffer = self.buffer.write().await;
            let (should_compact, prior_summary, prior_retained_from) = {
                let cm = self.context_manager.lock().await;
                (
                    cm.needs_compaction(
                        buffer.protocol(),
                        compact_model.context_window,
                        compact_model.max_output_tokens,
                    ),
                    cm.summary.clone(),
                    cm.retained_from,
                )
            };
            if should_compact {
                let compaction_id = Uuid::new_v4();
                self.emit(BackendEvent::ContextCompactionStarted {
                    session_id: self.session_id,
                    compaction_id,
                    manual: false,
                    model_id: Some(self.active_model.model_id.clone()),
                });

                let compaction_messages = buffer.protocol().load().to_vec();
                let compaction_result = {
                    let cm = self.context_manager.lock().await;
                    cm.compact(
                        &self.llm,
                        &compact_model,
                        &tools,
                        &compaction_messages,
                        CompactionRequest {
                            session_id,
                            compaction_id,
                            event_tx: None,
                        },
                    )
                    .await
                };
                let result = match compaction_result {
                    Ok(result) => result,
                    Err(error) => {
                        self.emit(BackendEvent::ContextCompacted {
                            session_id: self.session_id,
                            compaction_id: Some(compaction_id),
                            compacted: false,
                            manual: false,
                            summary: None,
                            retained_from: 0,
                            model_id: Some(self.active_model.model_id.clone()),
                            completed_at: Some(Utc::now()),
                            error: Some(error.to_string()),
                        });
                        return Err(error);
                    }
                };

                let mut marker = Message::compaction_auto(&result.summary, self.session_id);
                tidev_agent::context_manager::inherit_compaction_thinking_level(
                    &mut marker,
                    &compaction_messages,
                );
                marker.metadata.prior_summary = prior_summary;
                marker.metadata.prior_retained_from = Some(prior_retained_from);
                self.session_manager.apply_compaction(
                    self.session_id,
                    &result.summary,
                    result.retained_from,
                    &marker,
                )?;
                buffer.append(marker);
                self.context_manager
                    .lock()
                    .await
                    .apply_compaction(result.summary.clone(), result.retained_from);
                self.emit(BackendEvent::ContextCompacted {
                    session_id: self.session_id,
                    compaction_id: Some(compaction_id),
                    compacted: true,
                    manual: false,
                    summary: Some(result.summary),
                    retained_from: result.retained_from,
                    model_id: Some(self.active_model.model_id.clone()),
                    completed_at: Some(Utc::now()),
                    error: None,
                });
                preparation = RequestPreparation {
                    auto_compacted: true,
                };
            }
        }

        // Busy prompts are appended only after compaction so the next user
        // message remains verbatim after the summary marker.
        self.materialize_pending_prompts().await?;
        Ok(preparation)
    }

    async fn load_messages(&self, session_id: Uuid) -> Result<Vec<Message>> {
        if session_id != self.session_id {
            anyhow::bail!(
                "agent context is bound to session {}, got {}",
                self.session_id,
                session_id
            );
        }

        // Resolve request metadata from the latest durable user message.
        let buffer = self.buffer.read().await;
        let current_mode = buffer
            .load()
            .iter()
            .rev()
            .find(|message| message.role == MessageRole::User && !message.is_compaction())
            .and_then(|message| {
                buffer
                    .app_data(message.id)
                    .and_then(|data| data.mode.as_deref()?.parse::<Mode>().ok())
            })
            .unwrap_or(self.mode);
        *self.request_mode.write().unwrap() = current_mode;

        let messages = {
            let cm = self.context_manager.lock().await;
            cm.build_request_messages(buffer.protocol())?
        };
        Ok(messages)
    }
}

#[cfg(test)]
mod tool_result_order_tests {
    use super::*;

    fn call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            name: "read".to_string(),
            arguments: "{}".to_string(),
            thought_signature: None,
        }
    }

    #[test]
    fn reorders_completion_results_to_match_assistant_tool_calls() {
        let calls = vec![call("first"), call("second"), call("third")];
        let results = vec![
            (calls[2].clone(), ToolExecutionResult::new("third result")),
            (calls[0].clone(), ToolExecutionResult::new("first result")),
            (calls[1].clone(), ToolExecutionResult::new("second result")),
        ];

        let ordered = order_tool_results(&calls, results);

        assert_eq!(
            ordered
                .iter()
                .map(|(tool_call, _)| tool_call.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert_eq!(
            ordered
                .iter()
                .map(|(_, result)| result.output.as_str())
                .collect::<Vec<_>>(),
            ["first result", "second result", "third result"]
        );
    }
}

#[cfg(test)]
mod fast_mode_tests {
    use super::*;

    fn model() -> ActiveModel {
        ActiveModel {
            provider_id: "openai".to_string(),
            provider_display_name: "OpenAI".to_string(),
            base_url: "https://api.openai.com/v1".to_string(),
            user_agent: None,
            headers: std::collections::BTreeMap::new(),
            session_header: None,
            api_type: tidev_llm::ApiType::OpenAiResponses,
            model_id: "gpt-5".to_string(),
            request_model_id: "gpt-5".to_string(),
            display_name: "GPT-5".to_string(),
            context_window: 128_000,
            max_output_tokens: 4096,
            temperature: None,
            supports_images: false,
            supports_parallel_tool_calls: true,
            system_prompt: String::new(),
            api_key: None,
            extra_body: None,
            thinking_level: tidev_llm::reasoning::ThinkingLevelType::None,
        }
    }

    #[test]
    fn fast_mode_adds_priority_service_tier() {
        let fast = to_llm_provider_config(&model(), true);
        assert_eq!(
            fast.extra_body,
            Some(serde_json::json!({"service_tier": "priority"}))
        );

        let normal = to_llm_provider_config(&model(), false);
        assert_eq!(normal.extra_body, None);
    }
}

// ---------------------------------------------------------------------------
// Subagent support — private helpers used by execute_tools for task tool calls.
// ---------------------------------------------------------------------------

/// Holds all the resources a subagent needs (owned, 'static-capable).
struct SubagentSpawner {
    session_manager: SessionManager,
    buffer: Arc<RwLock<CoreMessageBuffer>>,
    tool_registry: Arc<ToolRegistry>,
    llm: LlmClient,
    active_model: ActiveModel,
    workspace_root: PathBuf,
    config_dir: PathBuf,
    event_bus: CoreEventBus,
    mode: Mode,
    snapshot: Option<SnapshotService>,
    config: Arc<StdRwLock<AppConfig>>,
    auth: Arc<StdRwLock<AuthStore>>,
    session_start_hash: Option<String>,
}

/// Parameters describing a subagent invocation.
struct SubagentConfig {
    tool_call: ToolCall,
    child_session_id: Option<Uuid>,
    parent_session_id: Uuid,
    parent_request_id: u64,
    cancel_token: CancellationToken,
}

/// Execute a `task` tool call by spawning a subagent loop.
async fn execute_task_tool(
    spawner: SubagentSpawner,
    config: SubagentConfig,
) -> Result<(ToolExecutionResult, Uuid)> {
    // 1. Parse the task arguments.
    let args: Value = serde_json::from_str(&config.tool_call.arguments)
        .context("failed to parse task tool arguments")?;

    let subagent_type_str = args
        .get("subagent_type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("task tool missing 'subagent_type'"))?;

    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let agent_type = AgentType::parse(subagent_type_str)
        .ok_or_else(|| anyhow::anyhow!("unknown subagent type '{subagent_type_str}'"))?;

    // Plan mode rejects delegation to fixer subagents (they perform writes).
    // Moved here from tidev-tools task.rs: the main loop intercepts all task
    // calls in execute_tools, so this check only takes effect in core.
    if spawner.mode == Mode::Plan && agent_type == AgentType::Fixer {
        anyhow::bail!(
            "Task delegation to fixer subagent rejected: Plan mode is read-only and does not allow write operations. \
            You may delegate to read-only subagents (explorer, librarian, oracle) in plan mode. \
            Switch to build mode to use the fixer subagent."
        );
    }

    // 2. Build the child definition without inheriting the parent's prompt.
    let agent_def = build_agent_def(agent_type);

    // 3. Resolve child model: check [agent.models] config, fall back to parent model.
    let child_model = {
        let agent_type_name = agent_type.display_name();
        let cfg = spawner.config.read().unwrap();
        let auth = spawner.auth.read().unwrap();
        match cfg.resolve_agent_active_model(&auth, agent_type_name) {
            Ok(Some(model)) => model,
            _ => {
                let mut m = spawner.active_model.clone();
                m.system_prompt = agent_def.system_prompt.clone();
                m.thinking_level = ThinkingLevelType::default();
                m
            }
        }
    };
    let fast_mode = spawner.config.read().unwrap().ui.fast_mode;
    let child_model_config = to_llm_provider_config(&child_model, fast_mode);

    // 4. Filter tools based on child model, then agent type + mode.
    let model_tools = spawner.tool_registry.definitions_for_model(&child_model);
    let sub_tools = filter_subagent_tools(&model_tools, agent_type, spawner.mode)?;

    // 5. Create or restore the child session. The assigned task and any
    // workspace instructions are stored before the child loop can build its
    // first request. A resumed child only reads its existing durable history.
    let (child_session_id, child_buffer) = match config.child_session_id {
        Some(child_session_id) => {
            let session = spawner
                .session_manager
                .load_session(child_session_id)?
                .ok_or_else(|| anyhow::anyhow!("child session {child_session_id} not found"))?;
            if session.system_prompt != agent_def.system_prompt {
                anyhow::bail!(
                    "child session {child_session_id} has a different persisted system prompt"
                );
            }
            let messages = spawner
                .session_manager
                .load_session_messages(child_session_id)
                .context("failed to load child session messages")?;
            (
                child_session_id,
                Arc::new(RwLock::new(CoreMessageBuffer::from_session_messages(
                    messages,
                ))),
            )
        }
        None => {
            let child_session_id = Uuid::new_v4();
            spawner
                .session_manager
                .create_session(
                    child_session_id,
                    &spawner.workspace_root.to_string_lossy(),
                    &child_model.provider_id,
                    &child_model.provider_display_name,
                    &child_model.model_id,
                    &child_model.display_name,
                    &format!("subagent:{:?} {}", agent_type, description),
                    &agent_def.system_prompt,
                    Some(config.parent_session_id),
                    None,
                )
                .context("failed to create child session")?;

            let configured_instructions = {
                let cfg = spawner.config.read().unwrap();
                let mut sources = cfg.instructions.clone();
                sources.extend(
                    cfg.model_instruction_files(&child_model.provider_id, &child_model.model_id),
                );
                sources
            };
            let (instruction_reminder, instruction_sources) = instruction_reminder_for_new_message(
                &spawner.workspace_root,
                &spawner.config_dir,
                &configured_instructions,
                &[],
            )?;
            let content = match instruction_reminder {
                Some(reminder) => format!("{reminder}\n\n{prompt}"),
                None => prompt,
            };
            let user_msg = Message::new(MessageRole::User, content);
            let mut messages = vec![user_msg.clone()];
            if let Some(notice) =
                instruction_loaded_notice(&spawner.workspace_root, &instruction_sources)
            {
                messages.push(notice);
            }
            let app_data = HashMap::from([(
                user_msg.id,
                MessageAppData {
                    mode: Some(spawner.mode.as_str().to_string()),
                    ..Default::default()
                },
            )]);
            spawner
                .session_manager
                .append_messages_with_app_data_and_instruction_sources(
                    child_session_id,
                    &messages,
                    &app_data,
                    &instruction_sources,
                )
                .context("failed to seed child session")?;
            if !instruction_sources.is_empty() {
                let _ = spawner
                    .event_bus
                    .send_backend(BackendEvent::InstructionsLoaded {
                        session_id: child_session_id,
                        sources: instruction_sources,
                    });
            }
            let session_messages = messages
                .into_iter()
                .map(|message| {
                    let data = app_data.get(&message.id).cloned().unwrap_or_default();
                    crate::SessionMessage::new(message, data)
                })
                .collect();
            (
                child_session_id,
                Arc::new(RwLock::new(CoreMessageBuffer::from_session_messages(
                    session_messages,
                ))),
            )
        }
    };

    // 6. Emit SubagentStatus that the child has started (parent session).
    let _ = spawner
        .event_bus
        .send_backend(BackendEvent::SubagentStatus {
            session_id: config.parent_session_id,
            request_id: config.parent_request_id,
            tool_call_id: config.tool_call.id.clone(),
            child_session_id,
            status_text: format!("Started {:?} subagent", agent_type),
            current_tool_call: None,
            assistant_message: Box::new(None),
            content_delta: None,
            reasoning_delta: None,
        });

    // Persist the child association as application data on the parent
    // assistant message so it survives session reloads without entering the
    // protocol metadata sent to an LLM.
    let assistant_message_id = {
        let buffer = spawner.buffer.read().await;
        buffer
            .load()
            .iter()
            .find(|message| {
                message.role == MessageRole::Assistant
                    && message
                        .tool_calls
                        .iter()
                        .any(|tool_call| tool_call.id == config.tool_call.id)
            })
            .map(|message| message.id)
    };
    if let Some(message_id) = assistant_message_id {
        let mut app_data = {
            let buffer = spawner.buffer.read().await;
            buffer.app_data(message_id).cloned().unwrap_or_default()
        };
        app_data.child_session_id = Some(child_session_id);
        spawner
            .buffer
            .write()
            .await
            .set_app_data(message_id, app_data);
        let _ = spawner.session_manager.update_message_child_session_id(
            config.parent_session_id,
            message_id,
            child_session_id,
        );
    }

    // 7. Create child CoreContext.
    let child_thinking_level = child_model.thinking_level.clone();
    let child_ctx = CoreContext::new(
        spawner.llm,
        spawner.session_manager,
        spawner.tool_registry,
        Arc::new(Mutex::new(ContextManager::new())),
        child_buffer.clone(),
        spawner.event_bus.for_session(child_session_id),
        // Subagents inherit the parent's tool permissions. No frontend
        // approval channel is installed for a child context.
        ApprovalBroker::new(tokio::sync::mpsc::unbounded_channel().0),
        child_session_id,
        spawner.mode,
        agent_def.system_prompt.clone(),
        child_model_config,
        config.cancel_token.clone(),
        sub_tools,
        Vec::new(),
        spawner.workspace_root,
        child_model,
        spawner.snapshot,
        spawner.config,
        spawner.auth,
        spawner.session_start_hash,
        spawner.config_dir,
        None,
    );

    let loop_config = AgentLoopConfig {
        session_id: child_session_id,
        system_prompt: agent_def.system_prompt.clone(),
        thinking_level: child_thinking_level,
        event_tx: child_ctx.event_tx(),
        cancel: config.cancel_token.clone(),
        // Subagents run in isolation — they don't process main-session
        // user messages, so the steering signal never fires.
        steer_signal: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    // 8. Run the inner loop.
    let result = tidev_agent::run_agent_loop(&child_ctx, loop_config).await;

    // 9. Collect the final assistant message from the child buffer.
    let final_output = {
        let buf = child_buffer.read().await;
        buf.load()
            .iter()
            .rev()
            .find(|m| m.role == tidev_llm::message::MessageRole::Assistant)
            .cloned()
    };

    // 10. Build the protocol result separately from the child-session
    // association. The parent emits ToolCompleted for the result, while the
    // association remains host-owned application data.
    let final_result = match result {
        Ok(()) => match final_output {
            Some(msg) if !msg.content.is_empty() => ToolExecutionResult::new(msg.content),
            _ => ToolExecutionResult::new("(Subagent completed without text output)".to_string()),
        },
        Err(e) => ToolExecutionResult::new(format!("Subagent failed: {e}")),
    };
    Ok((final_result, child_session_id))
}

fn build_agent_def(agent_type: AgentType) -> AgentDefinition {
    AgentDefinition {
        display_name: agent_type.display_name().to_string(),
        description: agent_type.description().to_string(),
        system_prompt: subagent_task_description(agent_type).to_string(),
        allowed_tools: agent_type
            .default_tool_restrictions()
            .map(|tools| tools.iter().map(|tool| (*tool).to_string()).collect()),
        temperature: None,
        read_only: agent_type.is_read_only(),
    }
}

fn subagent_task_description(agent_type: AgentType) -> &'static str {
    match agent_type {
        AgentType::General => "Handle the assigned task.",
        AgentType::Explorer => "Locate relevant code and report concise, evidence-based findings.",
        AgentType::Librarian => "Research relevant documentation and summarize reliable findings.",
        AgentType::Oracle => "Analyze the problem and provide a clear technical recommendation.",
        AgentType::Fixer => "Implement the requested change and report the result.",
    }
}

fn filter_subagent_tools(
    parent_tools: &[ToolDefinition],
    agent_type: AgentType,
    mode: Mode,
) -> Result<Vec<ToolDefinition>> {
    let allowed = agent_type.default_tool_restrictions();
    let read_only = agent_type.is_read_only();

    let filtered: Vec<ToolDefinition> = parent_tools
        .iter()
        .filter(|def| {
            let name = &def.name;
            let canonical =
                tidev_utils::tool_name::canonical_tool_name(name).unwrap_or(name.as_str());

            // Plan mode or read-only agent: only read tools.
            if mode == Mode::Plan || read_only {
                return is_read_tool(canonical);
            }

            // Agent type restrictions.
            match allowed {
                Some(list) => list.contains(&canonical),
                None => true,
            }
        })
        .filter(|def| {
            let name = &def.name;
            let canonical =
                tidev_utils::tool_name::canonical_tool_name(name).unwrap_or(name.as_str());
            // Extra safety: never include write tools for read-only agents.
            !(read_only && is_write_tool(canonical))
        })
        // Never include the task tool — subagents must not spawn further subagents.
        .filter(|def| {
            let canonical =
                tidev_utils::tool_name::canonical_tool_name(&def.name).unwrap_or(&def.name);
            canonical != "task"
        })
        .cloned()
        .collect();
    Ok(filtered)
}

fn is_read_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "glob"
            | "grep"
            | "websearch"
            | "webfetch"
            | "question"
            | "mcp_list"
            | "mcp_search"
            | "mcp_call"
    )
}

fn is_write_tool(name: &str) -> bool {
    matches!(
        name,
        "write" | "edit" | "apply_patch" | "shell" | "todowrite"
    )
}

#[cfg(test)]
mod child_session_app_data_tests {
    use super::*;

    #[test]
    fn finds_child_session_from_matching_assistant_tool_call() {
        let tool_call = ToolCall {
            id: "call-1".to_string(),
            name: "task".to_string(),
            arguments: "{}".to_string(),
            thought_signature: None,
        };
        let mut assistant = Message::new(MessageRole::Assistant, "");
        assistant.tool_calls.push(tool_call);
        let child_session_id = Uuid::new_v4();
        let mut buffer = CoreMessageBuffer::empty();
        buffer.append_with_app_data(
            assistant,
            MessageAppData {
                child_session_id: Some(child_session_id),
                ..MessageAppData::default()
            },
        );

        assert_eq!(
            child_session_id_for_tool_call(&buffer, "call-1"),
            Some(child_session_id)
        );
        assert_eq!(child_session_id_for_tool_call(&buffer, "missing"), None);
    }
}

#[cfg(test)]
mod full_tool_output_semantics_tests {
    use super::*;

    fn tool_call(name: &str) -> ToolCall {
        ToolCall {
            id: format!("call-{name}"),
            name: name.to_string(),
            arguments: "{}".to_string(),
            thought_signature: None,
        }
    }

    #[test]
    fn only_task_results_receive_full_output_marker() {
        let mut task_result = ToolExecutionResult::new("complete output");
        let mut regular_result = ToolExecutionResult::new("previewable output");

        mark_full_tool_result(&tool_call("task"), &mut task_result);
        mark_full_tool_result(&tool_call("shell"), &mut regular_result);

        assert!(task_result.metadata.preserve_full_output);
        assert!(!regular_result.metadata.preserve_full_output);
    }

    #[test]
    fn test_truncate_and_archive_tool_output() {
        let short = "short output";
        assert!(!should_truncate_tool_output(short));

        let many_lines: String = (1..=300).map(|i| format!("line {i}\n")).collect();
        assert!(should_truncate_tool_output(&many_lines));
        let truncated = truncate_and_archive_tool_output("out-test1234", &many_lines);
        assert!(truncated.contains("line 1"));
        assert!(truncated.contains("line 150"));
        assert!(truncated.contains("... [skipped 120 lines] ..."));
        assert!(truncated.contains("line 300"));
        assert!(truncated.contains("tidev tool-output out-test1234"));
    }
}

pub(crate) fn should_truncate_tool_output(output: &str) -> bool {
    output.len() > 30_000 || output.lines().count() > 250
}

pub(crate) fn truncate_and_archive_tool_output(output_id: &str, raw_output: &str) -> String {
    let total_bytes = raw_output.len();
    let total_lines = raw_output.lines().count();

    let (shown_text, shown_lines) = if total_lines > 250 {
        let lines: Vec<&str> = raw_output.lines().collect();
        let head_count = 150.min(lines.len());
        let tail_count = 30.min(lines.len().saturating_sub(head_count));
        let head = lines[..head_count].join("\n");
        let tail = if tail_count > 0 {
            format!(
                "\n\n... [skipped {} lines] ...\n\n{}",
                lines.len() - head_count - tail_count,
                lines[lines.len() - tail_count..].join("\n")
            )
        } else {
            String::new()
        };
        (format!("{head}{tail}"), head_count + tail_count)
    } else {
        // Line count is small, but byte size is large (> 30KB)
        let mut head_end = 20_000.min(total_bytes);
        while head_end > 0 && !raw_output.is_char_boundary(head_end) {
            head_end -= 1;
        }
        let head = &raw_output[..head_end];
        let mut tail_start = total_bytes.saturating_sub(5_000);
        while tail_start < total_bytes && !raw_output.is_char_boundary(tail_start) {
            tail_start += 1;
        }
        let tail = &raw_output[tail_start..];
        let text = format!(
            "{head}\n\n... [skipped {} bytes] ...\n\n{tail}",
            total_bytes - head_end - (total_bytes - tail_start)
        );
        let lines_in_text = text.lines().count();
        (text, lines_in_text)
    };

    let shown_kb = (shown_text.len() as f64 / 1024.0).round() as usize;
    let total_kb = (total_bytes as f64 / 1024.0).round() as usize;

    format!(
        "{shown_text}\n\n[Output truncated: showing {shown_lines} of {total_lines} lines ({shown_kb}KB of {total_kb}KB).\n\
        Full output saved with ID: {output_id}\n\
        To inspect the full output, run: tidev tool-output {output_id} | <filter_command>\n\
        Example: tidev tool-output {output_id} | grep -E 'error|failed|warn' -C 3]"
    )
}
