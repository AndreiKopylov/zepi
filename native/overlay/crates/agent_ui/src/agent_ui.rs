pub mod agent_connection_store;
mod agent_diff;
mod agent_panel;
mod completion_provider;
mod config_options;
pub(crate) mod conversation_view;
mod diagnostics;
mod zepi_reference;
mod zepi_pi_ui;
mod zepi_verification;
mod zepi_queue;
mod zepi_task_windows;
pub mod zepi_task;
mod zepi_session_store;
pub mod zepi_theme;
pub mod draft_prompt_store;
mod entry_view_state;
mod external_source_prompt;
mod inline_assistant;
mod mention_set;
mod message_editor;
mod mode_selector;
mod model_search;
mod model_selector;
mod model_selector_popover;
mod profile_selector;
pub mod terminal_thread_metadata_store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod thread_import;

/// Branding for the bundled pi agent: show "pi" with the pi logo, not the id/sparkle.
pub(crate) fn zepi_pi_label(id: &str) -> Option<gpui::SharedString> {
    (id == "zepi-pi").then(|| gpui::SharedString::from("pi"))
}
pub(crate) fn zepi_pi_icon(id: &str) -> Option<gpui::SharedString> {
    if id != "zepi-pi" { return None; }
    // On-disk copy next to the exe (icons/pi.svg); the UI reads external svg from disk.
    let exe = std::env::current_exe().ok()?;
    Some(gpui::SharedString::from(exe.parent()?.join("icons").join("pi.svg").to_string_lossy().into_owned()))
}
pub mod thread_metadata_store;
pub mod thread_worktree_archive;

pub mod threads_archive_view;
mod ui;
mod unicode_confusables;

use std::rc::Rc;
use std::sync::Arc;

use ::ui::IconName;
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::{AgentProfileId, AgentSettings};
use anyhow::Context as _;
use command_palette_hooks::CommandPaletteFilter;
use editor::{Editor, scroll::Autoscroll};
use fs::Fs;
use gpui::{
    Action, App, Context, Entity, ImageSource, Resource, SharedString, SharedUri, TaskExt, Window,
    actions,
};
use language::{
    LanguageRegistry,
};
use project::{AgentId, Project, ProjectPath};
use prompt_store::{self, PromptBuilder};
use rope::Point;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{Settings as _, SidebarSide};
use std::any::TypeId;
use std::path::{Path, PathBuf};
use util::{
    paths::SanitizedPath,
    rel_path::{RelPath, RelPathBuf},
};
use workspace::Workspace;

pub use crate::agent_connection_store::{ActiveAcpConnection, AgentConnectionStore};
pub use crate::agent_panel::{
    AgentPanel, AgentPanelEvent, AgentPanelTerminalInfo, TerminalId, ThreadTitleRegenerationResult,
};
pub use crate::inline_assistant::InlineAssistant;
pub use crate::message_editor::MessageEditorEvent;
pub use crate::thread_metadata_store::ThreadId;
pub use agent_diff::{AgentDiffPane, AgentDiffToolbar};
pub use conversation_view::open_markdown_in_workspace;
pub use conversation_view::{ConversationView, StateChange};
pub use external_source_prompt::ExternalSourcePrompt;
pub(crate) use mode_selector::ModeSelector;
pub(crate) use model_selector::ModelSelector;
pub(crate) use model_selector_popover::ModelSelectorPopover;
pub use thread_import::{
    AcpThreadImportOnboarding, CrossChannelImportOnboarding, ThreadImportModal,
    channels_with_threads, import_threads_from_other_channels,
};
pub use zed_actions::agent::CycleFavoriteModels;
pub use zed_actions::{CreateWorktree, NewWorktreeBranchTarget, SwitchWorktree};

pub(crate) fn resolve_agent_image(
    dest_url: &str,
    worktree_roots: &[PathBuf],
) -> Option<ImageSource> {
    if dest_url.starts_with("http://") || dest_url.starts_with("https://") {
        return Some(ImageSource::Resource(Resource::Uri(SharedUri::from(
            dest_url.to_string(),
        ))));
    }

    let path = Path::new(dest_url);
    if path.is_absolute() && path.exists() {
        return Some(ImageSource::Resource(Resource::Path(Arc::from(path))));
    }

    for root in worktree_roots {
        let absolute_path = root.join(dest_url);
        if absolute_path.exists() {
            return Some(ImageSource::Resource(Resource::Path(Arc::from(
                absolute_path.as_path(),
            ))));
        }
    }

    None
}

pub(crate) fn project_path_for_file_link(
    project: &Project,
    path: &Path,
    cx: &App,
) -> Option<ProjectPath> {
    let path_style = project.path_style(cx);
    let validate_path = |project_path: ProjectPath, relative_path: &str| {
        if project.get_open_buffer(&project_path, cx).is_none()
            && !project.entry_for_path(&project_path, cx)?.is_file()
        {
            return None;
        }
        let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
        let worktree = worktree.read(cx);
        let mut prefix = RelPathBuf::new();
        for component in relative_path.split(path_style.separators_ch()) {
            match component {
                "" | "." => {}
                ".." => {
                    let entry = worktree.entry_for_path(&prefix)?;
                    if !entry.is_dir() || entry.canonical_path.is_some() || !prefix.pop() {
                        return None;
                    }
                }
                component => prefix.push_component(component).ok()?,
            }
        }
        Some(project_path)
    };
    let path = SanitizedPath::new(path).as_path();
    if path_style.is_absolute(path) {
        let project_path = project.project_path_for_absolute_path(path, cx)?;
        let worktree = project.worktree_for_id(project_path.worktree_id, cx)?;
        let root = worktree.read(cx).abs_path();
        let root_length = root
            .to_str()?
            .trim_end_matches(path_style.separators_ch())
            .len();
        let relative_path = path
            .to_str()?
            .get(root_length..)?
            .trim_start_matches(path_style.separators_ch());
        validate_path(project_path, relative_path)
    } else {
        project.visible_worktrees(cx).find_map(|worktree| {
            let worktree = worktree.read(cx);
            [
                path.strip_prefix(worktree.root_name().as_std_path()).ok(),
                Some(path),
            ]
            .into_iter()
            .flatten()
            .find_map(|relative_path| {
                let path = RelPath::new(relative_path, path_style).ok()?.into_arc();
                validate_path(
                    ProjectPath {
                        worktree_id: worktree.id(),
                        path,
                    },
                    relative_path.to_str()?,
                )
            })
        })
    }
}

/// Opens `abs_path` in the workspace, moving the cursor to `point` when one
/// is given. Paths outside every worktree are only opened when a file exists
/// there, so broken agent links don't create empty buffers.
pub(crate) fn open_abs_path_at_point(
    workspace: &mut Workspace,
    abs_path: PathBuf,
    point: Option<Point>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project_path = workspace.project().read_with(cx, |project, cx| {
        project_path_for_file_link(project, &abs_path, cx)
    });
    let project = workspace.project().downgrade();
    let workspace = cx.weak_entity();
    window
        .spawn(cx, async move |cx| {
            let task = if let Some(project_path) = project_path {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_path(project_path, None, true, window, cx)
                    })
                    .ok()
            } else {
                let path = abs_path
                    .to_str()
                    .context("file link path is not valid UTF-8")?;
                let Ok(task) =
                    project.update(cx, |project, cx| project.resolve_abs_file_link(path, cx))
                else {
                    return Ok(());
                };
                let Some(resolved_path) = task
                    .await
                    .with_context(|| format!("resolving agent file link {abs_path:?}"))?
                else {
                    log::warn!(
                        "Could not resolve agent file link to {abs_path:?}: no matching file"
                    );
                    return Ok(());
                };
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_resolved_path(resolved_path, window, cx)
                    })
                    .ok()
            };
            let Some(task) = task else {
                return Ok(());
            };
            let item = task.await?;
            let Some(point) = point else {
                return Ok(());
            };
            let Some(editor) = item.downcast::<Editor>() else {
                return Ok(());
            };
            editor
                .update_in(cx, |editor, window, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        let point = buffer
                            .read(cx)
                            .snapshot()
                            .point_from_external_input(point.row, point.column);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                        editor.request_autoscroll(Autoscroll::center(), cx);
                    }
                })
                .ok();
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

pub const DEFAULT_THREAD_TITLE: &str = "New Agent Thread";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentThreadSource {
    AgentPanel,
    GitPanel,
    Sidebar,
}

impl AgentThreadSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AgentPanel => "agent_panel",
            Self::GitPanel => "git_panel",
            Self::Sidebar => "sidebar",
        }
    }
}

pub(crate) fn agent_sidebar_side(cx: &App) -> &'static str {
    match AgentSettings::get_global(cx).sidebar_side() {
        SidebarSide::Left => "left",
        SidebarSide::Right => "right",
    }
}

actions!(
    agent,
    [
        /// Toggles the menu to create new agent threads.
        ToggleNewThreadMenu,
        /// Toggles the options menu for agent settings and preferences.
        ToggleOptionsMenu,
        /// Shows or hides the chat minimap.
        ToggleChatMinimap,
        /// Toggles the profile or mode selector for switching between agent profiles.
        ToggleProfileSelector,
        /// Cycles through available session modes.
        CycleModeSelector,
        /// Expands the message editor to full size.
        ExpandMessageEditor,
        /// Archives the currently selected thread.
        ArchiveSelectedThread,
        /// Removes the currently selected thread.
        RemoveSelectedThread,
        /// Renames the currently selected thread.
        RenameSelectedThread,
        /// Starts a chat conversation with follow-up enabled.
        ChatWithFollow,
        /// Cycles to the next inline assist suggestion.
        CycleNextInlineAssist,
        /// Cycles to the previous inline assist suggestion.
        CyclePreviousInlineAssist,
        /// Opens the active thread as a markdown file.
        OpenActiveThreadAsMarkdown,
        /// Opens the agent diff view to review changes.
        OpenAgentDiff,
        /// Copies the current thread to the clipboard as JSON for debugging.
        CopyThreadToClipboard,
        /// Loads a thread from the clipboard JSON for debugging.
        LoadThreadFromClipboard,
        /// Reruns the rules-to-skills migration.
        RerunRulesToSkillsMigration,
        /// Keeps the current suggestion or change.
        Keep,
        /// Rejects the current suggestion or change.
        Reject,
        /// Rejects all suggestions or changes.
        RejectAll,
        /// Undoes the most recent reject operation, restoring the rejected changes.
        UndoLastReject,
        /// Keeps all suggestions or changes.
        KeepAll,
        /// Allow this operation only this time.
        AllowOnce,
        /// Allow this operation and remember the choice.
        AllowAlways,
        /// Reject this operation only this time.
        RejectOnce,
        /// Follows the agent's suggestions.
        Follow,
        /// Re-enables the fast mode warning for every provider and model.
        ResetFastModeWarnings,
        /// Opens the "Add Context" menu in the message editor.
        OpenAddContextMenu,
        /// Interrupts the current generation and sends the message immediately.
        SendImmediately,
        /// Sends the next queued message immediately.
        SendNextQueuedMessage,
        /// Removes the first message from the queue (the next one to be sent).
        RemoveFirstQueuedMessage,
        /// Edits the first message in the queue (the next one to be sent).
        EditFirstQueuedMessage,
        /// Toggles steering for the first queued message: when on, it interrupts
        /// the agent at its next step instead of waiting for it to finish.
        ToggleSteerFirstQueuedMessage,
        /// Clears all messages from the queue.
        ClearMessageQueue,
        /// Opens the permission granularity dropdown for the current tool call.
        OpenPermissionDropdown,
        /// Toggles thinking mode for models that support extended thinking.
        ToggleThinkingMode,
        /// Cycles through available thinking effort levels for the current model.
        CycleThinkingEffort,
        /// Toggles the thinking effort selector menu open or closed.
        ToggleThinkingEffortMenu,
        /// Toggles fast mode for models that support it.
        ToggleFastMode,
        /// Switches between Fast and Ultrafast when faster responses are enabled.
        CycleResponseSpeed,
        /// Resets a thread-only thread to your default profile, model, and model options.
        ResetThreadToDefaults,
        /// Saves a thread-only thread's profile, model, and model options as your defaults.
        SaveThreadAsDefaults,
        /// Scroll the output by one page up.
        ScrollOutputPageUp,
        /// Scroll the output by one page down.
        ScrollOutputPageDown,
        /// Scroll the output up by three lines.
        ScrollOutputLineUp,
        /// Scroll the output down by three lines.
        ScrollOutputLineDown,
        /// Scroll the output to the top.
        ScrollOutputToTop,
        /// Scroll the output to the bottom.
        ScrollOutputToBottom,
        /// Scroll the output to the previous user message.
        ScrollOutputToPreviousMessage,
        /// Scroll the output to the next user message.
        ScrollOutputToNextMessage,
        /// Toggles in-thread search over the current agent thread's contents.
        ToggleSearch,
        /// Import agent threads from other Zed release channels (e.g. Preview, Nightly).
        ImportThreadsFromOtherChannels,
        /// Starts a new terminal thread.
        NewTerminalThread,
    ]
);

actions!(
    dev,
    [
        /// Shows metadata for the currently active thread.
        ShowThreadMetadata,
        /// Shows metadata for all threads in the sidebar.
        ShowAllSidebarThreadMetadata,
    ]
);

/// Action to authorize a tool call with a specific permission option.
/// This is used by the permission granularity dropdown to authorize tool calls.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct AuthorizeToolCall {
    /// The tool call ID to authorize.
    pub tool_call_id: String,
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub request_id: Option<acp_thread::PermissionRequestId>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// The permission option ID to use.
    pub option_id: String,
    /// The kind of permission option (serialized as string).
    pub option_kind: String,
}

/// Action to select a permission granularity option from the dropdown.
/// This updates the selected granularity without triggering authorization.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct SelectPermissionGranularity {
    /// The tool call ID for which to select the granularity.
    pub tool_call_id: String,
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub request_id: Option<acp_thread::PermissionRequestId>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// The index of the selected granularity option.
    pub index: usize,
}

/// Action to toggle a command pattern checkbox in the permission dropdown.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ToggleCommandPattern {
    /// The tool call ID for which to toggle the pattern.
    pub tool_call_id: String,
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub request_id: Option<acp_thread::PermissionRequestId>,
    #[serde(default)]
    pub session_id: Option<String>,
    /// The index of the command pattern to toggle.
    pub pattern_index: usize,
}

/// Creates a new conversation thread, optionally based on an existing thread.
#[derive(Default, Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewThread;

/// Creates a new external agent conversation thread.
#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewExternalAgentThread {
    /// The agent id to use for the conversation.
    #[serde(deserialize_with = "deserialize_external_agent_id")]
    agent: AgentId,
}

fn deserialize_external_agent_id<'de, D>(deserializer: D) -> Result<AgentId, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AgentIdOrLegacyAgent {
        LegacyAgent(Agent),
        AgentId(AgentId),
    }

    match AgentIdOrLegacyAgent::deserialize(deserializer)? {
        AgentIdOrLegacyAgent::AgentId(agent_id) => Ok(agent_id),
        AgentIdOrLegacyAgent::LegacyAgent(Agent::Custom { id }) => Ok(id),
        AgentIdOrLegacyAgent::LegacyAgent(Agent::NativeAgent) => Ok(Agent::NativeAgent.id()),
        #[cfg(any(test, feature = "test-support"))]
        AgentIdOrLegacyAgent::LegacyAgent(Agent::Stub) => Ok(Agent::Stub.id()),
    }
}

#[derive(Clone, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct NewNativeAgentThreadFromSummary {
    from_session_id: acp_v2::SessionId,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Agent {
    #[default]
    #[serde(alias = "NativeAgent", alias = "TextThread")]
    NativeAgent,
    #[serde(alias = "Custom")]
    Custom {
        #[serde(rename = "name")]
        id: AgentId,
    },
    #[cfg(any(test, feature = "test-support"))]
    Stub,
}

impl From<AgentId> for Agent {
    fn from(id: AgentId) -> Self {
        if id.as_ref() == agent::ZED_AGENT_ID.as_ref() {
            return Self::NativeAgent;
        }
        #[cfg(any(test, feature = "test-support"))]
        if id.as_ref() == "stub" {
            return Self::Stub;
        }
        Self::Custom { id }
    }
}

impl Agent {
    pub fn id(&self) -> AgentId {
        match self {
            Self::NativeAgent => agent::ZED_AGENT_ID.clone(),
            Self::Custom { id } => id.clone(),
            #[cfg(any(test, feature = "test-support"))]
            Self::Stub => "stub".into(),
        }
    }

    pub fn is_native(&self) -> bool {
        matches!(self, Self::NativeAgent)
    }

    pub fn label(&self) -> SharedString {
        match self {
            Self::NativeAgent => "Zed Agent".into(),
            Self::Custom { id, .. } => id.0.clone(),
            #[cfg(any(test, feature = "test-support"))]
            Self::Stub => "Stub Agent".into(),
        }
    }

    pub fn icon(&self) -> Option<IconName> {
        match self {
            Self::NativeAgent => None,
            Self::Custom { .. } => Some(IconName::Sparkle),
            #[cfg(any(test, feature = "test-support"))]
            Self::Stub => None,
        }
    }

    pub fn server(
        &self,
        fs: Arc<dyn fs::Fs>,
        thread_store: Entity<agent::ThreadStore>,
    ) -> Rc<dyn agent_servers::AgentServer> {
        match self {
            Self::NativeAgent => Rc::new(agent::NativeAgentServer::new(fs, thread_store)),
            Self::Custom { id: name } => {
                Rc::new(agent_servers::CustomAgentServer::new(name.clone()))
            }
            #[cfg(any(test, feature = "test-support"))]
            Self::Stub => Rc::new(crate::test_support::StubAgentServer::default_response()),
        }
    }
}

/// Content to initialize new external agent with.
pub enum AgentInitialContent {
    ThreadSummary {
        session_id: acp_v2::SessionId,
        title: Option<SharedString>,
    },
    ContentBlock {
        blocks: Vec<acp_v2::ContentBlock>,
        auto_submit: bool,
    },
    FromExternalSource(ExternalSourcePrompt),
}

impl From<ExternalSourcePrompt> for AgentInitialContent {
    fn from(prompt: ExternalSourcePrompt) -> Self {
        Self::FromExternalSource(prompt)
    }
}

/// Opens the profile management interface for configuring agent tools and settings.
#[derive(PartialEq, Clone, Default, Debug, Deserialize, JsonSchema, Action)]
#[action(namespace = agent)]
#[serde(deny_unknown_fields)]
pub struct ManageProfiles {
    #[serde(default)]
    pub customize_tools: Option<AgentProfileId>,
}

impl ManageProfiles {
    pub fn customize_tools(profile_id: AgentProfileId) -> Self {
        Self {
            customize_tools: Some(profile_id),
        }
    }
}

pub(crate) fn humanize_token_count(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1000..=9999 => {
            let thousands = count / 1000;
            let hundreds = (count % 1000 + 50) / 100;
            if hundreds == 0 {
                format!("{}k", thousands)
            } else if hundreds == 10 {
                format!("{}k", thousands + 1)
            } else {
                format!("{}.{}k", thousands, hundreds)
            }
        }
        10_000..=999_999 => format!("{}k", (count + 500) / 1000),
        1_000_000..=9_999_999 => {
            let millions = count / 1_000_000;
            let hundred_thousands = (count % 1_000_000 + 50_000) / 100_000;
            if hundred_thousands == 0 {
                format!("{}M", millions)
            } else if hundred_thousands == 10 {
                format!("{}M", millions + 1)
            } else {
                format!("{}.{}M", millions, hundred_thousands)
            }
        }
        10_000_000.. => format!("{}M", (count + 500_000) / 1_000_000),
    }
}

/// Initializes the shared ACP workbench and history used by Zepi.
pub fn init(
    _fs: Arc<dyn Fs>,
    _prompt_builder: Arc<PromptBuilder>,
    _language_registry: Arc<LanguageRegistry>,
    _is_new_install: bool,
    _is_eval: bool,
    cx: &mut App,
) {
    zepi_session_store::init(cx);
    agent::ThreadStore::init_global(cx);
    prompt_store::init(cx);
    agent_panel::init(cx);
    thread_metadata_store::init(cx);
    draft_prompt_store::prune_empty_pi_drafts_on_load(cx);
    terminal_thread_metadata_store::init(cx);
    update_command_palette_filter(cx);
}

fn update_command_palette_filter(cx: &mut App) {
    CommandPaletteFilter::update_global(cx, |filter, _| {
        use editor::actions::{
            AcceptEditPrediction, AcceptNextLineEditPrediction, AcceptNextWordEditPrediction,
            NextEditPrediction, PreviousEditPrediction, ShowEditPrediction, ToggleEditPrediction,
        };
        let edit_prediction_actions = [
            TypeId::of::<AcceptEditPrediction>(),
            TypeId::of::<AcceptNextWordEditPrediction>(),
            TypeId::of::<AcceptNextLineEditPrediction>(),
            TypeId::of::<ShowEditPrediction>(),
            TypeId::of::<NextEditPrediction>(),
            TypeId::of::<PreviousEditPrediction>(),
            TypeId::of::<ToggleEditPrediction>(),
        ];

        let manage_skills_action = [TypeId::of::<zed_actions::assistant::ManageSkills>()];
        let skill_creator_actions = [
            TypeId::of::<zed_actions::assistant::OpenSkillCreator>(),
            TypeId::of::<zed_actions::assistant::CreateSkillFromUrl>(),
        ];

        for namespace in ["copilot", "edit_prediction", "zed_predict_onboarding"] {
            filter.hide_namespace(namespace);
        }
        filter.hide_action_types(&edit_prediction_actions);
        filter.hide_action_types(&manage_skills_action);
        filter.hide_action_types(&skill_creator_actions);
        filter.hide_action_types(&[
            TypeId::of::<zed_actions::assistant::OpenGlobalAgentsMdRules>(),
            TypeId::of::<zed_actions::assistant::OpenProjectAgentsMdRules>(),
            TypeId::of::<git::GenerateCommitMessage>(),
            TypeId::of::<NewTerminalThread>(),
            TypeId::of::<NewExternalAgentThread>(),
            TypeId::of::<NewNativeAgentThreadFromSummary>(),
            TypeId::of::<Keep>(),
            TypeId::of::<KeepAll>(),
            TypeId::of::<Reject>(),
            TypeId::of::<RejectAll>(),
            TypeId::of::<UndoLastReject>(),
            TypeId::of::<zed_actions::OpenZedPredictOnboarding>(),
        ]);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_settings::{AgentProfileId, AgentSettings};
    use command_palette_hooks::CommandPaletteFilter;
    use editor::actions::AcceptEditPrediction;
    use feature_flags::FeatureFlagAppExt as _;
    use gpui::{BorrowAppContext, TestAppContext, px};
    use language::language_settings::{AllLanguageSettings, EditPredictionProvider};
    use project::DisableAiSettings;
    use settings::{
        DockPosition, NotifyWhenAgentWaiting, PlaySoundWhenAgentDone, Settings, SettingsStore,
    };

    #[gpui::test]
    fn test_removed_saved_hosted_default_and_background_model_recovery(cx: &mut TestAppContext) {
        use language_model::{
            LanguageModelProvider, LanguageModelProviderName,
            fake_provider::FakeLanguageModelProvider,
        };

        let hosted = Arc::new(FakeLanguageModelProvider::new(
            language_model::ZED_CLOUD_PROVIDER_ID,
            language_model::ZED_CLOUD_PROVIDER_NAME,
        ));
        let claude = hosted.update_model("fake", |model| {
            model.id = LanguageModelId("claude-opus-4-6".into());
            model.name = "Claude Opus 4.6".to_string().into();
        });
        let personal = Arc::new(FakeLanguageModelProvider::new(
            LanguageModelProviderId("personal".into()),
            LanguageModelProviderName("Personal API key".into()),
        ));
        let personal_model = personal.model("personal-model");
        let selection = |provider: &str, model: &str| LanguageModelSelection {
            provider: provider.to_string().into(),
            model: model.to_string(),
            enable_thinking: false,
            effort: None,
            speed: None,
        };
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            AgentSettings::register(cx);
            language_model::init(cx);
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(hosted.clone(), cx);
                registry.register_provider(personal.clone(), cx);
            });
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let agent = settings.agent.get_or_insert_default();
                    agent.default_model = Some(selection("zed.dev", "claude-opus-4-6"));
                });
            });
            init_language_model_settings(cx);
            let registry = LanguageModelRegistry::read_global(cx);
            assert_eq!(registry.default_model().unwrap().id(), claude.id());
            assert_eq!(registry.default_fast_model(cx).unwrap().id(), claude.id());
            assert_eq!(registry.commit_message_model(cx).unwrap().id(), claude.id());
        });
        cx.run_until_parked();

        let luna_only = Arc::new(FakeLanguageModelProvider::new(
            language_model::ZED_CLOUD_PROVIDER_ID,
            language_model::ZED_CLOUD_PROVIDER_NAME,
        ));
        let luna = luna_only.update_model("fake", |model| {
            model.id = LanguageModelId("gpt-6-luna".into());
            model.name = "GPT-6 Luna".to_string().into();
        });
        cx.update(|cx| {
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(luna_only.clone(), cx);
            });
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let registry = LanguageModelRegistry::read_global(cx);
            assert!(luna_only.default_fast_model(cx).is_some());
            assert!(registry.default_model().is_none());
            assert!(registry.default_fast_model(cx).is_none());
            assert!(registry.commit_message_model(cx).is_none());
            assert!(registry.thread_summary_model(cx).is_none());
            assert!(registry.inline_assistant_model().is_none());
            assert_eq!(
                AgentSettings::get_global(cx)
                    .default_model
                    .as_ref()
                    .unwrap()
                    .model,
                "claude-opus-4-6",
                "catalog updates must not rewrite saved preferences"
            );
            assert!(registry.provider_for_model(&personal_model).is_ok());
        });

        // Explicitly changing the saved default restores background selection.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let agent = settings.agent.get_or_insert_default();
                    agent.default_model = Some(selection("zed.dev", "gpt-6-luna"));
                    agent.commit_message_model = Some(selection("zed.dev", "claude-opus-4-6"));
                });
            });
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let registry = LanguageModelRegistry::read_global(cx);
            assert_eq!(registry.default_model().unwrap().id(), luna.id());
            assert_eq!(registry.default_fast_model(cx).unwrap().id(), luna.id());
            assert_eq!(registry.commit_message_model(cx).unwrap().id(), luna.id());
            assert_eq!(registry.thread_summary_model(cx).unwrap().id(), luna.id());
        });

        // A personal default and explicit background override remain independent.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let agent = settings.agent.get_or_insert_default();
                    agent.default_model = Some(selection("personal", "personal-model"));
                    agent.commit_message_model = Some(selection("personal", "personal-model"));
                });
            });
            LanguageModelRegistry::global(cx).update(cx, |registry, cx| {
                registry.register_provider(luna_only, cx);
            });
        });
        cx.run_until_parked();
        cx.read(|cx| {
            let registry = LanguageModelRegistry::read_global(cx);
            assert_eq!(
                registry.default_model().unwrap().provider_id(),
                personal.id()
            );
            assert_eq!(
                registry.commit_message_model(cx).unwrap().provider_id(),
                personal.id()
            );
        });
    }

    #[gpui::test]
    fn test_agent_command_palette_visibility(cx: &mut TestAppContext) {
        // Init settings
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            command_palette_hooks::init(cx);
            AgentSettings::register(cx);
            DisableAiSettings::register(cx);
            AllLanguageSettings::register(cx);
        });

        let agent_settings = AgentSettings {
            enabled: true,
            button: true,
            dock: DockPosition::Right,
            flexible: true,
            default_width: px(300.),
            default_height: px(600.),
            max_content_width: Some(px(850.)),
            default_model: None,
            subagent_model: None,
            inline_assistant_model: None,
            inline_assistant_use_streaming_tools: false,
            commit_message_model: None,
            commit_message_include_project_rules: true,
            commit_message_instructions: None,
            thread_summary_model: None,
            compaction_model: None,
            inline_alternatives: vec![],
            favorite_models: vec![],
            default_profile: AgentProfileId::default(),
            profiles: Default::default(),
            notify_when_agent_waiting: NotifyWhenAgentWaiting::default(),
            play_sound_when_agent_done: PlaySoundWhenAgentDone::Never,
            prevent_idle_sleep: true,
            single_file_review: false,
            model_parameters: vec![],
            auto_compact: agent_settings::AutoCompactSettings {
                enabled: false,
                threshold: agent_settings::AutoCompactThreshold::DEFAULT,
            },
            enable_feedback: false,
            expand_edit_card: true,
            expand_terminal_card: true,
            terminal_init_command: None,
            cancel_generation_on_terminal_stop: true,
            use_modifier_to_send: true,
            message_editor_min_lines: 1,
            tool_permissions: Default::default(),
            sandbox_permissions: Default::default(),
            show_turn_stats: false,
            show_merge_conflict_indicator: true,
            auto_generate_thread_titles: true,
            max_idle_retained_threads: 5,
            threads_sidebar: agent_settings::ThreadsSidebarSettings {
                auto_open: true,
                default_width: px(300.),
                position: settings::SidebarDockPosition::Left,
            },
            thinking_display: Default::default(),
        };

        cx.update(|cx| {
            AgentSettings::override_global(agent_settings.clone(), cx);
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: false }, cx);

            // Initial update
            update_command_palette_filter(cx);
        });

        // Assert visible
        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                !filter.is_hidden(&NewThread),
                "NewThread should be visible by default"
            );
            assert!(
                filter.is_hidden(&NewTerminalThread),
                "NewTerminalThread is hidden: zepi runs one pi thread per panel"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenSkillCreator),
                "OpenSkillCreator is hidden: skills come from pi"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::CreateSkillFromUrl),
                "CreateSkillFromUrl is hidden: skills come from pi"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenGlobalAgentsMdRules),
                "OpenGlobalAgentsMdRules is hidden: pi owns its instructions"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenProjectAgentsMdRules),
                "OpenProjectAgentsMdRules is hidden: pi owns its instructions"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::ManageSkills),
                "ManageSkills should be hidden even when AI is enabled"
            );
        });

        // Disable agent
        cx.update(|cx| {
            let mut new_settings = agent_settings.clone();
            new_settings.enabled = false;
            AgentSettings::override_global(new_settings, cx);

            // Trigger update
            update_command_palette_filter(cx);
        });

        // Assert hidden
        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                !filter.is_hidden(&NewThread),
                "NewThread stays visible when AI is disabled: pi is the only agent zepi exposes"
            );
            assert!(
                filter.is_hidden(&NewTerminalThread),
                "NewTerminalThread should be hidden when agent is disabled"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenGlobalAgentsMdRules),
                "OpenGlobalAgentsMdRules should be hidden when agent is disabled"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenProjectAgentsMdRules),
                "OpenProjectAgentsMdRules should be hidden when agent is disabled"
            );
        });

        // Test EditPredictionProvider
        // Enable EditPredictionProvider::Copilot
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.project
                        .all_languages
                        .edit_predictions
                        .get_or_insert(Default::default())
                        .provider = Some(EditPredictionProvider::Copilot);
                });
            });
            update_command_palette_filter(cx);
        });

        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                filter.is_hidden(&AcceptEditPrediction),
                "EditPrediction stays hidden: zepi does not ship edit predictions"
            );
        });

        // Disable EditPredictionProvider (None)
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |s| {
                    s.project
                        .all_languages
                        .edit_predictions
                        .get_or_insert(Default::default())
                        .provider = Some(EditPredictionProvider::None);
                });
            });
            update_command_palette_filter(cx);
        });

        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                filter.is_hidden(&AcceptEditPrediction),
                "EditPrediction should be hidden when provider is None"
            );
        });

        // Disable AI entirely
        cx.update(|cx| {
            AgentSettings::override_global(agent_settings.clone(), cx);
            DisableAiSettings::override_global(DisableAiSettings { disable_ai: true }, cx);
            update_command_palette_filter(cx);
        });

        cx.update(|cx| {
            let filter = CommandPaletteFilter::try_global(cx).unwrap();
            assert!(
                filter.is_hidden(&zed_actions::assistant::ManageSkills),
                "ManageSkills should be hidden when AI is disabled"
            );
            assert!(
                filter.is_hidden(&zed_actions::assistant::OpenSkillCreator),
                "OpenSkillCreator should be hidden when AI is disabled"
            );
            assert!(
                !filter.is_hidden(&NewThread),
                "NewThread stays visible: pi is the only agent zepi exposes"
            );
        });
    }

    async fn setup_backfill_test(cx: &mut TestAppContext) -> Arc<dyn Fs> {
        let fs = fs::FakeFs::new(cx.background_executor.clone());
        fs.save(
            paths::settings_file().as_path(),
            &"{}".into(),
            Default::default(),
        )
        .await
        .unwrap();

        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let store = SettingsStore::test(cx);
            cx.set_global(store);
            AgentSettings::register(cx);
            DisableAiSettings::register(cx);
            cx.set_staff(true);
        });

        fs
    }

    #[gpui::test]
    fn test_zepi_only_exposes_supported_agent_actions(cx: &mut App) {
        command_palette_hooks::init(cx);
        update_command_palette_filter(cx);
        let filter = CommandPaletteFilter::try_global(cx).unwrap();
        assert!(!filter.is_hidden(&NewThread));
        assert!(filter.is_hidden(&NewTerminalThread));
        assert!(filter.is_hidden(&Keep));
        assert!(filter.is_hidden(&KeepAll));
        assert!(filter.is_hidden(&Reject));
        assert!(filter.is_hidden(&RejectAll));
        assert!(filter.is_hidden(&UndoLastReject));
        assert!(!filter.is_hidden(&RejectOnce));
        assert!(filter.is_hidden(&zed_actions::assistant::OpenSkillCreator));
        assert!(filter.is_hidden(&editor::actions::AcceptEditPrediction));
    }
}
