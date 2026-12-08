//! Layered Action enum definitions.
//!
//! Domain sub-actions are grouped by module; the top-level `Action` provides
//! unified routing.

use std::path::PathBuf;

use uuid::Uuid;

use tidev_core::{GitDiffScope, GitDiffSnapshot, GitError, GitHistoryPage, GitStatusSnapshot};
use tidev_llm::message::MessageAttachment;

/// Panel action identifiers (launcher target).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelAction {
    Agents,
    McpServers,
    Message,
    Model,
    Search,
    Session,
    Settings,
    Skills,
    Instructions,
    Theme,
    Git,
}

// ---------------------------------------------------------------------------
// SessionSummary
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Domain sub-actions
// ---------------------------------------------------------------------------

/// Session management actions.
///
/// Note: variants containing `Result` only derive `Debug`, not `Clone`.
#[derive(Debug)]
pub(crate) enum SessionAction {
    Create,
    Select {
        session_id: Uuid,
        close_overlay: Option<OverlayKind>,
    },
    Rename(Uuid, String),
    Fork(Uuid),
    Undo,
    Redo,
    Compact,
    /// The currently open session was deleted via the session panel; reset
    /// the app to the welcome screen.
    CurrentSessionDeleted,
    /// Cycle thinking level (Shift+Tab / Ctrl+T).
    CycleThinkingLevel,
    /// Reload session list from store (after view mode change).
    Reload,
}

/// Chat/conversation actions.
#[derive(Clone, Debug)]
pub(crate) enum ChatAction {
    SendMessage {
        text: String,
        attachments: Vec<MessageAttachment>,
    },
    /// Replace the composer input with the given text (e.g. `/skill name`).
    SetInput(String),
    ScrollTo(Uuid),
    ScrollDelta(isize),
    /// Expand every thinking block in the current session (one-shot).
    ExpandAllThinking,
    /// Collapse every thinking block in the current session (one-shot).
    CollapseAllThinking,
}

/// Git panel tabs and backend query actions.
#[derive(Debug)]
pub(crate) enum GitAction {
    Refresh,
    SwitchTab(GitTab),
    LoadHistory {
        head: Option<String>,
        skip: usize,
    },
    LoadDiff {
        scope: GitDiffScope,
    },
    Loading {
        request_id: u64,
        query: GitQueryKind,
    },
    StatusReady {
        request_id: u64,
        result: Result<GitStatusSnapshot, GitError>,
    },
    HistoryReady {
        request_id: u64,
        result: Result<GitHistoryPage, GitError>,
    },
    DiffReady {
        request_id: u64,
        result: Result<GitDiffSnapshot, GitError>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitTab {
    Status,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GitQueryKind {
    Status,
    History,
    Diff,
}

/// Overlay (panel/dialog) management.
#[derive(Clone, Debug)]
pub(crate) enum OverlayAction {
    Open(OverlayKind),
    Close(OverlayKind),
}

/// Panel launcher actions.
#[derive(Clone, Debug)]
pub(crate) enum PanelLauncherAction {
    Select(PanelAction),
}

/// Theme management actions.
#[derive(Clone, Debug)]
pub(crate) enum ThemeAction {
    Set(String),
}

/// Search provider panel actions.
#[derive(Clone, Debug)]
pub(crate) enum SearchAction {
    /// Switch to the given provider and persist to config.
    SwitchProvider(String),
    /// Save an API key (or Google CX) to auth store.
    SaveApiKey {
        provider: String,
        key: String,
        is_cx: bool,
    },
}

/// Settings that can be changed from the settings panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingKey {
    NotificationEnabled,
    LoggingEnabled,
    LogLevel,
    SaveRequestBody,
    SaveResponseBody,
    ScrollSpeed,
    AllowSensitiveFileAccess,
    AllowOutsideWorkspaceAccess,
    SubagentEnabled,
    CollapseThinking,
    CollapseDiffs,
    EditMode,
    SendWhileBusy,
    FastMode,
    RightSidebarVisible,
    Language,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SettingValue {
    Bool(bool),
    Number(f32),
    Choice(String),
}

#[derive(Clone, Debug)]
pub(crate) enum SettingsAction {
    Change {
        key: SettingKey,
        value: SettingValue,
    },
}

/// Connect/configure LLM provider actions.
#[derive(Clone, Debug)]
pub(crate) enum ConnectAction {
    /// Save an API key for the given LLM provider.
    SaveApiKey { provider_id: String, key: String },
    /// Start the Codex OAuth browser login flow.
    StartOAuth {
        provider_id: String,
        display_name: String,
    },
    /// Deliver the browser authorization URL to the connect dialog.
    OAuthAuthorizationUrl { url: String },
    /// Deliver successful OAuth completion to the connect dialog.
    OAuthSuccess { display_name: String },
    /// Copy an existing provider API key to the system clipboard.
    CopyApiKey { provider_id: String },
    /// Remove all credentials for a provider (disconnect).
    Disconnect {
        provider_id: String,
        display_name: String,
    },
    /// Prune orphan auth entries whose provider is no longer in config.
    PruneOrphans,
}

/// MCP server management actions.
#[derive(Clone, Debug)]
pub(crate) enum McpAction {
    /// Connect or disconnect a server by name.
    Toggle(String),
    /// Refresh / reconnect a server.
    Refresh(String),
    /// Remove a server entirely (memory + config).
    Remove(String),
    /// Add a new server, or update an existing one.
    /// `original_name` is `Some` when editing and the name hasn't changed,
    /// or `None` when adding a brand new server.
    Upsert {
        name: String,
        config: tidev_config::mcp::McpServerConfig,
        original_name: Option<String>,
    },
}

/// Global instruction file actions.
#[derive(Clone, Debug)]
pub(crate) enum InstructionsAction {
    Reload,
    Edit,
    Delete,
}

// ---------------------------------------------------------------------------
// Tool approval pipeline types
// ---------------------------------------------------------------------------

/// User decision for a workspace boundary violation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum BoundaryDecision {
    /// Allow this one-time access.
    AllowOnce,
    /// Allow and remember in memory until exit.
    AllowUntilExit,
    /// Deny this one-time access.
    DenyOnce,
    /// Deny and remember in memory until exit.
    DenyUntilExit,
}

/// User decision for a sensitive file access violation.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SensitiveFileDecision {
    AllowOnce,
    AllowUntilExit,
    DenyOnce,
    DenyUntilExit,
}

// ---------------------------------------------------------------------------
// OverlayKind
// ---------------------------------------------------------------------------

/// Identifier for every overlay component.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OverlayKind {
    ImageViewer {
        data: Vec<u8>,
        filename: String,
    },
    PanelLauncher,
    QuestionDialog,
    WorkspaceBoundaryDialog,
    SensitiveFileDialog,
    ForkConfirmDialog {
        message_id: Uuid,
        message_count: usize,
    },
    UndoConfirmDialog {
        message_id: Uuid,
        content: String,
    },
    ConnectDialog,
    RenameDialog,
    StartupModelFallbackDialog,
    StartupProviderDialog,
    SessionPanel,
    SettingsPanel,
    ThemePanel,
    ModelPanel,
    AgentsPanel,
    SkillsPanel,
    InstructionsPanel,
    SearchPanel,
    MessagePanel,
    McpServerPanel,
    GitPanel,
}

impl PanelAction {
    pub(crate) fn overlay_kind(self) -> OverlayKind {
        match self {
            Self::Agents => OverlayKind::AgentsPanel,
            Self::McpServers => OverlayKind::McpServerPanel,
            Self::Message => OverlayKind::MessagePanel,
            Self::Model => OverlayKind::ModelPanel,
            Self::Search => OverlayKind::SearchPanel,
            Self::Session => OverlayKind::SessionPanel,
            Self::Settings => OverlayKind::SettingsPanel,
            Self::Skills => OverlayKind::SkillsPanel,
            Self::Instructions => OverlayKind::InstructionsPanel,
            Self::Theme => OverlayKind::ThemePanel,
            Self::Git => OverlayKind::GitPanel,
        }
    }
}

// ---------------------------------------------------------------------------
// Top-level Action
// ---------------------------------------------------------------------------

/// Top-level Action — the universal message type for all component communication.
#[derive(Debug)]
pub(crate) enum Action {
    // ── Lifecycle ──
    Quit,

    // ── Domain ──
    Session(SessionAction),
    Chat(ChatAction),
    Overlay(OverlayAction),
    PanelLauncher(PanelLauncherAction),
    Theme(ThemeAction),
    Search(SearchAction),
    Settings(SettingsAction),
    Connect(ConnectAction),
    Mcp(McpAction),
    Instructions(InstructionsAction),
    Git(GitAction),
    /// Copy the most recent completed assistant message to the clipboard.
    CopyLastAssistant,
    /// Show the localized notice used when an image is pasted for an
    /// image-incompatible model.
    ImageAttachmentUnsupported,
    /// Toggle the right-hand sidebar. `None` means flip current value.
    ToggleRightSidebar(Option<bool>),
    /// Toggle the persisted fast-mode setting for eligible GPT models.
    ToggleFastMode,

    // ── Tool approval pipeline ──
    /// Result from a WorkspaceBoundaryDialog.
    /// `reason` is an optional user-supplied text attached when denying.
    WorkspaceBoundaryResponse {
        path: PathBuf,
        decision: BoundaryDecision,
        reason: Option<String>,
    },
    /// Result from a SensitiveFileDialog.
    /// `reason` is an optional user-supplied text attached when denying.
    SensitiveFileResponse {
        path: PathBuf,
        decision: SensitiveFileDecision,
        reason: Option<String>,
    },
    /// Result from a QuestionDialog.
    /// `None` means the dialog was dismissed (rejected).
    QuestionResponse {
        output: Option<String>,
    },

    // ── Internal ──
    /// Show a one-line status notice at the bottom of the screen.
    Notice(String),
    /// Show a localized command usage notice.
    CommandUsage(&'static str),
    /// Show a localized clipboard error with the system error as payload.
    ClipboardError(String),
    Noop,
    /// The event was consumed by an overlay with no side effect (e.g. a
    /// scroll tick inside a panel that is already at its edge). Unlike
    /// `Noop`, this prevents scroll fall-through to the chat area.
    Consumed,
}
