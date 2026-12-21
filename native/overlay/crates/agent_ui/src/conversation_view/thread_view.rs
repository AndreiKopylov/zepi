use crate::{
    CycleResponseSpeed, DEFAULT_THREAD_TITLE, SelectPermissionGranularity,
    conversation_view::thread_search_bar::{ThreadSearchBar, ThreadSearchBarEvent},
    entry_view_state::{TERMINAL_CONTENT_TOP_PADDING, user_message_is_editable},
    open_abs_path_at_point, project_path_for_file_link,
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use agent_client_protocol::v2::schema as acp_v2;
use std::{cell::RefCell, path::Path};

use acp_thread::{
    Elicitation, ElicitationEntryId, ElicitationStatus, ForegroundActivity, OutputTokensUpdate,
    SandboxAuthorizationDetails, SandboxFallbackAuthorizationDetails, SandboxNotAppliedReason,
    SessionMessageSide, SubmissionId, SubmissionResponse, SubmissionState, ToolCallLocation,
    decode_path_escapes,
};
use agent::{
    SandboxStatusKey, SandboxStatusRefresh, SkillLoadingIssue, SkillLoadingIssueKind,
    SkillLoadingIssuesUpdated, ThreadSandbox, VerifiedSandboxStatus,
};
use agent_settings::UserAgentsMd;
use agent_skills::MAX_SKILL_DESCRIPTION_LEN;
use cloud_api_types::{SubmitAgentThreadFeedbackBody, SubmitAgentThreadFeedbackCommentsBody};
use editor::actions::OpenExcerpts;
use sandbox::{SandboxFsPolicy, SandboxNetPolicy, SandboxPolicy};

use crate::completion_provider::{AvailableSkill, PromptLocalCommand, pluralize};
use crate::message_editor::SharedSessionCapabilities;
use crate::ui::{
    SandboxGroup, SandboxRow, SandboxSection, SandboxStatusTooltip, TerminalSandboxWarning,
    TerminalToolHeader, fast_mode_button, thinking_effort_trigger,
};
use crate::unicode_confusables;

use db::kvp::KeyValueStore;
use gpui::List;
use gpui::StyledImage;
use gpui::Stateful;
use gpui::TaskExt;
use heapless::Vec as ArrayVec;
use itertools::Itertools;
use language_model::{
    FastModeConfirmation, LanguageModel, LanguageModelEffortLevel, LanguageModelId,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelRegistry, Speed,
};
use notifications::status_toast::StatusToast;
use project::ResolvedPath;
use settings::update_settings_file_with_completion;
use ui::{
    ButtonLike, CalloutBorderPosition, Checkbox, Indicator, SpinnerLabel, SpinnerVariant,
    SplitButton, SplitButtonStyle, Tab, ToggleState,
};
use url::Url;
use util::markdown::source_position_from_fragment;
use workspace::{OpenOptions, SERIALIZATION_THROTTLE_TIME, notifications::NotifyTaskExt as _};

use super::elicitation::{
    ElicitationCard, ElicitationCardHandlers, ElicitationFormState, should_render_elicitation,
};
use super::subagent_card::{
    AcpSubagentCard, SubagentCardState, SubagentStatus, acp_subagent_card,
};
use super::*;
use agent_client_protocol::v1::schema as acp_v1;

fn zepi_tool_duration_label(duration: std::time::Duration) -> String {
    if duration.as_secs() == 0 {
        if duration.as_millis() == 0 { "Took <1ms".into() }
        else { format!("Took {}ms", duration.as_millis()) }
    } else {
        format!("Took {}", duration_alt_display(duration))
    }
}

fn zepi_image_size(image: &gpui::Image) -> Option<(f32, f32)> {
    let b = image.bytes();
    match image.format() {
        gpui::ImageFormat::Png if b.len() >= 24 => {
            let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]) as f32;
            let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]) as f32;
            (w > 0.0 && h > 0.0).then_some((w, h))
        }
        gpui::ImageFormat::Jpeg => {
            let mut i = 2;
            while i + 9 < b.len() {
                if b[i] != 0xFF {
                    i += 1;
                    continue;
                }
                let marker = b[i + 1];
                if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
                    let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as f32;
                    let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as f32;
                    return (w > 0.0 && h > 0.0).then_some((w, h));
                }
                i += 2 + u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
            }
            None
        }
        _ => None,
    }
}

fn zepi_tool_input_summary(tool_call: &ToolCall) -> Option<String> {
    let obj = tool_call.raw_input.as_ref()?.as_object()?;
    let text = |key: &str| obj.get(key).and_then(|value| value.as_str()).map(|s| s.to_string());
    if let Some(command) = text("command").or_else(|| text("cmd")).or_else(|| text("script")) {
        return single_line(text("description").unwrap_or(command));
    }
    if let Some(pattern) = text("pattern").or_else(|| text("query")) {
        return single_line(match text("path") {
            Some(path) => format!("{pattern} · {path}"),
            None => pattern,
        });
    }
    text("path").or_else(|| text("file_path")).or_else(|| text("file"))
        .map(|path| std::path::Path::new(&path).file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or(path))
        .or_else(|| text("url"))
        .and_then(single_line)
}

/// Tool summaries live in a fixed-height row, so newlines must not leak into them.
fn single_line(text: String) -> Option<String> {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then_some(line)
}

/// How a parent's view names a subagent. An ACP parent's own title for the subagent
/// describes it in that view, so it wins over the subagent's title for itself.
pub(super) fn subagent_label(thread: &AcpThread) -> SharedString {
    thread
        .subagent_association()
        .and_then(|association| association.title.clone())
        .or_else(|| thread.title())
        .unwrap_or_else(|| "Subagent".into())
}

/// Most agents echo an accepted prompt almost immediately, so the in-flight status row
/// only appears for submissions that stay unsettled long enough to be worth reporting.
pub(crate) const UNSETTLED_SUBMISSION_REVEAL_DELAY: Duration = Duration::from_secs(1);

const DATA_RETENTION_LEARN_MORE_URL: &str = "https://support.claude.com/en/articles/15425996-data-retention-practices-for-mythos-class-models";

pub(super) struct ThreadRecovery {
    pub session_id: acp_v2::SessionId,
    pub work_dirs: Option<PathList>,
    pub title: Option<SharedString>,
    pub submissions: Vec<SavedSubmission>,
    pub draft: Vec<acp_v2::ContentBlock>,
    queued: Vec<QueuedMessageRecovery>,
}

struct QueuedMessageRecovery {
    content: Vec<acp_v2::ContentBlock>,
    tracked_buffers: Vec<Entity<Buffer>>,
}

pub(super) struct SavedSubmission {
    pub content: Arc<[acp_v2::ContentBlock]>,
    pub state: SubmissionState,
}

impl ThreadRecovery {
    pub(super) fn to_json(
        session_id: Option<&acp_v2::SessionId>,
        recovery: Option<&Self>,
        saved_submissions: &[SavedSubmission],
    ) -> Result<String> {
        #[derive(serde::Serialize)]
        struct SavedInput<'a> {
            session_id: Option<&'a acp_v2::SessionId>,
            draft: &'a [acp_v2::ContentBlock],
            queued: Vec<&'a [acp_v2::ContentBlock]>,
            submissions: Vec<(&'a [acp_v2::ContentBlock], &'a SubmissionState)>,
        }

        Ok(serde_json::to_string_pretty(&SavedInput {
            session_id,
            draft: recovery.map_or(&[], |recovery| recovery.draft.as_slice()),
            queued: recovery
                .into_iter()
                .flat_map(|recovery| &recovery.queued)
                .map(|queued| queued.content.as_slice())
                .collect(),
            submissions: saved_submissions
                .iter()
                .chain(
                    recovery
                        .into_iter()
                        .flat_map(|recovery| &recovery.submissions),
                )
                .map(|submission| (submission.content.as_ref(), &submission.state))
                .collect(),
        })?)
    }
}

#[derive(Default)]
struct ThreadFeedbackState {
    feedback: Option<ThreadFeedback>,
    comments_editor: Option<Entity<Editor>>,
}

impl ThreadFeedbackState {
    pub fn submit(
        &mut self,
        thread: Entity<AcpThread>,
        feedback: ThreadFeedback,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(telemetry) = thread.read(cx).connection().telemetry() else {
            return;
        };

        let project = thread.read(cx).project().read(cx);
        let client = project.client();
        let user_store = project.user_store();
        let organization = user_store.read(cx).current_organization();

        if self.feedback == Some(feedback) {
            return;
        }

        self.feedback = Some(feedback);
        match feedback {
            ThreadFeedback::Positive => {
                self.comments_editor = None;
            }
            ThreadFeedback::Negative => {
                self.comments_editor = Some(Self::build_feedback_comments_editor(window, cx));
            }
        }
        let session_id = thread.read(cx).session_id().clone();
        let parent_session_id = thread.read(cx).parent_session_id().cloned();
        let agent_telemetry_id = thread.read(cx).connection().telemetry_id();
        let task = telemetry.thread_data(&session_id, cx);
        let rating = match feedback {
            ThreadFeedback::Positive => "positive",
            ThreadFeedback::Negative => "negative",
        };
        cx.background_spawn(async move {
            let organization_id = organization
                .map(|organization| organization.id.clone())
                .context("no organization selected")?;
            let thread = task.await?;

            client
                .cloud_client()
                .submit_agent_feedback(SubmitAgentThreadFeedbackBody {
                    organization_id,
                    agent: agent_telemetry_id.to_string(),
                    session_id: session_id.to_string(),
                    parent_session_id: parent_session_id.map(|id| id.to_string()),
                    rating: rating.to_string(),
                    thread,
                })
                .await?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn submit_comments(&mut self, thread: Entity<AcpThread>, cx: &mut App) {
        let Some(telemetry) = thread.read(cx).connection().telemetry() else {
            return;
        };

        let Some(comments) = self
            .comments_editor
            .as_ref()
            .map(|editor| editor.read(cx).text(cx))
            .filter(|text| !text.trim().is_empty())
        else {
            return;
        };

        self.comments_editor.take();

        let project = thread.read(cx).project().read(cx);
        let client = project.client();
        let user_store = project.user_store();
        let organization = user_store.read(cx).current_organization();

        let session_id = thread.read(cx).session_id().clone();
        let agent_telemetry_id = thread.read(cx).connection().telemetry_id();
        let task = telemetry.thread_data(&session_id, cx);
        cx.background_spawn(async move {
            let organization_id = organization
                .map(|organization| organization.id.clone())
                .context("no organization selected")?;
            let thread = task.await?;

            client
                .cloud_client()
                .submit_agent_feedback_comments(SubmitAgentThreadFeedbackCommentsBody {
                    organization_id,
                    agent: agent_telemetry_id.to_string(),
                    session_id: session_id.to_string(),
                    comments,
                    thread,
                })
                .await?;

            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn clear(&mut self) {
        *self = Self::default()
    }

    pub fn dismiss_comments(&mut self) {
        self.comments_editor.take();
    }

    fn build_feedback_comments_editor(window: &mut Window, cx: &mut App) -> Entity<Editor> {
        let buffer = cx.new(|cx| {
            let empty_string = String::new();
            MultiBuffer::singleton(cx.new(|cx| Buffer::local(empty_string, cx)), cx)
        });

        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                editor::EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: Some(4),
                },
                buffer,
                None,
                window,
                cx,
            );
            editor.set_placeholder_text(
                "What went wrong? Share your feedback so we can improve.",
                window,
                cx,
            );
            editor
        });

        editor.read(cx).focus_handle(cx).focus(window, cx);
        editor
    }
}

struct GeneratingSpinner {
    variant: SpinnerVariant,
}

impl GeneratingSpinner {
    fn new(variant: SpinnerVariant) -> Self {
        Self { variant }
    }
}

impl Render for GeneratingSpinner {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        SpinnerLabel::with_variant(self.variant).size(LabelSize::Small)
    }
}

#[derive(IntoElement)]
struct GeneratingSpinnerElement {
    variant: SpinnerVariant,
}

impl GeneratingSpinnerElement {
    fn new(variant: SpinnerVariant) -> Self {
        Self { variant }
    }
}

impl RenderOnce for GeneratingSpinnerElement {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = match self.variant {
            SpinnerVariant::Dots => "generating-spinner-view",
            SpinnerVariant::Sand => "confirmation-spinner-view",
            _ => "spinner-view",
        };
        window.with_id(id, |window| {
            window.use_state(cx, |_, _| GeneratingSpinner::new(self.variant))
        })
    }
}

pub enum AcpThreadViewEvent {
    Interacted,
}

impl EventEmitter<AcpThreadViewEvent> for ThreadView {}

/// `cat -n`-style numbered code block, already stripped of its line-number
/// prefixes and ready to render. Line numbers are guaranteed to be contiguous
/// starting at `first_number`, so we only store the first number and the line
/// count rather than allocating a per-line `Vec`.
struct ParsedCatNumberedCode {
    code: String,
    first_number: u32,
    line_count: usize,
}

fn parse_cat_numbered_markdown_code_block(markdown: &str) -> Option<ParsedCatNumberedCode> {
    let (_tag, code) = parse_single_fenced_code_block(markdown)?;
    parse_cat_numbered_code(code)
}

fn parse_single_fenced_code_block(markdown: &str) -> Option<(&str, &str)> {
    let first_non_backtick = markdown.find(|character| character != '`')?;
    if first_non_backtick < 3 {
        return None;
    }

    let fence = &markdown[..first_non_backtick];
    let after_opening_fence = &markdown[first_non_backtick..];
    let tag_end = after_opening_fence.find('\n')?;
    let tag = &after_opening_fence[..tag_end];
    let after_tag = &after_opening_fence[tag_end + 1..];
    let closing_fence = format!("\n{fence}\n");
    let code = after_tag.strip_suffix(&closing_fence)?;
    Some((tag, code))
}

/// Walks `code` exactly once: for each line it validates and strips the
/// `NNN\t` prefix, then pushes the line's content into the accumulating
/// code buffer (with `\n` between lines, no trailing newline). Verifies that
/// the line numbers form a contiguous, increasing sequence.
fn parse_cat_numbered_code(code: &str) -> Option<ParsedCatNumberedCode> {
    if code.is_empty() {
        return None;
    }

    let mut output = String::with_capacity(code.len());
    let mut first_number = None;
    let mut expected_number = None;
    let mut line_count: usize = 0;
    for raw_line in code.split_inclusive('\n') {
        let line = strip_line_ending(raw_line);
        let (number, text) = parse_cat_numbered_line(line)?;
        if let Some(expected) = expected_number {
            if number != expected {
                return None;
            }
        } else {
            first_number = Some(number);
        }
        expected_number = number.checked_add(1);
        if line_count > 0 {
            output.push('\n');
        }
        output.push_str(text);
        line_count += 1;
    }

    Some(ParsedCatNumberedCode {
        code: output,
        first_number: first_number?,
        line_count,
    })
}

fn strip_line_ending(line: &str) -> &str {
    line.trim_suffix('\n').trim_suffix('\r')
}

fn parse_cat_numbered_line(line: &str) -> Option<(u32, &str)> {
    let (prefix, text) = line.split_once('\t')?;
    let number = prefix.trim();
    if number.is_empty()
        || !prefix
            .chars()
            .all(|character| character == ' ' || character.is_ascii_digit())
    {
        return None;
    }

    Some((number.parse().ok()?, text))
}

#[cfg(test)]
#[derive(IntoElement)]
struct CatNumberedCodeBlock {
    markdown: Entity<Markdown>,
    parsed: ParsedCatNumberedCode,
    markdown_style: MarkdownStyle,
    copy_button_id: String,
}

#[cfg(test)]
impl RenderOnce for CatNumberedCodeBlock {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        self.markdown
            .update(cx, |markdown, cx| markdown.ensure_parsed(cx));
        let language = self.markdown.read(cx).first_code_block_language();
        render_cat_numbered_code_block(
            self.parsed,
            language,
            self.markdown_style,
            self.copy_button_id,
            true,
            cx,
        )
    }
}

fn render_cat_numbered_code_block(
    parsed: ParsedCatNumberedCode,
    language: Option<Arc<Language>>,
    markdown_style: MarkdownStyle,
    copy_button_id: String,
    show_gutter: bool,
    cx: &App,
) -> AnyElement {
    use std::fmt::Write as _;

    let ParsedCatNumberedCode {
        code,
        first_number,
        line_count,
    } = parsed;

    // Line numbers are contiguous (verified during parsing), so the largest
    // line number is `first_number + line_count - 1`. Sizing the gutter to
    // that number's digit count means every rendered line contributes exactly
    // `gutter_width` bytes to the gutter, plus a newline between adjacent
    // lines.
    let last_number = first_number
        .saturating_add(u32::try_from(line_count.saturating_sub(1)).unwrap_or(u32::MAX));
    let gutter_width = last_number.to_string().len().max(1);
    let gutter_capacity = line_count * gutter_width + line_count.saturating_sub(1);

    let mut gutter = String::with_capacity(gutter_capacity);
    for i in 0..line_count {
        if i > 0 {
            gutter.push('\n');
        }
        let line_number = first_number.saturating_add(u32::try_from(i).unwrap_or(u32::MAX));
        // Writes to a `String` are infallible, so the `Result` can be ignored.
        let _ = write!(&mut gutter, "{line_number:>gutter_width$}");
    }

    let mut code_text_style = markdown_style.base_text_style.clone();
    code_text_style.refine(&markdown_style.code_block.text);

    let mut gutter_text_style = code_text_style.clone();
    gutter_text_style.color = cx.theme().colors().text_muted;

    let gutter_len = gutter.len();
    let gutter = StyledText::new(gutter).with_runs(vec![gutter_text_style.to_run(gutter_len)]);

    // Share `code` between syntax highlighting, the rendered `StyledText`, and
    // the copy button via a single `SharedString` (cheap `Arc` clones) instead
    // of cloning the underlying `String`.
    let code: SharedString = code.into();
    let code_runs = if !show_gutter && (code.starts_with("diff --git ") || code.starts_with("--- ") || code.starts_with("@@ "))
        && let Some(palette) = crate::zepi_theme::palette(cx)
    {
        tool_diff_runs(&code, code_text_style, &palette)
    } else {
        highlight_code_runs(&code, language.as_ref(), code_text_style, &markdown_style)
    };
    let code_text = StyledText::new(code.clone()).with_runs(code_runs);

    let code_block_id = format!("read-file-code-block-{copy_button_id}");
    let code_scroll_id = format!("read-file-code-scroll-{copy_button_id}");
    let mut container = div()
        .id(code_block_id)
        .group("read-file-code-block")
        .relative()
        .w_full()
        .whitespace_nowrap();
    container.style().refine(&markdown_style.code_block);

    // `overflow_x_scroll` only actually scrolls when the container is laid out
    // as a flex container: in GPUI the default `Display` is `Block`, and a
    // block-level child fills its parent's content width instead of overflowing
    // it, so there is nothing for the scroll viewport to scroll. Using `flex()`
    // on the scroll wrapper plus `flex_none()` on the inner item lets the inner
    // item take its natural width (the unwrapped code), which is what overflows.
    // `restrict_scroll_to_axis` then keeps vertical wheel events flowing through
    // to the outer thread scroller. This mirrors the standard markdown
    // code-block path in `crates/markdown/src/markdown.rs`.
    let code_scroll = div()
        .id(code_scroll_id)
        .flex()
        .flex_1()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .child(div().flex_none().child(code_text));

    container
        .child(
            h_flex()
                .items_start()
                .min_w_0()
                .w_full()
                .children(show_gutter.then(|| div().flex_none().pr_3().child(gutter)))
                .child(code_scroll),
        )
        .child(
            h_flex()
                .w_4()
                .absolute()
                .top_0()
                .right_0()
                .justify_end()
                .visible_on_hover("read-file-code-block")
                .child(CopyButton::new(copy_button_id, code).tooltip_label("Copy Code")),
        )
        .into_any_element()
}

fn tool_diff_runs(code: &str, mut style: TextStyle, palette: &crate::zepi_theme::PiPalette) -> Vec<TextRun> {
    let base = style.color;
    let mut in_hunk = false;
    code.split_inclusive('\n').map(|line| {
        if line.starts_with("@@ ") {
            in_hunk = true;
        } else if line.starts_with("diff --git ") {
            in_hunk = false;
        }
        style.color = match line.as_bytes()[0] {
            b'+' if in_hunk => palette.tool_diff_added,
            b'-' if in_hunk => palette.tool_diff_removed,
            b' ' if in_hunk => palette.tool_diff_context,
            _ => None,
        }.unwrap_or(base);
        style.to_run(line.len())
    }).collect()
}

fn highlight_code_runs(
    code: &str,
    language: Option<&Arc<Language>>,
    code_text_style: TextStyle,
    markdown_style: &MarkdownStyle,
) -> Vec<TextRun> {
    if code.is_empty() {
        return Vec::new();
    }

    let Some(language) = language else {
        return vec![code_text_style.to_run(code.len())];
    };

    let mut runs = Vec::new();
    let mut offset = 0;
    for (range, highlight_id) in language.highlight_text(code, 0..code.len()) {
        if range.start > offset {
            runs.push(code_text_style.to_run(range.start - offset));
        }

        let mut run_style = code_text_style.clone();
        if let Some(highlight) = markdown_style.syntax.get(highlight_id).cloned() {
            run_style = run_style.highlight(highlight);
        }
        runs.push(run_style.to_run(range.len()));
        offset = range.end;
    }

    if offset < code.len() {
        runs.push(code_text_style.to_run(code.len() - offset));
    }

    runs
}

#[cfg(test)]
mod numbered_code_block_tests {
    use super::*;

    #[test]
    fn tool_diff_colors_only_hunk_lines() {
        let palette = crate::zepi_theme::PiPalette {
            tool_diff_added: Some(gpui::green()),
            tool_diff_removed: Some(gpui::red()),
            tool_diff_context: Some(gpui::blue()),
            ..Default::default()
        };
        let code = "--- a/x\n+++ b/x\n@@ -1,2 +1,2 @@\n текст\n-old\n+new";
        let runs = tool_diff_runs(code, TextStyle::default(), &palette);
        assert_eq!(runs.iter().map(|run| run.len).sum::<usize>(), code.len());
        assert_eq!(runs[1].color, TextStyle::default().color);
        assert_eq!(runs[3].color, gpui::blue());
        assert_eq!(runs[4].color, gpui::red());
        assert_eq!(runs[5].color, gpui::green());
    }

    #[test]
    fn parses_cat_numbered_markdown_code_block() {
        let parsed = parse_cat_numbered_markdown_code_block(
            "```rs zed/crates/example.rs\n     2\tfn main() {\n     3\t    println!(\"hi\");\n     4\t}\n```\n",
        )
        .expect("cat-numbered block should parse");

        assert_eq!(parsed.line_count, 3);
        assert_eq!(parsed.first_number, 2);
        assert_eq!(parsed.code, "fn main() {\n    println!(\"hi\");\n}");
    }

    #[test]
    fn parses_cat_numbered_code_with_crlf_line_endings() {
        let parsed = parse_cat_numbered_code("     1\tline one\r\n     2\tline two\r\n")
            .expect("crlf-terminated cat-numbered code should parse");

        assert_eq!(parsed.line_count, 2);
        assert_eq!(parsed.first_number, 1);
        assert_eq!(parsed.code, "line one\nline two");
    }

    #[test]
    fn rejects_non_cat_numbered_code_block() {
        assert!(parse_cat_numbered_markdown_code_block("```rs\nfn main() {}\n```\n").is_none());
    }

    #[test]
    fn rejects_non_contiguous_cat_numbers() {
        assert!(
            parse_cat_numbered_markdown_code_block(
                "```rs\n     2\tlet a = 1;\n     4\tlet b = 2;\n```\n"
            )
            .is_none()
        );
    }

    #[gpui::test]
    fn numbered_output_starts_parsing_when_rendered(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let languages = Arc::new(language::LanguageRegistry::test(
            cx.background_executor.clone(),
        ));
        languages.add(language::rust_lang());
        let source = "```rust\n     1\tfn main() {}\n```\n";
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                SharedString::from(source),
                Some(languages),
                None,
                markdown::MarkdownOptions {
                    defer_parsing: true,
                    ..markdown::MarkdownOptions::default()
                },
                cx,
            )
        });
        let cx = cx.add_empty_window();
        markdown.read_with(cx, |markdown, _| {
            assert!(markdown.first_code_block_language().is_none());
            assert!(!markdown.has_pending_render());
        });
        let view = cx.new(|_| NumberedOutputView(markdown.clone()));
        cx.draw(
            gpui::point(px(0.0), px(0.0)),
            gpui::size(px(600.0), px(600.0)),
            |_, _| view.into_any_element(),
        );
        cx.run_until_parked();

        markdown.read_with(cx, |markdown, _| {
            assert_eq!(
                markdown
                    .first_code_block_language()
                    .map(|language| language.name()),
                Some(language::LanguageName::from("Rust")),
            );
            assert!(!markdown.has_pending_render());
        });
    }

    struct NumberedOutputView(Entity<Markdown>);

    impl Render for NumberedOutputView {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            CatNumberedCodeBlock {
                parsed: ParsedCatNumberedCode {
                    code: String::from("fn main() {}"),
                    first_number: 1,
                    line_count: 1,
                },
                markdown: self.0.clone(),
                markdown_style: MarkdownStyle::default(),
                copy_button_id: String::from("read-file-output-test"),
            }
        }
    }
}

/// Tracks the user's permission dropdown selection state for a specific request.
///
/// Default (no entry in the map) means the last dropdown choice is selected,
/// which is typically "Only this time".
#[derive(Clone)]
pub(crate) enum PermissionSelection {
    /// A specific choice from the dropdown (e.g., "Always for terminal", "Only this time").
    /// The index corresponds to the position in the `choices` list from `PermissionOptions`.
    Choice(usize),
    /// "Select options…" mode where individual command patterns can be toggled.
    /// Contains the indices of checked patterns in the `patterns` list.
    /// Only the pattern the user clicked is checked when this mode is first activated;
    /// the user must explicitly check any additional patterns.
    SelectedPatterns(Vec<usize>),
}

impl PermissionSelection {
    /// Returns the choice index if a specific dropdown choice is selected,
    /// or `None` if in per-command pattern mode.
    pub(crate) fn choice_index(&self) -> Option<usize> {
        match self {
            Self::Choice(index) => Some(*index),
            Self::SelectedPatterns(_) => None,
        }
    }

    fn is_pattern_checked(&self, index: usize) -> bool {
        match self {
            Self::SelectedPatterns(checked) => checked.contains(&index),
            _ => false,
        }
    }

    pub(super) fn has_any_checked_patterns(&self) -> bool {
        match self {
            Self::SelectedPatterns(checked) => !checked.is_empty(),
            _ => false,
        }
    }

    pub(super) fn toggle_pattern(&mut self, index: usize) {
        if let Self::SelectedPatterns(checked) = self {
            if let Some(pos) = checked.iter().position(|&i| i == index) {
                checked.swap_remove(pos);
            } else {
                checked.push(index);
            }
        }
    }
}


mod zepi_chat_bookmarks;
mod zepi_chat_heights;
mod zepi_chat_navigation;
#[cfg(all(windows, feature = "audio"))]
mod zepi_voice;

pub struct ThreadView {
    pub(crate) root_thread_id: ThreadId,
    pub session_id: acp_v2::SessionId,
    pub parent_session_id: Option<acp_v2::SessionId>,
    pub thread: Entity<AcpThread>,
    zepi_recipient: Option<WeakEntity<ThreadView>>,
    pub zepi_delivery_status: Option<SharedString>,
    pub(crate) conversation: Entity<super::Conversation>,
    pub server_view: WeakEntity<ConversationView>,
    pub agent_icon: IconName,
    pub agent_icon_from_external_svg: Option<SharedString>,
    pub agent_id: AgentId,
    pub agent_display_name: SharedString,
    pub focus_handle: FocusHandle,
    pub workspace: WeakEntity<Workspace>,
    pub entry_view_state: Entity<EntryViewState>,
    pub title_editor: Entity<Editor>,
    title_editor_sync_version: Option<(gpui::EntityId, clock::Global)>,
    title_edited: bool,
    pub config_options_view: Option<Entity<ConfigOptionsView>>,
    pub mode_selector: Option<Entity<ModeSelector>>,
    pub model_selector: Option<Entity<ModelSelectorPopover>>,
    pub profile_selector: Option<Entity<ProfileSelector>>,
    pub permission_dropdown_handle: PopoverMenuHandle<ContextMenu>,
    pub thread_retry_status: Option<RetryStatus>,
    pub(super) thread_error: Option<ThreadError>,
    pub thread_error_markdown: Option<Entity<Markdown>>,
    pub token_limit_callout_dismissed: bool,
    pub last_token_limit_telemetry: Option<acp_thread::TokenUsageRatio>,
    thread_feedback: ThreadFeedbackState,
    pub list_state: ListState,
    pub session_capabilities: SharedSessionCapabilities,
    pub expanded_tool_call_raw_inputs: HashSet<acp_v2::ToolCallId>,
    collapsed_sandbox_authorization_details: HashSet<acp_v2::ToolCallId>,
    collapsed_sandbox_network_details: HashSet<acp_v2::ToolCallId>,
    /// Sandbox escalation prompts whose "surprising Unicode" warning the user
    /// has explicitly acknowledged. Until a prompt's tool call is in this set,
    /// its allow buttons stay disabled. See [`Self::sandbox_confusable_findings`].
    acknowledged_confusable_warnings: HashSet<acp_v2::ToolCallId>,
    pub edits_expanded: bool,
    pub plan_expanded: bool,
    pub queue_expanded: bool,
    pub editor_expanded: bool,
    pub should_be_following: bool,
    pub editing_message: Option<usize>,
    pub message_queue: MessageQueue,
    zepi_queue_write: Option<futures::future::Shared<Task<Result<(), String>>>>,
    zepi_restoring_queue: bool,
    pub turn_fields: TurnFields,
    pub discarded_partial_edits: HashSet<acp_v2::ToolCallId>,
    pub is_loading_contents: bool,
    pub new_server_version_available: Option<SharedString>,
    pub resumed_without_history: bool,
    elicitation_form_states: HashMap<ElicitationEntryId, ElicitationFormState>,
    pub _cancel_task: Option<Task<()>>,
    _save_task: Option<Task<()>>,
    _draft_resolve_task: Option<Task<()>>,
    _sandbox_status_refresh_task: Option<Task<()>>,
    pub hovered_edited_file_buttons: Option<usize>,
    pub current_submission: Option<SubmissionId>,
    revealed_unsettled_submissions: HashSet<SubmissionId>,
    submission_reveal_tasks: HashMap<SubmissionId, Task<()>>,
    pub _subscriptions: Vec<Subscription>,
    pub message_editor: Entity<MessageEditor>,
    zepi_verification: crate::zepi_verification::State,
    #[cfg(all(windows, feature = "audio"))]
    zepi_voice: zepi_voice::VoiceState,
    pub(crate) zepi_pi_ui: crate::zepi_pi_ui::PiUiState,
    zepi_editor_instance: String,
    zepi_editor_revision: u64,
    zepi_last_editor_text: Option<String>,
    zepi_ui_columns: usize,
    zepi_was_generating: bool,
    zepi_turn_stats_restored: bool,
    zepi_read_language_loads: RefCell<HashSet<language::LanguageId>>,
    zepi_last_ui_columns: usize,
    zepi_last_ui_light: Option<bool>,
    pub add_context_menu_handle: PopoverMenuHandle<ContextMenu>,
    pub thinking_effort_menu_handle: PopoverMenuHandle<ContextMenu>,
    pub fast_mode_menu_handle: PopoverMenuHandle<ContextMenu>,
    pub project: WeakEntity<Project>,
    /// Cache + worktree snapshot for resolving paths in markdown code spans.
    /// Cloned from the parent `ConversationView` so the cache is shared and the
    /// snapshot stays in sync via the parent's project-event subscription.
    pub(crate) code_span_resolver: AgentCodeSpanResolver,
    pub show_external_source_prompt_warning: bool,
    /// Set until the end of a prompt pre-filled by an external link has been on
    /// screen.
    /// Sending is blocked meanwhile so content can't hide below the visible
    /// area.
    pub external_source_prompt_needs_review: bool,
    /// Watches the message editor's scroll position, only while
    /// [`Self::external_source_prompt_needs_review`] is set to `true`.
    pub(crate) _external_source_prompt_scroll_subscription: Option<Subscription>,
    pub show_codex_windows_warning: bool,
    sandbox_status: Option<VerifiedSandboxStatus>,
    sandbox_status_key: Option<SandboxStatusKey>,
    pending_sandbox_status_key: Option<SandboxStatusKey>,
    pub multi_root_callout_dismissed: bool,
    pub generating_indicator_in_list: bool,
    pub skill_loading_issues: Vec<SkillLoadingIssue>,
    /// Issues the user has explicitly dismissed. Each entry is matched against
    /// emitted issues by full equality; when an issue no longer appears in the
    /// latest replacement list (because the underlying file was fixed/removed), it's
    /// dropped from this set so a future regression of the same kind would
    /// re-show.
    dismissed_skill_loading_issues: HashSet<SkillLoadingIssue>,
    pub(crate) thread_search_bar: Option<Entity<super::thread_search_bar::ThreadSearchBar>>,
    pub(crate) thread_search_visible: bool,
    chat_navigation: zepi_chat_navigation::ChatNavigation,
    chat_bookmarks: zepi_chat_bookmarks::ChatBookmarks,
}
impl Focusable for ThreadView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ThreadView {
    pub(crate) fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.parent_session_id.is_some() {
            self.focus_handle.clone()
        } else {
            self.active_editor(cx).focus_handle(cx)
        }
    }
}

#[derive(Default)]
pub struct TurnFields {
    pub _turn_timer_task: Option<Task<()>>,
    pub last_turn_duration: Option<Duration>,
    pub last_turn_tokens: Option<u64>,
    pub turn_generation: usize,
    pub turn_started_at: Option<Instant>,
    pub turn_tokens: Option<u64>,
    pub reported_activity_generation: Option<u64>,
}

enum QueuedMessageDispatchSource {
    Automatic,
    Manual,
}

enum ThreadControlsPosition {
    /// Below a finalized assistant message.
    TurnEnd {
        user_message_index: Option<usize>,
        is_thread_bottom: bool,
    },
    /// Below the last entry when it isn't an assistant message.
    ThreadBottom,
}

/// How a tool call is rendered relative to its surroundings.
///
/// `Standalone` draws its own border/margin/location header. `Embedded` is
/// hosted by a container that provides its own framing (e.g. a permission row
/// inside a subagent card). `Floating` is like `Embedded`, but used for the
/// floating awaiting-permission row above the message editor: the tool call's
/// content is height-capped and scrollable so the row can never grow to consume
/// the entire panel and squeeze the conversation list out of view.
#[derive(Copy, Clone, PartialEq, Eq)]
enum ToolCallLayout {
    Standalone,
    Embedded,
    Floating,
}

impl ToolCallLayout {
    /// Stable discriminant used to disambiguate element ids when the same tool
    /// call is rendered in more than one layout at once (e.g. inline in the
    /// list *and* in the floating awaiting-permission row).
    fn id_str(self) -> &'static str {
        match self {
            ToolCallLayout::Standalone => "standalone",
            ToolCallLayout::Embedded => "embedded",
            ToolCallLayout::Floating => "floating",
        }
    }
}

fn full_path_for_empty_project_path(file: &dyn language::File, cx: &App) -> Option<String> {
    if file.path().file_name().is_some() {
        return None;
    }

    let full_path = file.full_path(cx).display().to_string();
    (!full_path.is_empty()).then_some(full_path)
}

fn skill_issue_file_label(path: &std::path::Path) -> String {
    let file_name = path.file_name().and_then(|name| name.to_str());
    let parent_name = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str());

    match (parent_name, file_name) {
        (Some(parent_name), Some(file_name)) => format!("{parent_name}/{file_name}"),
        (_, Some(file_name)) => file_name.to_string(),
        _ => path.display().to_string(),
    }
}

pub fn open_markdown_in_workspace(
    title: String,
    markdown: String,
    workspace: Entity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<()>> {
    let markdown_language_task = workspace
        .read(cx)
        .app_state()
        .languages
        .language_for_name("Markdown");
    let project = workspace.read(cx).project().clone();

    window.spawn(cx, async move |cx| {
        let markdown_language = markdown_language_task.await?;

        let buffer = project
            .update(cx, |project, cx| {
                project.create_buffer(Some(markdown_language), false, cx)
            })
            .await?;

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(markdown, cx);
            buffer.set_capability(language::Capability::ReadWrite, cx);
        });

        workspace.update_in(cx, |workspace, window, cx| {
            let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx).with_title(title.clone()));

            workspace.add_item_to_active_pane(
                Box::new(cx.new(|cx| {
                    let mut editor =
                        Editor::for_multibuffer(buffer, Some(project.clone()), window, cx);
                    editor.set_breadcrumb_header(title);
                    editor.disable_mouse_wheel_zoom();
                    editor
                })),
                None,
                true,
                window,
                cx,
            );
        })?;
        anyhow::Ok(())
    })
}

impl ThreadView {
    pub(super) fn snapshot_recovery(&self, cx: &App) -> Option<ThreadRecovery> {
        let thread = self.thread.read(cx);
        if !thread.uses_reported_activity() || !thread.is_observation_closed() {
            return None;
        }
        let editor = self.message_editor.read(cx);
        let draft = if editor.editor().read(cx).read_only(cx) {
            thread
                .draft_prompt()
                .map(<[_]>::to_vec)
                .unwrap_or_else(|| editor.draft_content_blocks_snapshot(cx))
        } else {
            editor.draft_content_blocks_snapshot(cx)
        };
        Some(ThreadRecovery {
            session_id: thread.session_id().clone(),
            work_dirs: thread.work_dirs().cloned(),
            title: thread.title(),
            submissions: thread
                .recoverable_submissions()
                .map(|(_, record)| SavedSubmission {
                    content: record.content.clone(),
                    state: record.state.clone(),
                })
                .collect(),
            draft,
            queued: self
                .message_queue
                .iter()
                .map(|entry| {
                    let editor = entry.editor.read(cx);
                    QueuedMessageRecovery {
                        content: if editor.editor().read(cx).read_only(cx) {
                            entry.content.clone()
                        } else {
                            editor.draft_content_blocks_snapshot(cx)
                        },
                        tracked_buffers: entry.tracked_buffers.clone(),
                    }
                })
                .collect(),
        })
    }

    pub(super) fn restore_recovery(
        &mut self,
        recovery: &ThreadRecovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for queued in &recovery.queued {
            self.add_to_queue(
                queued.content.clone(),
                queued.tracked_buffers.clone(),
                window,
                cx,
            );
        }
        self.message_queue.pause();
    }

    pub(crate) fn new(
        root_thread_id: ThreadId,
        thread: Entity<AcpThread>,
        conversation: Entity<super::Conversation>,
        server_view: WeakEntity<ConversationView>,
        agent_icon: IconName,
        agent_icon_from_external_svg: Option<SharedString>,
        agent_id: AgentId,
        agent_display_name: SharedString,
        workspace: WeakEntity<Workspace>,
        entry_view_state: Entity<EntryViewState>,
        config_options_view: Option<Entity<ConfigOptionsView>>,
        mode_selector: Option<Entity<ModeSelector>>,
        model_selector: Option<Entity<ModelSelectorPopover>>,
        profile_selector: Option<Entity<ProfileSelector>>,
        list_state: ListState,
        session_capabilities: SharedSessionCapabilities,
        resumed_without_history: bool,
        project: WeakEntity<Project>,
        code_span_resolver: AgentCodeSpanResolver,
        thread_store: Option<Entity<ThreadStore>>,
        initial_content: Option<AgentInitialContent>,
        mut subscriptions: Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session_id = thread.read(cx).session_id().clone();
        let parent_session_id = thread.read(cx).parent_session_id().cloned();


        if thread.read(cx).connection().agent_id().as_ref() == "zepi-pi" {
            session_capabilities.write().zepi_thread = Some(thread.downgrade());
            if parent_session_id.is_none() {
                let view = cx.weak_entity();
                entry_view_state.update(cx, |state, _| state.bookmark_view = Some(view));
            }
        }

        subscriptions.push(cx.observe(&thread, |this, _, cx| {
            // Streamed tails and the generating indicator change row heights after the list
            // cached them; reopening the thread heals it, so heal it at turn end instead.
            let generating = this.zepi_is_generating(cx);
            if this.zepi_was_generating && !generating {
                let count = this.list_state.item_count();
                this.list_state.remeasure_items(count.saturating_sub(2)..count);
                if this.list_state.is_near_end(gpui::px(64.)).unwrap_or(true) {
                    this.list_state.scroll_to_end();
                }
            }
            this.zepi_was_generating = generating;
            cx.notify();
        }));
        subscriptions.push(cx.observe(&conversation, |_, _, cx| cx.notify()));
        subscriptions.push(cx.subscribe(&thread, |this, _, event, cx| {
            if matches!(
                event,
                AcpThreadEvent::ToolAuthorizationRequested(_)
                    | AcpThreadEvent::ToolAuthorizationReceived(_)
            ) {
                // Request-owned controls change row height without changing the tool snapshot.
                this.list_state
                    .remeasure_items(0..this.list_state.item_count());
                cx.notify();
            }
        }));

        let has_slash_completions = session_capabilities.read().has_slash_completions();
        let placeholder = if !workspace::zepi_mode() {
            "Describe a task, or use @ to reference code…".to_string()
        } else {
            placeholder_text(agent_display_name.as_ref(), has_slash_completions)
        };

        let mut should_auto_submit = false;
        let mut show_external_source_prompt_warning = false;
        let mut external_source_prompt_needs_review = false;

        let message_editor = cx.new(|cx| {
            let mut editor = MessageEditor::new(
                workspace.clone(),
                project.clone(),
                thread_store,
                session_capabilities.clone(),
                agent_id.clone(),
                &placeholder,
                editor::EditorMode::AutoHeight {
                    min_lines: AgentSettings::get_global(cx).message_editor_min_lines,
                    max_lines: Some(if !workspace::zepi_mode() {
                        6
                    } else {
                        AgentSettings::get_global(cx).set_message_editor_max_lines()
                    }),
                },
                window,
                cx,
            );
            let content_blocks = if let Some(content) = initial_content {
                match content {
                    AgentInitialContent::ThreadSummary { session_id, title } => {
                        editor.insert_thread_summary(session_id, title, window, cx);
                        None
                    }
                    AgentInitialContent::ContentBlock {
                        blocks,
                        auto_submit,
                    } => {
                        should_auto_submit = auto_submit;
                        Some(blocks)
                    }
                    AgentInitialContent::FromExternalSource {
                        blocks,
                        needs_review,
                    } => {
                        show_external_source_prompt_warning = true;
                        external_source_prompt_needs_review = needs_review;
                        // SECURITY: Be explicit about not auto submitting
                        // prompt from external source.
                        should_auto_submit = false;
                        Some(blocks)
                    }
                }
            } else {
                thread.read(cx).draft_prompt().map(|draft| draft.to_vec())
            };
            if let Some(blocks) = content_blocks {
                if blocks.iter().all(acp_thread::content::can_convert_to_v1) {
                    editor.set_message(blocks, window, cx);
                } else {
                    should_auto_submit = false;
                    thread.update(cx, |thread, cx| {
                        thread.set_draft_prompt(Some(blocks.clone()), cx);
                    });
                    editor.set_read_only(true, cx);
                    editor.set_source_message(blocks, window, cx);
                }
            }
            editor
        });

        let show_codex_windows_warning = cfg!(windows)
            && project.upgrade().is_some_and(|p| p.read(cx).is_local())
            && agent_id.as_ref() == "Codex";

        if let Some(project) = project.upgrade() {
            subscriptions.push(cx.subscribe(&project, {
                let resolver = code_span_resolver.clone();
                move |this: &mut Self, project, event: &project::Event, cx| {
                    match event {
                        project::Event::BufferEdited { .. } => this.zepi_verification.changed(None),
                        project::Event::WorktreeUpdatedEntries(id, changes) => {
                            if let Some(tree) = project.read(cx).worktree_for_id(*id, cx) {
                                let root = tree.read(cx).abs_path();
                                for (path, _, _) in changes.iter() { this.zepi_verification.changed(Some(root.join(path.as_std_path()))); }
                            }
                        }
                        project::Event::WorktreeRemoved(_) | project::Event::WorktreePathsChanged { .. } => this.zepi_verification.changed(None),
                        _ => {}
                    }
                    if matches!(event, project::Event::BufferEdited { .. } | project::Event::WorktreePathsChanged { .. }) { cx.notify(); }
                    if matches!(
                        event,
                        project::Event::WorktreeAdded(_)
                            | project::Event::WorktreeRemoved(_)
                            | project::Event::WorktreeUpdatedEntries(_, _)
                    ) {
                        resolver.clear_cache();
                        cx.notify();
                    }
                }
            }));
        }

        let (title_editor, title_editor_sync_version) = {
            let metadata = ThreadMetadataStore::try_global(cx)
                .and_then(|store| store.read(cx).entry(root_thread_id).cloned());
            let initial_title = if parent_session_id.is_none() {
                metadata.as_ref().and_then(|m| m.title_override.clone())
                    .or_else(|| thread.read(cx).title())
                    .or_else(|| metadata.as_ref().and_then(|m| m.title()))
            } else {
                None
            }
            .or_else(|| thread.read(cx).title())
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_text(initial_title, window, cx);
                editor
            });
            let version = Self::title_editor_version(editor.read(cx), cx);
            subscriptions.push(cx.subscribe_in(&editor, window, Self::handle_title_editor_event));
            (editor, version)
        };

        if parent_session_id.is_none()
            && let Some(store) = ThreadMetadataStore::try_global(cx)
        {
            subscriptions.push(cx.subscribe_in(
                &store,
                window,
                |this,
                 store,
                 event: &crate::thread_metadata_store::ThreadTitleChanged,
                 window,
                 cx| {
                    if event.thread_id != this.root_thread_id {
                        return;
                    }
                    let Some(metadata) = store.read(cx).entry(event.thread_id) else {
                        return;
                    };
                    let display_title = metadata.display_title();
                    if let Some(title) = &event.stored_title {
                        if metadata.title.as_ref() == Some(title) {
                            this.thread.update(cx, |thread, cx| {
                                thread.update_session_info(
                                    acp_v2::SessionInfoUpdate::new().title(title.to_string()),
                                    cx,
                                );
                            });
                        }
                    } else if let Some(thread) = this.as_native_thread(cx) {
                        thread.update(cx, |thread, cx| thread.cancel_title_generation(cx));
                    }
                    this.sync_title_editor(display_title, window, cx);
                },
            ));
        }

        subscriptions.push(cx.subscribe_in(
            &entry_view_state,
            window,
            Self::handle_entry_view_event,
        ));

        subscriptions.push(cx.subscribe_in(
            &message_editor,
            window,
            Self::handle_message_editor_event,
        ));

        let external_source_prompt_scroll_subscription =
            external_source_prompt_needs_review.then(|| {
                let editor = message_editor.read(cx).editor().clone();

                cx.subscribe(
                    &editor,
                    |this: &mut Self, _editor, event: &EditorEvent, cx| {
                        if matches!(event, EditorEvent::ScrollPositionChanged { .. }) {
                            this.update_external_source_prompt_review(cx);
                        }
                    },
                )
            });

        if let Some(config_options_view) = &config_options_view {
            subscriptions.push(cx.observe(config_options_view, |_, _, cx| cx.notify()));
        }

        // If this thread is backed by a NativeAgent, listen for skill loading
        // issues so we can surface them as banners. The agent emits a single
        // replacement-style event per project refresh, so we overwrite our
        // local list rather than appending — this also clears stale issues
        // once a user resolves them.
        if let Some(native_connection) = thread
            .read(cx)
            .connection()
            .clone()
            .downcast::<agent::NativeAgentConnection>()
        {
            let project_id = thread.read(cx).project().entity_id();
            subscriptions.push(cx.subscribe(
                &native_connection.0,
                move |this: &mut Self, _agent, event: &SkillLoadingIssuesUpdated, cx| {
                    if event.project_id != project_id {
                        return;
                    }
                    // Drop dismissals for issues that no longer appear in the emitted
                    // list — the underlying file must have been fixed or removed, so a
                    // future regression should re-show.
                    this.dismissed_skill_loading_issues
                        .retain(|dismissed| event.issues.contains(dismissed));

                    // Show only issues that haven't been dismissed.
                    this.skill_loading_issues = event
                        .issues
                        .iter()
                        .filter(|issue| !this.dismissed_skill_loading_issues.contains(issue))
                        .cloned()
                        .collect();
                    cx.notify();
                },
            ));

            // A "no model selected" error is stale as soon as the thread has a
            // usable model
            if let Some(native_thread) = native_connection.thread(thread.read(cx).session_id(), cx)
            {
                subscriptions.push(cx.subscribe_in(
                    &native_thread,
                    window,
                    |this: &mut Self, _thread, _event: &agent::ModelChanged, window, cx| {
                        if matches!(this.thread_error, Some(ThreadError::NoModelSelected)) {
                            this.clear_thread_error(cx);
                        }
                        if let Some(model_selector) = &this.model_selector {
                            model_selector.update(cx, |model_selector, cx| {
                                model_selector.refresh_selected_model(window, cx);
                            });
                        }
                    },
                ));
                // The thread-only indicator follows the thread's mark.
                subscriptions.push(cx.observe(&native_thread, |_, _, cx| cx.notify()));
            }
        }

        if agent_id.as_ref() == "zepi-pi" && parent_session_id.is_none() {
            use zepi_chat_navigation::ChatMinimapHidden;

            ChatMinimapHidden::init(cx);
            subscriptions.push(cx.observe_global::<ChatMinimapHidden>(|_, cx| cx.notify()));
        }

        #[cfg(all(windows, feature = "audio"))]
        if agent_id.as_ref() == "zepi-pi" {
            use audio::zepi_voice::Availability;

            Availability::init(cx);
            subscriptions.push(cx.observe_global::<Availability>(|this, cx| {
                if !Availability::get(cx) {
                    this.cancel_voice_input(cx);
                }
                cx.notify();
            }));
        }

        subscriptions.push(cx.observe(&message_editor, |this, editor, cx| {
            this.zepi_publish_editor(cx);
            if editor.read(cx).editor().read(cx).read_only(cx) {
                this._draft_resolve_task.take();
                return;
            }
            let is_empty = editor.read(cx).editor().read(cx).is_empty(cx);
            let draft_contents_task = if is_empty {
                None
            } else {
                Some(editor.update(cx, |editor, cx| editor.draft_contents(cx)))
            };
            this._draft_resolve_task = Some(cx.spawn(async move |this, cx| {
                let draft = if let Some(task) = draft_contents_task {
                    let blocks = task.await.ok().filter(|b| !b.is_empty());
                    blocks
                } else {
                    None
                };
                this.update(cx, |this, cx| {
                    if this.message_editor.read(cx).editor().read(cx).read_only(cx) {
                        return;
                    }
                    this.thread.update(cx, |thread, cx| {
                        thread.set_draft_prompt(draft, cx);
                    });
                    this.schedule_save(cx);
                })
                .ok();
            }));
        }));

        let current_submission = thread.read(cx).latest_submission_id();
        // Submissions that were already in flight when this view was built have had
        // time to settle, so they are shown without a reveal delay.
        let revealed_unsettled_submissions = thread
            .read(cx)
            .recoverable_submissions()
            .map(|(submission_id, _)| submission_id)
            .collect();
        let list_state = if agent_id.as_ref() == "zepi-pi" && list_state.item_count() >= 200 {
            let thread = thread.clone();
            let entry_view_state = entry_view_state.clone();
            list_state
                .with_estimated_item_height(px(128.))
                .with_initial_item_heights(move |width, rem, cx| {
                    let max_width = AgentSettings::get_global(cx).max_content_width;
                    let expanded = &entry_view_state.read(cx).expanded_activity;
                    zepi_chat_heights::estimate(
                        thread.read(cx).entries(),
                        width.min(max_width.unwrap_or(width)),
                        rem,
                        |index| expanded.contains(&index),
                        cx,
                    )
                })
        } else {
            list_state.measure_all()
        };
        let mut this = Self {
            root_thread_id,
            zepi_recipient: None,
            zepi_delivery_status: None,
            session_id,
            parent_session_id,
            focus_handle: cx.focus_handle(),
            thread,
            conversation,
            server_view,
            agent_icon,
            agent_icon_from_external_svg,
            agent_id,
            agent_display_name,
            workspace,
            entry_view_state,
            title_editor,
            title_editor_sync_version,
            title_edited: false,
            config_options_view,
            mode_selector,
            model_selector,
            profile_selector,
            list_state,
            session_capabilities,
            resumed_without_history,
            _subscriptions: subscriptions,
            permission_dropdown_handle: PopoverMenuHandle::default(),
            thread_retry_status: None,
            thread_error: None,
            thread_error_markdown: None,
            token_limit_callout_dismissed: false,
            last_token_limit_telemetry: None,
            thread_feedback: Default::default(),
            expanded_tool_call_raw_inputs: HashSet::default(),
            collapsed_sandbox_authorization_details: HashSet::default(),
            collapsed_sandbox_network_details: HashSet::default(),
            acknowledged_confusable_warnings: HashSet::default(),
            edits_expanded: false,
            plan_expanded: false,
            queue_expanded: true,
            editor_expanded: false,
            should_be_following: false,
            editing_message: None,
            message_queue: MessageQueue::default(),
            zepi_queue_write: None,
            zepi_restoring_queue: false,
            turn_fields: TurnFields::default(),
            discarded_partial_edits: HashSet::default(),
            is_loading_contents: false,
            new_server_version_available: None,
            elicitation_form_states: HashMap::default(),
            _cancel_task: None,
            _save_task: None,
            _draft_resolve_task: None,
            _sandbox_status_refresh_task: None,
            hovered_edited_file_buttons: None,
            current_submission,
            revealed_unsettled_submissions,
            submission_reveal_tasks: HashMap::default(),
            message_editor,
            zepi_pi_ui: Default::default(),
            zepi_verification: Default::default(),
            #[cfg(all(windows, feature = "audio"))]
            zepi_voice: Default::default(),
            zepi_editor_instance: uuid::Uuid::new_v4().to_string(),
            zepi_editor_revision: 0,
            zepi_last_editor_text: None,
            zepi_ui_columns: 80,
            zepi_was_generating: false,
            zepi_turn_stats_restored: false,
            zepi_read_language_loads: RefCell::new(HashSet::default()),
            zepi_last_ui_columns: 0,
            zepi_last_ui_light: None,
            add_context_menu_handle: PopoverMenuHandle::default(),
            thinking_effort_menu_handle: PopoverMenuHandle::default(),
            fast_mode_menu_handle: PopoverMenuHandle::default(),
            project,
            code_span_resolver,
            show_external_source_prompt_warning,
            external_source_prompt_needs_review,
            _external_source_prompt_scroll_subscription: external_source_prompt_scroll_subscription,
            show_codex_windows_warning,
            sandbox_status: None,
            sandbox_status_key: None,
            pending_sandbox_status_key: None,
            multi_root_callout_dismissed: false,
            generating_indicator_in_list: false,
            skill_loading_issues: Vec::new(),
            dismissed_skill_loading_issues: HashSet::default(),
            thread_search_bar: None,
            thread_search_visible: false,
            chat_navigation: Default::default(),
            chat_bookmarks: Default::default(),
        };

        this.zepi_restore_queue(window, cx);
        this.zepi_publish_editor(cx);
        this.sync_reported_activity(cx);
        this.sync_generating_indicator(cx);
        this.sync_editor_mode(cx);
        this.sync_existing_elicitation_states(window, cx);
        let list_state_for_scroll = this.list_state.clone();
        let thread_view = cx.entity().downgrade();

        this.list_state
            .set_scroll_handler(move |_event, _window, cx| {
                let list_state = list_state_for_scroll.clone();
                let thread_view = thread_view.clone();
                // N.B. We must defer because the scroll handler is called while the
                // ListState's RefCell is mutably borrowed. Reading logical_scroll_top()
                // directly would panic from a double borrow.
                cx.defer(move |cx| {
                    let scroll_top = list_state.logical_scroll_top();
                    let _ = thread_view.update(cx, |this, cx| {
                        this.chat_navigation.clear_pin();
                        this.chat_bookmarks.clear_pin();
                        if let Some(thread) = this.as_native_thread(cx) {
                            thread.update(cx, |thread, _cx| {
                                thread.set_ui_scroll_position(Some(scroll_top));
                            });
                        }
                        this.schedule_save(cx);
                    });
                });
            });

        if should_auto_submit {
            this.send(window, cx);
        }
        this
    }

    /// Schedule a throttled save of the thread state (draft prompt, scroll position, etc.).
    /// Multiple calls within `SERIALIZATION_THROTTLE_TIME` are coalesced into a single save.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self._save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(SERIALIZATION_THROTTLE_TIME)
                .await;
            this.update(cx, |this, cx| {
                if let Some(thread) = this.as_native_thread(cx) {
                    thread.update(cx, |_thread, cx| cx.notify());
                }
            })
            .ok();
        }));
    }

    pub fn handle_message_editor_event(
        &mut self,
        _editor: &Entity<MessageEditor>,
        event: &MessageEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The three skill-watcher trigger points all live here:
        // - `Focus` fires when the user clicks into the input box.
        // - `SlashAutocompleteOpened` fires when the completion
        //   provider is asked for slash commands.
        // - `Send` fires when the user submits the conversation.
        // All three triggers are idempotent; firing the same one
        // repeatedly is a no-op once a scan or watch is active.
        if matches!(
            event,
            MessageEditorEvent::Focus
                | MessageEditorEvent::SlashAutocompleteOpened
                | MessageEditorEvent::Send
        ) {
            if let Some(connection) = self.as_native_connection(cx) {
                connection.ensure_skills_scan_started(cx);
                if let Some(project) = self.project.upgrade() {
                    connection.refresh_skills_for_project(project, cx);
                }
            }
        }

        match event {
            MessageEditorEvent::Send => self.send(window, cx),
            MessageEditorEvent::SendImmediately => self.interrupt_and_send(window, cx),
            MessageEditorEvent::Cancel => {
                if !self.close_thread_search(window, cx) {
                    self.cancel_generation(cx);
                }
            }
            MessageEditorEvent::Focus => {
                self.cancel_editing(&Default::default(), window, cx);
            }
            MessageEditorEvent::LostFocus => {}
            MessageEditorEvent::SlashAutocompleteOpened => {}
            MessageEditorEvent::LocalCommandInvoked(command) => {
                self.run_local_command(*command, window, cx);
            }
            MessageEditorEvent::InputAttempted { .. } => {}
            MessageEditorEvent::Edited => {}
        }
    }

    fn run_local_command(
        &mut self,
        command: PromptLocalCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            PromptLocalCommand::ThumbsUp => {
                self.handle_feedback_click(ThreadFeedback::Positive, window, cx);
                self.show_local_command_toast("Thanks for your feedback!", cx);
            }
            PromptLocalCommand::ThumbsDown => {
                self.handle_feedback_click(ThreadFeedback::Negative, window, cx);
            }
        }
    }

    fn show_local_command_toast(&self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        // Shown after positive feedback, replacing the inline button state.
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let toast = StatusToast::new(message, cx, |this, _cx| {
                this.icon(
                    Icon::new(IconName::Check)
                        .size(IconSize::Small)
                        .color(Color::Success),
                )
            });
            workspace.toggle_status_toast(toast, cx);
        });
    }

    pub(crate) fn as_native_connection(
        &self,
        cx: &App,
    ) -> Option<Rc<agent::NativeAgentConnection>> {
        let acp_thread = self.thread.read(cx);
        acp_thread.connection().clone().downcast()
    }

    pub fn as_native_thread(&self, cx: &App) -> Option<Entity<agent::Thread>> {
        let acp_thread = self.thread.read(cx);
        self.as_native_connection(cx)?
            .thread(acp_thread.session_id(), cx)
    }

    /// Resolves the message editor's contents into content blocks. For profiles
    /// that do not enable any tools, directory mentions are expanded to inline
    /// file contents since the agent can't read files on its own.
    fn resolve_message_contents(
        &self,
        message_editor: &Entity<MessageEditor>,
        cx: &mut App,
    ) -> Task<Result<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>> {
        if message_editor.read(cx).editor().read(cx).read_only(cx) {
            return Task::ready(Err(anyhow!(
                "This draft contains unsupported content and cannot be edited or sent. Discard the draft to write a new message."
            )));
        }
        let expand = self.as_native_thread(cx).is_some_and(|thread| {
            let thread = thread.read(cx);
            AgentSettings::get_global(cx)
                .profiles
                .get(thread.profile())
                .is_some_and(|profile| profile.tools.is_empty())
        });
        message_editor.update(cx, |message_editor, cx| message_editor.contents(expand, cx))
    }

    pub fn current_model_id(&self, cx: &App) -> Option<String> {
        let selector = self.model_selector.as_ref()?;
        let model = selector.read(cx).active_model(cx)?;
        Some(model.id.to_string())
    }

    pub fn current_mode_id(&self, cx: &App) -> Option<Arc<str>> {
        if let Some(thread) = self.as_native_thread(cx) {
            Some(thread.read(cx).profile().0.clone())
        } else {
            let mode_selector = self.mode_selector.as_ref()?;
            Some(mode_selector.read(cx).mode().0)
        }
    }

    fn is_subagent(&self) -> bool {
        self.parent_session_id.is_some()
    }

    fn has_visible_conversation(&self, cx: &App) -> bool {
        self.generating_indicator_in_list
            || self.thread.read(cx).entries().iter().any(|entry| {
                !matches!(entry, AgentThreadEntry::UserMessage(message)
                    if message.content.source_blocks().is_empty())
            })
    }

    pub(super) fn can_edit_user_message(&self, index: usize, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        thread
            .entries()
            .get(index)
            .and_then(AgentThreadEntry::user_message)
            .is_some_and(|message| user_message_is_editable(&self.agent_id, thread, message, cx))
    }

    /// Returns the currently active editor, either for a message that is being
    /// edited or the editor for a new message.
    pub(crate) fn active_editor(&self, cx: &App) -> Entity<MessageEditor> {
        if let Some(index) = self.editing_message
            && let Some(editor) = self
                .entry_view_state
                .read(cx)
                .entry(index)
                .and_then(|entry| entry.message_editor())
                .cloned()
        {
            editor
        } else {
            self.message_editor.clone()
        }
    }

    pub(crate) fn zepi_editor_snapshot(&self, cx: &App) -> serde_json::Value {
        serde_json::json!({"instance": self.zepi_editor_instance, "revision": self.zepi_editor_revision,
            "text": self.message_editor.read(cx).text(cx), "columns": self.zepi_ui_columns, "appearance": if cx.theme().appearance().is_light() {"light"} else {"dark"}, "toolsExpanded": self.entry_view_state.read(cx).all_tools_expanded})
    }

    pub(crate) fn zepi_publish_editor(&mut self, cx: &mut Context<Self>) {
        let text = self.message_editor.read(cx).text(cx);
        if self.zepi_last_editor_text.as_ref() == Some(&text) && self.zepi_last_ui_columns == self.zepi_ui_columns && self.zepi_last_ui_light == Some(cx.theme().appearance().is_light()) { return; }
        self.zepi_last_ui_light = Some(cx.theme().appearance().is_light());
        self.zepi_last_ui_columns = self.zepi_ui_columns;
        self.zepi_last_editor_text = Some(text);
        self.zepi_editor_revision += 1;
        let thread = self.thread.read(cx);
        let connection = thread.connection().clone();
        let session_id = thread.session_id().clone();
        if connection.agent_id().as_ref() == "zepi-pi" {
            connection.zepi_sync_ui(session_id, self.zepi_editor_snapshot(cx), cx).detach_and_log_err(cx);
        }
    }

    pub fn has_queued_messages(&self) -> bool {
        !self.message_queue.is_empty()
    }

    fn materialize_tool_call_views(
        &mut self,
        entry_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state.update(cx, |state, cx| {
            state.materialize_entry(entry_ix, &self.thread, window, cx);
        });
    }

    // events

    pub fn handle_entry_view_event(
        &mut self,
        _: &Entity<EntryViewState>,
        event: &EntryViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &event.view_event {
            ViewEvent::NewDiff(tool_call_id) => {
                if self.agent_id.as_ref() != "zepi-pi" && AgentSettings::get_global(cx).expand_edit_card {
                    self.entry_view_state.update(cx, |state, _cx| {
                        state.expand_tool_call(tool_call_id.clone());
                    });
                }
            }
            ViewEvent::NewTerminal(tool_call_id) => {
                if self.agent_id.as_ref() != "zepi-pi" && AgentSettings::get_global(cx).expand_terminal_card {
                    self.entry_view_state.update(cx, |state, _cx| {
                        state.expand_tool_call(tool_call_id.clone());
                    });
                }
            }
            ViewEvent::TerminalMovedToBackground(tool_call_id) => {
                self.entry_view_state.update(cx, |state, _cx| {
                    state.collapse_tool_call(tool_call_id);
                });
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Focus) => {
                if self.can_edit_user_message(event.entry_index, cx) {
                    self.editing_message = Some(event.entry_index);
                    cx.notify();
                }
            }
            ViewEvent::MessageEditorEvent(editor, MessageEditorEvent::LostFocus) => {
                let thread = self.thread.read(cx);
                if let Some(AgentThreadEntry::UserMessage(message)) =
                    thread.entries().get(event.entry_index)
                    && user_message_is_editable(&self.agent_id, thread, message, cx)
                    && editor.read(cx).text(cx).as_str() == message.content.to_markdown(cx)
                {
                    self.editing_message = None;
                    cx.notify();
                }
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::SendImmediately) => {}
            ViewEvent::MessageEditorEvent(editor, MessageEditorEvent::Send) => {
                self.regenerate(event.entry_index, editor.clone(), window, cx);
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Cancel) => {
                self.cancel_editing(&Default::default(), window, cx);
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::SlashAutocompleteOpened) => {
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::LocalCommandInvoked(_)) => {}
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::Edited) => {
                if self.supports_chat_navigation() {
                    cx.notify();
                }
            }
            ViewEvent::MessageEditorEvent(_editor, MessageEditorEvent::InputAttempted { .. }) => {}
            ViewEvent::OpenDiffLocation {
                path,
                position,
                split,
            } => {
                self.open_diff_location(path, *position, *split, window, cx);
            }
        }
    }

    fn open_diff_location(
        &self,
        path: &str,
        position: Point,
        split: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let Some(project_path) = project.read(cx).find_project_path(path, cx) else {
            return;
        };

        let open_task = if split {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.split_path(project_path, window, cx)
                })
                .log_err()
        } else {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.open_path(project_path, None, true, window, cx)
                })
                .log_err()
        };

        let Some(open_task) = open_task else {
            return;
        };

        window
            .spawn(cx, async move |cx| {
                let item = open_task.await?;
                let Some(editor) = item.downcast::<Editor>() else {
                    return anyhow::Ok(());
                };
                editor.update_in(cx, |editor, window, cx| {
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()),
                        window,
                        cx,
                        |selections| {
                            selections.select_ranges([position..position]);
                        },
                    );
                })?;
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
    }

    // turns

    pub fn start_turn(&mut self, cx: &mut Context<Self>) -> usize {
        // A previous response may have settled while the new prompt's contents were loading.
        self.thread_error.take();
        self.initialize_turn(cx)
    }

    fn initialize_turn(&mut self, cx: &mut Context<Self>) -> usize {
        self.turn_fields.turn_generation += 1;
        let generation = self.turn_fields.turn_generation;
        self.turn_fields.turn_started_at = Some(Instant::now());
        self.turn_fields.last_turn_duration = None;
        self.turn_fields.last_turn_tokens = None;
        self.turn_fields.turn_tokens = Some(0);
        self.turn_fields._turn_timer_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
        generation
    }

    pub fn stop_turn(&mut self, generation: usize, cx: &mut Context<Self>) {
        if self.turn_fields.turn_generation != generation {
            return;
        }
        self.turn_fields.last_turn_duration = self
            .turn_fields
            .turn_started_at
            .take()
            .map(|started| started.elapsed());
        self.turn_fields.last_turn_tokens = self.turn_fields.turn_tokens.take();
        self.turn_fields._turn_timer_task = None;
        self.persist_turn_stats(cx);
    }

    /// Token and duration labels live in memory, so a restored thread reloads them.
    fn restore_turn_stats(&mut self, cx: &mut Context<Self>) {
        if self.zepi_turn_stats_restored { return; }
        self.zepi_turn_stats_restored = true;
        if self.agent_id.as_ref() != "zepi-pi" { return; }
        let session = self.thread.read(cx).session_id().to_string();
        let record = crate::zepi_task::read(&session, cx);
        if self.turn_fields.last_turn_tokens.is_none() && self.turn_fields.last_turn_duration.is_none() {
            self.turn_fields.last_turn_tokens = record.tokens;
            self.turn_fields.last_turn_duration = record.duration_ms.map(std::time::Duration::from_millis);
        }
        if self.thread.read(cx).token_usage().is_none() {
            if let Some(usage) = record.usage {
                self.thread.update(cx, |thread, cx| thread.update_token_usage(Some(usage), cx));
            }
        }
    }

    fn persist_turn_stats(&self, cx: &mut Context<Self>) {
        if self.agent_id.as_ref() != "zepi-pi" { return; }
        let session = self.thread.read(cx).session_id().to_string();
        crate::zepi_task::remember_turn(&session, self.turn_fields.last_turn_tokens, self.turn_fields.last_turn_duration, cx);
    }

    pub(crate) fn sync_reported_activity(&mut self, cx: &mut Context<Self>) {
        self.restore_turn_stats(cx);
        let thread = self.thread.read(cx);
        if !thread.uses_reported_activity() {
            return;
        }
        let activity = thread.foreground_activity();
        let activity_generation = thread.activity_generation();
        let started_at = thread.activity_started_at();
        let duration = thread.activity_duration();
        let output_tokens = thread.reported_activity_output_tokens();

        let mut zepi_persist_turn_stats = false;
        match activity {
            ForegroundActivity::Unconfirmed => {
                self.turn_fields.reported_activity_generation = None;
            }
            // Unknown activity neither ends the current turn nor starts a new one.
            ForegroundActivity::Unknown => {}
            ForegroundActivity::Running | ForegroundActivity::RequiresAction => {
                if self.turn_fields.reported_activity_generation != Some(activity_generation) {
                    self.initialize_turn(cx);
                    self.turn_fields.turn_started_at = started_at;
                    self.turn_fields.reported_activity_generation = Some(activity_generation);
                }
            }
            ForegroundActivity::Idle => {
                if self.turn_fields.turn_started_at.is_some() {
                    self.stop_turn(self.turn_fields.turn_generation, cx);
                }
                if self.turn_fields.reported_activity_generation != Some(activity_generation) {
                    self.turn_fields.last_turn_tokens = None;
                }
                self.turn_fields.reported_activity_generation = Some(activity_generation);
                self.turn_fields.last_turn_duration = duration;
                if let Some(output_tokens) = output_tokens {
                    self.turn_fields.last_turn_tokens = Some(output_tokens);
                }
                zepi_persist_turn_stats = true;
            }
        }
        if zepi_persist_turn_stats {
            self.persist_turn_stats(cx);
        }
        cx.notify();
    }

    pub(crate) fn sync_follow_agent_state(&mut self, cx: &mut Context<Self>) {
        self.should_be_following = self
            .workspace
            .update(cx, |workspace, _| {
                workspace.is_being_followed(CollaboratorId::Agent)
            })
            .unwrap_or_default();
    }

    pub(crate) fn report_activity_completion(
        &self,
        stop_reason: &Option<acp_v2::StopReason>,
        duration: Option<Duration>,
        cx: &App,
    ) {
        let thread = self.thread.read(cx);
        telemetry::event!(
            "Agent Turn Completed",
            agent = thread.connection().telemetry_id(),
            session = thread.session_id().clone(),
            parent_session_id = thread.parent_session_id().map(|id| id.to_string()),
            model = self.current_model_id(cx),
            mode = self.current_mode_id(cx),
            status = Self::activity_completion_status(stop_reason.as_ref()),
            turn_time_ms = duration.unwrap_or_default().as_millis(),
            side = crate::agent_sidebar_side(cx)
        );
    }

    fn activity_completion_status(stop_reason: Option<&acp_v2::StopReason>) -> &'static str {
        match stop_reason {
            Some(acp_v2::StopReason::EndTurn) => "success",
            Some(acp_v2::StopReason::Cancelled) => "cancelled",
            Some(
                acp_v2::StopReason::MaxTokens
                | acp_v2::StopReason::MaxTurnRequests
                | acp_v2::StopReason::Refusal
                | acp_v2::StopReason::Error(_),
            ) => "failure",
            _ => "unknown",
        }
    }

    pub(crate) fn in_flight_prompt(&self, cx: &App) -> Option<Arc<[acp_v2::ContentBlock]>> {
        let record = self.thread.read(cx);
        let record = record.submission(self.current_submission?)?;
        (!matches!(record.state, SubmissionState::Completed)).then(|| record.content.clone())
    }

    fn submission_text_parts<'a>(
        content: &'a [acp_v2::ContentBlock],
        separator: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let mut previous_text = None;
        content.iter().flat_map(move |block| {
            let is_text = matches!(block, acp_v2::ContentBlock::Text(_));
            let separate = previous_text
                .replace(is_text)
                .is_some_and(|previous| !(previous && is_text));
            let text = match block {
                acp_v2::ContentBlock::Text(text) => text.text.as_str(),
                acp_v2::ContentBlock::ResourceLink(link) => link.name.as_str(),
                acp_v2::ContentBlock::Resource(resource) => match &resource.resource {
                    acp_v2::EmbeddedResourceResource::TextResourceContents(resource) => {
                        resource.uri.as_str()
                    }
                    acp_v2::EmbeddedResourceResource::BlobResourceContents(resource) => {
                        resource.uri.as_str()
                    }
                    _ => "[Resource attachment]",
                },
                acp_v2::ContentBlock::Image(_) => "[Image attachment]",
                acp_v2::ContentBlock::Audio(_) => "[Audio attachment]",
                _ => "[Unsupported attachment]",
            };
            separate
                .then_some(separator)
                .into_iter()
                .chain(std::iter::once(text))
        })
    }

    fn restore_submission(
        &mut self,
        submission_id: SubmissionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.message_editor.read(cx).text(cx).is_empty() {
            return;
        }
        let content = self
            .thread
            .read(cx)
            .submission(submission_id)
            .and_then(|record| {
                matches!(
                    record.state,
                    SubmissionState::Failed(_) | SubmissionState::Cancelled
                )
                .then(|| record.content.to_vec())
            });
        if let Some(content) = content {
            if !content.iter().all(acp_thread::content::can_convert_to_v1) {
                self.handle_thread_error(
                    anyhow!(
                        "This saved submission contains unsupported content and cannot be restored. The original submission has been kept."
                    ),
                    cx,
                );
                return;
            }
            self.message_editor.update(cx, |editor, cx| {
                editor.set_message(content, window, cx);
            });
            // The editor is not a lossless ACP round trip. Keep the original until explicit discard.
            cx.notify();
        }
    }

    pub(crate) fn sync_submission_reveal(
        &mut self,
        submission_id: SubmissionId,
        cx: &mut Context<Self>,
    ) {
        let is_unsettled = self
            .thread
            .read(cx)
            .submission(submission_id)
            .is_some_and(|record| {
                matches!(
                    record.state,
                    SubmissionState::Pending | SubmissionState::Accepted { echoed: false, .. }
                )
            });
        if !is_unsettled {
            self.revealed_unsettled_submissions.remove(&submission_id);
            self.submission_reveal_tasks.remove(&submission_id);
            return;
        }
        if self.revealed_unsettled_submissions.contains(&submission_id)
            || self.submission_reveal_tasks.contains_key(&submission_id)
        {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(UNSETTLED_SUBMISSION_REVEAL_DELAY)
                .await;
            this.update(cx, |this, cx| {
                this.submission_reveal_tasks.remove(&submission_id);
                this.revealed_unsettled_submissions.insert(submission_id);
                cx.notify();
            })
            .log_err();
        });
        self.submission_reveal_tasks.insert(submission_id, task);
    }

    fn render_recoverable_submissions(&self, cx: &mut Context<Self>) -> Option<Stateful<Div>> {
        let submissions = {
            let thread = self.thread.read(cx);
            if !thread.uses_reported_activity() {
                return None;
            }
            thread
                .recoverable_submissions()
                .filter(|(submission_id, record)| {
                    !matches!(
                        record.state,
                        SubmissionState::Pending | SubmissionState::Accepted { echoed: false, .. }
                    ) || self.revealed_unsettled_submissions.contains(submission_id)
                })
                .map(|(submission_id, record)| {
                    let (status, detail, settled): (SharedString, Option<SharedString>, bool) =
                        match &record.state {
                            SubmissionState::Pending => ("Sending…".into(), None, false),
                            SubmissionState::Accepted { echoed: false, .. } => (
                                "Waiting…".into(),
                                Some("The agent accepted this message but hasn't shown it yet.".into()),
                                false,
                            ),
                            SubmissionState::Disconnected { receipt: Some(_) } => (
                                "Connection lost".into(),
                                Some("The agent accepted this message, then the connection was lost.".into()),
                                true,
                            ),
                            SubmissionState::Disconnected { receipt: None } => (
                                "Connection lost".into(),
                                Some("The agent may already have acted on this message. Sending it again could run the same work twice.".into()),
                                true,
                            ),
                            SubmissionState::Failed(error) => (
                                "Failed".into(),
                                Some(util::truncate_and_trailoff(error, 500).into()),
                                true,
                            ),
                            SubmissionState::Cancelled => ("Cancelled".into(), None, true),
                            _ => ("Message".into(), None, false),
                        };
                    let preview: String =
                        Self::submission_text_parts(&record.content, " ")
                            .flat_map(str::chars)
                            .take(201)
                            .map(|character| if character.is_whitespace() { ' ' } else { character })
                            .collect();
                    (
                        submission_id,
                        status,
                        detail,
                        settled,
                        matches!(
                            record.state,
                            SubmissionState::Failed(_) | SubmissionState::Cancelled
                        ),
                        SharedString::from(util::truncate_and_trailoff(&preview, 200)),
                    )
                })
                .collect::<Vec<_>>()
        };
        if submissions.is_empty() {
            return None;
        }
        let rows = submissions
            .into_iter()
            .map(|(submission_id, status, detail, settled, restorable, preview)| {
                let row_id = submission_id.as_u64();
                let status_color = match (settled, restorable) {
                    (false, _) => Color::Muted,
                    (true, true) => Color::Error,
                    (true, false) => Color::Warning,
                };
                h_flex()
                    .id(("recoverable-submission", row_id))
                    .w_full()
                    .px_3()
                    .py_0p5()
                    .gap_2()
                    .child(
                        div()
                            .id(("recoverable-submission-status", row_id))
                            .flex_none()
                            .child(
                                Label::new(status)
                                    .size(LabelSize::Small)
                                    .color(status_color),
                            )
                            .when_some(detail, |this, detail| {
                                this.tooltip(Tooltip::text(detail))
                            }),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(preview)
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .single_line()
                                .truncate(),
                        ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .child(
                                div()
                                    .debug_selector(move || format!("copy-submission-{row_id}"))
                                    .child(
                                        Button::new(("copy-submission", row_id), "Copy")
                                            .label_size(LabelSize::Small)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some(record) =
                                                    this.thread.read(cx).submission(submission_id)
                                                {
                                                    let text = Self::submission_text_parts(
                                                        &record.content,
                                                        "\n",
                                                    )
                                                    .collect::<String>();
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(text),
                                                    );
                                                }
                                            })),
                                    ),
                            )
                            .when(restorable, |this| {
                                this.child(
                                    div()
                                        .debug_selector(move || {
                                            format!("restore-submission-{row_id}")
                                        })
                                        .child(
                                            Button::new(("restore-submission", row_id), "Restore")
                                                .label_size(LabelSize::Small)
                                                .tooltip(Tooltip::text("Copy into an empty composer. The saved submission is kept until discarded."))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.restore_submission(
                                                            submission_id,
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                        ),
                                )
                            })
                            .when(settled, |this| {
                                this.child(
                                    Button::new(("discard-submission", row_id), "Discard")
                                        .label_size(LabelSize::Small)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.thread.update(cx, |thread, cx| {
                                                thread.forget_submission(submission_id, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
            })
            .collect::<Vec<_>>();
        Some(
            v_flex()
                .id("recoverable-submissions")
                .py_1()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .max_h(px(120.))
                .overflow_y_scroll()
                .children(rows),
        )
    }

    /// The context circle reads live usage, so the last known value is kept with the task.
    fn persist_token_usage(&self, cx: &mut Context<Self>) {
        if self.agent_id.as_ref() != "zepi-pi" { return; }
        let session = self.thread.read(cx).session_id().to_string();
        let usage = self.thread.read(cx).token_usage().cloned();
        crate::zepi_task::remember_usage(&session, usage, cx);
    }

    pub fn update_turn_tokens(&mut self, update: OutputTokensUpdate, cx: &mut Context<Self>) {
        self.persist_token_usage(cx);
        match update {
            OutputTokensUpdate::Unchanged => {}
            OutputTokensUpdate::LegacyAdd {
                activity_generation,
                output_tokens,
            } => {
                if self.thread.read(cx).activity_generation() != activity_generation {
                    return;
                }
                if self.thread.read(cx).foreground_activity() != ForegroundActivity::Idle {
                    self.sync_reported_activity(cx);
                }
                if let Some(tokens) = &mut self.turn_fields.turn_tokens {
                    *tokens += output_tokens;
                }
            }
            OutputTokensUpdate::Snapshot {
                activity_generation,
                ..
            } => {
                if self.thread.read(cx).activity_generation() != activity_generation {
                    return;
                }
                self.sync_reported_activity(cx);
            }
        }
        self.emit_token_limit_telemetry_if_needed(cx);
    }

    fn emit_token_limit_telemetry_if_needed(&mut self, cx: &App) {
        let (ratio, agent_telemetry_id, session_id) = {
            let thread_data = self.thread.read(cx);
            let Some(token_usage) = thread_data.token_usage() else {
                return;
            };
            (
                token_usage.ratio(),
                thread_data.connection().telemetry_id(),
                thread_data.session_id().clone(),
            )
        };

        let kind = match ratio {
            acp_thread::TokenUsageRatio::Normal => {
                self.last_token_limit_telemetry = None;
                return;
            }
            acp_thread::TokenUsageRatio::Warning => "warning",
            acp_thread::TokenUsageRatio::Exceeded => "exceeded",
        };

        let should_skip = self
            .last_token_limit_telemetry
            .as_ref()
            .is_some_and(|last| *last >= ratio);
        if should_skip {
            return;
        }

        self.last_token_limit_telemetry = Some(ratio);

        telemetry::event!(
            "Agent Token Limit Warning",
            agent = agent_telemetry_id,
            session_id = session_id,
            kind = kind,
        );
    }

    // sending

    fn clear_external_source_prompt_warning(&mut self, cx: &mut Context<Self>) {
        if self.show_external_source_prompt_warning || self.external_source_prompt_needs_review {
            self.show_external_source_prompt_warning = false;
            self.finish_external_source_prompt_review(cx);
        }
    }

    fn finish_external_source_prompt_review(&mut self, cx: &mut Context<Self>) {
        self.external_source_prompt_needs_review = false;
        self._external_source_prompt_scroll_subscription = None;
        cx.notify();
    }

    fn update_external_source_prompt_review(&mut self, cx: &mut Context<Self>) {
        if !self.external_source_prompt_needs_review {
            return;
        }

        let editor = self.message_editor.read(cx).editor().clone();
        if editor.update(cx, |editor, cx| is_end_of_editor_visible(editor, cx)) {
            self.finish_external_source_prompt_review(cx);
        }
    }

    fn can_send_external_source_prompt(&mut self, cx: &mut Context<Self>) -> bool {
        self.update_external_source_prompt_review(cx);

        if !self.external_source_prompt_needs_review {
            return true;
        }

        // Bring back a dismissed warning, since it explains why sending did
        // nothing.
        if !self.show_external_source_prompt_warning {
            self.show_external_source_prompt_warning = true;
            cx.notify();
        }

        false
    }

    pub fn zepi_is_generating(&self, cx: &App) -> bool {
        self.thread.read(cx).status() != ThreadStatus::Idle
    }

    pub fn zepi_recipient(&self) -> Option<Entity<ThreadView>> {
        self.zepi_recipient.as_ref().and_then(|recipient| recipient.upgrade())
    }

    pub fn zepi_set_recipient(&mut self, recipient: Option<Entity<ThreadView>>, cx: &mut Context<Self>) {
        self.zepi_recipient = recipient.map(|view| view.downgrade());
        self.zepi_delivery_status = None;
        cx.notify();
    }

    pub(super) fn zepi_reconcile_boundary(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<_> = self.message_queue.iter().filter(|entry| entry.boundary).map(|entry| entry.delivery_id.clone()).collect();
        if ids.is_empty() { return; }
        let connection = self.thread.read(cx).connection().clone();
        let session = self.session_id.clone();
        cx.spawn(async move |this, cx| {
            for ids in ids.chunks(256) {
                let response = cx.update(|cx| connection.zepi_delivery_status(session.clone(), ids.to_vec(), cx)).await;
                this.update(cx, |this, cx| {
                    match response {
                        Ok(response) => {
                            if let Some(rows) = response["deliveries"].as_array() {
                                for row in rows {
                                    if let (Some(id), Some(state)) = (row["id"].as_str(), row["state"].as_str()) {
                                        if state != "running" { this.zepi_delivery_settled(id, state == "completed", cx); }
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            for id in ids { this.zepi_delivery_settled(id, false, cx); }
                            this.zepi_delivery_status = Some(format!("Check agent history before resending: {error}").into());
                            cx.notify();
                        }
                    }
                }).ok();
            }
        }).detach();
    }

    pub(super) fn zepi_delivery_settled(&mut self, id: &str, completed: bool, cx: &mut Context<Self>) {
        self.message_queue.finish_delivery(id, completed);
        if completed {
            self.message_queue.reconcile(&serde_json::json!({"deliveries":[{"id":id,"state":"completed"}]}));
        }
        let _ = self.zepi_persist_queue(cx);
        cx.notify();
    }

    pub fn zepi_send_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.message_editor.read(cx).is_empty(cx) || self.is_loading_contents { return; }
        let selected = self.zepi_recipient();
        let thread = selected.as_ref().map(|recipient| recipient.read(cx).thread.clone()).unwrap_or_else(|| self.thread.clone());
        let recipient = selected.unwrap_or_else(|| cx.entity());
        let target = thread.read(cx).title().unwrap_or_else(|| "Main agent".into());
        let session_id = thread.read(cx).session_id().clone();
        let connection = thread.read(cx).connection().clone();
        let editor = self.message_editor.clone();
        let snapshot = editor.read(cx).text(cx);
        let is_command = snapshot.trim_start().starts_with('/');
        let contents = self.resolve_message_contents(&editor, cx);
        self.is_loading_contents = true;
        self.zepi_delivery_status = Some(format!("Sending to {target}…").into());
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let mut delivery_id = None;
            let result: Result<()> = async {
                let (content, tracked_buffers) = contents.await?;
                if content.is_empty() { return Ok(()); }
                let (id, queue_id, persisted) = recipient.update_in(cx, |recipient, window, cx| {
                    recipient.add_to_queue(content.clone(), tracked_buffers, window, cx);
                    let id = recipient.message_queue.last_id().unwrap();
                    let delivery_id = recipient.message_queue.entry_by_id(id).unwrap().delivery_id.clone();
                    if is_command {
                        // pi.steer does not execute slash commands. Preserve command
                        // dispatch and give it first place after the current turn.
                        recipient.message_queue.prioritize(id);
                    } else {
                        let mut entry = recipient.message_queue.remove(id).unwrap();
                        entry.boundary = true;
                        recipient.message_queue.begin_delivery(entry);
                    }
                    let persisted = recipient.zepi_persist_queue(cx);
                    cx.notify();
                    (delivery_id, id, persisted)
                })?;
                delivery_id = Some(id.clone());
                persisted.await.map_err(anyhow::Error::msg)?;
                if is_command {
                    recipient.update_in(cx, |recipient, window, cx| {
                        if !recipient.zepi_is_generating(cx) { recipient.send_queued_message_now(queue_id, window, cx); }
                    })?;
                } else {
                    let mut request = acp_v2::PromptRequest::new(session_id, content.clone());
                    request.meta = Some(acp_v2::Meta::from_iter([("zepiDeliveryId".into(), id.clone().into())]));
                    let injected = cx.update(|_, cx| connection.zepi_send_next(request, cx))?.await?;
                    if !injected {
                        let response = acp_thread::legacy_prompt_response(
                            thread.update(cx, |thread, cx| thread.zepi_send_delivery(content, false, id.clone(), cx)),
                        )
                        .await?;
                        recipient.update(cx, |recipient, cx| recipient.zepi_delivery_settled(&id, response.is_some_and(|response| response.stop_reason == acp_v1::StopReason::EndTurn), cx));
                    }
                }
                this.update_in(cx, |this, window, cx| {
                    if editor.read(cx).text(cx) == snapshot { editor.update(cx, |editor, cx| editor.clear(window, cx)); }
                    this.zepi_recipient = None;
                    this.zepi_delivery_status = is_command.then(|| format!("Command queued first for {target}").into());
                })?;
                Ok(())
            }.await;
            if result.is_err() {
                if let Some(id) = delivery_id { recipient.update(cx, |recipient, cx| recipient.zepi_delivery_settled(&id, false, cx)); }
            }
            this.update(cx, |this, cx| {
                this.is_loading_contents = false;
                if let Err(error) = result { this.zepi_delivery_status = Some(format!("Message not delivered: {error}").into()); }
                cx.notify();
            }).ok();
        }).detach();
    }

    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_loading_contents && !self.message_editor.read(cx).is_empty(cx) {
            if let Some(recipient) = self.zepi_recipient() {
                let editor = self.message_editor.clone();
                let snapshot = editor.read(cx).text(cx);
                let contents = self.resolve_message_contents(&editor, cx);
                self.is_loading_contents = true;
                cx.spawn_in(window, async move |this, cx| {
                    let result: Result<()> = async {
                        let (content, tracked_buffers) = contents.await?;
                        if content.is_empty() { return Ok(()); }
                        recipient.update_in(cx, |recipient, window, cx| {
                            recipient.message_queue.resume();
                            if recipient.zepi_is_generating(cx) {
                                recipient.add_to_queue(content, tracked_buffers, window, cx);
                            } else {
                                recipient.send_content(Task::ready(Ok(Some((content, tracked_buffers)))), false, window, cx);
                            }
                        })?;
                        this.update_in(cx, |this, window, cx| {
                            if editor.read(cx).text(cx) == snapshot { editor.update(cx, |editor, cx| editor.clear(window, cx)); }
                            this.zepi_recipient = None;
                            this.zepi_delivery_status = Some("Message submitted to selected agent".into());
                        })?;
                        Ok(())
                    }.await;
                    this.update(cx, |this, cx| {
                        this.is_loading_contents = false;
                        if let Err(error) = result { this.zepi_delivery_status = Some(format!("Message not delivered: {error}").into()); }
                        cx.notify();
                    }).ok();
                }).detach();
                cx.notify();
                return;
            }
        }

        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            self.handle_thread_error(
                anyhow!(
                    "This draft contains unsupported content and cannot be edited or sent. Discard the draft to write a new message."
                ),
                cx,
            );
            return;
        }
        if self.is_loading_contents {
            return;
        }

        if !self.can_send_external_source_prompt(cx) {
            return;
        }

        let thread = &self.thread;
        let message_editor = self.message_editor.clone();

        let is_editor_empty = message_editor.read(cx).is_empty(cx);
        let is_generating = thread.read(cx).status() == ThreadStatus::Generating;

        if is_editor_empty {
            if self.message_queue.can_fast_track()
                && let Some(id) = self.message_queue.first_id()
                && !self.validate_queued_entry(id, cx)
            {
                return;
            }
            if let Some(entry) = self.message_queue.try_fast_track(is_generating) {
                self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Manual, window, cx);
            }
            return;
        }

        if self.try_pi_thread_copy_command(window, cx) {
            return;
        }

        if is_generating {
            cx.emit(AcpThreadViewEvent::Interacted);
            self.queue_message(message_editor, window, cx);
            return;
        }

        let text = message_editor.read(cx).text(cx);
        let text = text.trim();
        if self.agent_id.as_ref() != "zepi-pi" && (text == "/login" || text == "/logout") {
            let connection = thread.read(cx).connection().clone();
            let can_login = connection
                .auth_methods()
                .iter()
                .any(acp_thread::auth_methods::is_supported);
            // Does the agent have a specific logout command? Prefer that in case they need to reset internal state.
            let logout_supported = text == "/logout"
                && self
                    .session_capabilities
                    .read()
                    .available_commands()
                    .iter()
                    .any(|available_command| available_command.name() == "logout");
            if can_login && !logout_supported {
                message_editor.update(cx, |editor, cx| editor.clear(window, cx));
                self.clear_external_source_prompt_warning(cx);

                let connection = self.thread.read(cx).connection().clone();
                window.defer(cx, {
                    let server_view = self.server_view.clone();
                    move |window, cx| {
                        ConversationView::handle_auth_required(
                            server_view.clone(),
                            AuthRequired::new(),
                            connection,
                            None,
                            window,
                            cx,
                        );
                    }
                });
                cx.notify();
                return;
            }
        }

        // A built-in command (e.g. `/compact`): run the bare command without
        // echoing it as a user message, and queue any trailing text the user
        // typed so it isn't silently dropped.
        let native_command =
            leading_native_command(text, self.session_capabilities.read().available_commands());
        if let Some(command_name) = native_command {
            cx.emit(AcpThreadViewEvent::Interacted);
            self.send_command_queueing_remainder(message_editor, command_name, window, cx);
            return;
        }

        cx.emit(AcpThreadViewEvent::Interacted);
        self.send_impl(message_editor, window, cx)
    }

    fn try_pi_thread_copy_command(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.agent_id.as_ref() != "zepi-pi" {
            return false;
        }
        let editor = self.message_editor.read(cx);
        let text = editor.text(cx);
        let text = text.trim();
        let (command, argument) = text.split_at(text.find(char::is_whitespace).unwrap_or(text.len()));
        if !matches!(command, "/clone" | "/fork") {
            return false;
        }
        let argument = argument.trim();
        let thread = self.thread.read(cx);
        let error = if !matches!(editor.draft_content_blocks_snapshot(cx).as_slice(), [acp_v2::ContentBlock::Text(block)] if block.text.trim() == text) {
            Some("Thread copy commands do not accept attachments")
        } else if command == "/clone" && !argument.is_empty() {
            Some("Usage: /clone (no arguments)")
        } else if thread.status() != ThreadStatus::Idle
            && !(thread.status() == ThreadStatus::Generating && command == "/fork" && !argument.is_empty())
        {
            Some("Wait for the current run to finish or use Fork from Here on a saved message")
        } else if thread.is_draft_thread() || thread.parent_session_id().is_some() {
            Some("Only saved pi threads can be copied")
        } else {
            None
        };
        if let Some(error) = error {
            AgentPanel::show_deferred_toast(&self.workspace, error, cx);
            return true;
        }
        let Some((work_dirs, panel)) = thread.work_dirs().cloned().zip(
            self.workspace.upgrade().and_then(|workspace| workspace.read(cx).panel::<AgentPanel>(cx)),
        ) else {
            AgentPanel::show_deferred_toast(&self.workspace, "Thread workspace is unavailable", cx);
            return true;
        };
        let session_id = thread.session_id().clone();
        let pick_message = command == "/fork" && argument.is_empty();
        let message_id = (!argument.is_empty()).then(|| argument.to_owned());
        self.message_editor.update(cx, |editor, cx| editor.clear(window, cx));
        window.defer(cx, move |window, cx| {
            panel.update(cx, |panel, cx| {
                panel.zepi_copy_thread(session_id, work_dirs, message_id, pick_message, window, cx);
            });
        });
        true
    }

    /// Sends a bare `/command` turn and queues everything the user typed after
    /// it as a follow-up message. The queued remainder auto-processes when the
    /// command turn stops, so e.g. `/compact do X` compacts and then runs `do X`
    /// rather than discarding it.
    fn send_command_queueing_remainder(
        &mut self,
        message_editor: Entity<MessageEditor>,
        command_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Resolve the editor contents before clearing it: the resolve task
        // reads the editor lazily, so clearing first would wipe the contents.
        let contents = self.resolve_message_contents(&message_editor, cx);
        self.thread_error.take();
        self.thread_feedback.clear();
        self.editing_message.take();

        cx.spawn_in(window, async move |this, cx| {
            let (mut content, tracked_buffers) = contents.await?;

            cx.update(|window, cx| {
                message_editor.update(cx, |message_editor, cx| {
                    message_editor.clear(window, cx);
                });
            })?;

            // Strip the leading `/command` from the first text block; whatever
            // remains (including any later mention blocks) becomes the queued
            // follow-up message.
            if let Some(acp_v2::ContentBlock::Text(text_content)) = content.first_mut() {
                text_content.text = strip_leading_command(&text_content.text, &command_name);
            }
            if matches!(
                content.first(),
                Some(acp_v2::ContentBlock::Text(text)) if text.text.trim().is_empty()
            ) {
                content.remove(0);
            }

            let command_block =
                acp_v2::ContentBlock::Text(acp_v2::TextContent::new(format!("/{command_name}")));

            this.update_in(cx, |this, window, cx| {
                // Queue the remainder first, then start the command turn; the
                // queue auto-processes when the command turn stops.
                if !content.is_empty() {
                    this.add_to_queue(content, tracked_buffers, window, cx);
                }
                this.send_content(
                    Task::ready(Ok(Some((vec![command_block], Vec::new())))),
                    true,
                    window,
                    cx,
                );
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub fn send_impl(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let contents = self.resolve_message_contents(&message_editor, cx);

        self.thread_error.take();
        self.thread_feedback.clear();
        self.editing_message.take();
        // Sending a message is active engagement: un-freeze the queue if it
        // was paused by a manual stop.
        self.message_queue.resume();

        if self.should_be_following {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .ok();
        }

        let contents_task = cx.spawn_in(window, async move |_this, cx| {
            let (contents, tracked_buffers) = contents.await?;

            if contents.is_empty() {
                return Ok(None);
            }

            let _ = cx.update(|window, cx| {
                message_editor.update(cx, |message_editor, cx| {
                    message_editor.clear(window, cx);
                });
            });

            Ok(Some((contents, tracked_buffers)))
        });

        self.send_content(contents_task, false, window, cx);
    }

    pub fn send_content(
        &mut self,
        contents_task: Task<
            anyhow::Result<Option<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>>,
        >,
        is_native_command: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zepi_send_content(contents_task, is_native_command, None, window, cx);
    }

    fn zepi_send_content(
        &mut self,
        contents_task: Task<anyhow::Result<Option<(Vec<acp_v2::ContentBlock>, Vec<Entity<Buffer>>)>>>,
        is_native_command: bool,
        delivery_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let zepi_follow_tail = self.list_state.is_near_end(gpui::px(64.)).unwrap_or(true);
        let session_id = self.thread.read(cx).session_id().clone();
        let parent_session_id = self.thread.read(cx).parent_session_id().cloned();
        let agent_telemetry_id = self.thread.read(cx).connection().telemetry_id();
        let is_first_message = self.thread.read(cx).entries().is_empty();
        let thread = self.thread.downgrade();

        self.is_loading_contents = true;

        let model_id = self.current_model_id(cx);
        let mode_id = self.current_mode_id(cx);
        let guard = cx.new(|_| ());
        cx.observe_release(&guard, |this, _guard, cx| {
            this.is_loading_contents = false;
            cx.notify();
        })
        .detach();

        let side = crate::agent_sidebar_side(cx);

        let sending_id = delivery_id.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let Some((contents, tracked_buffers)) = contents_task.await? else {
                return Ok(true);
            };

            let uses_reported_activity =
                thread.read_with(cx, |thread, _| thread.uses_reported_activity())?;
            let generation = this.update(cx, |this, cx| {
                this.clear_external_source_prompt_warning(cx);
                this.thread_error.take();
                (!uses_reported_activity).then(|| this.start_turn(cx))
            })?;

            this.update_in(cx, |this, _window, cx| {
                this.set_editor_is_expanded(false, cx);
            })?;

            let _ = this.update(cx, |this, cx| {
                // keep the reading position when the user sent from mid-thread
                if zepi_follow_tail {
                    this.list_state.scroll_to_end();
                }
                cx.notify();
            });

            let _stop_turn = (!uses_reported_activity).then(|| {
                let this = this.clone();
                let mut cx = cx.clone();
                defer(move || {
                    this.update(&mut cx, |this, cx| {
                        if let Some(generation) = generation {
                            this.stop_turn(generation, cx);
                        }
                        cx.notify();
                    })
                    .ok();
                })
            });
            if is_first_message && thread.read_with(cx, |thread, _cx| thread.title().is_none())? {
                let mut text = String::new();
                let mut previous_text = false;
                for block in &contents {
                    let is_text = matches!(block, acp_v2::ContentBlock::Text(_));
                    match block {
                        acp_v2::ContentBlock::Text(content) => {
                            if !previous_text && !text.is_empty() {
                                text.push(' ');
                            }
                            text.push_str(&content.text);
                        }
                        acp_v2::ContentBlock::ResourceLink(link) => {
                            if !text.is_empty() {
                                text.push(' ');
                            }
                            text.push('@');
                            text.push_str(&link.name);
                        }
                        _ => {}
                    }
                    previous_text = is_text;
                }
                let text = text.lines().next().unwrap_or("").trim();
                if !text.is_empty() {
                    let title: SharedString = util::truncate_and_trailoff(text, 200).into();
                    thread.update(cx, |thread, cx| {
                        thread.set_provisional_title(title, cx);
                    })?;
                }
            }

            let turn_start_time = Instant::now();
            let send = thread.update(cx, |thread, cx| {
                thread.action_log().update(cx, |action_log, cx| {
                    for buffer in tracked_buffers {
                        action_log.buffer_read(buffer, cx)
                    }
                });
                drop(guard);

                telemetry::event!(
                    "Agent Message Sent",
                    agent = agent_telemetry_id,
                    session = session_id,
                    parent_session_id = parent_session_id.as_ref().map(|id| id.to_string()),
                    model = model_id,
                    mode = mode_id,
                    side = side
                );

                if let Some(id) = sending_id {
                    thread.zepi_send_delivery(contents, is_native_command, id, cx)
                } else if is_native_command {
                    thread.send_command(contents, cx)
                } else {
                    thread.send(contents, cx)
                }
            })?;
            let submission_id = send.id;

            let _ = this.update(cx, |this, cx| {
                this.current_submission = Some(submission_id);
                this.sync_generating_indicator(cx);
                cx.notify();
            });

            let res = send.await;
            let delivered = matches!(&res, Ok(Some(_)));
            let turn_time_ms = turn_start_time.elapsed().as_millis();
            drop(_stop_turn);
            if !uses_reported_activity {
                let status = if res.is_ok() { "success" } else { "failure" };
                telemetry::event!(
                    "Agent Turn Completed",
                    agent = agent_telemetry_id,
                    session = session_id,
                    parent_session_id = parent_session_id.as_ref().map(|id| id.to_string()),
                    model = model_id,
                    mode = mode_id,
                    status,
                    turn_time_ms,
                    side = side
                );
            }
            this.update(cx, |this, cx| {
                // Cancellation can return control to the UI before this response settles.
                if this.current_submission != Some(submission_id)
                    || generation
                        .is_some_and(|generation| this.turn_fields.turn_generation != generation)
                {
                    if let Err(error) = res {
                        log::debug!("Ignoring error from a superseded agent send: {error:#}");
                    }
                    return;
                }
                match res {
                    Ok(Some(SubmissionResponse::LegacyCompleted(_))) => {
                        this.current_submission.take();
                        this.sync_follow_agent_state(cx);
                    }
                    Ok(Some(SubmissionResponse::Accepted(_))) => {}
                    Ok(None) => {}
                    Err(error) => this.handle_thread_error(error, cx),
                }
            })?;
            anyhow::Ok(delivered)
        });

        cx.spawn(async move |this, cx| {
            let result = task.await;
            if let Some(id) = delivery_id {
                this.update(cx, |this, cx| {
                    this.message_queue.finish_delivery(&id, matches!(&result, Ok(true)));
                    let _ = this.zepi_persist_queue(cx);
                    cx.notify();
                }).ok();
            }
            if let Err(err) = result {
                this.update(cx, |this, cx| {
                    this.handle_thread_error(err, cx);
                })
                .ok();
            }
        })
        .detach();
    }

    pub fn interrupt_and_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.zepi_recipient().is_some() {
            self.zepi_send_next(window, cx);
            return;
        }
        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            self.handle_thread_error(
                anyhow!(
                    "This draft contains unsupported content and cannot be edited or sent. Discard the draft to write a new message."
                ),
                cx,
            );
            return;
        }
        if self.is_loading_contents {
            return;
        }

        if !self.can_send_external_source_prompt(cx) {
            return;
        }

        cx.emit(AcpThreadViewEvent::Interacted);

        let message_editor = self.message_editor.clone();
        if self.thread.read(cx).status() == ThreadStatus::Idle {
            self.send_impl(message_editor, window, cx);
            return;
        }

        self.stop_current_and_send_new_message(message_editor, window, cx);
    }

    fn stop_current_and_send_new_message(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.clone();
        self.message_queue.pause();

        let cancelled = thread.update(cx, |thread, cx| thread.cancel(cx));

        cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = cancelled.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
                return;
            }

            this.update_in(cx, |this, window, cx| {
                this.send_impl(message_editor, window, cx);
            })
            .log_err();
        })
        .detach();
    }

    pub(crate) fn handle_thread_error(
        &mut self,
        error: impl Into<ThreadError>,
        cx: &mut Context<Self>,
    ) {
        let error = error.into();
        self.emit_thread_error_telemetry(&error, cx);
        self.thread_error = Some(error);
        self.thread_error_markdown = None;
        cx.notify();
    }

    fn emit_thread_error_telemetry(&self, error: &ThreadError, cx: &mut Context<Self>) {
        let (error_kind, acp_error_code, message): (&str, Option<SharedString>, SharedString) =
            match error {
                ThreadError::ZedPaymentRequired => (
                    "payment_required",
                    None,
                    "You reached your free usage limit. Upgrade to Zed Pro for more prompts."
                        .into(),
                ),
                ThreadError::Refusal => {
                    let model_or_agent_name = self.current_model_name(cx);
                    let message = format!(
                        "{} refused to respond to this prompt. This can happen when a model believes the prompt violates its content policy or safety guidelines, so rephrasing it can sometimes address the issue.",
                        model_or_agent_name
                    );
                    ("refusal", None, message.into())
                }
                ThreadError::DataRetentionConsentRequired => {
                    let message = format!(
                        "{} is not available with Zero Data Retention.",
                        self.current_model_name(cx)
                    );
                    ("data_retention_consent_required", None, message.into())
                }
                ThreadError::AuthenticationRequired(message) => {
                    ("authentication_required", None, message.clone())
                }
                ThreadError::RateLimitExceeded { provider } => (
                    "rate_limit_exceeded",
                    None,
                    format!("{provider}'s rate limit was reached.").into(),
                ),
                ThreadError::ServerOverloaded { provider } => (
                    "server_overloaded",
                    None,
                    format!("{provider}'s servers are temporarily unavailable.").into(),
                ),
                ThreadError::PromptTooLarge => (
                    "prompt_too_large",
                    None,
                    "Context too large for the model's context window.".into(),
                ),
                ThreadError::NoCredentials { provider } => (
                    "no_api_key",
                    None,
                    format!("No credentials configured for {provider}.").into(),
                ),
                ThreadError::StreamError { provider } => (
                    "stream_error",
                    None,
                    format!("Connection to {provider}'s API was interrupted.").into(),
                ),
                ThreadError::AuthenticationFailed { provider } => (
                    "invalid_api_key",
                    None,
                    format!("Authentication with {provider} failed.").into(),
                ),
                ThreadError::PermissionDenied { provider, message } => (
                    "permission_denied",
                    None,
                    message.clone().unwrap_or_else(|| {
                        format!(
                            "{provider}'s API rejected the request due to insufficient permissions."
                        )
                        .into()
                    }),
                ),
                ThreadError::ProviderRejection { message } => {
                    ("provider_rejection", None, message.clone())
                }
                ThreadError::MaxOutputTokens => (
                    "max_output_tokens",
                    None,
                    "Model reached its maximum output length.".into(),
                ),
                ThreadError::NoModelSelected => {
                    ("no_model_selected", None, "No model selected.".into())
                }
                ThreadError::ApiError { provider } => (
                    "api_error",
                    None,
                    format!("{provider}'s API returned an unexpected error.").into(),
                ),
                ThreadError::Other {
                    acp_error_code,
                    message,
                } => ("other", acp_error_code.clone(), message.clone()),
            };

        let agent_telemetry_id = self.thread.read(cx).connection().telemetry_id();
        let session_id = self.thread.read(cx).session_id().clone();
        let parent_session_id = self
            .thread
            .read(cx)
            .parent_session_id()
            .map(|id| id.to_string());

        telemetry::event!(
            "Agent Panel Error Shown",
            agent = agent_telemetry_id,
            session_id = session_id,
            parent_session_id = parent_session_id,
            kind = error_kind,
            acp_error_code = acp_error_code,
            message = message,
        );
    }

    pub fn cancel_generation(&mut self, cx: &mut Context<Self>) {
        self.thread_retry_status.take();
        self.thread_error.take();
        self.message_queue.pause();
        self._cancel_task = Some(self.cancel_thread(&self.thread, cx));
        self.sync_generating_indicator(cx);
        cx.notify();
    }

    fn cancel_tool_call(&self, tool_call_id: acp_v2::ToolCallId, cx: &mut Context<Self>) {
        let cancellation = self
            .thread
            .update(cx, |thread, cx| thread.cancel_tool_call(&tool_call_id, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn cancel_terminal(&self, terminal_id: acp_v2::TerminalId, cx: &mut Context<Self>) {
        let cancellation = self
            .thread
            .update(cx, |thread, cx| thread.cancel_terminal(&terminal_id, cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
        .detach();
    }

    fn cancel_thread(&self, thread: &Entity<AcpThread>, cx: &mut Context<Self>) -> Task<()> {
        let cancellation = thread.update(cx, |thread, cx| thread.cancel(cx));
        cx.spawn(async move |this, cx| {
            if let Err(error) = cancellation.await {
                this.update(cx, |this, cx| this.handle_thread_error(error, cx))
                    .log_err();
            }
        })
    }

    pub fn retry_generation(&mut self, cx: &mut Context<Self>) {
        self.thread_error.take();

        let thread = &self.thread;
        if !thread.read(cx).can_retry(cx) {
            return;
        }

        let task = thread.update(cx, |thread, cx| thread.retry(cx));
        let submission_id = task.id;
        self.current_submission = Some(submission_id);
        cx.emit(AcpThreadViewEvent::Interacted);
        self.sync_generating_indicator(cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;

            this.update(cx, |this, cx| {
                if this.current_submission != Some(submission_id) {
                    return;
                }
                match result {
                    Err(error) => this.handle_thread_error(error, cx),
                    Ok(Some(SubmissionResponse::LegacyCompleted(_))) => {
                        this.current_submission = None;
                    }
                    Ok(Some(SubmissionResponse::Accepted(_)) | None) => {}
                }
            })
        })
        .detach();
    }

    pub fn regenerate(
        &mut self,
        entry_ix: usize,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_loading_contents || !self.can_edit_user_message(entry_ix, cx) {
            return;
        }
        if self.agent_id.as_ref() == "zepi-pi" {
            let contents = self.resolve_message_contents(&message_editor, cx);
            self.is_loading_contents = true;
            cx.spawn_in(window, async move |this, cx| {
                let result = contents.await;
                this.update_in(cx, |this, window, cx| {
                    this.is_loading_contents = false;
                    match result {
                        Ok((content, buffers)) if !content.is_empty() => {
                            this.cancel_editing(&Default::default(), window, cx);
                            cx.emit(AcpThreadViewEvent::Interacted);
                            if this.zepi_is_generating(cx) {
                                this.add_to_queue(content, buffers, window, cx);
                            } else {
                                this.send_content(Task::ready(Ok(Some((content, buffers)))), false, window, cx);
                            }
                        }
                        Err(error) => this.zepi_delivery_status = Some(format!("Message not sent: {error}").into()),
                        _ => {}
                    }
                    cx.notify();
                }).ok();
            }).detach();
            return;
        }
        let thread = self.thread.clone();

        let Some(client_id) = thread.update(cx, |thread, _| {
            thread
                .entries()
                .get(entry_ix)?
                .user_message()?
                .client_id
                .clone()
        }) else {
            return;
        };

        cx.spawn_in(window, async move |this, cx| {
            // Check if there are any edits from prompts before the one being regenerated.
            //
            // If there are, we keep/accept them since we're not regenerating the prompt that created them.
            //
            // If editing the prompt that generated the edits, they are auto-rejected
            // through the `rewind` function in the `acp_thread`.
            //
            // Subagent edits never show up as diffs in the parent thread's entries (they
            // are only forwarded to the parent's action log), so treat any earlier
            // subagent tool call as potentially having edits. Keeping all edits is a
            // no-op when the subagent didn't make any.
            let has_earlier_edits = thread.read_with(cx, |thread, _| {
                thread.entries().iter().take(entry_ix).any(|entry| {
                    entry.diffs().next().is_some()
                        || matches!(
                            entry,
                            AgentThreadEntry::ToolCall(tool_call) if tool_call.is_subagent()
                        )
                })
            });

            if has_earlier_edits {
                thread.update(cx, |thread, cx| {
                    thread.action_log().update(cx, |action_log, cx| {
                        action_log.keep_all_edits(None, cx);
                    });
                });
            }

            thread
                .update(cx, |thread, cx| thread.rewind(client_id, cx))
                .await?;
            this.update_in(cx, |thread, window, cx| {
                // Rewind can outlive a source update that replaces the editor with a fallback.
                if message_editor.read(cx).editor().read(cx).read_only(cx) {
                    thread.handle_thread_error(
                        anyhow!(
                            "The conversation was rewound, but the message became read-only and was not resent."
                        ),
                        cx,
                    );
                    return;
                }
                cx.emit(AcpThreadViewEvent::Interacted);
                thread.send_impl(message_editor, window, cx);
                thread.activation_focus_handle(cx).focus(window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    // message queueing

    fn queue_message(
        &mut self,
        message_editor: Entity<MessageEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_idle = self.thread.read(cx).status() == acp_thread::ThreadStatus::Idle;

        if is_idle {
            self.send_impl(message_editor, window, cx);
            return;
        }

        let contents = self.resolve_message_contents(&message_editor, cx);

        cx.spawn_in(window, async move |this, cx| {
            let (content, tracked_buffers) = contents.await?;

            if content.is_empty() {
                return Ok::<(), anyhow::Error>(());
            }

            this.update_in(cx, |this, window, cx| {
                this.add_to_queue(content, tracked_buffers, window, cx);
                message_editor.update(cx, |message_editor, cx| {
                    message_editor.clear(window, cx);
                });
            })?;
            Ok(())
        })
        .detach_and_log_err(cx);
    }

    pub(super) fn zepi_persist_queue(&mut self, cx: &mut Context<Self>) -> futures::future::Shared<Task<Result<(), String>>> {
        if self.agent_id.as_ref() != "zepi-pi" || self.zepi_restoring_queue {
            return Task::ready(Ok(())).shared();
        }
        let key = crate::zepi_queue::key(self.root_thread_id, &self.session_id);
        let payload = serde_json::to_string(&self.message_queue.snapshot());
        let task = match payload {
            Ok(payload) => crate::zepi_session_store::write(crate::zepi_queue::NAMESPACE, key, payload, cx),
            Err(error) => Task::ready(Err(error.to_string())).shared(),
        };
        self.zepi_queue_write = Some(task.clone());
        let observer = task.clone();
        cx.spawn(async move |this, cx| {
            if let Err(error) = observer.await {
                this.update(cx, |this, cx| {
                    this.zepi_delivery_status = Some(format!("Queue could not be saved: {error}").into());
                    this.message_queue.pause();
                    cx.notify();
                }).ok();
            }
        }).detach();
        task
    }

    pub(super) fn zepi_restore_queue(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.agent_id.as_ref() != "zepi-pi" { return; }
        let key = crate::zepi_queue::key(self.root_thread_id, &self.session_id);
        let saved = match crate::zepi_queue::read(&key, cx) {
            Ok(saved) => saved,
            Err(error) => {
                self.zepi_delivery_status = Some(format!("Queue could not be restored: {error}").into());
                return;
            }
        };
        if saved.is_empty() { return; }
        self.zepi_restoring_queue = true;
        for saved in saved {
            self.add_to_queue(saved.content, vec![], window, cx);
            let id = self.message_queue.last_id().unwrap();
            let entry = self.message_queue.entry_by_id_mut(id).unwrap();
            entry.delivery_id = saved.delivery_id;
            entry.steer = saved.steer;
            entry.needs_review = saved.needs_review;
        }
        self.zepi_restoring_queue = false;
        self.message_queue.pause();
        let ids: Vec<_> = self.message_queue.iter().filter(|entry| entry.needs_review).map(|entry| entry.delivery_id.clone()).collect();
        if !ids.is_empty() {
            let connection = self.thread.read(cx).connection().clone();
            let session = self.session_id.clone();
            cx.spawn(async move |this, cx| {
                // Reconcile in bounded batches without replaying prompts or tools.
                for batch in ids.chunks(256) {
                    let query = cx.update(|cx| connection.zepi_delivery_status(session.clone(), batch.to_vec(), cx));
                    let result = query.await;
                    this.update(cx, |this, cx| {
                        match result {
                            Ok(result) => { this.message_queue.reconcile(&result); let _ = this.zepi_persist_queue(cx); }
                            Err(error) => { this.zepi_delivery_status = Some(format!("Check agent history before resending: {error}").into()); }
                        }
                        cx.notify();
                    }).ok();
                }
            }).detach();
        }
    }

    pub fn add_to_queue(
        &mut self,
        content: Vec<acp_v2::ContentBlock>,
        tracked_buffers: Vec<Entity<Buffer>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The ID must be allocated up front so the editor event subscription
        // can capture it before the entry (which owns the subscription) exists.
        let id = self.message_queue.next_id();

        let editor = cx.new(|cx| {
            let mut editor = MessageEditor::new(
                self.workspace.clone(),
                self.project.clone(),
                None,
                self.session_capabilities.clone(),
                self.agent_id.clone(),
                "",
                EditorMode::AutoHeight {
                    min_lines: 1,
                    max_lines: Some(10),
                },
                window,
                cx,
            );
            editor.set_read_only(true, cx);
            editor.set_source_message(content.clone(), window, cx);
            editor
        });

        let subscription =
            cx.subscribe_in(&editor, window, move |this, _editor, event, window, cx| {
                this.handle_queue_editor_event(id, event, window, cx);
            });

        self.message_queue.enqueue(QueueEntry {
            id,
            content,
            delivery_id: uuid::Uuid::new_v4().to_string(),
            needs_review: false,
            boundary: false,
            tracked_buffers,
            steer: false,
            editor,
            _subscription: subscription,
        });
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    fn handle_queue_editor_event(
        &mut self,
        id: QueueEntryId,
        event: &MessageEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MessageEditorEvent::InputAttempted {
                attempt,
                cursor_offset,
            } => {
                self.move_queued_message_to_main_editor(
                    id,
                    Some(attempt.clone()),
                    Some(*cursor_offset),
                    window,
                    cx,
                );
            }
            MessageEditorEvent::LostFocus => {
                self.save_queued_message(id, cx);
            }
            MessageEditorEvent::Cancel | MessageEditorEvent::Send => {
                window.focus(&self.message_editor.focus_handle(cx), cx);
            }
            MessageEditorEvent::SendImmediately => {
                self.send_queued_message_now(id, window, cx);
            }
            _ => {}
        }
    }

    fn save_queued_message(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        let Some(entry) = self.message_queue.entry_by_id(id) else {
            return;
        };
        if !entry
            .content
            .iter()
            .all(acp_thread::content::can_convert_to_v1)
        {
            return;
        }
        let contents_task = entry
            .editor
            .update(cx, |editor, cx| editor.contents(false, cx));

        cx.spawn(async move |this, cx| {
            let (content, tracked_buffers) = contents_task.await?;

            this.update(cx, |this, cx| {
                if let Some(entry) = this.message_queue.entry_by_id_mut(id) {
                    if !entry
                        .content
                        .iter()
                        .all(acp_thread::content::can_convert_to_v1)
                    {
                        return;
                    }
                    entry.content = content;
                    entry.tracked_buffers = tracked_buffers;
                }
                let _ = this.zepi_persist_queue(cx);
                cx.notify();
            })?;

            Ok::<(), anyhow::Error>(())
        })
        .detach_and_log_err(cx);
    }

    pub fn remove_from_queue(
        &mut self,
        id: QueueEntryId,
        cx: &mut Context<Self>,
    ) -> Option<QueueEntry> {
        let removed = self.message_queue.remove(id);
        if self.message_queue.is_empty() { self.zepi_delivery_status = None; }
        if removed.is_some() {
            self.sync_queue_flag_to_native_thread(cx);
        }
        removed
    }

    pub(super) fn move_queue_entry(&mut self, id: QueueEntryId, direction: isize, cx: &mut Context<Self>) {
        if self.message_queue.move_entry(id, direction) {
            self.sync_queue_flag_to_native_thread(cx);
            cx.notify();
        }
    }

    fn toggle_queue_entry_steer(&mut self, id: QueueEntryId, cx: &mut Context<Self>) {
        self.message_queue.toggle_steer(id);
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    pub fn sync_queue_flag_to_native_thread(&mut self, cx: &mut Context<Self>) {
        let _ = self.zepi_persist_queue(cx);
        if let Some(native_thread) = self.as_native_thread(cx) {
            // By default queued messages wait for the turn to fully complete.
            // Only a "steering" front message ends the turn at the next boundary.
            let end_at_boundary = self.message_queue.front_wants_steer()
                && self.message_queue.first().is_some_and(|entry| {
                    self.thread
                        .read(cx)
                        .validate_prompt_content(&entry.content)
                        .is_ok()
                });
            native_thread.update(cx, |thread, _| {
                thread.set_end_turn_at_next_boundary(end_at_boundary);
            });
        }
    }

    fn validate_queued_entry(&mut self, id: QueueEntryId, cx: &mut Context<Self>) -> bool {
        let Some(entry) = self.message_queue.entry_by_id(id) else {
            return false;
        };
        if let Err(error) = self.thread.read(cx).validate_prompt_content(&entry.content) {
            self.handle_thread_error(error, cx);
            return false;
        }
        true
    }

    pub fn send_queued_message_after_generation_stopped(
        &mut self,
        is_first_editor_focused: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.thread.read(cx).foreground_activity() != ForegroundActivity::Idle
            || self.is_loading_contents
        {
            return false;
        }
        if let Some(id) = self
            .message_queue
            .auto_send_candidate(is_first_editor_focused)
            .map(|entry| entry.id)
            && !self.validate_queued_entry(id, cx)
        {
            self.message_queue.pause();
        }
        if let Some(entry) = self
            .message_queue
            .on_generation_stopped(is_first_editor_focused)
        {
            self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Automatic, window, cx);
            true
        } else {
            false
        }
    }

    pub fn send_queued_message_now(
        &mut self,
        id: QueueEntryId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.validate_queued_entry(id, cx) {
            return;
        }
        if self.message_queue.entry_by_id(id).is_some_and(|entry| entry.needs_review) {
            self.move_queued_message_to_main_editor(id, None, None, window, cx);
            return;
        }
        self.message_queue.resume();
        let is_generating = self.thread.read(cx).status() == acp_thread::ThreadStatus::Generating;
        if let Some(entry) = self.message_queue.send_now(id, is_generating) {
            self.dispatch_queued_entry(entry, QueuedMessageDispatchSource::Manual, window, cx);
        }
    }

    /// The shared "actually send this entry" path, used by fast-track,
    /// auto-processing on Stopped, and "Send Now". The entry must already have
    /// been removed from the queue.
    fn dispatch_queued_entry(
        &mut self,
        entry: QueueEntry,
        source: QueuedMessageDispatchSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.zepi_delivery_status = None;
        let delivery_id = entry.delivery_id.clone();
        let content = entry.content.clone();
        let tracked_buffers = entry.tracked_buffers.clone();
        let queue_entry_id = entry.id;
        self.message_queue.begin_delivery(entry);
        let _persisted = self.zepi_persist_queue(cx);
        self.sync_queue_flag_to_native_thread(cx);

        cx.emit(AcpThreadViewEvent::Interacted);

        match source {
            QueuedMessageDispatchSource::Automatic => {}
            QueuedMessageDispatchSource::Manual => {
                self.message_editor.focus_handle(cx).focus(window, cx);
            }
        }


        // A queued message can itself be a built-in command (e.g. the user typed
        // `/compact` while a turn was generating). Detect that so we run it as a
        // command turn without echoing it as a user message, matching the
        // non-queued path.
        let is_native_command = content
            .first()
            .and_then(|block| match block {
                acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .and_then(|text| {
                leading_native_command(text, self.session_capabilities.read().available_commands())
            })
            .is_some();

        let cancelled = self.thread.update(cx, |thread, cx| thread.cancel(cx));

        let workspace = self.workspace.clone();

        let should_be_following = self.should_be_following;
        let contents_task = cx.spawn_in(window, async move |this, cx| {
            if let Err(error) = cancelled.await {
                this.update(cx, |this, cx| {
                    this.message_queue.restore_after_failed_send(queue_entry_id);
                    this.sync_queue_flag_to_native_thread(cx);
                    cx.notify();
                })
                .log_err();
                return Err(error);
            }
            if should_be_following {
                workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.follow(CollaboratorId::Agent, window, cx);
                    })
                    .ok();
            }

            Ok(Some((content.clone(), tracked_buffers)))
        });

        self.zepi_send_content(contents_task, is_native_command, Some(delivery_id), window, cx);
    }

    pub fn move_queued_message_to_main_editor(
        &mut self,
        id: QueueEntryId,
        attempt: Option<InputAttempt>,
        cursor_offset: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.message_editor.read(cx).editor().read(cx).read_only(cx) {
            self.handle_thread_error(
                anyhow!("Discard the unsupported draft before moving a queued message into the composer."),
                cx,
            );
            return false;
        }
        if self.message_queue.entry_by_id(id).is_some_and(|entry| {
            !entry
                .content
                .iter()
                .all(acp_thread::content::can_convert_to_v1)
        }) {
            self.handle_thread_error(
                anyhow!("This queued message contains unsupported content and cannot be edited."),
                cx,
            );
            return false;
        }
        let Some(queued_message) = self.remove_from_queue(id, cx) else {
            return false;
        };
        let queued_content = queued_message.content;
        let message_editor = self.message_editor.clone();

        window.focus(&message_editor.focus_handle(cx), cx);

        let adjusted_cursor_offset = if message_editor.read(cx).is_empty(cx) {
            message_editor.update(cx, |editor, cx| {
                editor.set_message(queued_content, window, cx);
            });
            cursor_offset
        } else {
            let existing_len = message_editor.read(cx).text(cx).len();
            let separator = "\n\n";
            message_editor.update(cx, |editor, cx| {
                editor.append_message(queued_content, Some(separator), window, cx);
            });
            cursor_offset.map(|offset| existing_len + separator.len() + offset)
        };

        message_editor.update(cx, |editor, cx| {
            if let Some(offset) = adjusted_cursor_offset {
                editor.set_cursor_offset(offset, window, cx);
            }
            match attempt {
                Some(InputAttempt::Text(text)) => {
                    editor.insert_text(&text, window, cx);
                }
                Some(InputAttempt::Paste(clipboard)) => {
                    editor.paste_item(&clipboard, window, cx);
                }
                None => {}
            }
        });

        cx.notify();
        true
    }

    /// Prevents `ChatWithFollow` from being propagated in case the prompt is
    /// from an external source and still need user review.
    ///
    /// Otherwise we could start the agent follow mechanism even though the
    /// message can't actually be sent.
    fn handle_message_editor_chat_with_follow(
        &mut self,
        _: &crate::ChatWithFollow,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_send_external_source_prompt(cx) {
            cx.stop_propagation();
        }
    }

    /// Gates whether the thread's message editor should toggle soft wrap based
    /// on whether the current prompt was imported and, thus, needs to be
    /// reviewed before being sent.
    ///
    /// Disabling soft wrap could end up with text overflowing horizontally,
    /// which would break the way we're currently checking whether the prompt
    /// has been reviewed, which is simply done by confirming whether the last
    /// display row is fully visible.
    fn handle_message_editor_toggle_soft_wrap(
        &mut self,
        _: &editor::actions::ToggleSoftWrap,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.external_source_prompt_needs_review {
            return;
        }

        cx.stop_propagation();
        if let Some(workspace) = self.workspace.upgrade() {
            workspace.update(cx, |workspace, cx| {
                let toast = StatusToast::new(
                    "Soft wrap is required until the prompt is reviewed.",
                    cx,
                    |toast, _| toast,
                );
                workspace.toggle_status_toast(toast, cx);
            });
        }
    }

    fn handle_message_editor_move_up(
        &mut self,
        _: &zed_actions::editor::MoveUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.message_editor.read(cx).is_empty(cx) {
            cx.propagate();
            return;
        }
        let Some(last_id) = self.message_queue.last_id() else {
            cx.propagate();
            return;
        };
        self.move_queued_message_to_main_editor(last_id, None, None, window, cx);
    }

    // editor methods

    pub fn expand_message_editor(
        &mut self,
        _: &ExpandMessageEditor,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_visible_conversation(cx) && std::env::var_os("ZEPI_ROOT").is_none() {
            return;
        }
        self.set_editor_is_expanded(!self.editor_expanded, cx);
        cx.stop_propagation();
    }

    pub fn set_editor_is_expanded(&mut self, is_expanded: bool, cx: &mut Context<Self>) {
        self.editor_expanded = is_expanded;
        self.sync_editor_mode(cx);
        cx.notify();
    }

    fn title_editor_version(editor: &Editor, cx: &App) -> Option<(gpui::EntityId, clock::Global)> {
        editor
            .buffer()
            .read(cx)
            .as_singleton()
            .map(|buffer| (buffer.entity_id(), buffer.read(cx).version()))
    }

    pub(super) fn sync_title_editor(
        &mut self,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.title_editor.read(cx).text(cx) == title
            || ThreadMetadataStore::try_global(cx).is_some_and(|store| {
                store
                    .read(cx)
                    .is_editing_title(self.root_thread_id, &self.title_editor)
            })
        {
            return;
        }
        self.title_editor_sync_version = self.title_editor.update(cx, |editor, cx| {
            editor.set_text(title, window, cx);
            Self::title_editor_version(editor, cx)
        });
    }

    pub fn handle_title_editor_event(
        &mut self,
        title_editor: &Entity<Editor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::BufferEdited => {
                if self.is_subagent() || !title_editor.read(cx).is_focused(window) {
                    return;
                }

                // BufferEdited has no origin; equal text can still be an explicit user rename.
                let version = Self::title_editor_version(title_editor.read(cx), cx);
                if version.is_some() && version == self.title_editor_sync_version {
                    return;
                }
                self.title_edited = true;
                if let Some(store) = ThreadMetadataStore::try_global(cx) {
                    store.update(cx, |store, cx| {
                        store.edit_title(self.root_thread_id, title_editor, cx);
                    });
                }
            }
            EditorEvent::Blurred => {
                let store = ThreadMetadataStore::try_global(cx)
                    .filter(|store| store.read(cx).entry(self.root_thread_id).is_some());
                if std::mem::take(&mut self.title_edited) {
                    let title = if let Some(store) = &store {
                        store.update(cx, |store, cx| {
                            store.finish_title_edit(self.root_thread_id, title_editor, cx)
                        })
                    } else {
                        let title = title_editor.read(cx).text(cx);
                        (!title.is_empty()).then(|| title.into())
                    };
                    if let Some(title) = title {
                        self.sync_renamed_title(title, window, cx);
                    }
                }
                if title_editor.read(cx).text(cx).is_empty() {
                    let title = store
                        .and_then(|store| store.read(cx).entry(self.root_thread_id)?.title())
                        .or_else(|| self.thread.read(cx).title())
                        .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into());
                    self.sync_title_editor(title, window, cx);
                }
            }
            _ => {}
        }
    }

    pub fn sync_renamed_title(&self, title: SharedString, window: &mut Window, cx: &mut App) {
        if self.is_subagent() {
            return;
        }
        let connection = self.thread.read(cx).connection().clone();
        if self.as_native_thread(cx).is_none()
            && let Some(store) = ThreadMetadataStore::try_global(cx)
            && store.read(cx).entry(self.root_thread_id).is_some()
        {
            store
                .update(cx, |store, cx| {
                    store.sync_session_title(
                        self.root_thread_id,
                        self.session_id.clone(),
                        title,
                        std::future::ready(Ok(AgentConnectedState { connection })),
                        cx,
                    )
                })
                .detach_and_notify_err(self.workspace.clone(), window, cx);
        } else {
            self.thread
                .update(cx, |thread, cx| thread.set_title(title, cx))
                .detach_and_notify_err(self.workspace.clone(), window, cx);
        }
    }

    pub fn cancel_editing(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.editing_message.take()
            && let Some(editor) = &self
                .entry_view_state
                .read(cx)
                .entry(index)
                .and_then(|e| e.message_editor())
                .cloned()
        {
            editor.update(cx, |editor, cx| {
                if let Some(user_message) = self
                    .thread
                    .read(cx)
                    .entries()
                    .get(index)
                    .and_then(|e| e.user_message())
                {
                    editor.set_source_message(
                        user_message.content.source_blocks().to_vec(),
                        window,
                        cx,
                    );
                }
            })
        };
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    pub fn authorize_permission_request(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        outcome: SelectedPermissionOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_permission_request(session_id, request_id, outcome, cx);
        });
        if self.should_be_following {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .ok();
        }
        cx.notify();
    }

    pub fn allow_always(&mut self, _: &AllowAlways, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_allow_blocked_by_confusables(cx) {
            return;
        }
        self.authorize_pending_tool_call(acp_v2::PermissionOptionKind::AllowAlways, window, cx);
    }

    pub fn allow_once(&mut self, _: &AllowOnce, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_allow_blocked_by_confusables(cx) {
            return;
        }
        self.authorize_pending_with_granularity(true, window, cx);
    }

    /// Whether the currently pending permission prompt is blocked by an
    /// unacknowledged surprising-Unicode warning, so the keyboard allow
    /// shortcuts must be ignored (mirroring the disabled allow buttons).
    fn pending_allow_blocked_by_confusables(&self, cx: &Context<Self>) -> bool {
        let session_id = self.thread.read(cx).session_id().clone();
        let Some((_, tool_call_id, _)) = self
            .conversation
            .read(cx)
            .pending_tool_call(&session_id, cx)
        else {
            return false;
        };
        self.thread.read(cx).entries().iter().any(|entry| {
            matches!(
                entry,
                AgentThreadEntry::ToolCall(call)
                    if call.id == tool_call_id && self.sandbox_confusables_block_allow(call, cx)
            )
        })
    }

    pub fn reject_once(&mut self, _: &RejectOnce, window: &mut Window, cx: &mut Context<Self>) {
        self.authorize_pending_with_granularity(false, window, cx);
    }

    pub fn authorize_pending_tool_call(
        &mut self,
        kind: acp_v2::PermissionOptionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let session_id = self.thread.read(cx).session_id().clone();
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_pending_tool_call(&session_id, kind, cx)
        })?;
        if self.should_be_following {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .ok();
        }
        cx.notify();
        Some(())
    }

    fn has_pending_request_elicitation(&self, cx: &App) -> bool {
        self.server_view
            .read_with(cx, |server_view, cx| {
                server_view
                    .request_elicitation_store()
                    .is_some_and(|store| {
                        store.read(cx).elicitations().iter().any(|elicitation| {
                            matches!(elicitation.status, ElicitationStatus::Pending { .. })
                        })
                    })
            })
            .unwrap_or(false)
    }

    pub fn sync_elicitation_state_for_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let elicitation_id = {
            let thread = self.thread.read(cx);
            let Some(AgentThreadEntry::Elicitation(elicitation_id)) = thread.entries().get(index)
            else {
                return;
            };
            elicitation_id.clone()
        };

        let thread = self.thread.read(cx);
        let entry = thread.elicitation(&elicitation_id).map(|(_, elicitation)| {
            (
                elicitation_id.clone(),
                matches!(elicitation.status, ElicitationStatus::Pending { .. }),
                match &elicitation.request.mode {
                    acp_v2::ElicitationMode::Form(mode) => Some((
                        mode.requested_schema.clone(),
                        elicitation.v1_string_patterns.clone(),
                    )),
                    _ => None,
                },
            )
        });

        let Some((id, is_pending, schema)) = entry else {
            return;
        };

        if is_pending
            && let Some((schema, patterns)) = schema
            && !self.elicitation_form_states.contains_key(&id)
        {
            self.elicitation_form_states.insert(
                id,
                ElicitationFormState::with_v1_string_patterns(&schema, patterns, window, cx),
            );
        } else if !is_pending {
            self.elicitation_form_states.remove(&id);
        }
    }

    fn sync_existing_elicitation_states(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let entry_count = self.thread.read(cx).entries().len();
        for index in 0..entry_count {
            self.sync_elicitation_state_for_entry(index, window, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_elicitation_form_state(&self, id: &ElicitationEntryId) -> bool {
        self.elicitation_form_states.contains_key(id)
    }

    fn submit_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = self
            .thread
            .read(cx)
            .elicitation(&elicitation_id)
            .map(|(_, elicitation)| elicitation.request.mode.clone());

        let Some(mode) = mode else {
            return;
        };

        match mode {
            acp_v2::ElicitationMode::Form(mode) => {
                let Some(state) = self.elicitation_form_states.get_mut(&elicitation_id) else {
                    return;
                };
                let Some(submission) = state.begin_submission(cx) else {
                    return;
                };
                let schema = mode.requested_schema;
                let validation_task = cx.background_spawn(async move {
                    let result = submission.validate(&schema);
                    (submission, result)
                });
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let (submission, result) = validation_task.await;
                    this.update(cx, |this, cx| {
                        let is_current = this
                            .elicitation_form_states
                            .get_mut(&elicitation_id)
                            .is_some_and(|state| {
                                state.validation_matches_current_values(&submission, cx)
                            });
                        if !is_current {
                            cx.notify();
                            return;
                        }
                        match result {
                            Ok(content) => {
                                this.respond_to_elicitation(
                                    elicitation_id,
                                    acp_v2::CreateElicitationResponse::new(
                                        acp_v2::ElicitationAction::Accept(
                                            acp_v2::ElicitationAcceptAction::new().content(content),
                                        ),
                                    ),
                                    cx,
                                );
                            }
                            Err(errors) => {
                                if let Some(state) =
                                    this.elicitation_form_states.get_mut(&elicitation_id)
                                {
                                    state.set_errors(errors);
                                }
                                cx.notify();
                            }
                        }
                    })
                    .log_err();
                })
                .detach();
            }
            acp_v2::ElicitationMode::Url(_) => {
                self.respond_to_elicitation(
                    elicitation_id,
                    acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Accept(
                        acp_v2::ElicitationAcceptAction::new(),
                    )),
                    cx,
                );
            }
            _ => {}
        }
    }

    fn decline_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.respond_to_elicitation(
            elicitation_id,
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Decline),
            cx,
        );
    }

    fn cancel_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.respond_to_elicitation(
            elicitation_id,
            acp_v2::CreateElicitationResponse::new(acp_v2::ElicitationAction::Cancel),
            cx,
        );
    }

    fn dismiss_url_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.elicitation_form_states.remove(&elicitation_id);
        self.thread.update(cx, |thread, cx| {
            thread.cancel_elicitation(&elicitation_id, cx);
        });
        cx.notify();
    }

    fn respond_to_elicitation(
        &mut self,
        elicitation_id: ElicitationEntryId,
        response: acp_v2::CreateElicitationResponse,
        cx: &mut Context<Self>,
    ) {
        let session_id = self.session_id.clone();
        self.elicitation_form_states.remove(&elicitation_id);
        self.conversation.update(cx, |conversation, cx| {
            conversation.respond_to_elicitation(session_id, elicitation_id, response, cx);
        });
        cx.notify();
    }

    fn handle_authorize_tool_call(
        &mut self,
        action: &AuthorizeToolCall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        let option_id = acp_v2::PermissionOptionId::new(action.option_id.clone());
        let option_kind = match action.option_kind.as_str() {
            "AllowOnce" => acp_v2::PermissionOptionKind::AllowOnce,
            "AllowAlways" => acp_v2::PermissionOptionKind::AllowAlways,
            "RejectOnce" => acp_v2::PermissionOptionKind::RejectOnce,
            "RejectAlways" => acp_v2::PermissionOptionKind::RejectAlways,
            _ => return,
        };

        self.authorize_permission_request(
            session_id,
            request_id,
            SelectedPermissionOutcome::new(option_id, option_kind),
            window,
            cx,
        );
    }

    fn permission_action_target(
        &self,
        session_id: Option<&str>,
        request_id: Option<PermissionRequestId>,
        tool_call_id: &str,
        cx: &App,
    ) -> Option<(acp_v2::SessionId, PermissionRequestId)> {
        let session_id = session_id
            .map(acp_v2::SessionId::new)
            .unwrap_or_else(|| self.thread.read(cx).session_id().clone());
        let conversation = self.conversation.read(cx);
        let request = if let Some(id) = request_id {
            conversation.permission_request(&session_id, id, cx)?
        } else {
            conversation
                .threads
                .get(&session_id)?
                .read(cx)
                .permission_request_for_tool(&acp_v2::ToolCallId::new(tool_call_id))?
        };
        request.legacy_options()?;
        Some((session_id, request.id))
    }

    pub fn handle_select_permission_granularity(
        &mut self,
        action: &SelectPermissionGranularity,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        self.conversation.update(cx, |conversation, cx| {
            conversation.set_permission_choice(&session_id, request_id, action.index, cx);
        });
    }

    pub fn handle_toggle_command_pattern(
        &mut self,
        action: &crate::ToggleCommandPattern,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((session_id, request_id)) = self.permission_action_target(
            action.session_id.as_deref(),
            action.request_id,
            &action.tool_call_id,
            cx,
        ) else {
            return;
        };
        self.conversation.update(cx, |conversation, cx| {
            conversation.toggle_permission_pattern(
                &session_id,
                request_id,
                action.pattern_index,
                cx,
            );
        });
    }

    fn authorize_pending_with_granularity(
        &mut self,
        is_allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let session_id = self.thread.read(cx).session_id().clone();
        let (returned_session_id, request) = self
            .conversation
            .read(cx)
            .pending_permission_request(&session_id, cx)?;
        self.authorize_with_granularity(returned_session_id, request.id, is_allow, window, cx)
    }

    fn authorize_with_granularity(
        &mut self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        self.conversation.update(cx, |conversation, cx| {
            conversation.authorize_with_granularity(session_id, request_id, is_allow, cx)
        })?;
        if self.should_be_following {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                })
                .ok();
        }
        cx.notify();
        Some(())
    }

    // edits

    pub fn keep_all(&mut self, _: &KeepAll, _window: &mut Window, cx: &mut Context<Self>) {
        crate::agent_diff::keep_and_save(&self.thread, None, self.workspace.clone(), cx);
    }

    pub fn reject_all(&mut self, _: &RejectAll, _window: &mut Window, cx: &mut Context<Self>) {
        let thread = &self.thread;
        let telemetry = ActionLogTelemetry::from(thread.read(cx));
        let action_log = thread.read(cx).action_log().clone();
        let preserved = action_log.read(cx).changed_buffers(cx).any(|(buffer, _)| {
            action_log.read(cx).review_rejection_reason(buffer.read(cx).remote_id(), cx).is_some()
        });

        action_log
            .update(cx, |action_log, cx| {
                action_log.reject_all_edits(Some(telemetry), cx)
            })
            .detach();

        if preserved {
            if let Some(workspace) = self.workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    let toast = StatusToast::new("Some files were preserved. Review overlapping edits manually, or wait for the diff to finish updating.", cx, |this, _| this);
                    workspace.toggle_status_toast(toast, cx);
                });
            }
        } else if action_log.read(cx).has_pending_undo() {
            if let Some(workspace) = self.workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    crate::ui::show_undo_reject_toast(workspace, action_log, cx);
                });
            }
        }
    }

    pub fn undo_last_reject(
        &mut self,
        _: &UndoLastReject,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = &self.thread;
        let action_log = thread.read(cx).action_log().clone();
        action_log
            .update(cx, |action_log, cx| action_log.undo_last_reject(cx))
            .detach()
    }

    pub fn open_edited_buffer(
        &mut self,
        buffer: &Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = &self.thread;
        if self.agent_id.as_ref() == "zepi-pi" {
            AgentDiff::open_file(thread.clone(), buffer.clone(), self.workspace.clone(), window, cx).log_err();
            return;
        }

        let Some(diff) =
            AgentDiffPane::deploy(thread.clone(), self.workspace.clone(), window, cx).log_err()
        else {
            return;
        };

        diff.update(cx, |diff, cx| {
            diff.move_to_path(PathKey::for_buffer(buffer, cx), window, cx)
        })
    }

    // thread stuff

    pub fn clear_thread_error(&mut self, cx: &mut Context<Self>) {
        self.thread_error = None;
        self.thread_error_markdown = None;
        self.token_limit_callout_dismissed = true;
        cx.notify();
    }

    fn is_following(&self, cx: &App) -> bool {
        match self.thread.read(cx).status() {
            ThreadStatus::Generating => self
                .workspace
                .read_with(cx, |workspace, _| {
                    workspace.is_being_followed(CollaboratorId::Agent)
                })
                .unwrap_or(false),
            _ => self.should_be_following,
        }
    }

    fn toggle_following(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let following = self.is_following(cx);

        self.should_be_following = !following;
        self.workspace
            .update(cx, |workspace, cx| {
                if following {
                    workspace.unfollow(CollaboratorId::Agent, window, cx);
                } else {
                    workspace.follow(CollaboratorId::Agent, window, cx);
                }
            })
            .ok();

        telemetry::event!("Follow Agent Selected", following = !following);
    }

    fn callout_border_position(&self) -> CalloutBorderPosition {
        if self.list_state.item_count() > 0 {
            CalloutBorderPosition::Top
        } else {
            CalloutBorderPosition::Bottom
        }
    }

    pub fn render_thread_retry_status_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        let state = self.thread_retry_status.as_ref()?;
        let callout = Callout::new()
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title(state.last_error.clone())
            .dismiss_action(
                IconButton::new("dismiss-retry-status", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Dismiss"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.thread_retry_status = None;
                        cx.notify();
                    })),
            );

        if let Some(fallback_model) = acp_thread::refusal_fallback_model_from_meta(&state.meta) {
            return Some(callout.description(format!("Retrying with {fallback_model}")));
        }

        let next_attempt_in = state
            .duration
            .saturating_sub(Instant::now().saturating_duration_since(state.started_at));
        if next_attempt_in.is_zero() && self.agent_id.as_ref() != "zepi-pi" {
            return None;
        }

        let next_attempt_in_secs = next_attempt_in.as_secs_f64().ceil() as u64;

        let retry_message = if next_attempt_in.is_zero() {
            format!("Retrying (Attempt {} of {})…", state.attempt, state.max_attempts)
        } else if state.max_attempts == 1 {
            if next_attempt_in_secs == 1 {
                "Retrying. Next attempt in 1 second.".to_string()
            } else {
                format!("Retrying. Next attempt in {next_attempt_in_secs} seconds.")
            }
        } else if next_attempt_in_secs == 1 {
            format!(
                "Retrying. Next attempt in 1 second (Attempt {} of {}).",
                state.attempt, state.max_attempts,
            )
        } else {
            format!(
                "Retrying. Next attempt in {next_attempt_in_secs} seconds (Attempt {} of {}).",
                state.attempt, state.max_attempts,
            )
        };

        Some(
            callout
                .border_position(self.callout_border_position())
                .description(retry_message),
        )
    }

    fn activity_bar_bg(&self, cx: &Context<Self>) -> Hsla {
        let editor_bg_color = cx.theme().colors().editor_background;
        let active_color = cx.theme().colors().element_selected;
        editor_bg_color.blend(active_color.opacity(0.3))
    }

    pub fn render_activity_bar(
        &self,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let thread = self.thread.read(cx);
        let action_log = thread.action_log();
        let telemetry = ActionLogTelemetry::from(thread);
        let changed_buffers = action_log.read(cx).changed_buffers(cx).collect::<Vec<_>>();
        let plan = thread.plan().filter(|plan| !plan.is_empty(cx));
        let has_plan = plan.is_some();
        let queue_is_empty = !self.has_queued_messages();

        let awaiting_permission = self
            .render_main_agent_awaiting_permission(window, cx)
            .or_else(|| self.render_subagents_awaiting_permission(cx));
        let generic_permissions = self.render_generic_permissions(cx);
        let awaiting_permission = match (generic_permissions, awaiting_permission) {
            (Some(generic), Some(legacy)) => Some(
                v_flex()
                    .child(generic)
                    .child(Divider::horizontal().color(DividerColor::Border))
                    .child(legacy)
                    .into_any(),
            ),
            (generic, legacy) => generic.or(legacy),
        };
        let has_awaiting_permission = awaiting_permission.is_some();

        if changed_buffers.is_empty()
            && !has_plan
            && queue_is_empty
            && !has_awaiting_permission
        {
            return None;
        }

        // Temporarily always enable ACP edit controls. This is temporary, to lessen the
        // impact of a nasty bug that causes them to sometimes be disabled when they shouldn't
        // be, which blocks you from being able to accept or reject edits. This switches the
        // bug to be that sometimes it's enabled when it shouldn't be, which at least doesn't
        // block you from using the panel.
        let pending_edits = false;

        let plan_expanded = self.plan_expanded;
        let edits_expanded = self.edits_expanded;
        let queue_expanded = self.queue_expanded;

        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        // Drop shadows have no opaque surface to blend into on a transparent
        // window, so they render as a dark halo; only apply them when opaque.
        let opaque_window =
            cx.theme().window_background_appearance() == gpui::WindowBackgroundAppearance::Opaque;

        h_flex()
            .w_full()
            .px_2()
            .justify_center()
            .child(
                v_flex()
                    .when_some(max_content_width, |this, max_w| this.flex_basis(max_w))
                    .when(max_content_width.is_none(), |this| this.w_full())
                    .flex_shrink_1()
                    .flex_grow_0()
                    .max_w_full()
                    .bg(self.activity_bar_bg(cx))
                    .border_1()
                    .border_b_0()
                    .border_color(cx.theme().colors().border)
                    .rounded_t_md()
                    .when(opaque_window, |this| {
                        this.shadow(vec![
                            gpui::BoxShadow::new(px(1.), px(-1.), gpui::black().opacity(0.12))
                                .blur_radius(px(2.)),
                        ])
                    })
                    .when_some(awaiting_permission, |this, element| this.child(element))
                    .when(
                        has_awaiting_permission
                            && (has_plan || !changed_buffers.is_empty() || !queue_is_empty),
                        |this| this.child(Divider::horizontal().color(DividerColor::Border)),
                    )
                    .when_some(plan, |this, plan| {
                        this.child(self.render_plan_summary(plan, window, cx))
                            .when(plan_expanded, |parent| {
                                parent.child(self.render_plan_body(plan, window, cx))
                            })
                    })
                    .when(has_plan && !changed_buffers.is_empty(), |this| {
                        this.child(Divider::horizontal().color(DividerColor::Border))
                    })
                    .when(
                        !changed_buffers.is_empty() && thread.parent_session_id().is_none(),
                        |this| {
                            this.child(self.render_edits_summary(
                                &changed_buffers,
                                edits_expanded,
                                pending_edits,
                                cx,
                            ))
                            .when(edits_expanded, |parent| {
                                parent.child(self.render_edited_files(
                                    action_log,
                                    telemetry.clone(),
                                    &changed_buffers,
                                    pending_edits,
                                    cx,
                                ))
                            })
                        },
                    )
                    .when(!queue_is_empty, |this| {
                        this.when(has_plan || !changed_buffers.is_empty(), |this| {
                            this.child(Divider::horizontal().color(DividerColor::Border))
                        })
                        .child(self.render_message_queue_summary(window, cx))
                        .when(queue_expanded, |parent| {
                            parent.child(self.render_message_queue_entries(window, cx))
                        })
                    }),
            )
            .into_any()
            .into()
    }

    fn render_edited_files(
        &self,
        action_log: &Entity<ActionLog>,
        telemetry: ActionLogTelemetry,
        changed_buffers: &[(Entity<Buffer>, Entity<BufferDiff>)],
        pending_edits: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let editor_bg_color = cx.theme().colors().editor_background;

        // Sort edited files alphabetically for consistency with Git diff view
        let mut sorted_buffers: Vec<_> = changed_buffers.iter().collect();
        sorted_buffers.sort_by(|(buffer_a, _), (buffer_b, _)| {
            let path_a = buffer_a.read(cx).file().map(|f| f.path().clone());
            let path_b = buffer_b.read(cx).file().map(|f| f.path().clone());
            path_a.cmp(&path_b)
        });

        v_flex()
            .id("edited_files_list")
            .max_h_40()
            .overflow_y_scroll()
            .child(
                v_flex().children(sorted_buffers.into_iter().enumerate().flat_map(
                    |(index, (buffer, diff))| {
                        let file = buffer.read(cx).file()?;
                        let path = file.path();
                        let path_style = file.path_style(cx);
                        let separator = file.path_style(cx).primary_separator();

                        let fallback_full_path =
                            full_path_for_empty_project_path(file.as_ref(), cx);

                        let file_path = path.parent().and_then(|parent| {
                            if parent.is_empty() {
                                None
                            } else {
                                Some(
                                    Label::new(format!(
                                        "{}{separator}",
                                        parent.display(path_style)
                                    ))
                                    .color(Color::Muted)
                                    .size(LabelSize::XSmall)
                                    .buffer_font(cx),
                                )
                            }
                        });

                        let file_name = path
                            .file_name()
                            .map(|name| {
                                Label::new(name.to_string())
                                    .size(LabelSize::XSmall)
                                    .buffer_font(cx)
                                    .ml_1()
                            })
                            .or_else(|| {
                                fallback_full_path.as_ref().map(|path| {
                                    Label::new(path.clone())
                                        .size(LabelSize::XSmall)
                                        .buffer_font(cx)
                                        .ml_1()
                                })
                            });

                        let full_path = fallback_full_path
                            .unwrap_or_else(|| path.display(path_style).to_string());

                        let file_icon = FileIcons::get_icon(path.as_std_path(), cx)
                            .map(Icon::from_path)
                            .map(|icon| icon.color(Color::Muted).size(IconSize::Small))
                            .unwrap_or_else(|| {
                                Icon::new(IconName::File)
                                    .color(Color::Muted)
                                    .size(IconSize::Small)
                            });

                        let file_stats = DiffStats::single_file(diff.read(cx));
                        let reason = action_log.read(cx).review_rejection_reason(buffer.read(cx).remote_id(), cx);
                        let overlap = action_log.read(cx).review_has_external_overlap(buffer.read(cx).remote_id(), cx);

                        let buttons = self.render_edited_files_buttons(
                            index,
                            buffer,
                            action_log,
                            &telemetry,
                            pending_edits,
                            editor_bg_color,
                            cx,
                        );

                        let element = h_flex()
                            .group("edited-code")
                            .id(("file-container", index))
                            .relative()
                            .min_w_0()
                            .p_1p5()
                            .gap_2()
                            .justify_between()
                            .bg(editor_bg_color)
                            .when(index < changed_buffers.len() - 1, |parent| {
                                parent.border_color(cx.theme().colors().border).border_b_1()
                            })
                            .child(
                                h_flex()
                                    .id(("file-name-path", index))
                                    .cursor_pointer()
                                    .pr_0p5()
                                    .gap_0p5()
                                    .rounded_xs()
                                    .child(file_icon)
                                    .children(file_name)
                                    .children(file_path)
                                    .when_some(reason, |this, reason| this.child(
                                        h_flex().id(("review-protection", index))
                                            .child(Label::new(if overlap { "Manual review" } else { "Updating" }).size(LabelSize::XSmall).color(Color::Warning))
                                            .tooltip(Tooltip::text(reason))
                                    ))
                                    .child(
                                        DiffStat::new(
                                            "file",
                                            file_stats.lines_added as usize,
                                            file_stats.lines_removed as usize,
                                        )
                                        .label_size(LabelSize::XSmall),
                                    )
                                    .hover(|s| s.bg(cx.theme().colors().element_hover))
                                    .tooltip({
                                        move |_, cx| {
                                            Tooltip::with_meta(
                                                "Go to File",
                                                None,
                                                full_path.clone(),
                                                cx,
                                            )
                                        }
                                    })
                                    .on_click({
                                        let buffer = buffer.clone();
                                        cx.listener(move |this, _, window, cx| {
                                            this.open_edited_buffer(&buffer, window, cx);
                                        })
                                    }),
                            )
                            .child(buttons);

                        Some(element)
                    },
                )),
            )
            .into_any_element()
    }

    fn render_edited_files_buttons(
        &self,
        index: usize,
        buffer: &Entity<Buffer>,
        action_log: &Entity<ActionLog>,
        telemetry: &ActionLogTelemetry,
        pending_edits: bool,
        editor_bg_color: Hsla,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let reason = action_log.read(cx).review_rejection_reason(buffer.read(cx).remote_id(), cx);
        let overlap = action_log.read(cx).review_has_external_overlap(buffer.read(cx).remote_id(), cx);
        h_flex()
            .id("edited-buttons-container")
            .visible_on_hover("edited-code")
            .absolute()
            .right_0()
            .px_1()
            .gap_1()
            .bg(editor_bg_color)
            .on_hover(cx.listener(move |this, is_hovered, _window, cx| {
                if *is_hovered {
                    this.hovered_edited_file_buttons = Some(index);
                } else if this.hovered_edited_file_buttons == Some(index) {
                    this.hovered_edited_file_buttons = None;
                }
                cx.notify();
            }))
            .child(
                Button::new("review", "Review")
                    .label_size(LabelSize::Small)
                    .on_click({
                        let buffer = buffer.clone();
                        cx.listener(move |this, _, window, cx| {
                            this.open_edited_buffer(&buffer, window, cx);
                        })
                    }),
            )
            .child(
                Button::new(("reject-file", index), "Reject")
                    .label_size(LabelSize::Small)
                    .disabled(pending_edits || reason.is_some())
                    .when_some(reason, |this, reason| this.tooltip(Tooltip::text(reason)))
                    .on_click({
                        let buffer = buffer.clone();
                        let action_log = action_log.clone();
                        let telemetry = telemetry.clone();
                        move |_, _, cx| {
                            action_log.update(cx, |action_log, cx| {
                                action_log
                                    .reject_edits_in_ranges(
                                        buffer.clone(),
                                        vec![Anchor::min_max_range_for_buffer(
                                            buffer.read(cx).remote_id(),
                                        )],
                                        Some(telemetry.clone()),
                                        cx,
                                    )
                                    .0
                                    .detach_and_log_err(cx);
                            })
                        }
                    }),
            )
            .child(
                Button::new(("keep-file", index), if overlap { "Keep Current" } else { "Keep" })
                    .label_size(LabelSize::Small)
                    .disabled(pending_edits)
                    .on_click({
                        let buffer = buffer.clone();
                        let action_log = action_log.clone();
                        let telemetry = telemetry.clone();
                        move |_, _, cx| {
                            action_log.update(cx, |action_log, cx| {
                                action_log.keep_edits_in_range(
                                    buffer.clone(),
                                    Anchor::min_max_range_for_buffer(buffer.read(cx).remote_id()),
                                    Some(telemetry.clone()),
                                    cx,
                                );
                            })
                        }
                    }),
            )
    }

    fn collect_subagent_items_for_sessions(
        entries: &[AgentThreadEntry],
        awaiting_session_ids: &[acp_v2::SessionId],
        cx: &App,
    ) -> Vec<(SharedString, usize)> {
        let tool_calls_by_session: HashMap<_, _> = entries
            .iter()
            .enumerate()
            .filter_map(|(entry_ix, entry)| {
                let AgentThreadEntry::ToolCall(tool_call) = entry else {
                    return None;
                };
                let info = tool_call.subagent_session_info.as_ref()?;
                let summary_text = tool_call.label.read(cx).source().to_string();
                let subagent_summary = if summary_text.is_empty() {
                    SharedString::from("Subagent")
                } else {
                    SharedString::from(summary_text)
                };
                Some((info.session_id.clone(), (subagent_summary, entry_ix)))
            })
            .collect();

        awaiting_session_ids
            .iter()
            .filter_map(|session_id| tool_calls_by_session.get(session_id).cloned())
            .collect()
    }

    fn permission_tool_call<'a>(
        thread: &'a AcpThread,
        request: &acp_v2::RequestPermissionRequest,
    ) -> Option<(usize, &'a ToolCall)> {
        if &request.session_id != thread.session_id() {
            return None;
        }
        let acp_v2::RequestPermissionSubject::ToolCall(subject) = request.subject.as_ref()? else {
            return None;
        };
        thread.tool_call(&subject.tool_call.tool_call_id)
    }

    fn render_generic_tool_permissions(
        &self,
        active_session_id: &acp_v2::SessionId,
        tool_call: &ToolCall,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        // Embedded child rows keep their session-labelled prompt in the parent permission area.
        if active_session_id != &self.session_id {
            return None;
        }
        let conversation = self.conversation.read(cx);
        let thread = self.thread.read(cx);
        let cards = conversation
            .permission_requests
            .get(&self.session_id)?
            .iter()
            .filter_map(|request_id| {
                let request = thread.permission_request(*request_id)?.generic_request()?;
                let (_, subject) = Self::permission_tool_call(thread, request)?;
                (subject.id == tool_call.id).then(|| {
                    self.render_generic_permission_card(
                        self.session_id.clone(),
                        *request_id,
                        request,
                        None,
                        cx,
                    )
                })
            })
            .collect::<Vec<_>>();
        if cards.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("generic-tool-permissions")
                .max_h(px(320.0))
                .overflow_y_scroll()
                .children(cards)
                .into_any(),
        )
    }

    fn render_generic_permissions(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let conversation = self.conversation.read(cx);
        let mut cards = Vec::new();
        for (session_id, request_ids) in &conversation.permission_requests {
            if self.is_subagent() && session_id != &self.session_id {
                continue;
            }
            let Some(thread) = conversation.threads.get(session_id) else {
                continue;
            };
            let thread = thread.read(cx);
            for request_id in request_ids {
                let Some(request) = thread
                    .permission_request(*request_id)
                    .and_then(PermissionRequest::generic_request)
                else {
                    continue;
                };
                if session_id == &self.session_id
                    && Self::permission_tool_call(thread, request).is_some()
                {
                    continue;
                }
                let source = if session_id == &self.session_id {
                    None
                } else {
                    Some(format!(
                        "Subagent: {} ({session_id})",
                        subagent_label(thread)
                    ))
                };
                cards.push(self.render_generic_permission_card(
                    session_id.clone(),
                    *request_id,
                    request,
                    source,
                    cx,
                ));
            }
        }
        if cards.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .id("generic-permissions")
                .debug_selector(|| "standalone-generic-permissions".to_string())
                .max_h(px(320.0))
                .overflow_y_scroll()
                .children(cards)
                .into_any(),
        )
    }

    pub(super) fn render_generic_permission_card(
        &self,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        request: &acp_v2::RequestPermissionRequest,
        source: Option<String>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let subject = match &request.subject {
            Some(acp_v2::RequestPermissionSubject::Command(command)) => Some(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .debug_selector(|| {
                                format!("generic-permission-command-{}", command.command)
                            })
                            .child(command.command.clone()),
                    )
                    .child(format!("Working directory: {}", command.cwd.0.display())),
            ),
            Some(acp_v2::RequestPermissionSubject::ToolCall(_)) => None,
            Some(acp_v2::RequestPermissionSubject::Other(subject)) => Some(
                v_flex()
                    .debug_selector(|| format!("generic-permission-unknown-{}", subject.type_))
                    .child(format!("Unknown permission subject: {}", subject.type_)),
            ),
            Some(_) => Some(v_flex().child("Unknown permission subject")),
            None => None,
        };
        v_flex()
            .id(format!("generic-permission-{request_id:?}"))
            .debug_selector(|| format!("generic-permission-{request_id:?}"))
            .p_2()
            .gap_2()
            .w_full()
            .min_w_0()
            .text_ui_sm(cx)
            .children(source.map(|source| {
                div()
                    .debug_selector(|| format!("generic-permission-source-{session_id}"))
                    .text_color(cx.theme().colors().text_muted)
                    .child(source)
            }))
            .child(
                div()
                    .debug_selector(|| format!("generic-permission-title-{}", request.title))
                    .child(request.title.clone()),
            )
            .children(request.description.as_ref().map(|description| {
                div()
                    .debug_selector(|| format!("generic-permission-description-{description}"))
                    .child(markdown::MarkdownLabel(description.into()))
            }))
            .children(subject)
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .flex_wrap()
                    .children(request.options.iter().map(|option| {
                        let option_id = option.option_id.clone();
                        let session_id = session_id.clone();
                        div()
                            .min_w_0()
                            .max_w_full()
                            .debug_selector(|| {
                                format!("generic-permission-option-{request_id:?}-{option_id}")
                            })
                            .child(
                                Button::new(
                                    format!("generic-permission-option-{request_id:?}-{option_id}"),
                                    option.name.clone(),
                                )
                                .label_size(LabelSize::Small)
                                .full_width()
                                .truncate(true)
                                .tooltip(Tooltip::text(option.name.clone()))
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.conversation.update(cx, |conversation, cx| {
                                            conversation.select_permission_option(
                                                &session_id,
                                                request_id,
                                                option_id.clone(),
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    },
                                )),
                            )
                    }))
                    .child(
                        div()
                            .debug_selector(|| format!("generic-permission-cancel-{request_id:?}"))
                            .child(
                                Button::new(
                                    format!("generic-permission-cancel-{request_id:?}"),
                                    "Cancel",
                                )
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.conversation.update(cx, |conversation, cx| {
                                            conversation.cancel_permission_request(
                                                &session_id,
                                                request_id,
                                                cx,
                                            );
                                        });
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            )
            .into_any()
    }

    fn render_subagents_awaiting_permission(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let awaiting = self.conversation.read(cx).subagents_awaiting_permission(cx);

        if awaiting.is_empty() {
            return None;
        }

        let awaiting_session_ids: Vec<_> = awaiting
            .iter()
            .map(|(session_id, _)| session_id.clone())
            .collect();

        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let subagent_items =
            Self::collect_subagent_items_for_sessions(entries, &awaiting_session_ids, cx);

        if subagent_items.is_empty() {
            return None;
        }

        let item_count = subagent_items.len();

        Some(
            v_flex()
                .child(
                    h_flex()
                        .py_1()
                        .px_2()
                        .w_full()
                        .gap_1()
                        .border_b_1()
                        .border_color(cx.theme().colors().border)
                        .child(
                            Label::new("Subagents Awaiting Permission:")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .child(Label::new(item_count.to_string()).size(LabelSize::Small)),
                )
                .child(
                    v_flex().children(subagent_items.into_iter().enumerate().map(
                        |(ix, (label, entry_ix))| {
                            let is_last = ix == item_count - 1;
                            let group = format!("group-{}", entry_ix);

                            h_flex()
                                .cursor_pointer()
                                .id(format!("subagent-permission-{}", entry_ix))
                                .group(&group)
                                .p_1()
                                .pl_2()
                                .min_w_0()
                                .w_full()
                                .gap_1()
                                .justify_between()
                                .bg(cx.theme().colors().editor_background)
                                .hover(|s| s.bg(cx.theme().colors().element_hover))
                                .when(!is_last, |this| {
                                    this.border_b_1().border_color(cx.theme().colors().border)
                                })
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .child(
                                            Icon::new(IconName::Circle)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                        .child(
                                            Label::new(label)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted)
                                                .truncate(),
                                        ),
                                )
                                .child(
                                    div().visible_on_hover(&group).child(
                                        Label::new("Scroll to Subagent")
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.list_state.scroll_to(ListOffset {
                                        item_ix: entry_ix,
                                        offset_in_item: px(0.0),
                                    });
                                    cx.notify();
                                }))
                        },
                    )),
                )
                .into_any(),
        )
    }

    pub(crate) fn render_main_agent_awaiting_permission(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let active_session_id = self.thread.read(cx).session_id().clone();
        let conversation = self.conversation.read(cx);
        let thread = self.thread.read(cx);
        let request =
            conversation.pending_permission_request_for_session(&active_session_id, cx)?;
        let (entry_ix, tool_call) = if let Some(request) = request.generic_request() {
            Self::permission_tool_call(thread, request)?
        } else {
            if self.is_subagent() {
                return None;
            }
            let tool_call_id =
                conversation.pending_tool_call_for_session(&active_session_id, cx)?;
            thread.tool_call(&tool_call_id)?
        };
        let pending_count = conversation
            .permission_requests
            .get(&active_session_id)?
            .iter()
            .filter_map(|id| thread.permission_request(*id))
            .filter(|request| {
                request.legacy_tool_call_id().is_some()
                    || request.generic_request().is_some_and(|request| {
                        Self::permission_tool_call(thread, request).is_some()
                    })
            })
            .count();

        let scroll_icon = if self.list_state.item_is_above_viewport(entry_ix)? {
            IconName::ArrowUp
        } else if self.list_state.item_is_below_viewport(entry_ix)? {
            IconName::ArrowDown
        } else {
            return None;
        };

        let focus_handle = self.focus_handle(cx);

        let card = self.render_any_tool_call(
            &active_session_id,
            entry_ix,
            tool_call,
            &focus_handle,
            ToolCallLayout::Floating,
            window,
            cx,
        );

        let label: SharedString = if pending_count > 1 {
            format!("Awaiting Confirmation ({pending_count})").into()
        } else {
            "Awaiting Confirmation".into()
        };

        let header = h_flex()
            .p_1p5()
            .pl_2()
            .w_full()
            .gap_1p5()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                h_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .w_2()
                            .justify_center()
                            .child(GeneratingSpinnerElement::new(SpinnerVariant::Sand)),
                    )
                    .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                Button::new("main-agent-permission-scroll-to", "Scroll")
                    .label_size(LabelSize::Small)
                    .end_icon(
                        Icon::new(scroll_icon)
                            .size(IconSize::XSmall)
                            .color(Color::Default),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.list_state.scroll_to(ListOffset {
                            item_ix: entry_ix,
                            offset_in_item: px(0.0),
                        });
                        cx.notify();
                    })),
            );

        Some(v_flex().child(header).child(card).into_any())
    }

    fn render_message_queue_summary(
        &self,
        _window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let queue_count = self.message_queue.len();
        let title: SharedString = if queue_count == 1 {
            "1 Queued Message".into()
        } else {
            format!("{} Queued Messages", queue_count).into()
        };

        h_flex()
            .p_1()
            .w_full()
            .gap_1()
            .justify_between()
            .when(self.queue_expanded, |this| {
                this.border_b_1().border_color(cx.theme().colors().border)
            })
            .child(
                h_flex()
                    .id("queue_summary")
                    .gap_1()
                    .child(Disclosure::new("queue_disclosure", self.queue_expanded))
                    .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.queue_expanded = !this.queue_expanded;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("clear_queue", "Clear All")
                    .label_size(LabelSize::Small)
                    .key_binding(
                        KeyBinding::for_action(&ClearMessageQueue, cx)
                            .map(|kb| kb.size(rems_from_px(12_f32))),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_queue(cx);
                    })),
            )
            .into_any_element()
    }

    fn clear_queue(&mut self, cx: &mut Context<Self>) {
        self.message_queue.clear();
        self.sync_queue_flag_to_native_thread(cx);
        cx.notify();
    }

    fn render_plan_summary(
        &self,
        plan: &Plan,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let plan_expanded = self.plan_expanded;
        let plan_path = match &plan.content {
            PlanContent::Markdown { path, .. } => path.clone(),
            PlanContent::Items(_) => None,
        };

        let title = match &plan.content {
            PlanContent::Items(_) => self.render_plan_items_title(plan, window, cx),
            PlanContent::Markdown { markdown, .. } => {
                let heading = markdown_plan_heading(markdown.read(cx).source());
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        Label::new("Plan")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when_some(heading, |this, heading| {
                        this.child(
                            Label::new(heading.to_owned())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    })
            }
        };

        h_flex()
            .id("plan_summary")
            .debug_selector(|| "plan_summary".into())
            .p_1()
            .w_full()
            .gap_1()
            .when(plan_expanded, |this| {
                this.border_b_1().border_color(cx.theme().colors().border)
            })
            .child(Disclosure::new("plan_disclosure", plan_expanded))
            .child(title.flex_1())
            .when_some(plan_path, |this, path| {
                this.child(
                    IconButton::new("open-plan-file", IconName::ArrowUpRight)
                        .icon_size(IconSize::XSmall)
                        .shape(ui::IconButtonShape::Square)
                        .tooltip(Tooltip::text("Open Plan File"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_plan_file(path.clone(), window, cx);
                            cx.stop_propagation();
                        })),
                )
            })
            .child(
                IconButton::new("dismiss-plan", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .shape(ui::IconButtonShape::Square)
                    .tooltip(Tooltip::text("Clear Plan"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.thread.update(cx, |thread, cx| thread.clear_plan(cx));
                        cx.stop_propagation();
                    })),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.plan_expanded = !this.plan_expanded;
                cx.notify();
            }))
            .into_any_element()
    }

    fn open_plan_file(&self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let project_path = self
            .project
            .upgrade()
            .and_then(|project| project.read(cx).find_project_path(&path, cx));
        let Some(open_task) = self
            .workspace
            .update(cx, |workspace, cx| {
                if let Some(project_path) = project_path {
                    workspace.open_path(project_path, None, true, window, cx)
                } else {
                    workspace.open_abs_path(
                        path,
                        OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                }
            })
            .log_err()
        else {
            return;
        };
        open_task.detach_and_log_err(cx);
    }

    fn render_plan_items_title(&self, plan: &Plan, window: &mut Window, cx: &Context<Self>) -> Div {
        let plan_expanded = self.plan_expanded;
        let stats = plan.stats();

        if let Some(entry) = stats.in_progress_entry
            && !plan_expanded
        {
            h_flex()
                .cursor_default()
                .relative()
                .w_full()
                .gap_1()
                .truncate()
                .child(
                    Label::new("Current:")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors().text_muted)
                        .line_clamp(1)
                        .child(MarkdownElement::new(
                            entry.content.clone(),
                            plan_label_markdown_style(&entry.source.status, window, cx),
                        )),
                )
                .when(stats.pending > 0, |this| {
                    this.child(
                        h_flex()
                            .absolute()
                            .top_0()
                            .right_0()
                            .h_full()
                            .child(div().min_w_8().h_full().bg(linear_gradient(
                                90.,
                                linear_color_stop(self.activity_bar_bg(cx), 1.),
                                linear_color_stop(self.activity_bar_bg(cx).opacity(0.2), 0.),
                            )))
                            .child(
                                div().pr_0p5().bg(self.activity_bar_bg(cx)).child(
                                    Label::new(format!("{} left", stats.pending))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            ),
                    )
                })
        } else {
            let status_label = plan_summary_label(&stats, plan.entries().len());

            h_flex()
                .debug_selector(|| format!("plan-status-{status_label}"))
                .w_full()
                .gap_1()
                .justify_between()
                .child(
                    Label::new("Plan")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Label::new(status_label)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .mr_1(),
                )
        }
    }

    fn render_plan_body(&self, plan: &Plan, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        match &plan.content {
            PlanContent::Items(entries) => self
                .render_plan_entries(entries, window, cx)
                .into_any_element(),
            PlanContent::Markdown { markdown, .. } => v_flex()
                .id("plan_markdown")
                .max_h_64()
                .overflow_y_scroll()
                .px_2()
                .py_1()
                .bg(cx.theme().colors().editor_background)
                .text_xs()
                .child(MarkdownElement::new(
                    markdown.clone(),
                    MarkdownStyle::themed(MarkdownFont::Agent, window, cx),
                ))
                .into_any_element(),
        }
    }

    fn render_plan_entries(
        &self,
        entries: &[acp_thread::PlanEntry],
        window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        v_flex()
            .id("plan_items_list")
            .max_h_40()
            .overflow_y_scroll()
            .child(
                v_flex().children(entries.iter().enumerate().flat_map(|(index, entry)| {
                    let entry_bg = cx.theme().colors().editor_background;
                    let tooltip_text: SharedString =
                        entry.content.read(cx).source().to_string().into();
                    let (icon_name, icon_color) = match &entry.source.status {
                        acp_v2::PlanEntryStatus::InProgress => {
                            (IconName::TodoProgress, Color::Accent)
                        }
                        acp_v2::PlanEntryStatus::Completed => {
                            (IconName::TodoComplete, Color::Success)
                        }
                        acp_v2::PlanEntryStatus::Cancelled => (IconName::Close, Color::Muted),
                        _ => (IconName::TodoPending, Color::Muted),
                    };
                    let icon = Icon::new(icon_name).size(IconSize::Small).color(icon_color);
                    let icon = if matches!(entry.source.status, acp_v2::PlanEntryStatus::InProgress)
                    {
                        icon.with_rotate_animation(2).into_any_element()
                    } else {
                        icon.into_any_element()
                    };

                    Some(
                        h_flex()
                            .id(("plan_entry_row", index))
                            .debug_selector(|| format!("plan-entry-{index}-{icon_name:?}"))
                            .py_1()
                            .px_2()
                            .gap_2()
                            .justify_between()
                            .relative()
                            .bg(entry_bg)
                            .when(index < entries.len() - 1, |parent| {
                                parent.border_color(cx.theme().colors().border).border_b_1()
                            })
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .id(("plan_entry", index))
                                    .gap_1p5()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(icon)
                                    .child(MarkdownElement::new(
                                        entry.content.clone(),
                                        plan_label_markdown_style(&entry.source.status, window, cx),
                                    )),
                            )
                            .child(div().absolute().top_0().right_0().h_full().w_8().bg(
                                linear_gradient(
                                    90.,
                                    linear_color_stop(entry_bg, 1.),
                                    linear_color_stop(entry_bg.opacity(0.), 0.),
                                ),
                            ))
                            .tooltip(Tooltip::text(tooltip_text)),
                    )
                })),
            )
            .into_any_element()
    }

    fn render_context_compaction(
        &self,
        entry_ix: usize,
        compaction: &acp_thread::ContextCompaction,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_compacting = compaction.is_in_progress();
        let summary = &compaction.summary;
        let error = compaction.error.clone();
        let has_details = summary.blocks().len() > 0 || error.is_some();
        let is_expanded = self
            .entry_view_state
            .read(cx)
            .is_compaction_expanded(entry_ix);
        let details = (is_expanded && has_details).then_some((summary, error));

        let id = format!("context-compaction-{entry_ix}");
        let header_label = match &compaction.status {
            acp_thread::ContextCompactionStatus::InProgress => "Compacting Context…",
            acp_thread::ContextCompactionStatus::Completed => compaction
                .meta
                .as_ref()
                .and_then(|meta| meta.get("zepiCompactionTitle"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Context Compacted"),
            acp_thread::ContextCompactionStatus::Failed => "Compaction Failed",
            acp_thread::ContextCompactionStatus::Canceled => "Compaction Canceled",
            acp_thread::ContextCompactionStatus::Other(_) => "Context Compaction",
        };
        let chevron_end = if is_expanded {
            IconName::ChevronUp
        } else {
            IconName::ChevronDown
        };
        let header = h_flex()
            .gap_1()
            .w_full()
            .child(Divider::horizontal())
            .child(
                Button::new(id, header_label.to_owned())
                    .label_size(LabelSize::Small)
                    .loading(is_compacting)
                    .disabled(!has_details)
                    .start_icon(
                        Icon::new(IconName::Compact)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(has_details, |this| {
                        this.end_icon(
                            Icon::new(chevron_end)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .on_click(cx.listener(
                            move |this, _event: &ClickEvent, window, cx| {
                                this.toggle_compaction_expansion(entry_ix, window, cx);
                            },
                        ))
                    }),
            )
            .child(Divider::horizontal());

        div()
            .px_5()
            .w_full()
            .child(
                v_flex()
                    .pt_1p5()
                    .mb_1p5()
                    .gap_1p5()
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .rounded_sm()
                    .child(header)
                    .when_some(details, |this, (summary, error)| {
                        this.border_color(self.tool_card_border_color(cx))
                            .bg(cx.theme().colors().editor_background.opacity(0.2))
                            .when(summary.blocks().len() > 0, |this| {
                                this.child(
                                    v_flex()
                                        .id(("compaction-summary", entry_ix))
                                        .p_2()
                                        .gap_2()
                                        .text_ui(cx)
                                        .children(summary.blocks().enumerate().map(
                                            |(content_ix, content)| {
                                                self.render_output_content_block(
                                                    entry_ix, content_ix, content, None, None, true,
                                                    window, cx,
                                                )
                                            },
                                        )),
                                )
                            })
                            .when_some(error, |this, error| {
                                let mut style =
                                    crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx);
                                style.base_text_style.color = Color::Error.color(cx);
                                this.child(
                                    div()
                                        .id(("compaction-error", entry_ix))
                                        .p_2()
                                        .child(self.render_markdown(error, style, cx)),
                                )
                            })
                            .child(
                                h_flex()
                                    .border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                                    .child(
                                        IconButton::new(
                                            ("compaction-summary-collapse", entry_ix),
                                            IconName::ChevronUp,
                                        )
                                        .full_width()
                                        .on_click(
                                            cx.listener(
                                                move |this, _event: &ClickEvent, window, cx| {
                                                    this.entry_view_state.update(
                                                        cx,
                                                        |state, _cx| {
                                                            state.collapse_compaction(entry_ix);
                                                        },
                                                    );
                                                    this.refresh_thread_search(window, cx);
                                                    cx.notify();
                                                },
                                            ),
                                        ),
                                    ),
                            )
                    }),
            )
            .into_any()
    }

    pub(super) fn toggle_compaction_expansion(
        &mut self,
        entry_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // If tail following is active and the entry is not yet expanded, we'll
        // want to anchor the list's scroll position, to prevent it from
        // automatically scrolling to the end of the compaction context element,
        // which would feel off, as we assume the user is trying to read it from
        // top to bottom.
        if self.list_state.is_following_tail()
            && !self
                .entry_view_state
                .read(cx)
                .is_compaction_expanded(entry_ix)
        {
            self.list_state.pause_following_tail();
        }

        self.entry_view_state.update(cx, |state, _cx| {
            state.toggle_compaction_expansion(entry_ix);
        });
        self.list_state.remeasure_items(entry_ix..entry_ix + 1);
        self.refresh_thread_search(window, cx);
        cx.notify();
    }

    fn render_edits_summary(
        &self,
        changed_buffers: &[(Entity<Buffer>, Entity<BufferDiff>)],
        expanded: bool,
        pending_edits: bool,
        cx: &Context<Self>,
    ) -> Div {
        const EDIT_NOT_READY_TOOLTIP_LABEL: &str = "Wait until file edits are complete.";

        let focus_handle = self.focus_handle(cx);

        h_flex()
            .p_1()
            .justify_between()
            .flex_wrap()
            .when(expanded, |this| {
                this.border_b_1().border_color(cx.theme().colors().border)
            })
            .child(
                h_flex()
                    .id("edits-container")
                    .cursor_pointer()
                    .gap_1()
                    .child(Disclosure::new("edits-disclosure", expanded))
                    .map(|this| {
                        if pending_edits {
                            this.child(
                                Label::new(format!(
                                    "Editing {} {}…",
                                    changed_buffers.len(),
                                    if changed_buffers.len() == 1 {
                                        "file"
                                    } else {
                                        "files"
                                    }
                                ))
                                .color(Color::Muted)
                                .size(LabelSize::Small)
                                .with_animation(
                                    "edit-label",
                                    Animation::new(Duration::from_secs(2))
                                        .repeat()
                                        .with_easing(pulsating_between(0.3, 0.7)),
                                    |label, delta| label.alpha(delta),
                                ),
                            )
                        } else {
                            let stats = DiffStats::all_files(changed_buffers.iter().cloned(), cx);
                            let dot_divider = || {
                                Label::new("•")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Disabled)
                            };

                            this.child(
                                Label::new("Edits")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(dot_divider())
                            .child(
                                Label::new(format!(
                                    "{} {}",
                                    changed_buffers.len(),
                                    if changed_buffers.len() == 1 { "file" } else { "files" }
                                ))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .child(dot_divider())
                            .child(DiffStat::new(
                                "total",
                                stats.lines_added as usize,
                                stats.lines_removed as usize,
                            ))
                        }
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.edits_expanded = !this.edits_expanded;
                        cx.notify();
                    })),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("review-changes", IconName::ListTodo)
                            .icon_size(IconSize::Small)
                            .tooltip({
                                let focus_handle = focus_handle.clone();
                                move |_window, cx| {
                                    Tooltip::for_action_in(
                                        "Review Changes",
                                        &OpenAgentDiff,
                                        &focus_handle,
                                        cx,
                                    )
                                }
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                let buffers = this.thread.read(cx).action_log().read(cx)
                                    .changed_buffers(cx).map(|(buffer, _)| buffer).collect::<Vec<_>>();
                                if this.agent_id.as_ref() == "zepi-pi" && buffers.len() == 1 {
                                    this.open_edited_buffer(&buffers[0], window, cx);
                                } else {
                                    window.dispatch_action(OpenAgentDiff.boxed_clone(), cx);
                                }
                            })),
                    )
                    .child(Divider::vertical().color(DividerColor::Border))
                    .child(
                        Button::new("reject-all-changes", "Reject All")
                            .label_size(LabelSize::Small)
                            .disabled(pending_edits)
                            .when(pending_edits, |this| {
                                this.tooltip(Tooltip::text(EDIT_NOT_READY_TOOLTIP_LABEL))
                            })
                            .key_binding(
                                KeyBinding::for_action_in(&RejectAll, &focus_handle, cx)
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.reject_all(&RejectAll, window, cx);
                            })),
                    )
                    .child(
                        Button::new("keep-all-changes", "Keep All")
                            .label_size(LabelSize::Small)
                            .disabled(pending_edits)
                            .when(pending_edits, |this| {
                                this.tooltip(Tooltip::text(EDIT_NOT_READY_TOOLTIP_LABEL))
                            })
                            .key_binding(
                                KeyBinding::for_action_in(&KeepAll, &focus_handle, cx)
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.keep_all(&KeepAll, window, cx);
                            })),
                    ),
            )
    }

    fn is_subagent_canceled_or_failed(&self, cx: &App) -> bool {
        let Some(parent_session_id) = self.parent_session_id.as_ref() else {
            return false;
        };

        // A subagent that reports its own state shows that. Otherwise, as for a native
        // subagent saved before it recorded outcomes, its outcome is its parent's tool call.
        let thread = self.thread.read(cx);
        if thread.subagent_association().is_some() && thread.has_received_session_state() {
            return SubagentCardState::from_acp_subagent(thread, None)
                .status
                .is_failed_or_canceled();
        }

        let my_session_id = thread.session_id().clone();

        self.server_view
            .upgrade()
            .and_then(|sv| sv.read(cx).thread_view(parent_session_id))
            .is_some_and(|parent_view| {
                parent_view
                    .read(cx)
                    .thread
                    .read(cx)
                    .tool_call_for_subagent(&my_session_id)
                    .is_some_and(|tool_call| {
                        SubagentStatus::from_tool_call(tool_call, cx).is_failed_or_canceled()
                    })
            })
    }

    /// Role/model/state/duration/cost of this subagent, taken from the parent card's tool call
    fn subagent_summary(
        &self,
        parent_session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<SharedString> {
        let session_id = self.thread.read(cx).session_id().clone();
        let parent = self.server_view.upgrade()?;
        let parent_thread = parent.read(cx).as_connected()?;
        let parent_thread = parent_thread.threads.get(parent_session_id)?.clone();
        let parent_thread = parent_thread.read(cx).thread.clone();
        let parent_thread = parent_thread.read(cx);
        parent_thread.entries().iter().find_map(|entry| {
            let AgentThreadEntry::ToolCall(tool_call) = entry else {
                return None;
            };
            let info = tool_call.subagent_session_info.as_ref()?;
            if info.session_id != session_id {
                return None;
            }
            let agent = tool_call.raw_input.as_ref()?.get("zepiAgent")?;
            let detail = agent.get("detail")?.as_str()?;
            (!detail.is_empty()).then(|| SharedString::from(detail.to_string()))
        })
    }

    pub(crate) fn render_subagent_titlebar(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if self.parent_session_id.is_none() {
            return None;
        }
        let parent_session_id = self.thread.read(cx).parent_session_id()?.clone();

        let server_view = self.server_view.clone();
        let thread = self.thread.clone();
        let is_done = thread.read(cx).status() == ThreadStatus::Idle;
        let is_canceled_or_failed = self.is_subagent_canceled_or_failed(cx);
       let summary = self.subagent_summary(&parent_session_id, cx);
       // An ACP subagent can only be cancelled when its parent advertises `cancel` for it.
        let can_stop = !is_done
            && thread
                .read(cx)
                .subagent_association()
                .is_none_or(|association| association.can_cancel);

        let max_content_width = AgentSettings::get_global(cx).max_content_width;

        Some(
            h_flex()
                .w_full()
                .min_h(Tab::container_height(cx))
                .items_start()
                .border_b_1()
                .when(is_done && is_canceled_or_failed, |this| {
                    this.border_dashed()
                })
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().editor_background.opacity(0.2))
                .child(
                    h_flex()
                        .size_full()
                        .items_start()
                        .when_some(max_content_width, |this, max_w| this.max_w(max_w).mx_auto())
                        .pl_2()
                        .pr_1()
                        .flex_shrink_0()
                        .justify_between()
                        .gap_1()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .gap_2()
                                        .child(
                                            Icon::new(IconName::ForwardArrowUp)
                                                .size(IconSize::Small)
                                                .color(Color::Muted),
                                        )
                                        .child(self.title_editor.clone())
                                        .when(is_done && is_canceled_or_failed, |this| {
                                            this.child(Icon::new(IconName::Close).color(Color::Error))
                                        })
                                        .when(is_done && !is_canceled_or_failed, |this| {
                                            this.child(Icon::new(IconName::Check).color(Color::Success))
                                        }),
                                )
                                .when_some(summary, |this, summary| {
                                    this.child(
                                        Label::new(summary)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted)
                                            .truncate(),
                                    )
                                })
                                .when(is_done && is_canceled_or_failed, |this| {
                                    this.child(Icon::new(IconName::Close).color(Color::Error))
                                })
                                .when(is_done && !is_canceled_or_failed, |this| {
                                    this.child(Icon::new(IconName::Check).color(Color::Success))
                                }),
                        )
                        .child(
                            h_flex()
                                .gap_0p5()
                                .when(can_stop, |this| {
                                    this.child(
                                        div()
                                            .debug_selector(|| "subagent-titlebar-stop".into())
                                            .child(
                                                IconButton::new("stop_subagent", IconName::Stop)
                                                    .icon_size(IconSize::Small)
                                                    .icon_color(Color::Error)
                                                    .tooltip(Tooltip::text("Stop Subagent"))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.cancel_thread(&thread, cx)
                                                                .detach();
                                                        },
                                                    )),
                                            ),
                                    )
                                })
                                .child(
                                    IconButton::new("minimize_subagent", IconName::Dash)
                                        .icon_size(IconSize::Small)
                                        .tooltip(Tooltip::text("Minimize Subagent"))
                                        .on_click(move |_, window, cx| {
                                            let _ = server_view.update(cx, |server_view, cx| {
                                                server_view.navigate_to_thread(
                                                    parent_session_id.clone(),
                                                    window,
                                                    cx,
                                                );
                                            });
                                        }),
                                ),
                        ),
                ),
        )
    }

    pub fn render_message_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.is_subagent() {
            return h_flex()
                .px_2()
                .py_1()
                .children(
                    self.config_options_view
                        .clone()
                        .filter(|view| view.read(cx).is_read_only()),
                )
                .into_any_element();
        }

        let focus_handle = self.message_editor.focus_handle(cx);
        let editor_bg_color = cx.theme().colors().editor_background;

        let editor_expanded = self.editor_expanded;
        let (expand_icon, expand_tooltip) = if editor_expanded {
            (IconName::Minimize, "Minimize Message Editor")
        } else {
            (IconName::Maximize, "Expand Message Editor")
        };

        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        let has_messages = self.has_visible_conversation(cx);
        let zepi = std::env::var_os("ZEPI_ROOT").is_some();
        // zepi keeps the composer compact at the bottom instead of filling the panel
        let fills_container = editor_expanded || (!has_messages && !zepi);
        let view = cx.entity().downgrade();
        let measure = gpui::canvas(move |bounds, _window, cx| {
            let font = theme::theme_settings(cx).buffer_font(cx);
            let font_id = cx.text_system().resolve_font(&font);
            let cell = cx.text_system().advance(font_id, px(12.), 'm').map(|size| f32::from(size.width)).unwrap_or(7.2).max(1.);
            let columns = ((f32::from(bounds.size.width) - 16.) / cell).floor().clamp(10., 1000.) as usize;
            let view = view.clone();
            cx.defer(move |cx| {let _ = view.update(cx, |this, cx| {
                this.zepi_ui_columns = columns;this.zepi_publish_editor(cx);
            });});
        }, |_, _, _, _| {}).absolute().size_full().top_0().left_0();
        let composer_is_read_only = self.message_editor.read(cx).editor().read(cx).read_only(cx);
        let discard_draft_button = composer_is_read_only.then(|| {
            div()
                .debug_selector(|| "discard-protected-draft".into())
                .child(
                    Button::new("discard-protected-draft", "Discard draft")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this._draft_resolve_task.take();
                            this.message_editor.update(cx, |editor, cx| {
                                editor.set_read_only(false, cx);
                                editor.set_message(Vec::new(), window, cx);
                            });
                            this.clear_thread_error(cx);
                        })),
                )
        });

        h_flex()
            .py_2()
            .when(zepi, |this| this.py_1())
            .bg(editor_bg_color)
            .justify_center()
            .relative()
            .on_action(cx.listener(Self::handle_message_editor_move_up))
            .map(|this| {
                #[cfg(all(windows, feature = "audio"))]
                let this = this.on_action(cx.listener(Self::cancel_voice_action));
                if has_messages {
                    this.on_action(cx.listener(Self::expand_message_editor))
                        .flex_none()
                        .border_t_1()
                        .border_color(cx.theme().colors().border)
                        .when(editor_expanded, |this| this.h(vh(0.8, window)).min_h_0().flex_shrink_1())
                } else if zepi {
                    this.flex_none()
                        .w_full()
                        .border_t_1()
                        .border_color(cx.theme().colors().border)
                        .when(editor_expanded, |this| this.h(vh(0.8, window)).min_h_0().flex_shrink_1())
                } else {
                    this.flex_1().size_full()
                }
            })
            .child(
                v_flex()
                    .when_some(max_content_width, |this, max_w| this.flex_basis(max_w))
                    .when(max_content_width.is_none(), |this| this.w_full())
                    .min_w_0()
                    .when(fills_container, |this| this.h_full())
                    .px_2()
                    .flex_shrink_1()
                    .flex_grow_0()
                    .justify_between()
                    .gap_2()
                    .when(zepi, |this| this.gap_1())
                    .relative()
                    .child(measure)
                    .when(self.zepi_pi_ui.widgets.values().any(|widget| widget.placement == "aboveEditor"), |this| this.child(self.zepi_pi_ui.widgets("aboveEditor", cx)))
                    .child(
                        v_flex()
                            .id("zepi-composer-scroll")
                            .relative()
                            .w_full()
                            .min_h_0()
                            .when(fills_container, |this| this.flex_1())
                            .pt_1()
                            .pr_2p5()
                            .capture_action(
                                cx.listener(Self::handle_message_editor_toggle_soft_wrap),
                            )
                            .capture_action(
                                cx.listener(Self::handle_message_editor_chat_with_follow),
                            )
                            .when(zepi, |this| {
                                let palette = crate::zepi_theme::palette(cx).unwrap_or_default();
                                this.rounded_md()
                                    .border_1()
                                    .border_color(if focus_handle.contains_focused(window, cx) {
                                        palette.border_accent.or(palette.border)
                                    } else {
                                        palette.border
                                    }.unwrap_or(cx.theme().colors().border_variant))
                                    .bg(palette.user_bg.unwrap_or(cx.theme().colors().editor_background))
                            })
                            .child(self.message_editor.clone())
                            .when(has_messages || zepi, |this| {
                                this.child(
                                    h_flex()
                                        .absolute()
                                        .top_0()
                                        .right_0()
                                        .opacity(0.5)
                                        .hover(|s| s.opacity(1.0))
                                        .child(
                                            IconButton::new("toggle-height", expand_icon)
                                                .icon_size(IconSize::Small)
                                                .icon_color(Color::Muted)
                                                .tooltip({
                                                    move |_window, cx| {
                                                        Tooltip::for_action_in(
                                                            expand_tooltip,
                                                            &ExpandMessageEditor,
                                                            &focus_handle,
                                                            cx,
                                                        )
                                                    }
                                                })
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.expand_message_editor(
                                                        &ExpandMessageEditor,
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        ),
                                )
                            }),
                    )
                    .when(self.zepi_pi_ui.widgets.values().any(|widget| widget.placement == "belowEditor"), |this| this.child(self.zepi_pi_ui.widgets("belowEditor", cx)))
                    .when_some(self.zepi_pi_ui.footer.as_ref(), |this, lines| this.child(crate::zepi_pi_ui::PiUiState::component("pi-footer".into(), lines, cx)))
                    .when(self.zepi_pi_ui.footer.is_none() && !self.zepi_pi_ui.statuses.is_empty(), |this| this.child(self.zepi_pi_ui.statuses()))
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_none()
                            .flex_wrap()
                            .justify_between()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_0p5()
                                    .child(self.render_add_context_button(cx))
                                    .child(self.render_follow_toggle(cx))
                                    .map(|this| match &self.config_options_view {
                                        Some(config_view) => this
                                            .children(config_view.read(cx).response_controls(cx)),
                                        None => this
                                            .children(self.render_fast_mode_control(cx))
                                            .children(self.render_thinking_control(cx)),
                                    }),
                            )
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_wrap()
                                    .gap_1()
                                    .children(self.render_activity_status_label(cx))
                                    .children(discard_draft_button)
                                    .children(self.render_token_usage(cx))
                                    .children(self.render_thread_only_indicator(cx))
                                    .children(self.profile_selector.clone())
                                    .map(|this| match self.config_options_view.clone() {
                                        Some(config_view) => this.child(config_view),
                                        None => this
                                            .children(self.mode_selector.clone())
                                            .children(self.model_selector.clone()),
                                    })
                                    .map(|this| {
                                        #[cfg(all(windows, feature = "audio"))]
                                        let this = this.children(self.render_voice_input(cx));
                                        this
                                    })
                                    .child(self.render_send_button(cx)),
                            ),
                    ),
            )
            .into_any()
    }

    fn render_thread_only_indicator(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.as_native_thread(cx)?;
        if !thread.read(cx).is_thread_only() {
            return None;
        }

        let can_reset = thread.read(cx).can_reset_to_defaults(cx);
        let thread = thread.downgrade();
        let trigger = ButtonLike::new("thread-only-indicator")
            .width(px(24.))
            .aria_label("Thread-Only Mode")
            .child(Indicator::dot().color(Color::Accent));
        Some(
            PopoverMenu::new("thread-only-menu")
                .trigger_with_tooltip(trigger, Tooltip::text("Thread-Only Mode"))
                .anchor(gpui::Anchor::BottomRight)
                .offset(gpui::point(px(0.), px(-2.)))
                .menu(move |window, cx| {
                    let thread = thread.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                        menu.custom_row(|_window, _cx| {
                            div()
                                .max_w_72()
                                .child(Label::new("Thread-Only Mode"))
                                .child(
                                    Label::new(
                                        "Changes to the model, profile and other options in \
                                         this thread aren't saved as your defaults.",
                                    )
                                    .color(Color::Muted),
                                )
                                .into_any_element()
                        })
                        .separator()
                        .when(can_reset, |menu| {
                            let thread = thread.clone();
                            menu.entry(
                                "Reset to Defaults",
                                Some(Box::new(ResetThreadToDefaults)),
                                move |_window, cx| {
                                    thread
                                        .update(cx, |thread, cx| thread.reset_to_defaults(cx))
                                        .ok();
                                },
                            )
                        })
                        .entry(
                            "Save as Default",
                            Some(Box::new(SaveThreadAsDefaults)),
                            move |_window, cx| {
                                thread
                                    .update(cx, |thread, cx| thread.save_as_defaults(cx))
                                    .ok();
                            },
                        )
                    }))
                })
                .into_any_element(),
        )
    }

    fn render_activity_status_label(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        let thread = self.thread.read(cx);
        let (id, label, tooltip): (_, SharedString, _) = match thread.foreground_activity() {
            ForegroundActivity::Unconfirmed => (
                "activity-unconfirmed",
                "Activity unconfirmed".into(),
                "The session is attached, but the agent has not reported its activity. You can send manually; automatic sends wait for confirmed Idle.",
            ),
            ForegroundActivity::Unknown => (
                "activity-unknown",
                "Activity unknown".into(),
                "The agent can't currently tell whether it is working. You can send manually; automatic sends wait for confirmed Idle.",
            ),
            ForegroundActivity::Idle => {
                let background_count = thread.background_work().map_or(0, <[_]>::len);
                if background_count == 0 {
                    return None;
                }
                (
                    "activity-background",
                    if background_count == 1 {
                        "1 task in background".into()
                    } else {
                        format!("{background_count} tasks in background").into()
                    },
                    "The agent finished responding, but work it started keeps running in the background, such as a dev server or a scheduled task.",
                )
            }
            ForegroundActivity::Running | ForegroundActivity::RequiresAction => return None,
        };
        Some(
            div()
                .id(id)
                .debug_selector(move || id.into())
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .tooltip(Tooltip::text(tooltip)),
        )
    }

    fn render_queue_steer_button(
        &self,
        entry_id: QueueEntryId,
        index: usize,
        is_next: bool,
        steer_on: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let focus_handle = self.message_editor.focus_handle(cx);

        Button::new(("steer", index), "Steer")
            .label_size(LabelSize::Small)
            .toggle_state(steer_on)
            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
            .when(is_next, |this| {
                this.key_binding(
                    KeyBinding::for_action_in(&ToggleSteerFirstQueuedMessage, &focus_handle, cx)
                        .map(|kb| kb.size(rems_from_px(12_f32))),
                )
            })
            .tooltip(move |_window, cx| {
                Tooltip::with_meta(
                    "Steer",
                    None,
                    "Interrupt the agent at its next step to send this message. \
                     When off, queued messages wait for the agent to finish.",
                    cx,
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_queue_entry_steer(entry_id, cx);
            }))
    }

    fn render_message_queue_entries(
        &self,
        _window: &mut Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let message_editor = self.message_editor.read(cx);
        let focus_handle = message_editor.focus_handle(cx);

        let queue_len = self.message_queue.len();
        let can_fast_track = self.message_queue.can_fast_track();
        let is_native = self.as_native_thread(cx).is_some();

        v_flex()
            .id("message_queue_list")
            .max_h_40()
            .overflow_y_scroll()
            .when(self.message_queue.is_paused(), |view| view.child(
                h_flex().px_2().py_1().child(Label::new("Queue paused").size(LabelSize::Small).color(Color::Muted))
            ))
            .children(self.message_queue.iter().enumerate().map(|(index, entry)| {
                let entry_id = entry.id;
                let editor = &entry.editor;
                let is_next = index == 0;
                let (icon_color, tooltip_text) = if entry.boundary {
                    (Color::Muted, "Waiting for pi to consume this message at its next step")
                } else if entry.needs_review {
                    (Color::Warning, "Delivery interrupted. Review agent history before resending.")
                } else if is_next {
                    (Color::Accent, "Next in Queue")
                } else {
                    (Color::Muted, "In Queue")
                };

                let editor_focused = editor.focus_handle(cx).is_focused(_window);
                let keybinding_size = rems_from_px(12_f32);
                let steer_on = entry.steer;

                h_flex()
                    .group("queue_entry")
                    .w_full()
                    .flex_wrap()
                    .p_1p5()
                    .gap_1()
                    .bg(cx.theme().colors().editor_background)
                    .when(index < queue_len - 1, |this| {
                        this.border_b_1()
                            .border_color(cx.theme().colors().border_variant)
                    })
                    .child(
                        div()
                            .id("next_in_queue")
                            .flex_none()
                            .child(
                                Icon::new(IconName::Circle)
                                    .size(IconSize::Small)
                                    .color(icon_color),
                            )
                            .tooltip(Tooltip::text(tooltip_text)),
                    )
                    .child(editor.clone())
                    .child(
                        h_flex().gap_1()
                            .child(IconButton::new(("queue_move_up", index), IconName::ArrowUp)
                                .icon_size(IconSize::Small)
                                .disabled(!self.message_queue.can_move(entry_id, -1))
                                .tooltip(Tooltip::text("Move Message Up"))
                                .on_click(cx.listener(move |this, _, _, cx| this.move_queue_entry(entry_id, -1, cx))))
                            .child(IconButton::new(("queue_move_down", index), IconName::ArrowDown)
                                .icon_size(IconSize::Small)
                                .disabled(!self.message_queue.can_move(entry_id, 1))
                                .tooltip(Tooltip::text("Move Message Down"))
                                .on_click(cx.listener(move |this, _, _, cx| this.move_queue_entry(entry_id, 1, cx))))
                    )
                    .child(if editor_focused {
                        h_flex()
                            .gap_1()
                            .ml_auto()
                            .justify_end()
                            .child(
                                IconButton::new(("edit", index), IconName::Pencil).disabled(entry.boundary)
                                    .icon_size(IconSize::Small)
                                    .tooltip(|_window, cx| {
                                        Tooltip::with_meta(
                                            "Edit Queued Message",
                                            None,
                                            "Type anything to edit",
                                            cx,
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.move_queued_message_to_main_editor(
                                            entry_id, None, None, window, cx,
                                        );
                                    })),
                            )
                            .when(is_native, |row| {
                                row.child(self.render_queue_steer_button(
                                    entry_id, index, is_next, steer_on, cx,
                                ))
                            })
                            .child(
                                Button::new(("send_now_focused", index), "Send Now")
                                    .label_size(LabelSize::Small)
                                    .disabled(entry.boundary)
                                    .style(ButtonStyle::Outlined)
                                    .key_binding(
                                        KeyBinding::for_action_in(
                                            &SendImmediately,
                                            &editor.focus_handle(cx),
                                            cx,
                                        )
                                        .map(|kb| kb.size(keybinding_size)),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.send_queued_message_now(entry_id, window, cx);
                                    })),
                            )
                    } else {
                        h_flex()
                            .when(!is_next, |this| this.visible_on_hover("queue_entry"))
                            .gap_1()
                            .ml_auto()
                            .justify_end()
                            .child(
                                IconButton::new(("delete", index), IconName::Trash).disabled(entry.boundary)
                                    .icon_size(IconSize::Small)
                                    .tooltip({
                                        let focus_handle = focus_handle.clone();
                                        move |_window, cx| {
                                            if is_next {
                                                Tooltip::for_action_in(
                                                    "Remove Message from Queue",
                                                    &RemoveFirstQueuedMessage,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            } else {
                                                Tooltip::simple("Remove Message from Queue", cx)
                                            }
                                        }
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_from_queue(entry_id, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                IconButton::new(("edit", index), IconName::Pencil).disabled(entry.boundary)
                                    .icon_size(IconSize::Small)
                                    .tooltip({
                                        let focus_handle = focus_handle.clone();
                                        move |_window, cx| {
                                            if is_next {
                                                Tooltip::for_action_in(
                                                    "Edit",
                                                    &EditFirstQueuedMessage,
                                                    &focus_handle,
                                                    cx,
                                                )
                                            } else {
                                                Tooltip::simple("Edit", cx)
                                            }
                                        }
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.move_queued_message_to_main_editor(
                                            entry_id, None, None, window, cx,
                                        );
                                    })),
                            )
                            .when(is_native, |row| {
                                row.child(self.render_queue_steer_button(
                                    entry_id, index, is_next, steer_on, cx,
                                ))
                            })
                            .child(
                                Button::new(("send_now", index), if entry.boundary { "Sending next…" } else if entry.needs_review { "Review" } else { "Send Now" })
                                    .label_size(LabelSize::Small)
                                    .disabled(entry.boundary)
                                    .when(is_next, |this| this.style(ButtonStyle::Outlined))
                                    .when(is_next && message_editor.is_empty(cx), |this| {
                                        let action: Box<dyn gpui::Action> = if can_fast_track {
                                            Box::new(Chat)
                                        } else {
                                            Box::new(SendNextQueuedMessage)
                                        };

                                        this.key_binding(
                                            KeyBinding::for_action_in(
                                                action.as_ref(),
                                                &focus_handle,
                                                cx,
                                            )
                                            .map(|kb| kb.size(keybinding_size)),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.send_queued_message_now(entry_id, window, cx);
                                    })),
                            )
                    })
            }))
            .into_any_element()
    }

    fn supports_split_token_display(&self, cx: &App) -> bool {
        self.as_native_thread(cx)
            .and_then(|thread| thread.read(cx).model())
            .is_some_and(|model| model.supports_split_token_display())
    }

    fn render_token_usage(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let thread = self.thread.read(cx);
        let is_pi = self.agent_id.as_ref() == "zepi-pi";
        let reported_usage = thread.token_usage();
        let empty_usage = acp_thread::TokenUsage::default();
        let usage = reported_usage.or(is_pi.then_some(&empty_usage))?;
        let show_split = self.supports_split_token_display(cx);
        let output_rate_label = is_pi.then(|| {
            match thread.zepi_turn().model_tokens_per_second {
                Some(0) => "<1 tok/s".into(),
                Some(rate) => format!("{rate} tok/s"),
                None => "— tok/s".into(),
            }
        });

        let cost_label = thread
            .cost()
            .map(|cost| {
                let precision = if cost.amount > 0.0 && cost.amount < 0.01 {
                    4
                } else {
                    2
                };
                format!("{:.prec$} {}", cost.amount, cost.currency, prec = precision)
            })
            .or_else(|| (is_pi && reported_usage.is_none()).then(|| "—".into()));

        let progress_color = |ratio: f32| -> Hsla {
            if ratio >= 0.85 {
                cx.theme().status().warning
            } else {
                cx.theme().colors().text_muted
            }
        };

        let used = crate::humanize_token_count(usage.used_tokens);
        let max = if is_pi && usage.max_tokens == 0 {
            "—".into()
        } else {
            crate::humanize_token_count(usage.max_tokens)
        };
        let input_tokens_label = crate::humanize_token_count(usage.input_tokens);
        let output_tokens_label = crate::humanize_token_count(usage.output_tokens);

        let progress_ratio = if usage.max_tokens > 0 {
            usage.used_tokens as f32 / usage.max_tokens as f32
        } else {
            0.0
        };

        let ring_size = px(16.0);
        let stroke_width = px(2.);

        let percentage = format!("{}%", (progress_ratio * 100.0).round() as u32);

        let tooltip_separator_color = Color::Custom(cx.theme().colors().text_disabled.opacity(0.6));

        let (project_rules_count, project_entry_ids) = self
            .as_native_thread(cx)
            .map(|thread| {
                let project_context = thread.read(cx).project_context().read(cx);
                let project_entry_ids = project_context
                    .worktrees
                    .iter()
                    .filter_map(|wt| wt.rules_file.as_ref())
                    .map(|rf| ProjectEntryId::from_usize(rf.project_entry_id))
                    .collect::<Vec<_>>();
                let project_rules_count = project_entry_ids.len();
                (project_rules_count, project_entry_ids)
            })
            .unwrap_or_default();

        let global_agents_md_loaded = UserAgentsMd::global(cx)
            .and_then(|md| md.content())
            .is_some();

        let workspace = self.workspace.clone();

        let (max_input_tokens, max_output_tokens) = self
            .as_native_thread(cx)
            .map(|thread| {
                let thread = thread.read(cx);
                (
                    thread.input_token_capacity().unwrap_or(usage.max_tokens),
                    thread
                        .model()
                        .and_then(|model| model.max_output_tokens())
                        .unwrap_or(0),
                )
            })
            .unwrap_or((usage.max_tokens, 0));
        let input_max_label = crate::humanize_token_count(max_input_tokens);
        let output_max_label = crate::humanize_token_count(max_output_tokens);

        let build_tooltip = {
            move |_window: &mut Window, cx: &mut App| {
                let percentage = percentage.clone();
                let used = used.clone();
                let max = max.clone();
                let input_tokens_label = input_tokens_label.clone();
                let output_tokens_label = output_tokens_label.clone();
                let input_max_label = input_max_label.clone();
                let output_max_label = output_max_label.clone();
                let project_entry_ids = project_entry_ids.clone();
                let workspace = workspace.clone();
                let cost_label = cost_label.clone();
                let output_rate_label = output_rate_label.clone();
                cx.new(move |_cx| TokenUsageTooltip {
                    percentage,
                    used,
                    max,
                    input_tokens: input_tokens_label,
                    output_tokens: output_tokens_label,
                    input_max: input_max_label,
                    output_max: output_max_label,
                    show_split,
                    cost_label,
                    output_rate_label,
                    separator_color: tooltip_separator_color,
                    global_agents_md_loaded,
                    project_rules_count,
                    project_entry_ids,
                    workspace,
                })
                .into()
            }
        };

        if show_split {
            let input_max_raw = max_input_tokens;
            let output_max_raw = max_output_tokens;

            let input_ratio = if input_max_raw > 0 {
                usage.input_tokens as f32 / input_max_raw as f32
            } else {
                0.0
            };
            let output_ratio = if output_max_raw > 0 {
                usage.output_tokens as f32 / output_max_raw as f32
            } else {
                0.0
            };

            Some(
                h_flex()
                    .id("split_token_usage")
                    .flex_shrink_0()
                    .gap_1p5()
                    .mr_1()
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Icon::new(IconName::ArrowUp)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                CircularProgress::new(
                                    usage.input_tokens as f32,
                                    input_max_raw as f32,
                                    ring_size,
                                    cx,
                                )
                                .stroke_width(stroke_width)
                                .progress_color(progress_color(input_ratio)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .child(
                                Icon::new(IconName::ArrowDown)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                CircularProgress::new(
                                    usage.output_tokens as f32,
                                    output_max_raw as f32,
                                    ring_size,
                                    cx,
                                )
                                .stroke_width(stroke_width)
                                .progress_color(progress_color(output_ratio)),
                            ),
                    )
                    .hoverable_tooltip(build_tooltip)
                    .into_any_element(),
            )
        } else {
            Some(
                h_flex()
                    .id("circular_progress_tokens")
                    .mt_px()
                    .mr_1()
                    .when(is_pi, |this| this.mr(px(-2.5)))
                    .child(
                        CircularProgress::new(progress_ratio, 1.0, ring_size, cx)
                            .stroke_width(stroke_width)
                            .progress_color(progress_color(progress_ratio)),
                    )
                    .hoverable_tooltip(build_tooltip)
                    .into_any_element(),
            )
        }
    }

    fn refresh_sandbox_status(&mut self, cx: &mut Context<Self>) -> Option<VerifiedSandboxStatus> {
        let thread = self.as_native_thread(cx)?;
        let (key, refresh) =
            thread.update(cx, |thread, cx| thread.refresh_verified_sandbox_status(cx))?;

        if self.sandbox_status_key.as_ref() == Some(&key) {
            return self.sandbox_status.clone();
        }

        match refresh {
            SandboxStatusRefresh::Ready(status) => {
                self.sandbox_status = Some(status.clone());
                self.sandbox_status_key = Some(key);
                self.pending_sandbox_status_key = None;
                Some(status)
            }
            SandboxStatusRefresh::Pending(task) => {
                if self.pending_sandbox_status_key.as_ref() != Some(&key) {
                    self.sandbox_status = None;
                    self.sandbox_status_key = None;
                    self.pending_sandbox_status_key = Some(key.clone());
                    self._sandbox_status_refresh_task = Some(cx.spawn(async move |this, cx| {
                        let status = task.await;
                        this.update(cx, |this, cx| {
                            if this.pending_sandbox_status_key.as_ref() == Some(&key) {
                                this.sandbox_status = Some(status);
                                this.sandbox_status_key = Some(key);
                                this.pending_sandbox_status_key = None;
                                cx.notify();
                            }
                        })
                        .ok();
                    }));
                }
                None
            }
        }
    }

    pub fn render_sandbox_status(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let status = self.refresh_sandbox_status(cx)?;
        let settings_sandbox = status.settings_sandbox.clone();
        let thread_sandbox = status.thread_sandbox.clone();
        let baseline = status.baseline_writable_paths;

        // The lock is struck only when the *merged* result is unsandboxed (the
        // agent runs with ambient permissions). A layer that is merely wide open
        // but still sandboxed keeps the closed lock.
        let (icon, icon_color) = if settings_sandbox
            .clone()
            .merge(thread_sandbox.clone())
            .is_unsandboxed()
        {
            (IconName::LockOff, Color::Muted)
        } else {
            (IconName::Lock, Color::Default)
        };

        let tooltip = match (settings_sandbox, thread_sandbox) {
            // No sandbox at all because the user turned it off in settings: the
            // per-thread layer is moot, so don't show it.
            (ThreadSandbox::Unsandboxed, _) => SandboxStatusTooltip::disabled_in_settings(),
            // Sandboxed by settings, but disabled for this thread: show the
            // settings scope (greyed) for context above the disabled status.
            (ThreadSandbox::Sandboxed(settings_policy), ThreadSandbox::Unsandboxed) => {
                let settings = augment_settings_sandbox_policy(&settings_policy, baseline);
                SandboxStatusTooltip::disabled_for_thread(sandbox_section(
                    "Defined in your settings:",
                    &settings,
                    true,
                ))
            }
            (
                ThreadSandbox::Sandboxed(settings_policy),
                ThreadSandbox::Sandboxed(thread_policy),
            ) => {
                let settings = augment_settings_sandbox_policy(&settings_policy, baseline);
                let thread = SandboxPolicyDisplay::from_policy(&thread_policy);
                // Omit the per-thread section when it grants nothing extra.
                let thread = (!sandbox_policy_grants_nothing(&thread))
                    .then(|| sandbox_section("Allowed for this thread:", &thread, false));
                SandboxStatusTooltip::enabled(
                    sandbox_section("Defined in your settings:", &settings, true),
                    thread,
                )
            }
        };

        Some(
            h_flex()
                .gap_1()
                .child(
                    IconButton::new("sandbox-status", icon)
                        .icon_size(IconSize::Small)
                        .icon_color(icon_color)
                        .tooltip(Tooltip::element(move |_window, _cx| {
                            tooltip.clone().into_any_element()
                        }))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(zed_actions::OpenSettingsAt {
                                    path: zed_actions::AGENT_SANDBOX_SETTINGS_PATH.to_string(),
                                    target: None,
                                }),
                                cx,
                            );
                        }),
                )
                .child(Divider::vertical())
                .into_any_element(),
        )
    }

    fn render_fast_mode_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.as_native_thread(cx)?.read(cx);
        let model = thread.model()?;
        if model.supports_ultrafast_mode {
            return Some(
                self.render_response_speed_picker(
                    model.supports_fast_mode(),
                    thread
                        .speed()
                        .filter(|speed| model.supports_speed(*speed))
                        .unwrap_or_default(),
                    cx,
                ),
            );
        }
        if !model.supports_fast_mode() {
            return None;
        }
        let is_fast = matches!(thread.speed(), Some(Speed::Fast));

        let (tooltip_label, new_speed) = if is_fast {
            ("Disable Fast Mode", Speed::Standard)
        } else {
            ("Enable Fast Mode", Speed::Fast)
        };

        let focus_handle = self.message_editor.focus_handle(cx);

        let pending_confirmation = (!is_fast)
            .then(|| self.pending_fast_mode_confirmation(cx))
            .flatten();

        let icon_button = fast_mode_button("fast-mode", is_fast, cx);

        if let Some((provider_id, model_id, confirmation)) = pending_confirmation {
            let weak_self = cx.entity().downgrade();
            let tooltip_focus = focus_handle;

            return Some(
                PopoverMenu::new("fast-mode-warning")
                    .with_handle(self.fast_mode_menu_handle.clone())
                    .trigger_with_tooltip(icon_button, move |_, cx| {
                        Tooltip::for_action_in(tooltip_label, &ToggleFastMode, &tooltip_focus, cx)
                    })
                    .menu(move |window, cx| {
                        let weak_self = weak_self.clone();
                        let confirmation = confirmation.clone();
                        let provider_id = provider_id.clone();
                        let model_id = model_id.clone();

                        Some(ContextMenu::build(window, cx, move |menu, _window, _cx| {
                            let message = confirmation.message.clone();
                            menu.custom_row(move |_window, _cx| {
                                div()
                                    .max_w_72()
                                    .child(Label::new(confirmation.title.clone()))
                                    .child(Label::new(message.clone()).color(Color::Muted))
                                    .into_any_element()
                            })
                            .separator()
                            .item(ContextMenuEntry::new("Enable Now").handler({
                                let weak_self = weak_self.clone();
                                move |_window, cx| {
                                    weak_self
                                        .update(cx, |this, cx| {
                                            this.apply_fast_mode_speed(Speed::Fast, cx);
                                        })
                                        .log_err();
                                }
                            }))
                            .item(
                                ContextMenuEntry::new("Enable and Don't Show Again").handler({
                                    let weak_self = weak_self.clone();
                                    let provider_id = provider_id.clone();
                                    let model_id = model_id;
                                    move |_window, cx| {
                                        weak_self
                                            .update(cx, |this, cx| {
                                                this.apply_fast_mode_speed(Speed::Fast, cx);
                                            })
                                            .log_err();
                                        set_fast_mode_warning_dismissed(
                                            &provider_id,
                                            &model_id,
                                            cx,
                                        );
                                    }
                                }),
                            )
                        }))
                    })
                    .offset(gpui::Point {
                        x: px(0.0),
                        y: px(-2.0),
                    })
                    .anchor(gpui::Anchor::BottomLeft)
                    .into_any_element(),
            );
        }

        Some(
            icon_button
                .tooltip(move |_, cx| {
                    Tooltip::for_action_in(tooltip_label, &ToggleFastMode, &focus_handle, cx)
                })
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.apply_fast_mode_speed(new_speed, cx);
                }))
                .into_any_element(),
        )
    }

    fn render_response_speed_picker(
        &self,
        supports_fast: bool,
        speed: Speed,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (icon, label) = match speed {
            Speed::Standard => (IconName::FastForwardOff, "Response Speed: Standard"),
            Speed::Fast => (IconName::FastForward, "Response Speed: Fast"),
            Speed::Ultrafast => (IconName::FastForwardUltrafast, "Response Speed: Ultrafast"),
        };
        let button = ButtonLike::new("response-speed")
            .selected_style(ButtonStyle::Tinted(TintColor::Accent))
            .aria_label(label)
            .child(
                Icon::new(icon)
                    .size(IconSize::Small)
                    .color(if speed == Speed::Standard {
                        Color::Disabled
                    } else {
                        Color::Accent
                    }),
            );
        let focus = self.message_editor.focus_handle(cx);
        let view = cx.entity().downgrade();
        PopoverMenu::new("response-speed-menu")
            .trigger_with_tooltip(button, move |_, cx| {
                let focus = focus.clone();
                cx.new(|_| ResponseSpeedTooltip {
                    focus,
                    speed,
                    supports_fast,
                })
                .into()
            })
            .anchor(gpui::Anchor::BottomRight)
            .offset(gpui::point(px(0.), px(-2.)))
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _, _| {
                    menu = menu.header("Speed").spacing(ui::ListItemSpacing::Sparse);
                    for (choice, label, description) in [
                        (Speed::Standard, "Standard", "Default Speed and Usage"),
                        (Speed::Fast, "Fast", "Faster Responses  •  Higher Usage"),
                        (
                            Speed::Ultrafast,
                            "Ultrafast",
                            "Fastest Responses  •  Highest Usage",
                        ),
                    ] {
                        if choice == Speed::Fast && !supports_fast {
                            continue;
                        }
                        let view = view.clone();
                        menu = menu.custom_entry(
                            move |_, _| {
                                h_flex()
                                    .w_full()
                                    .justify_between()
                                    .gap_4()
                                    .child(
                                        v_flex().child(Label::new(label)).child(
                                            Label::new(description)
                                                .size(LabelSize::Small)
                                                .color(Color::Muted),
                                        ),
                                    )
                                    .when(choice == speed, |row| {
                                        row.child(
                                            Icon::new(IconName::Check)
                                                .size(IconSize::Small)
                                                .color(Color::Accent),
                                        )
                                    })
                                    .into_any_element()
                            },
                            move |_, cx| {
                                view.update(cx, |this, cx| this.apply_fast_mode_speed(choice, cx))
                                    .log_err();
                            },
                        );
                    }
                    menu
                }))
            })
            .into_any_element()
    }

    fn pending_fast_mode_confirmation(
        &self,
        cx: &App,
    ) -> Option<(
        LanguageModelProviderId,
        LanguageModelId,
        FastModeConfirmation,
    )> {
        let thread = self.as_native_thread(cx)?.read(cx);
        let model = thread.model()?;
        let provider_id = model.provider_id();
        let model_id = model.id();
        let confirmation = LanguageModelRegistry::read_global(cx)
            .provider(&provider_id)
            .and_then(|provider| provider.fast_mode_confirmation(cx))?;
        if fast_mode_warning_dismissed(&provider_id, &model_id, cx) {
            return None;
        }
        Some((provider_id, model_id, confirmation))
    }

    fn render_thinking_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let thread = self.as_native_thread(cx)?.read(cx);
        let model = thread.model()?;

        let supports_thinking = model.supports_thinking();
        if !supports_thinking {
            return None;
        }

        let effort_levels = model.supported_effort_levels();
        let selected_effort = thread.thinking_effort().cloned();
        let supports_disabling_thinking =
            model.supports_disabling_thinking_at_effort(selected_effort.as_deref());
        let supports_disabling_thinking_at_any_effort = supports_disabling_thinking
            || effort_levels.iter().any(|effort_level| {
                model.supports_disabling_thinking_at_effort(Some(effort_level.value.as_ref()))
            });

        // A toggle would be dishonest for models that always think at every
        // effort level: only offer the effort selector.
        if !supports_disabling_thinking_at_any_effort {
            if effort_levels.is_empty() {
                return None;
            }
            return Some(
                self.render_effort_selector(effort_levels, selected_effort, true, cx)
                    .into_any_element(),
            );
        }

        let thinking = thread.thinking_enabled() || !supports_disabling_thinking;

        let (tooltip_label, icon, color) = if !supports_disabling_thinking {
            (None, IconName::ThinkingMode, Color::Accent)
        } else if thinking {
            (
                Some("Disable Thinking Mode"),
                IconName::ThinkingMode,
                Color::Accent,
            )
        } else {
            (
                Some("Enable Thinking Mode"),
                IconName::ThinkingModeOff,
                Color::Custom(cx.theme().colors().icon_disabled.opacity(0.8)),
            )
        };

        let focus_handle = self.message_editor.focus_handle(cx);

        let thinking_toggle = IconButton::new("thinking-mode", icon)
            .icon_size(IconSize::Small)
            .icon_color(color)
            .map(|this| {
                if let Some(tooltip_label) = tooltip_label {
                    this.tooltip(move |_, cx| {
                        Tooltip::for_action_in(
                            tooltip_label,
                            &ToggleThinkingMode,
                            &focus_handle,
                            cx,
                        )
                    })
                } else {
                    this.tooltip(Tooltip::text(
                        "Thinking is always on at this effort level. Select a lower effort level to make it optional.",
                    ))
                }
            });
        let thinking_toggle = if supports_disabling_thinking {
            thinking_toggle.on_click(cx.listener(move |this, _, _window, cx| {
                if let Some(thread) = this.as_native_thread(cx) {
                    thread.update(cx, |thread, cx| {
                        let enable_thinking = !thread.thinking_enabled();
                        thread.set_thinking_enabled(enable_thinking, cx);
                        thread.save_model_options(cx, move |model| {
                            model.enable_thinking = enable_thinking
                        });
                    });
                }
            }))
        } else {
            thinking_toggle.cursor_style(gpui::CursorStyle::Arrow)
        };

        if effort_levels.is_empty() {
            return Some(thinking_toggle.into_any_element());
        }

        if !thinking {
            return Some(thinking_toggle.into_any_element());
        }

        let left_btn = thinking_toggle;
        let right_btn = self.render_effort_selector(effort_levels, selected_effort, false, cx);

        Some(
            SplitButton::new(left_btn, right_btn.into_any_element())
                .style(SplitButtonStyle::Transparent)
                .into_any_element(),
        )
    }

    fn render_effort_selector(
        &self,
        supported_effort_levels: Vec<LanguageModelEffortLevel>,
        selected_effort: Option<String>,
        standalone: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let weak_self = cx.weak_entity();

        let default_effort_level = supported_effort_levels
            .iter()
            .find(|effort_level| effort_level.is_default)
            .cloned();

        let selected = selected_effort.and_then(|effort| {
            supported_effort_levels
                .iter()
                .find(|level| level.value == effort)
                .cloned()
        });

        let label = selected
            .clone()
            .or(default_effort_level)
            .map_or("Select Effort".into(), |effort| effort.name);

        let focus_handle = self.message_editor.focus_handle(cx);
        let show_cycle_row = supported_effort_levels.len() > 1;

        let tooltip = Tooltip::element({
            move |_, cx| {
                let mut content = v_flex().gap_1().child(
                    h_flex()
                        .gap_2()
                        .justify_between()
                        .child(Label::new("Change Thinking Effort"))
                        .child(KeyBinding::for_action_in(
                            &ToggleThinkingEffortMenu,
                            &focus_handle,
                            cx,
                        )),
                );

                if show_cycle_row {
                    content = content.child(
                        h_flex()
                            .pt_1()
                            .gap_2()
                            .justify_between()
                            .border_t_1()
                            .border_color(cx.theme().colors().border_variant)
                            .child(Label::new("Cycle Thinking Effort"))
                            .child(KeyBinding::for_action_in(
                                &CycleThinkingEffort,
                                &focus_handle,
                                cx,
                            )),
                    );
                }

                content.into_any_element()
            }
        });

        let trigger = thinking_effort_trigger(
            "effort-selector-trigger",
            label,
            self.thinking_effort_menu_handle.is_deployed(),
            standalone,
            None,
        );

        PopoverMenu::new("effort-selector")
            .trigger_with_tooltip(trigger, tooltip)
            .menu(move |window, cx| {
                Some(ContextMenu::build(window, cx, |mut menu, _window, _cx| {
                    menu = menu.header("Change Thinking Effort");

                    for effort_level in supported_effort_levels.clone() {
                        let is_selected = selected
                            .as_ref()
                            .is_some_and(|selected| selected.value == effort_level.value);
                        let entry = ContextMenuEntry::new(effort_level.name)
                            .toggleable(IconPosition::End, is_selected);

                        let pick_effort = |thread_only: Option<bool>| {
                            let effort = effort_level.value.clone();
                            let weak_self = weak_self.clone();
                            move |window: &mut Window, cx: &mut App| {
                                let effort = effort.to_string();
                                // A click has no secondary confirm of its own, so
                                // it goes by the same modifier a picker row does.
                                let thread_only =
                                    thread_only.unwrap_or_else(|| window.modifiers().secondary(cx));
                                weak_self
                                    .update(cx, |this, cx| {
                                        this.pick_native_agent_thinking_effort(
                                            effort,
                                            thread_only,
                                            cx,
                                        );
                                    })
                                    .ok();
                            }
                        };
                        menu.push_item(
                            entry
                                .handler(pick_effort(None))
                                .secondary_handler(pick_effort(Some(true))),
                        );
                    }

                    menu
                }))
            })
            .with_handle(self.thinking_effort_menu_handle.clone())
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            })
            .anchor(gpui::Anchor::BottomLeft)
    }

    fn render_send_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let message_editor = self.message_editor.read(cx);
        let is_editor_empty = message_editor.is_empty(cx);
        let focus_handle = message_editor.focus_handle(cx);

        let is_generating = self.thread.read(cx).status() == ThreadStatus::Generating;
        let is_unconfirmed = self.thread.read(cx).status() == ThreadStatus::Unconfirmed;
        let needs_review = self.external_source_prompt_needs_review;

        if self.is_loading_contents {
            div()
                .id("loading-message-content")
                .px_1()
                .tooltip(Tooltip::text("Loading Added Context…"))
                .child(loading_contents_spinner(IconSize::default()))
                .into_any_element()
        } else if (is_generating || is_unconfirmed) && is_editor_empty {
            IconButton::new("stop-generation", IconName::Stop)
                .icon_color(Color::Error)
                .style(ButtonStyle::Tinted(TintColor::Error))
                .tooltip(move |_window, cx| {
                    Tooltip::for_action(
                        if is_unconfirmed {
                            "Request Stop (Activity Unconfirmed)"
                        } else {
                            "Stop Generation"
                        },
                        &editor::actions::Cancel,
                        cx,
                    )
                })
                .on_click(cx.listener(|this, _event, _, cx| this.cancel_generation(cx)))
                .into_any_element()
        } else {
            let send_icon = if is_generating {
                IconName::QueueMessage
            } else {
                IconName::Send
            };
            IconButton::new("send-message", send_icon)
                .style(ButtonStyle::Filled)
                .map(|this| {
                    if (is_editor_empty && !is_generating) || needs_review {
                        this.disabled(true).icon_color(Color::Muted)
                    } else {
                        this.icon_color(crate::zepi_theme::palette(cx).and_then(|p| p.accent)
                            .map(Color::Custom).unwrap_or(Color::Accent))
                    }
                })
                .tooltip(move |_window, cx| {
                    if needs_review {
                        Tooltip::with_meta(
                            "Scroll to the End to Send",
                            None,
                            "Prompts from external links must be reviewed in full before sending.",
                            cx,
                        )
                    } else if is_editor_empty && !is_generating {
                        Tooltip::for_action("Type to Send", &Chat, cx)
                    } else if is_generating {
                        let focus_handle = focus_handle.clone();

                        Tooltip::element(move |_window, cx| {
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .justify_between()
                                        .child(Label::new("Queue and Send"))
                                        .child(KeyBinding::for_action_in(&Chat, &focus_handle, cx)),
                                )
                                .child(
                                    h_flex()
                                        .pt_1()
                                        .gap_2()
                                        .justify_between()
                                        .border_t_1()
                                        .border_color(cx.theme().colors().border_variant)
                                        .child(Label::new("Send Immediately"))
                                        .child(KeyBinding::for_action_in(
                                            &SendImmediately,
                                            &focus_handle,
                                            cx,
                                        )),
                                )
                                .into_any_element()
                        })(_window, cx)
                    } else {
                        Tooltip::for_action("Send Message", &Chat, cx)
                    }
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.send(window, cx);
                }))
                .into_any_element()
        }
    }

    fn render_add_context_button(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let focus_handle = self.message_editor.focus_handle(cx);
        let weak_self = cx.weak_entity();

        PopoverMenu::new("add-context-menu")
            .trigger_with_tooltip(
                IconButton::new("add-context", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted),
                {
                    move |_window, cx| {
                        Tooltip::for_action_in(
                            "Add Context",
                            &OpenAddContextMenu,
                            &focus_handle,
                            cx,
                        )
                    }
                },
            )
            .anchor(gpui::Anchor::BottomLeft)
            .with_handle(self.add_context_menu_handle.clone())
            .offset(gpui::Point {
                x: px(0.0),
                y: px(-2.0),
            })
            .menu(move |window, cx| {
                weak_self
                    .update(cx, |this, cx| this.build_add_context_menu(window, cx))
                    .ok()
            })
    }

    fn build_add_context_menu(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<ContextMenu> {
        let message_editor = self.message_editor.clone();
        let workspace = self.workspace.clone();
        let session_capabilities = self.session_capabilities.read();
        let supports_images = session_capabilities.supports_images();
        let supports_embedded_context = session_capabilities.supports_embedded_context();
        let available_skills = session_capabilities.completion_skills();
        drop(session_capabilities);

        let has_editor_selection = workspace
            .upgrade()
            .and_then(|ws| {
                ws.read(cx)
                    .active_item(cx)
                    .and_then(|item| item.downcast::<Editor>())
            })
            .is_some_and(|editor| {
                editor.update(cx, |editor, cx| {
                    editor.has_non_empty_selection(&editor.display_snapshot(cx))
                })
            });

        let has_terminal_selection = workspace
            .upgrade()
            .and_then(|ws| ws.read(cx).panel::<TerminalPanel>(cx))
            .is_some_and(|panel| !panel.read(cx).terminal_selections(cx).is_empty());

        let has_selection = has_editor_selection || has_terminal_selection;

        ContextMenu::build(window, cx, move |menu, _window, _cx| {
            menu.key_context("AddContextMenu")
                .item(
                    ContextMenuEntry::new("Files & Directories")
                        .icon(IconName::File)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .handler({
                            let message_editor = message_editor.clone();
                            move |window, cx| {
                                message_editor.focus_handle(cx).focus(window, cx);
                                message_editor.update(cx, |editor, cx| {
                                    editor.insert_context_type("file", window, cx);
                                });
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Symbols")
                        .icon(IconName::Code)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .handler({
                            let message_editor = message_editor.clone();
                            move |window, cx| {
                                message_editor.focus_handle(cx).focus(window, cx);
                                message_editor.update(cx, |editor, cx| {
                                    editor.insert_context_type("symbol", window, cx);
                                });
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Threads")
                        .icon(IconName::Thread)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .handler({
                            let message_editor = message_editor.clone();
                            move |window, cx| {
                                message_editor.focus_handle(cx).focus(window, cx);
                                message_editor.update(cx, |editor, cx| {
                                    editor.insert_context_type("thread", window, cx);
                                });
                            }
                        }),
                )
                .when(!available_skills.is_empty(), |this| {
                    this.submenu_with_colored_icon("Skills", IconName::Sparkle, Color::Muted, {
                        let message_editor = message_editor.clone();
                        let available_skills = available_skills.clone();
                        move |mut menu, _window, _cx| {
                            for skill in &available_skills {
                                menu = menu
                                    .item(Self::skill_menu_entry(skill, message_editor.clone()));
                            }
                            menu
                        }
                    })
                })
                .item(
                    ContextMenuEntry::new("Image")
                        .icon(IconName::Image)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .disabled(!supports_images)
                        .handler({
                            let message_editor = message_editor.clone();
                            move |window, cx| {
                                message_editor.focus_handle(cx).focus(window, cx);
                                message_editor.update(cx, |editor, cx| {
                                    editor.add_images_from_picker(window, cx);
                                });
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Selection")
                        .icon(IconName::CursorIBeam)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .disabled(!has_selection)
                        .handler({
                            move |window, cx| {
                                window.dispatch_action(
                                    zed_actions::agent::AddSelectionToThread.boxed_clone(),
                                    cx,
                                );
                            }
                        }),
                )
                .item(
                    ContextMenuEntry::new("Branch Diff")
                        .icon(IconName::GitBranch)
                        .icon_color(Color::Muted)
                        .icon_size(IconSize::XSmall)
                        .disabled(!supports_embedded_context)
                        .handler({
                            move |window, cx| {
                                message_editor.update(cx, |editor, cx| {
                                    editor.insert_branch_diff_crease(window, cx);
                                });
                            }
                        }),
                )
        })
    }

    fn skill_menu_entry(
        skill: &AvailableSkill,
        message_editor: Entity<crate::message_editor::MessageEditor>,
    ) -> ContextMenuEntry {
        let label = format!("{} ({})", skill.name, skill.source);
        let skill = skill.clone();

        ContextMenuEntry::new(label)
            .icon(IconName::Sparkle)
            .icon_color(Color::Muted)
            .icon_size(IconSize::XSmall)
            .handler(move |window, cx| {
                message_editor.focus_handle(cx).focus(window, cx);
                message_editor.update(cx, |editor, cx| {
                    editor.insert_skill_crease(&skill, window, cx);
                });
            })
    }

    fn render_follow_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let following = self.is_following(cx);

        let tooltip_label = if following {
            if self.agent_id.as_ref() == agent::ZED_AGENT_ID.as_ref() {
                format!("Stop Following the {}", self.agent_id)
            } else {
                format!("Stop Following {}", self.agent_id)
            }
        } else {
            if self.agent_id.as_ref() == agent::ZED_AGENT_ID.as_ref() {
                format!("Follow the {}", self.agent_id)
            } else {
                format!("Follow {}", self.agent_id)
            }
        };

        IconButton::new("follow-agent", IconName::Crosshair)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .toggle_state(following)
            .selected_icon_color(Some(Color::Custom(cx.theme().players().agent().cursor)))
            .tooltip(move |_window, cx| {
                if following {
                    Tooltip::for_action(tooltip_label.clone(), &Follow, cx)
                } else {
                    Tooltip::with_meta(
                        tooltip_label.clone(),
                        Some(&Follow),
                        "Track the agent's location as it reads and edits files.",
                        cx,
                    )
                }
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_following(window, cx);
            }))
    }
}

struct ResponseSpeedTooltip {
    focus: FocusHandle,
    speed: Speed,
    supports_fast: bool,
}

impl Render for ResponseSpeedTooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.speed != Speed::Standard;
        ui::tooltip_container(cx, move |container, cx| {
            container
                .gap_0p5()
                .when(self.supports_fast, |container| {
                    container
                        .child(
                            h_flex()
                                .gap_4()
                                .justify_between()
                                .child(
                                    Label::new("Cycle Response Speed")
                                        .when(!enabled, |label| label.color(Color::Muted)),
                                )
                                .child(KeyBinding::for_action_in(
                                    &CycleResponseSpeed,
                                    &self.focus,
                                    cx,
                                )),
                        )
                        .child(div().my_0p5().child(Divider::horizontal()))
                })
                .child(
                    h_flex()
                        .gap_4()
                        .justify_between()
                        .child(Label::new(if enabled {
                            "Disable Fast Mode"
                        } else {
                            "Enable Fast Mode"
                        }))
                        .child(KeyBinding::for_action_in(&ToggleFastMode, &self.focus, cx)),
                )
        })
    }
}

struct TokenUsageTooltip {
    percentage: String,
    used: String,
    max: String,
    input_tokens: String,
    output_tokens: String,
    input_max: String,
    output_max: String,
    show_split: bool,
    cost_label: Option<String>,
    output_rate_label: Option<String>,
    separator_color: Color,
    global_agents_md_loaded: bool,
    project_rules_count: usize,
    project_entry_ids: Vec<ProjectEntryId>,
    workspace: WeakEntity<Workspace>,
}

impl Render for TokenUsageTooltip {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let separator_color = self.separator_color;
        let percentage = self.percentage.clone();
        let used = self.used.clone();
        let max = self.max.clone();
        let input_tokens = self.input_tokens.clone();
        let output_tokens = self.output_tokens.clone();
        let input_max = self.input_max.clone();
        let output_max = self.output_max.clone();
        let show_split = self.show_split;
        let cost_label = self.cost_label.clone();
        let output_rate_label = self.output_rate_label.clone();
        let global_agents_md_loaded = self.global_agents_md_loaded;
        let project_rules_count = self.project_rules_count;
        let project_entry_ids = self.project_entry_ids.clone();
        let workspace = self.workspace.clone();

        ui::tooltip_container(cx, move |container, cx| {
            container
                .min_w_40()
                .child(
                    Label::new("Context")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .when(!show_split, |this| {
                    this.child(
                        h_flex()
                            .gap_0p5()
                            .child(Label::new(percentage.clone()))
                            .child(Label::new("\u{2022}").color(separator_color).mx_1())
                            .child(Label::new(used.clone()))
                            .child(Label::new("/").color(separator_color))
                            .child(Label::new(max.clone()).color(Color::Muted)),
                    )
                })
                .when(show_split, |this| {
                    this.child(
                        v_flex()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .child(Label::new("Input:").color(Color::Muted).mr_0p5())
                                    .child(Label::new(input_tokens))
                                    .child(Label::new("/").color(separator_color))
                                    .child(Label::new(input_max).color(Color::Muted)),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .child(Label::new("Output:").color(Color::Muted).mr_0p5())
                                    .child(Label::new(output_tokens))
                                    .child(Label::new("/").color(separator_color))
                                    .child(Label::new(output_max).color(Color::Muted)),
                            ),
                    )
                })
                .children(
                    [("Output speed", output_rate_label), ("Cost", cost_label)]
                        .into_iter()
                        .filter_map(|(title, value)| {
                            let value = value?;
                            Some(
                                v_flex()
                                    .mt_1p5()
                                    .pt_1p5()
                                    .gap_0p5()
                                    .border_t_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .child(
                                        Label::new(title).color(Color::Muted).size(LabelSize::Small),
                                    )
                                    .child(Label::new(value)),
                            )
                        }),
                )
                .when(
                    global_agents_md_loaded || project_rules_count > 0,
                    move |this| {
                        this.child(
                            v_flex()
                                .mt_1p5()
                                .pt_1p5()
                                .pb_0p5()
                                .gap_0p5()
                                .border_t_1()
                                .border_color(cx.theme().colors().border_variant)
                                .child(
                                    Label::new("Rules")
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                )
                                .child(
                                    v_flex()
                                        .mx_neg_1()
                                        .when(global_agents_md_loaded, {
                                            let workspace = workspace.clone();
                                            move |this| {
                                                this.child(
                                                    Button::new(
                                                        "open-global-agents-md",
                                                        "1 global rule",
                                                    )
                                                    .end_icon(
                                                        Icon::new(IconName::ArrowUpRight)
                                                            .color(Color::Muted)
                                                            .size(IconSize::XSmall),
                                                    )
                                                    .on_click(move |_, window, cx| {
                                                        workspace
                                                            .update(cx, |workspace, cx| {
                                                                crate::agent_panel::open_global_rules(
                                                                    workspace, window, cx,
                                                                );
                                                            })
                                                            .log_err();
                                                    }),
                                                )
                                            }
                                        })
                                        .when(project_rules_count > 0, move |this| {
                                            let workspace = workspace.clone();
                                            let project_entry_ids = project_entry_ids.clone();
                                            this.child(
                                                Button::new(
                                                    "open-project-rules",
                                                    format!(
                                                        "{} {}",
                                                        project_rules_count,
                                                        pluralize(
                                                            "project rule",
                                                            project_rules_count
                                                        )
                                                    ),
                                                )
                                                .end_icon(
                                                    Icon::new(IconName::ArrowUpRight)
                                                        .color(Color::Muted)
                                                        .size(IconSize::XSmall),
                                                )
                                                .on_click(move |_, window, cx| {
                                                    let _ =
                                                        workspace.update(cx, |workspace, cx| {
                                                            let project =
                                                                workspace.project().read(cx);
                                                            let paths = project_entry_ids
                                                                .iter()
                                                                .flat_map(|id| {
                                                                    project.path_for_entry(*id, cx)
                                                                })
                                                                .collect::<Vec<_>>();
                                                            for path in paths {
                                                                workspace
                                                                    .open_path(
                                                                        path, None, true, window,
                                                                        cx,
                                                                    )
                                                                    .detach_and_log_err(cx);
                                                            }
                                                        });
                                                }),
                                            )
                                        }),
                                ),
                        )
                    },
                )
        })
    }
}

/// A display-ready snapshot of a sandbox policy for the status tooltip.
///
/// The opaque `HostFilesystemLocation`s in a policy are stringified up front,
/// when this is built, so the tooltip state (which outlives the build and is
/// captured by the lazy tooltip closure) never holds the locations' fds open.
#[derive(Clone)]
struct SandboxPolicyDisplay {
    fs: SandboxFsDisplay,
    network: SandboxNetPolicy,
}

/// The filesystem write-access portion of a [`SandboxPolicyDisplay`].
#[derive(Clone)]
enum SandboxFsDisplay {
    Unrestricted,
    Restricted(Vec<WritableEntryDisplay>),
}

/// A single writable entry to display in the sandbox tooltip: either a real host
/// location (already stringified for display) or the Linux-only host-isolated
/// `/tmp` overlay, which has no backing host path and is purely a label.
#[derive(Clone)]
enum WritableEntryDisplay {
    Path(String),
    // Only ever constructed on Linux (the bwrap `--tmpfs /tmp` overlay), so the
    // variant is gated to match and avoid dead-code warnings elsewhere.
    #[cfg(target_os = "linux")]
    IsolatedTmp,
}

impl SandboxPolicyDisplay {
    /// Display a policy verbatim (used for the per-thread overrides, which carry
    /// no implicit baseline grants). Takes the policy by reference and stringifies
    /// its locations immediately, so no fd is retained past this call.
    fn from_policy(policy: &SandboxPolicy) -> Self {
        let fs = match &policy.fs {
            SandboxFsPolicy::Unrestricted { .. } => SandboxFsDisplay::Unrestricted,
            SandboxFsPolicy::Restricted { writable_paths, .. } => SandboxFsDisplay::Restricted(
                writable_paths
                    .iter()
                    .map(|location| {
                        WritableEntryDisplay::Path(location.untrusted_path_display().to_string())
                    })
                    .collect(),
            ),
        };
        SandboxPolicyDisplay {
            fs,
            network: policy.network.clone(),
        }
    }
}

/// Fold the always-granted baseline writable paths (the project's worktree
/// roots, derived from the same source the terminal tool uses) and, on Linux,
/// the host-isolated `/tmp` overlay into a settings policy for display. These
/// are part of what the sandbox grants whenever it's active but aren't
/// persistent-settings entries, so they're shown in the "from your settings"
/// section rather than stored. A no-op when the fs is unrestricted (rendered as
/// "All paths"), since there's nothing to scope.
fn augment_settings_sandbox_policy(
    policy: &SandboxPolicy,
    baseline: Vec<PathBuf>,
) -> SandboxPolicyDisplay {
    let fs = match &policy.fs {
        SandboxFsPolicy::Unrestricted { .. } => SandboxFsDisplay::Unrestricted,
        SandboxFsPolicy::Restricted { writable_paths, .. } => {
            // Dedup by display string. We deliberately don't open the locations'
            // fds to dedup by inode here: this is a display-only tooltip and the
            // string is the location's identity for that purpose. The string can
            // only diverge from the captured inode while a symlink-swap is
            // actively in progress, and in that case the bind validator refuses
            // to run the command at all (see the `sandbox` crate) — so showing the
            // requested path is always safe, and not worth a blocking syscall on
            // the render path.
            let mut merged: Vec<String> = Vec::new();
            let baseline_paths = baseline.iter().map(|path| path.display().to_string());
            let granted_paths = writable_paths
                .iter()
                .map(|location| location.untrusted_path_display().to_string());
            for path in baseline_paths.chain(granted_paths) {
                if !merged.contains(&path) {
                    merged.push(path);
                }
            }
            // `mut` is only needed on Linux, where the isolated `/tmp` entry is
            // pushed below.
            #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
            let mut entries: Vec<WritableEntryDisplay> =
                merged.into_iter().map(WritableEntryDisplay::Path).collect();
            // The ephemeral, host-isolated tmpfs at /tmp is Linux-specific (the
            // bwrap `--tmpfs /tmp` overlay). It's a display-only label, not a
            // real host path, so it can't be a captured location.
            #[cfg(target_os = "linux")]
            entries.push(WritableEntryDisplay::IsolatedTmp);
            SandboxFsDisplay::Restricted(entries)
        }
    };
    SandboxPolicyDisplay {
        fs,
        network: policy.network.clone(),
    }
}

fn sandbox_section(title: &str, policy: &SandboxPolicyDisplay, show_empty: bool) -> SandboxSection {
    let write_empty = fs_grants_nothing(&policy.fs);
    let network_empty = network_grants_nothing(&policy.network);
    let mut section = SandboxSection::new(title.to_string());

    if show_empty || !write_empty {
        section =
            section.group(SandboxGroup::new("Write Access").rows(sandbox_fs_rows(&policy.fs)));
    }

    if show_empty || !network_empty {
        section = section
            .group(SandboxGroup::new("Network Access").rows(sandbox_network_rows(&policy.network)));
    }

    section
}

/// Whether a policy grants nothing worth surfacing, used to decide whether to
/// show the per-thread overrides section at all.
fn sandbox_policy_grants_nothing(policy: &SandboxPolicyDisplay) -> bool {
    fs_grants_nothing(&policy.fs) && network_grants_nothing(&policy.network)
}

fn fs_grants_nothing(fs: &SandboxFsDisplay) -> bool {
    matches!(fs, SandboxFsDisplay::Restricted(entries) if entries.is_empty())
}

fn network_grants_nothing(network: &SandboxNetPolicy) -> bool {
    match network {
        SandboxNetPolicy::Blocked => true,
        SandboxNetPolicy::Restricted {
            allowed_domains, ..
        } => allowed_domains.is_empty(),
        SandboxNetPolicy::Unrestricted => false,
    }
}

/// Rows for the write-access group: a message for the "all"/"none" cases, or one
/// row per granted path.
fn sandbox_fs_rows(fs: &SandboxFsDisplay) -> Vec<SandboxRow> {
    match fs {
        SandboxFsDisplay::Unrestricted => vec![SandboxRow::message(
            "All paths except protected Git metadata",
        )],
        SandboxFsDisplay::Restricted(entries) if entries.is_empty() => {
            vec![SandboxRow::message("None")]
        }
        SandboxFsDisplay::Restricted(entries) => entries
            .iter()
            .map(|entry| match entry {
                // The display string was captured up front.
                WritableEntryDisplay::Path(path) => SandboxRow::path(PathBuf::from(path)),
                #[cfg(target_os = "linux")]
                WritableEntryDisplay::IsolatedTmp => {
                    SandboxRow::path(PathBuf::from("/tmp (isolated)"))
                }
            })
            .collect(),
    }
}

/// Rows for the network-access group: a message for the "all"/"none" cases, or
/// one row per allowed domain.
fn sandbox_network_rows(network: &SandboxNetPolicy) -> Vec<SandboxRow> {
    match network {
        SandboxNetPolicy::Unrestricted => vec![SandboxRow::message("All domains (unrestricted)")],
        SandboxNetPolicy::Blocked => vec![SandboxRow::message("None")],
        SandboxNetPolicy::Restricted {
            allowed_domains, ..
        } if allowed_domains.is_empty() => {
            vec![SandboxRow::message("None")]
        }
        SandboxNetPolicy::Restricted {
            allowed_domains, ..
        } => allowed_domains
            .iter()
            .map(|domain| SandboxRow::domain(domain.clone()))
            .collect(),
    }
}

impl ThreadView {
    fn render_entries(&mut self, cx: &mut Context<Self>) -> List {
        let max_content_width = AgentSettings::get_global(cx).max_content_width;
        let centered_container = move |content: AnyElement| {
            h_flex().w_full().justify_center().child(
                div()
                    .when_some(max_content_width, |this, max_w| this.max_w(max_w))
                    .w_full()
                    .child(content),
            )
        };

        // Adjacent rows share a turn, including hundreds of collapsed tool calls.
        let turn_activity = RefCell::new(None);
        list(
            self.list_state.clone(),
            cx.processor(move |this, index: usize, window, cx| {
                let prompt_marks = this.render_prompt_bookmarks(index, cx);
                let entries = this.thread.read(cx).entries();
                if let Some(entry) = entries.get(index) {
                    let mut activity = turn_activity.borrow_mut();
                    if activity.as_ref().is_none_or(|&(first, end, _, _)| !(first..end).contains(&index)) {
                        *activity = this.zepi_activity(index, cx);
                    }
                    let rendered = this.render_entry(index, entries.len(), entry, prompt_marks, activity.as_ref(), window, cx);
                    centered_container(rendered.into_any_element()).into_any_element()
                } else if this.generating_indicator_in_list {
                    let confirmation = this.thread.read(cx).is_waiting_for_confirmation()
                        || this.has_pending_request_elicitation(cx);
                    let rendered = this.render_generating(confirmation, cx);
                    centered_container(rendered.into_any_element()).into_any_element()
                } else {
                    Empty.into_any()
                }
            }),
        )
        .with_sizing_behavior(gpui::ListSizingBehavior::Auto)
        .flex_grow_1()
        // Keep the bottom gap when a collapsed tool call becomes the last entry.
        .when(self.agent_id.as_ref() == "zepi-pi", |list| list.pb(rems_from_px(10_f32)))
    }

    /// A turn's execution is one disclosure. Inner thinking/tool disclosures keep
    /// their own state, and permission requests remain reachable when it is closed.
    pub(super) fn zepi_activity(&self, entry_ix: usize, cx: &App) -> Option<(usize, usize, usize, String)> {
        if self.agent_id.as_ref() != "zepi-pi" { return None; }
        let entries = self.thread.read(cx).entries();
        if matches!(entries.get(entry_ix), Some(AgentThreadEntry::UserMessage(_))) { return None; }
        let start = entries[..entry_ix].iter().rposition(|entry| entry.user_message().is_some())
            .map_or(0, |index| index + 1);
        let end = entries[entry_ix..].iter().position(|entry| entry.user_message().is_some())
            .map_or(entries.len(), |index| entry_ix + index);
        let mut first = None;
        let mut count = 0;
        let mut preview = String::new();
        // Count every step, but format only the latest one.
        for (index, entry) in entries.iter().enumerate().take(end).skip(start).rev() {
            match entry {
                AgentThreadEntry::ToolCall(tool) => {
                    first = Some(index);
                    count += 1;
                    if count > 1 { continue; }
                    let label = tool.label.read(cx).source().to_string();
                    preview = match zepi_tool_input_summary(tool) {
                        Some(summary) => format!("{label} · {summary}"),
                        None => label,
                    };
                }
                AgentThreadEntry::AssistantMessage(message) => {
                    for chunk in message.chunks.iter().rev() {
                        if let AssistantMessageChunk::Thought { block, .. } = chunk {
                            first = Some(index);
                            count += 1;
                            if count > 1 { continue; }
                            let text = block.to_markdown(cx);
                            let last_line = text.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("");
                            preview = if last_line.is_empty() { "Thinking".into() } else { format!("Thinking · {last_line}") };
                        }
                    }
                }
                _ => {}
            }
        }
        first.map(|first| (first, end, count, preview.split_whitespace().collect::<Vec<_>>().join(" ")))
    }

    fn render_entry(
        &self,
        entry_ix: usize,
        total_entries: usize,
        entry: &AgentThreadEntry,
        prompt_marks: Option<AnyElement>,
        activity: Option<&(usize, usize, usize, String)>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let activity_collapsed = activity.is_some_and(|(first, _, _, _)|
            !self.entry_view_state.read(cx).expanded_activity.contains(first));
        let is_thread_bottom = entry_ix + 1 == total_entries;
        let is_indented = entry.is_indented();
        let is_first_indented = is_indented
            && self
                .thread
                .read(cx)
                .entries()
                .get(entry_ix.saturating_sub(1))
                .is_none_or(|entry| !entry.is_indented());

        let mut assistant_message_is_blank = false;

        let primary = match &entry {
            AgentThreadEntry::UserMessage(message) => {
                if message.content.source_blocks().is_empty() {
                    return Empty.into_any_element();
                }
                let Some(editor) = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.message_editor())
                    .cloned()
                else {
                    return Empty.into_any_element();
                };

                let editing = self.editing_message == Some(entry_ix);
                let editor_focus = editor.focus_handle(cx).is_focused(window);
                let focus_border = cx.theme().colors().border_focused;
                // Drop shadows render as a dark halo on transparent windows.
                let opaque_window = cx.theme().window_background_appearance()
                    == gpui::WindowBackgroundAppearance::Opaque;

                let is_subagent = self.is_subagent();
                let is_editable =
                    user_message_is_editable(&self.agent_id, self.thread.read(cx), message, cx);
                let source_is_representable = message
                    .content
                    .source_blocks()
                    .iter()
                    .all(acp_thread::content::can_convert_to_v1);
                let agent_name = if is_subagent {
                    "subagents".into()
                } else {
                    self.agent_id.clone()
                };

                v_flex()
                    .id(("user_message", entry_ix))
                    .map(|this| {
                        if is_first_indented {
                            this.pt_0p5()
                        } else {
                            this.pt_2()
                        }
                    })
                    .pb_3()
                    .px_2()
                    .gap_1p5()
                    .w_full()
                    .child(
                        div()
                            .relative()
                            .child(
                                div()
                                    .py_3()
                                    .px_2()
                                    .rounded_md()
                                    .bg(crate::zepi_theme::palette(cx).and_then(|p| p.user_bg).unwrap_or_else(|| cx.theme().colors().editor_background))
                                    .border_1()
                                    .when(is_indented, |this| {
                                        this.py_2().px_2().when(opaque_window, |this| {
                                            this.shadow_sm()
                                        })
                                    })
                                    .border_color(crate::zepi_theme::palette(cx).and_then(|p| p.border).unwrap_or_else(|| cx.theme().colors().border))
                                    .map(|this| {
                                        if !is_editable {
                                            if is_subagent {
                                                return this.border_dashed();
                                            }
                                            return this;
                                        }
                                        if editing && editor_focus {
                                            return this.border_color(focus_border);
                                        }
                                        if editing && !editor_focus {
                                            return this.border_dashed()
                                        }
                                        this.when(opaque_window, |this| this.shadow_md())
                                            .hover(|s| {
                                                s.border_color(focus_border.opacity(0.8))
                                            })
                                    })
                                    .when(std::env::var_os("ZEPI_ROOT").is_some(), |this| {
                                        this.px_3().py_3().rounded(px(8.))
                                    })
                                    .when(
                                        self.chat_navigation.highlights(
                                            entry_ix,
                                            message.content.source_version(),
                                        ),
                                        |this| this.border_color(focus_border),
                                    )
                                    .text_xs()
                                    .child(editor.clone().into_any_element())
                                    .children(prompt_marks)
                            )
                            .when(editor_focus, |this| {
                                let base_container = h_flex()
                                    .absolute()
                                    .top_neg_3p5()
                                    .right_3()
                                    .gap_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().colors().border)
                                    .bg(crate::zepi_theme::palette(cx).and_then(|p| p.user_bg).unwrap_or_else(|| cx.theme().colors().editor_background))
                                    .overflow_hidden();

                                let is_loading_contents = self.is_loading_contents;
                                if is_editable {
                                    this.child(
                                        base_container
                                            .child(
                                                IconButton::new("cancel", IconName::Close)
                                                    .disabled(is_loading_contents)
                                                    .icon_color(Color::Error)
                                                    .icon_size(IconSize::XSmall)
                                                    .on_click(cx.listener(Self::cancel_editing))
                                            )
                                            .child(
                                                if is_loading_contents {
                                                    div()
                                                        .id("loading-edited-message-content")
                                                        .tooltip(Tooltip::text("Loading Added Context…"))
                                                        .child(loading_contents_spinner(IconSize::XSmall))
                                                        .into_any_element()
                                                } else {
                                                    IconButton::new("regenerate", IconName::Return)
                                                        .icon_color(Color::Muted)
                                                        .icon_size(IconSize::XSmall)
                                                        .tooltip(Tooltip::text(
                                                            if self.agent_id.as_ref() == "zepi-pi" { "Send the edited question as a new message" } else { "Editing will restart the thread from this point." }
                                                        ))
                                                        .on_click(cx.listener({
                                                            let editor = editor.clone();
                                                            move |this, _, window, cx| {
                                                                this.regenerate(
                                                                    entry_ix, editor.clone(), window, cx,
                                                                );
                                                            }
                                                        })).into_any_element()
                                                }
                                            )
                                    )
                                } else {
                                    this.child(
                                        base_container
                                            .border_dashed()
                                            .child(IconButton::new("non_editable", IconName::PencilUnavailable)
                                                .icon_size(IconSize::Small)
                                                .icon_color(Color::Muted)
                                                .style(ButtonStyle::Transparent)
                                                .tooltip(Tooltip::element({
                                                    let agent_name = agent_name.clone();
                                                    move |_, _| {
                                                        v_flex()
                                                            .gap_1()
                                                            .child(Label::new("Unavailable Editing"))
                                                            .child(
                                                                div().max_w_64().child(
                                                                    Label::new(if source_is_representable {
                                                                        format!(
                                                                            "Editing previous messages is not available for {} yet.",
                                                                            agent_name
                                                                        )
                                                                    } else {
                                                                        "This message contains unsupported content and cannot be edited or resent.".to_string()
                                                                    })
                                                                    .size(LabelSize::Small)
                                                                    .color(Color::Muted),
                                                                ),
                                                            )
                                                            .into_any_element()
                                                    }
                                                }))),
                                    )
                                }
                            }),
                    )
                    .child(h_flex().justify_end().gap_1()
                        .child(IconButton::new(("copy-question", entry_ix), IconName::Copy)
                            .icon_size(IconSize::Small).tooltip(Tooltip::text("Copy question"))
                            .on_click({ let text = message.content.to_markdown(cx); move |_, _, cx| {
                                cx.stop_propagation();
                                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            }}))
                        .when(is_editable, |row| row
                            .child(IconButton::new(("edit-question", entry_ix), IconName::Pencil)
                                .icon_size(IconSize::Small).tooltip(Tooltip::text("Edit question"))
                                .disabled(self.is_loading_contents)
                                .on_click(cx.listener({ let editor = editor.clone(); move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.editing_message = Some(entry_ix);
                                    editor.focus_handle(cx).focus(window, cx);
                                    cx.notify();
                                }})))
                            .child(IconButton::new(("resend-question", entry_ix), IconName::RotateCw)
                                .icon_size(IconSize::Small).tooltip(Tooltip::text("Send question again"))
                                .disabled(self.is_loading_contents)
                                .on_click(cx.listener({ let editor = editor.clone(); move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.regenerate(entry_ix, editor.clone(), window, cx);
                                }})))))
                    .into_any()
            }
            AgentThreadEntry::AssistantMessage(AssistantMessage {
                chunks,
                indented: _,
                is_subagent_output: _,
            }) => {
                let mut is_blank = true;

                let message_body = v_flex()
                    .w_full()
                    .gap_3()
                    .children(chunks.iter().enumerate().filter_map(
                        |(chunk_ix, chunk)| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                let this_is_blank = !block.visible_content(cx);
                                is_blank = is_blank && this_is_blank;
                                (!this_is_blank).then(|| {
                                    div()
                                        .id(("assistant-message-chunk", chunk_ix))
                                        .child(self.render_message_content(
                                            entry_ix, chunk_ix, block, None, window, cx,
                                        ))
                                        .into_any_element()
                                })
                            }
                            AssistantMessageChunk::Thought { block, .. } => {
                                if activity_collapsed { return None; }
                                let this_is_blank = !block.visible_content(cx);
                                is_blank = is_blank && this_is_blank;
                                (!this_is_blank).then(|| {
                                    self.render_thinking_block(
                                        entry_ix, chunk_ix, block, window, cx,
                                    )
                                    .into_any_element()
                                })
                            }
                        },
                    ))
                    .into_any();

                assistant_message_is_blank = is_blank;

                if is_blank {
                    Empty.into_any()
                } else {
                    v_flex()
                        .px_5()
                        .py_1p5()
                        .when(is_thread_bottom && self.agent_id.as_ref() != "zepi-pi", |this| {
                            this.pb_4()
                        })
                        .w_full()
                        .text_ui(cx)
                        .child(message_body)
                        .when_some(
                            self.entry_view_state
                                .read(cx)
                                .entry(entry_ix)
                                .and_then(|entry| entry.focus_handle(cx)),
                            |this, handle| this.track_focus(&handle),
                        )
                        .into_any()
                }
            }
            AgentThreadEntry::ToolCall(tool_call) if activity_collapsed
                && !matches!(tool_call.status(), ToolCallStatus::WaitingForConfirmation { .. }) => Empty.into_any(),
            AgentThreadEntry::ToolCall(tool_call) => {
                // A canceled tool call that produced visible output is still worth
                // showing, but one that was canceled before producing anything just
                // renders as a useless "Canceled" card — hide those entirely.
                if matches!(tool_call.status(), ToolCallStatus::Canceled) {
                    let has_visible_content =
                        tool_call.content().iter().any(|content| match content {
                            ToolCallContent::ContentBlock { block, .. } => {
                                block.visible_content(cx)
                            }
                            ToolCallContent::Diff(_)
                            | ToolCallContent::LegacyDiff { .. }
                            | ToolCallContent::Terminal { .. } => true,
                            ToolCallContent::DiffPatch { render, .. } => {
                                !render.files.is_empty()
                                    || render.fallback.as_ref().is_some_and(|markdown| {
                                        !markdown.read(cx).source().is_empty()
                                    })
                            }
                            ToolCallContent::SessionReference(_) => true,
                            ToolCallContent::Text { markdown, .. }
                            | ToolCallContent::Other { markdown, .. } => {
                                !markdown.read(cx).source().is_empty()
                            }
                        });
                    if !has_visible_content {
                        return Empty.into_any();
                    }
                }

                let tool_call = self.render_any_tool_call(
                    self.thread.read(cx).session_id(),
                    entry_ix,
                    tool_call,
                    &self.focus_handle(cx),
                    ToolCallLayout::Standalone,
                    window,
                    cx,
                );

                if let Some(handle) = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.focus_handle(cx))
                {
                    tool_call.track_focus(&handle).into_any()
                } else {
                    tool_call.into_any()
                }
            }
            AgentThreadEntry::Elicitation(elicitation_id) => {
                let thread = self.thread.read(cx);
                if let Some((_, elicitation)) = thread.elicitation(elicitation_id)
                    && should_render_elicitation(elicitation)
                {
                    let elicitation = self.render_elicitation(entry_ix, elicitation, window, cx);

                    if let Some(handle) = self
                        .entry_view_state
                        .read(cx)
                        .entry(entry_ix)
                        .and_then(|entry| entry.focus_handle(cx))
                    {
                        elicitation.track_focus(&handle).into_any()
                    } else {
                        elicitation.into_any()
                    }
                } else {
                    Empty.into_any()
                }
            }
            AgentThreadEntry::ContextCompaction(compaction) => {
                self.render_context_compaction(entry_ix, compaction, window, cx)
            }
            AgentThreadEntry::SessionMessage(message) => {
                let session_message =
                    match acp_subagent_card(self.thread.read(cx), entry_ix, message, cx) {
                        Some(card) => self.render_acp_subagent_card(entry_ix, &card, window, cx),
                        None => self.render_session_message(entry_ix, message, window, cx),
                    };
                if let Some(handle) = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.focus_handle(cx))
                {
                    session_message.track_focus(&handle).into_any()
                } else {
                    session_message.into_any()
                }
            }
        };

        let primary = if let Some(&(first, end, count, ref preview)) = activity.filter(|(first, _, _, _)| *first == entry_ix) {
            let running = end == total_entries && self.zepi_is_generating(cx);
            let open = !activity_collapsed;
            let muted = crate::zepi_theme::palette(cx).and_then(|p| p.muted).map(Color::Custom).unwrap_or(Color::Muted);
            v_flex().w_full()
                .child(h_flex().id(("execution-activity", first)).debug_selector(move || format!("execution-activity-{first}")).mx_5().my_2().py_2().gap_2()
                    .cursor_pointer().overflow_hidden()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.entry_view_state.update(cx, |state, _| {
                            if !state.expanded_activity.remove(&first) { state.expanded_activity.insert(first); }
                        });
                        this.list_state.remeasure_items(first..end);
                        cx.notify();
                    }))
                    .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight })
                        .size(IconSize::Small).color(muted))
                    .when(running, |row| row.child(GeneratingSpinnerElement::new(SpinnerVariant::Dots)))
                    .child(Label::new(format!("{} · {count} {}", if running { "Working" } else { "Activity" }, if count == 1 { "step" } else { "steps" }))
                        .size(LabelSize::Small).color(muted))
                    .when(!open, |row| row.child(div().flex_1().min_w_0().overflow_hidden()
                        .child(Label::new(util::truncate_and_trailoff(preview, 140).to_string())
                            .truncate().size(LabelSize::Small).color(muted)))))
                .child(primary).into_any_element()
        } else { primary };

        let is_subagent_output = self.is_subagent()
            && matches!(entry, AgentThreadEntry::AssistantMessage(msg) if msg.is_subagent_output);

        let primary = if is_subagent_output {
            v_flex()
                .w_full()
                .child(
                    h_flex()
                        .id("subagent_output")
                        .px_5()
                        .py_1()
                        .gap_2()
                        .child(Divider::horizontal())
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Icon::new(IconName::ForwardArrowUp)
                                        .color(Color::Muted)
                                        .size(IconSize::Small),
                                )
                                .child(
                                    Label::new("Subagent Output")
                                        .size(LabelSize::Custom(self.tool_name_font_size()))
                                        .color(Color::Muted),
                                ),
                        )
                        .child(Divider::horizontal())
                        .tooltip(Tooltip::text("Everything below this line was sent as output from this subagent to the main agent.")),
                )
                .child(primary)
                .into_any_element()
        } else {
            primary
        };

        let thread = self.thread.clone();

        let primary = if is_indented {
            let line_top = if is_first_indented {
                rems_from_px(-12.0_f32)
            } else {
                rems_from_px(0.0_f32)
            };

            div()
                .relative()
                .w_full()
                .pl_5()
                .bg(cx.theme().colors().panel_background.opacity(0.2))
                .child(
                    div()
                        .absolute()
                        .left(rems_from_px(18.0_f32))
                        .top(line_top)
                        .bottom_0()
                        .w_px()
                        .bg(cx.theme().colors().border.opacity(0.6)),
                )
                .child(primary)
                .into_any_element()
        } else {
            primary
        };

        let is_generating = matches!(thread.read(cx).status(), ThreadStatus::Generating);

        let is_turn_end = Self::entry_is_finalized_turn_end(thread.read(cx).entries(), entry_ix)
            .unwrap_or(!is_generating);

        let primary = if is_turn_end && !assistant_message_is_blank {
            let user_message_index = {
                let thread = thread.read(cx);
                thread
                    .entries()
                    .iter()
                    .take(entry_ix)
                    .rposition(|entry| thread.is_user_authored_scroll_target(entry))
            };

            v_flex()
                .w_full()
                .child(primary)
                .child(self.render_thread_controls(
                    &thread,
                    entry_ix,
                    ThreadControlsPosition::TurnEnd {
                        user_message_index,
                        is_thread_bottom,
                    },
                    cx,
                ))
                .into_any_element()
        } else {
            primary
        };

        let is_assistant = matches!(entry, AgentThreadEntry::AssistantMessage(_));

        let comments_editor = self.thread_feedback.comments_editor.clone();

        let primary = if is_thread_bottom {
            v_flex()
                .w_full()
                .child(primary)
                .when(!is_assistant, |this| {
                    this.child(self.render_thread_controls(
                        &thread,
                        entry_ix,
                        ThreadControlsPosition::ThreadBottom,
                        cx,
                    ))
                })
                .when_some(comments_editor, |this, editor| {
                    this.child(Self::render_feedback_feedback_editor(editor, cx))
                })
                .into_any_element()
        } else {
            primary
        };

        if let Some(editing_index) = self.editing_message
            && self.agent_id.as_ref() != "zepi-pi"
            && editing_index < entry_ix
        {
            let is_subagent = self.is_subagent();

            let backdrop = div()
                .id(("backdrop", entry_ix))
                .size_full()
                .absolute()
                .inset_0()
                .bg(cx.theme().colors().panel_background)
                .opacity(0.8)
                .block_mouse_except_scroll()
                .on_click(cx.listener(Self::cancel_editing));

            div()
                .relative()
                .child(primary)
                .when(!is_subagent, |this| this.child(backdrop))
                .into_any_element()
        } else {
            primary
        }
    }

    fn render_elicitation(
        &self,
        entry_ix: usize,
        elicitation: &Elicitation,
        _window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        ElicitationCard::new(
            entry_ix,
            elicitation,
            self.agent_display_name.clone(),
            self.elicitation_form_states.get(&elicitation.id),
            self.elicitation_card_handlers(cx),
        )
        .render(cx)
    }

    fn elicitation_card_handlers(&self, cx: &Context<Self>) -> ElicitationCardHandlers {
        let view = cx.entity().downgrade();

        ElicitationCardHandlers::new(
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.submit_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.decline_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.cancel_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, window, cx| {
                    view.update(cx, |this, cx| {
                        this.dismiss_url_elicitation(elicitation_id, window, cx);
                    })
                    .log_err();
                }
            },
            move |_elicitation_id, url, _window, cx| cx.open_url(&url),
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                            form.set_boolean(&field_name, value);
                            cx.notify();
                        }
                    })
                    .log_err();
                }
            },
            {
                let view = view.clone();
                move |elicitation_id, field_name, value, cx| {
                    view.update(cx, |this, cx| {
                        if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                            form.set_single_select(&field_name, value);
                            cx.notify();
                        }
                    })
                    .log_err();
                }
            },
            move |elicitation_id, field_name, value, selected, cx| {
                view.update(cx, |this, cx| {
                    if let Some(form) = this.elicitation_form_states.get_mut(&elicitation_id) {
                        form.set_multi_select(&field_name, value, selected);
                        cx.notify();
                    }
                })
                .log_err();
            },
        )
    }

    fn render_feedback_feedback_editor(editor: Entity<Editor>, cx: &Context<Self>) -> Div {
        h_flex()
            .key_context("AgentFeedbackMessageEditor")
            .on_action(cx.listener(move |this, _: &menu::Cancel, _, cx| {
                this.thread_feedback.dismiss_comments();
                cx.notify();
            }))
            .on_action(cx.listener(move |this, _: &menu::Confirm, _window, cx| {
                this.submit_feedback_message(cx);
            }))
            .p_2()
            .mb_2()
            .mx_5()
            .gap_1()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().editor_background)
            .child(div().w_full().child(editor))
            .child(
                h_flex()
                    .child(
                        IconButton::new("dismiss-feedback-message", IconName::Close)
                            .icon_color(Color::Error)
                            .icon_size(IconSize::XSmall)
                            .shape(ui::IconButtonShape::Square)
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.thread_feedback.dismiss_comments();
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::new("submit-feedback-message", IconName::Return)
                            .icon_size(IconSize::XSmall)
                            .shape(ui::IconButtonShape::Square)
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.submit_feedback_message(cx);
                            })),
                    ),
            )
    }

    /// A turn ends when no further assistant output (message or tool call)
    /// follows before the next user message, and it's finalized once a user
    /// message follows it.
    fn entry_is_finalized_turn_end(entries: &[AgentThreadEntry], entry_ix: usize) -> Option<bool> {
        if !matches!(
            entries.get(entry_ix),
            Some(AgentThreadEntry::AssistantMessage(_))
        ) {
            return Some(false);
        }

        for entry in &entries[entry_ix + 1..] {
            match entry {
                AgentThreadEntry::UserMessage(_) => return Some(true),
                AgentThreadEntry::AssistantMessage(_) | AgentThreadEntry::ToolCall(_) => {
                    return Some(false);
                }
                _ => {}
            }
        }

        None
    }

    fn render_thread_controls(
        &self,
        thread: &Entity<AcpThread>,
        entry_ix: usize,
        position: ThreadControlsPosition,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let (user_message_index, is_thread_bottom) = match position {
            ThreadControlsPosition::TurnEnd {
                user_message_index,
                is_thread_bottom,
            } => (user_message_index, is_thread_bottom),
            ThreadControlsPosition::ThreadBottom => (None, true),
        };

        let is_generating = matches!(thread.read(cx).status(), ThreadStatus::Generating);
        let needs_confirmation = thread.read(cx).is_waiting_for_confirmation()
            || self.has_pending_request_elicitation(cx);

        if is_thread_bottom && (is_generating || needs_confirmation) {
            return Empty.into_any_element();
        }

        // The zepi subagent fallback needs &self at render time, so capture the text upfront.
        let copy_response_text =
            Self::agent_message_copy_index(thread.read(cx).entries(), entry_ix, cx).and_then(
                |response_index| {
                    Self::get_agent_message_content(thread.read(cx).entries(), response_index, cx)
                        .or_else(|| self.subagent_response_text(cx))
                },
            );

        let copy_response_button = copy_response_text.map(|text| {
            CopyButton::new(("copy_agent_response", entry_ix), "")
                .icon_size(IconSize::Small)
                .tooltip_label("Copy This Agent Response")
                .custom_on_click(move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                })
        });

        let scroll_to_recent_user_prompt = (!self.is_subagent()).then(|| IconButton::new(
            ("scroll_to_recent_user_prompt", entry_ix),
            IconName::UserArrowUp,
        )
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .tooltip(Tooltip::text("Scroll to User Message"))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.scroll_to_user_message_index(user_message_index, cx);
        })));

        let scroll_to_top = is_thread_bottom.then(|| {
            let scope = cx.entity();
            IconButton::new(("scroll_to_top", entry_ix), IconName::ArrowUp)
                .icon_size(IconSize::Small)
                .icon_color(Color::Muted)
                .tooltip(Tooltip::text("Scroll to Top"))
                .on_click(move |_, _, cx: &mut App| {
                    scope.update(cx, |view, cx| {
                        view.scroll_to_top(cx);
                        cx.notify();
                    });
                })
        });

        let show_stats = is_thread_bottom && AgentSettings::get_global(cx).show_turn_stats;

        let last_turn_clock = show_stats
            .then(|| {
                self.turn_fields
                    .last_turn_duration
                    .filter(|&duration| duration > STOPWATCH_THRESHOLD)
                    .map(|duration| {
                        Label::new(duration_alt_display(duration))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    })
            })
            .flatten();

        let last_turn_tokens_label = last_turn_clock
            .is_some()
            .then(|| {
                self.turn_fields
                    .last_turn_tokens
                    .filter(|&tokens| tokens > TOKEN_THRESHOLD)
                    .map(|tokens| {
                        Label::new(format!("{} tokens", crate::humanize_token_count(tokens)))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                    })
            })
            .flatten();

        let feedback_buttons = is_thread_bottom
            .then(|| {
                (self.is_subagent() && self.is_thread_feedback_enabled(cx)).then(|| {
                    let feedback = self.thread_feedback.feedback;
                    let tooltip_meta =
                        "Rating the thread sends all of your current conversation to the Zed team.";

                    h_flex()
                        .child(
                            IconButton::new("feedback-thumbs-up", IconName::ThumbsUp)
                                .icon_size(IconSize::Small)
                                .icon_color(match feedback {
                                    Some(ThreadFeedback::Positive) => Color::Accent,
                                    _ => Color::Muted,
                                })
                                .tooltip(move |window, cx| match feedback {
                                    Some(ThreadFeedback::Positive) => {
                                        Tooltip::text("Thanks for your feedback!")(window, cx)
                                    }
                                    _ => Tooltip::with_meta(
                                        "Helpful Response",
                                        None,
                                        tooltip_meta,
                                        cx,
                                    ),
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.handle_feedback_click(ThreadFeedback::Positive, window, cx);
                                })),
                        )
                        .child(
                            IconButton::new("feedback-thumbs-down", IconName::ThumbsDown)
                                .icon_size(IconSize::Small)
                                .icon_color(match feedback {
                                    Some(ThreadFeedback::Negative) => Color::Accent,
                                    _ => Color::Muted,
                                })
                                .tooltip(move |window, cx| match feedback {
                                    Some(ThreadFeedback::Negative) => Tooltip::text(
                                        "We appreciate your feedback and will use it to improve in the future.",
                                    )(
                                        window, cx
                                    ),
                                    _ => Tooltip::with_meta(
                                        "Not Helpful Response",
                                        None,
                                        tooltip_meta,
                                        cx,
                                    ),
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.handle_feedback_click(ThreadFeedback::Negative, window, cx);
                                })),
                        )
                })
            })
            .flatten();

        let separator_dots = || {
            Label::new("•")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .alpha(0.5)
        };

        h_flex()
            .w_full()
            .py_1p5()
            .px_4()
            .justify_end()
            .opacity(0.4)
            .hover(|s| s.opacity(1.))
            .when(
                last_turn_tokens_label.is_some() || last_turn_clock.is_some(),
                |this| {
                    this.child(
                        h_flex()
                            .px_1()
                            .gap_1()
                            .when_some(last_turn_tokens_label, |this, label| {
                                this.child(label).child(separator_dots())
                            })
                            .when_some(last_turn_clock, |this, label| {
                                this.child(label).child(separator_dots())
                            }),
                    )
                },
            )
            .when_some(feedback_buttons, |this, buttons| this.child(buttons))
            .when_some(copy_response_button, |this, button| this.child(button))
            .when_some(scroll_to_recent_user_prompt, |this, button| this.child(button))
            .when_some(scroll_to_top, |this, button| this.child(button))
            .into_any_element()
    }

    fn is_thread_feedback_enabled(&self, cx: &App) -> bool {
        util::maybe!({
            let project = self.thread.read(cx).project().read(cx);
            let user_store = project.user_store();
            if let Some(configuration) = user_store.read(cx).current_organization_configuration() {
                if !configuration.is_agent_thread_feedback_enabled {
                    return false;
                }
            }

            AgentSettings::get_global(cx).enable_feedback
                && self.thread.read(cx).connection().telemetry().is_some()
        })
    }

    // The local slash commands the message editor should currently expose.
    // Kept in sync with the availability of the corresponding actions via
    // `sync_local_commands`.
    fn available_local_commands(&self, cx: &App) -> Vec<PromptLocalCommand> {
        let mut commands = Vec::new();

        if self.is_thread_feedback_enabled(cx) {
            commands.push(PromptLocalCommand::ThumbsUp);
            commands.push(PromptLocalCommand::ThumbsDown);
        }

        commands
    }

    // Pushes the current set of available local commands to the message
    // editor so they appear in its slash-command popup.
    pub(crate) fn sync_local_commands(&self, cx: &App) {
        let commands = self.available_local_commands(cx);
        self.message_editor.read(cx).set_local_commands(commands);
    }

    fn render_request_elicitations(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let server_view = self.server_view.clone();
        let handlers_view = server_view.clone();
        server_view
            .read_with(cx, |server_view, cx| {
                let Some(connection) = server_view.request_elicitation_connection() else {
                    return Vec::new();
                };
                server_view.render_request_elicitations(&connection, handlers_view, cx)
            })
            .unwrap_or_default()
    }

    pub(crate) fn scroll_to_user_message_index(
        &mut self,
        user_message_index: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        if entries.is_empty() {
            return;
        }

        // Scroll to the provided user message, or fall back to the most recent one.
        // (Fallback: if no user message exists, scroll to the bottom.)
        if let Some(ix) = user_message_index.or_else(|| {
            entries
                .iter()
                .rposition(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.0),
            });
            cx.notify();
        } else {
            self.scroll_to_end(cx);
        }
    }

    pub fn scroll_to_end(&mut self, cx: &mut Context<Self>) {
        self.list_state.scroll_to_end();
        cx.notify();
    }

    pub(crate) fn scroll_to_entry(&mut self, entry_ix: usize, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix: entry_ix,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    fn handle_feedback_click(
        &mut self,
        feedback: ThreadFeedback,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thread_feedback
            .submit(self.thread.clone(), feedback, window, cx);
        cx.notify();
    }

    fn submit_feedback_message(&mut self, cx: &mut Context<Self>) {
        let thread = self.thread.clone();
        self.thread_feedback.submit_comments(thread, cx);
        cx.notify();
    }

    pub(crate) fn scroll_to_top(&mut self, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset::default());
        cx.notify();
    }

    fn scroll_output_page_up(
        &mut self,
        _: &ScrollOutputPageUp,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page_height = self.list_state.viewport_bounds().size.height;
        self.list_state.scroll_by(-page_height * 0.9);
        cx.notify();
    }

    fn scroll_output_page_down(
        &mut self,
        _: &ScrollOutputPageDown,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page_height = self.list_state.viewport_bounds().size.height;
        self.list_state.scroll_by(page_height * 0.9);
        cx.notify();
    }

    fn scroll_output_line_up(
        &mut self,
        _: &ScrollOutputLineUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.scroll_by(-window.line_height() * 3.);
        cx.notify();
    }

    fn scroll_output_line_down(
        &mut self,
        _: &ScrollOutputLineDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.list_state.scroll_by(window.line_height() * 3.);
        cx.notify();
    }

    fn scroll_output_to_top(
        &mut self,
        _: &ScrollOutputToTop,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_to_top(cx);
    }

    fn scroll_output_to_bottom(
        &mut self,
        _: &ScrollOutputToBottom,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scroll_to_end(cx);
    }

    fn scroll_output_to_previous_message(
        &mut self,
        _: &ScrollOutputToPreviousMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let current_ix = self.list_state.logical_scroll_top().item_ix;
        if let Some(target_ix) = (0..current_ix).rev().find(|&i| {
            entries
                .get(i)
                .is_some_and(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: target_ix,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn scroll_output_to_next_message(
        &mut self,
        _: &ScrollOutputToNextMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        let entries = thread.entries();
        let current_ix = self.list_state.logical_scroll_top().item_ix;
        if let Some(target_ix) = (current_ix + 1..entries.len()).find(|&i| {
            entries
                .get(i)
                .is_some_and(|entry| thread.is_user_authored_scroll_target(entry))
        }) {
            self.list_state.scroll_to(ListOffset {
                item_ix: target_ix,
                offset_in_item: px(0.),
            });
            cx.notify();
        }
    }

    fn refresh_thread_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.thread_search_visible {
            return;
        }
        if let Some(bar) = self.thread_search_bar.clone() {
            bar.update(cx, |bar, cx| bar.update_matches(window, cx));
        }
    }

    /// Hides the thread search bar, clears its highlights, and returns focus to
    /// the message editor. Returns `true` if the search bar was visible.
    pub(crate) fn close_thread_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.thread_search_visible {
            return false;
        }

        if let Some(bar) = self.thread_search_bar.clone() {
            bar.update(cx, |bar, cx| bar.clear_highlights(cx));
        }

        self.thread_search_visible = false;
        self.message_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
        true
    }

    pub(crate) fn toggle_search(
        &mut self,
        _: &crate::ToggleSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let search_bar = if let Some(search_bar) = self.thread_search_bar.clone() {
            search_bar
        } else {
            let thread = self.thread.clone();
            let view = cx.entity().downgrade();
            let on_activate =
                Arc::new(move |entry_ix: usize, _window: &mut Window, cx: &mut App| {
                    // Avoid re-entering `ThreadView` when search navigation is forwarded
                    // from a `ThreadView` action handler.
                    let view = view.clone();
                    cx.defer(move |cx| {
                        view.update(cx, |this, cx| {
                            this.list_state.scroll_to(gpui::ListOffset {
                                item_ix: entry_ix,
                                offset_in_item: gpui::px(0.),
                            });
                            cx.notify();
                        })
                        .ok();
                    });
                });
            let search_bar = cx.new(|cx| {
                ThreadSearchBar::new(
                    thread,
                    self.entry_view_state.clone(),
                    on_activate,
                    window,
                    cx,
                )
            });
            self._subscriptions.push(cx.subscribe_in(
                &search_bar,
                window,
                |this, _bar, event, window, cx| {
                    if matches!(event, ThreadSearchBarEvent::Dismissed) {
                        this.thread_search_visible = false;
                        this.message_editor.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    }
                },
            ));
            self.thread_search_bar = Some(search_bar.clone());
            search_bar
        };

        // Re-focus an open bar unless it already owns focus.
        let search_bar_focused = search_bar.focus_handle(cx).contains_focused(window, cx);

        if self.thread_search_visible && search_bar_focused {
            search_bar.update(cx, |bar, cx| bar.clear_highlights(cx));
            self.thread_search_visible = false;
            self.message_editor.focus_handle(cx).focus(window, cx);
            cx.notify();
        } else {
            self.thread_search_visible = true;
            search_bar.update(cx, |bar, cx| bar.focus_and_refresh(window, cx));
            cx.notify();
        }
    }

    pub fn open_thread_as_markdown(
        &self,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let thread = self.thread.read(cx);
        let thread_title = thread
            .title()
            .unwrap_or_else(|| DEFAULT_THREAD_TITLE.into())
            .to_string();
        let markdown = thread.to_markdown(cx);

        open_markdown_in_workspace(thread_title, markdown, workspace, window, cx)
    }

    pub(crate) fn sync_editor_mode(&mut self, cx: &mut Context<Self>) {
        let has_messages = self.has_visible_conversation(cx);
        let v2_empty_state = !has_messages;

        if !has_messages && std::env::var_os("ZEPI_ROOT").is_none() {
            self.editor_expanded = false;
        }

        let mode = if self.editor_expanded {
            EditorMode::Full {
                scale_ui_elements_with_buffer_font_size: false,
                show_active_line_background: false,
                sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
            }
        } else if v2_empty_state && std::env::var_os("ZEPI_ROOT").is_none() {
            // zepi keeps the empty-state composer compact; Full mode would collapse it to zero height
            EditorMode::Full {
                scale_ui_elements_with_buffer_font_size: false,
                show_active_line_background: false,
                sizing_behavior: SizingBehavior::Default,
            }
        } else {
            let (min_lines, max_lines) = if std::env::var_os("ZEPI_ROOT").is_some() {
                let max = crate::zepi_theme::composer_max_lines();
                (crate::zepi_theme::composer_min_lines().min(max), max)
            } else {
                let settings = AgentSettings::get_global(cx);
                (
                    settings.message_editor_min_lines,
                    settings.set_message_editor_max_lines(),
                )
            };
            EditorMode::AutoHeight {
                min_lines,
                max_lines: Some(max_lines),
            }
        };
        self.message_editor.update(cx, |editor, cx| {
            editor.set_mode(mode, cx);
        });
    }

    /// Ensures the list item count includes (or excludes) an extra item for the generating indicator
    pub(crate) fn sync_generating_indicator(&mut self, cx: &App) {
        let thread = self.thread.read(cx);

        let is_generating =
            matches!(thread.status(), ThreadStatus::Generating) && !thread.is_compacting();

        if is_generating && !self.generating_indicator_in_list {
            let entries_count = self.thread.read(cx).entries().len();
            self.list_state.splice(entries_count..entries_count, 1);
            self.generating_indicator_in_list = true;
        } else if !is_generating && self.generating_indicator_in_list {
            let entries_count = self.thread.read(cx).entries().len();
            self.list_state.splice(entries_count..entries_count + 1, 0);
            self.generating_indicator_in_list = false;
        }
    }

    fn render_generating(&self, confirmation: bool, cx: &App) -> impl IntoElement {
        if self.thread.read(cx).is_cancelling() {
            return h_flex().py_2().px(rems_from_px(22_f32)).gap_2()
                .child(GeneratingSpinnerElement::new(SpinnerVariant::Dots))
                .child(Label::new("Stopping · waiting for the current operation").size(LabelSize::Small).color(Color::Muted))
                .into_any_element();
        }
        if !confirmation && !self.zepi_pi_ui.working_visible { return div().into_any_element(); }
        // Zepi shows live progress in the activity row above; the tail spinner row
        // only carries text while confirming or stopping.
        if !confirmation && self.agent_id.as_ref() == "zepi-pi" { return div().into_any_element(); }
        let show_stats = AgentSettings::get_global(cx).show_turn_stats;
        let elapsed_label = show_stats
            .then(|| {
                self.turn_fields.turn_started_at.and_then(|started_at| {
                    let elapsed = started_at.elapsed();
                    (elapsed > STOPWATCH_THRESHOLD).then(|| duration_alt_display(elapsed))
                })
            })
            .flatten();

        let is_blocked_on_terminal_command =
            !confirmation && self.is_blocked_on_terminal_command(cx);
        let is_waiting = confirmation || self.thread.read(cx).has_in_progress_tool_calls();

        let turn_tokens_label = elapsed_label
            .is_some()
            .then(|| {
                self.turn_fields
                    .turn_tokens
                    .filter(|&tokens| tokens > TOKEN_THRESHOLD)
                    .map(|tokens| crate::humanize_token_count(tokens))
            })
            .flatten();

        let arrow_icon = if is_waiting {
            IconName::ArrowUp
        } else {
            IconName::ArrowDown
        };

        h_flex()
            .id("generating-spinner")
            .py_2()
            .px(rems_from_px(22_f32))
            .gap_2()
            .map(|this| {
                if confirmation {
                    this.child(
                        h_flex()
                            .w_2()
                            .justify_center()
                            .child(GeneratingSpinnerElement::new(SpinnerVariant::Sand)),
                    )
                    .child(
                        div().min_w(rems(8.)).child(
                            LoadingLabel::new("Awaiting Confirmation")
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .single_line(),
                        ),
                    )
                } else if is_blocked_on_terminal_command {
                    this
                } else if let Some(frames) = self.zepi_pi_ui.working_indicator.as_ref().and_then(|indicator| indicator.frames.clone()) {
                    if frames.is_empty() { this } else if frames.len() == 1 {
                        this.child(Label::new(frames[0].clone()).size(LabelSize::Small).color(Color::Muted))
                    } else {
                        let interval = self.zepi_pi_ui.working_indicator.as_ref().and_then(|i| i.interval_ms).unwrap_or(80).max(16);
                        let duration = Duration::from_millis(interval.saturating_mul(frames.len() as u64));
                        this.child(div().with_animation("pi-working-indicator", Animation::new(duration).repeat(), move |div, delta| {
                            let index = ((delta * frames.len() as f32) as usize).min(frames.len() - 1);
                            div.child(Label::new(frames[index].clone()).size(LabelSize::Small).color(Color::Muted))
                        }))
                    }
                } else {
                    this.child(h_flex().w_2().justify_center().child(GeneratingSpinnerElement::new(SpinnerVariant::Dots)))
                }
            })
            .when(!confirmation, |this| this.when_some(self.zepi_pi_ui.working_message.clone(), |this, message|
                this.child(Label::new(message).size(LabelSize::Small).color(Color::Muted))))
            .when_some(elapsed_label, |this, elapsed| {
                this.child(
                    Label::new(elapsed)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when_some(turn_tokens_label, |this, tokens| {
                this.child(
                    h_flex()
                        .gap_0p5()
                        .child(
                            Icon::new(arrow_icon)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new(format!("{} tokens", tokens))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
            .into_any_element()
    }

    pub(crate) fn auto_expand_streaming_thought(&mut self, cx: &mut Context<Self>) {
        let thread = self.thread.clone();
        let changed = self.entry_view_state.update(cx, |state, cx| {
            let thread = thread.read(cx);
            if thread.status() != ThreadStatus::Generating {
                return false;
            }
            state.auto_expand_streaming_thought(thread, cx)
        });
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn clear_auto_expand_tracking(&mut self, cx: &mut Context<Self>) {
        self.entry_view_state.update(cx, |state, _cx| {
            state.clear_auto_expand_tracking();
        });
    }

    fn toggle_thinking_block_expansion(
        &mut self,
        key: (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.entry_view_state.update(cx, |state, cx| {
            state.toggle_thinking_block_expansion(key, cx);
        });
        self.refresh_thread_search(window, cx);
        cx.notify();
    }

    fn render_message_content(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        content: &acp_thread::MessageContent,
        text_color: Option<Hsla>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        v_flex().w_full().gap_3().children(
            content
                .blocks()
                .enumerate()
                .filter(|(_, block)| block.visible_content(cx))
                .map(|(block_ix, block)| {
                    let content = self.render_output_content_block(
                        entry_ix, block_ix, block, None, text_color, false, window, cx,
                    );
                    div()
                        .id(("message-content-block", block_ix))
                        .debug_selector(move || {
                            format!("message-content-{entry_ix}-{chunk_ix}-{block_ix}")
                        })
                        .child(self.render_message_context_menu(
                            entry_ix,
                            block.markdown().cloned(),
                            content,
                            cx,
                        ))
                }),
        )
    }

    fn render_thinking_block(
        &self,
        entry_ix: usize,
        chunk_ix: usize,
        chunk: &acp_thread::MessageContent,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let thinking = crate::zepi_theme::palette(cx).and_then(|p| p.thinking_text.or(p.muted));
        let header_id = SharedString::from(format!("thinking-block-header-{}", entry_ix));
        let card_header_id = SharedString::from("inner-card-header");

        let key = (entry_ix, chunk_ix);

        let entry_view_state = self.entry_view_state.read(cx);
        let (is_open, is_constrained) = entry_view_state.thinking_block_state(key, cx);
        let should_auto_scroll = entry_view_state.is_auto_expanded_thinking_block(key);
        let scroll_handle = entry_view_state
            .entry(entry_ix)
            .and_then(|entry| entry.scroll_handle_for_assistant_message_chunk(chunk_ix));

        if should_auto_scroll {
            if let Some(ref handle) = scroll_handle {
                handle.scroll_to_bottom();
            }
        }

        let panel_bg = crate::zepi_theme::palette(cx).and_then(|p| p.page_bg)
            .unwrap_or_else(|| ConversationView::surface_background(cx));

        v_flex()
            .id(("thinking-block", chunk_ix))
            .gap_1()
            .child(
                h_flex()
                    .id(header_id)
                    .debug_selector(move || format!("thinking-header-{entry_ix}-{chunk_ix}"))
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .group(&card_header_id)
                    .relative()
                    .w_full()
                    .pr_1()
                    .justify_between()
                    .child(
                        h_flex()
                            .h(window.line_height() - px(2.))
                            .gap_1p5()
                            .overflow_hidden()
                            .child(
                                Icon::new(IconName::ToolThink)
                                    .size(IconSize::Small)
                                    .color(thinking.map(Color::Custom).unwrap_or(Color::Muted)),
                            )
                            .child(
                                div()
                                    .text_size(self.tool_name_font_size())
                                    .text_color(thinking.unwrap_or(cx.theme().colors().text_muted))
                                    .child(self.zepi_pi_ui.hidden_thinking_label.clone().unwrap_or_else(|| "Thinking".into())),
                            ),
                    )
                    .child(
                        Disclosure::new(("expand", entry_ix), is_open)
                            .opened_icon(IconName::ChevronUp)
                            .closed_icon(IconName::ChevronDown)
                            .visible_on_hover(&card_header_id)
                            .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.toggle_thinking_block_expansion(key, window, cx);
                            })),
                    )
                    .on_click(cx.listener(move |this, _event: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                                this.toggle_thinking_block_expansion(key, window, cx);
                    }))
                    .map(|header| {
                        self.render_message_context_menu(entry_ix, None, header.into_any(), cx)
                    }),
            )
            .when(is_open, |this| {
                this.child(
                    div()
                        .when(is_constrained, |this| this.relative())
                        .child(
                            div()
                                .id(("thinking-content", chunk_ix))
                                .ml_1p5()
                                .pl_3p5()
                                .border_l_1()
                                .border_color(self.tool_card_border_color(cx))
                                .when(is_constrained, |this| this.max_h_64())
                                .when_some(scroll_handle, |this, scroll_handle| {
                                    this.track_scroll(&scroll_handle)
                                })
                                .overflow_hidden()
                                .child(
                                    self.render_message_content(
                                        entry_ix, chunk_ix, chunk, thinking, window, cx,
                                    ),
                                ),
                        )
                        .when(is_constrained, |this| {
                            this.child(div().absolute().inset_0().size_full().bg(linear_gradient(
                                180.,
                                linear_color_stop(panel_bg.opacity(0.8), 0.),
                                linear_color_stop(panel_bg.opacity(0.), 0.1),
                            )))
                        }),
                )
            })
            .into_any_element()
    }

    fn render_message_context_menu(
        &self,
        entry_ix: usize,
        markdown: Option<Entity<Markdown>>,
        message_body: AnyElement,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let workspace = self.workspace.clone();
        let trigger_markdown = markdown.clone();
        let trigger_editor = self.message_editor.clone();
        let menu_editor = self.message_editor.clone();

        right_click_menu(format!("agent_context_menu-{}", entry_ix))
            .trigger(move |_, _, _| {
                div()
                    .child(message_body)
                    .on_action(
                        move |_: &zed_actions::agent::AddSelectionToThread, window, cx| {
                            let text = trigger_markdown
                                .as_ref()
                                .and_then(|markdown| {
                                    markdown.read(cx).selected_source().map(|text| text.to_string())
                                })
                                .filter(|text| !text.is_empty());
                            let Some(text) = text else {
                                cx.propagate();
                                return;
                            };
                            trigger_editor.update(cx, |editor, cx| {
                                editor.insert_text(&text, window, cx);
                            });
                            trigger_editor.read(cx).focus_handle(cx).focus(window, cx);
                        },
                    )
            })
            .menu(move |window, cx| {
                let focus = window.focused(cx);
                let entity = entity.clone();
                let workspace = workspace.clone();
                let markdown = markdown.clone();
                let menu_editor = menu_editor.clone();

                ContextMenu::build(window, cx, move |menu, _, cx| {
                    let this = entity.read(cx);
                    let is_at_top = this.list_state.logical_scroll_top().item_ix == 0;
                    let menu = menu.when_some(markdown.as_ref(), |menu, markdown| {
                        this.chat_bookmark_menu(menu, entry_ix, markdown, entity.downgrade(), cx)
                    });
                    let markdown = markdown.as_ref().map(|markdown| markdown.read(cx));
                    let context_menu_link =
                        markdown.and_then(|markdown| markdown.context_menu_link().cloned());
                    let selected_text = markdown
                        .and_then(|markdown| markdown.context_menu_selected_text().cloned());
                    let selected_markdown = markdown
                        .and_then(|markdown| markdown.context_menu_selected_markdown().cloned());

                    let copy_this_agent_response =
                        ContextMenuEntry::new("Copy This Agent Response").handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    let entries = this.thread.read(cx).entries();
                                    if let Some(text) =
                                        Self::get_agent_message_content(entries, entry_ix, cx)
                                    {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                });
                            }
                        });

                    let scroll_item = if is_at_top {
                        ContextMenuEntry::new("Scroll to Bottom").handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    this.scroll_to_end(cx);
                                });
                            }
                        })
                    } else {
                        ContextMenuEntry::new("Scroll to Top").handler({
                            let entity = entity.clone();
                            move |_, cx| {
                                entity.update(cx, |this, cx| {
                                    this.scroll_to_top(cx);
                                });
                            }
                        })
                    };

                    let open_thread_as_markdown = ContextMenuEntry::new("Open Thread as Markdown")
                        .handler({
                            let entity = entity.clone();
                            let workspace = workspace.clone();
                            move |window, cx| {
                                if let Some(workspace) = workspace.upgrade() {
                                    entity
                                        .update(cx, |this, cx| {
                                            this.open_thread_as_markdown(workspace, window, cx)
                                        })
                                        .detach_and_log_err(cx);
                                }
                            }
                        });

                    menu.when_some(focus, |menu, focus| menu.context(focus))
                        .when_some(context_menu_link, |menu, url| {
                            menu.entry("Copy Link", None, move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url.to_string()));
                            })
                            .separator()
                        })
                        .when_some(selected_text.clone(), |menu, selected_text| {
                            let composer = menu_editor.clone();
                            menu.item(
                                ContextMenuEntry::new("Copy selection into composer")
                                    .action(
                                        zed_actions::agent::AddSelectionToThread.boxed_clone(),
                                    )
                                    .handler(move |window, cx| {
                                        composer.update(cx, |editor, cx| {
                                            editor.insert_text(&selected_text.to_string(), window, cx);
                                        });
                                        composer.read(cx).focus_handle(cx).focus(window, cx);
                                    }),
                            )
                        })
                        .when_some(selected_text, |menu, selected_text| {
                            menu.entry("Copy", Some(Box::new(markdown::Copy)), move |_, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    selected_text.to_string(),
                                ));
                            })
                        })
                        .when_some(selected_markdown, |menu, selected_markdown| {
                            menu.entry(
                                "Copy as Markdown",
                                Some(Box::new(markdown::CopyAsMarkdown)),
                                move |_, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        selected_markdown.to_string(),
                                    ));
                                },
                            )
                        })
                        .item(copy_this_agent_response)
                        .separator()
                        .item(scroll_item)
                        .item(open_thread_as_markdown)
                })
            })
            .into_any_element()
    }

    /// The subagent reply in full: the Copy button inside the card copies the sub-thread, not the parent
    fn subagent_response_text(&self, cx: &App) -> Option<String> {
        if !self.is_subagent() {
            return None;
        }
        let thread = self.thread.read(cx);
        let parts: Vec<String> = thread
            .entries()
            .iter()
            .filter_map(|entry| {
                let AgentThreadEntry::AssistantMessage(message) = entry else {
                    return None;
                };
                let text: String = message
                    .chunks
                    .iter()
                    .filter_map(|chunk| match chunk {
                        AssistantMessageChunk::Message { block, .. } => {
                            let markdown = block.to_markdown(cx);
                            (!markdown.trim().is_empty()).then_some(markdown)
                        }
                        AssistantMessageChunk::Thought { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join("

");
                (!text.is_empty()).then_some(text)
            })
            .collect();
        let text = parts.join("

");
        (!text.is_empty()).then_some(text)
    }

    fn agent_message_copy_index(
        entries: &[AgentThreadEntry],
        entry_index: usize,
        cx: &App,
    ) -> Option<usize> {
        entries
            .get(..=entry_index)?
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, entry)| !matches!(entry, AgentThreadEntry::UserMessage(_)))
            .find_map(|(index, entry)| match entry {
                AgentThreadEntry::AssistantMessage(message) => message
                    .chunks
                    .iter()
                    .any(|chunk| match chunk {
                        AssistantMessageChunk::Message { block, .. } => block.visible_content(cx),
                        AssistantMessageChunk::Thought { .. } => false,
                    })
                    .then_some(index),
                _ => None,
            })
    }

    fn get_agent_message_content(
        entries: &[AgentThreadEntry],
        entry_index: usize,
        cx: &App,
    ) -> Option<String> {
        let entry = entries.get(entry_index)?;
        if matches!(entry, AgentThreadEntry::UserMessage(_)) {
            return None;
        }

        let start_index = (0..entry_index)
            .rev()
            .find(|&i| matches!(entries.get(i), Some(AgentThreadEntry::UserMessage(_))))
            .map(|i| i + 1)
            .unwrap_or(0);

        let end_index = (entry_index + 1..entries.len())
            .find(|&i| matches!(entries.get(i), Some(AgentThreadEntry::UserMessage(_))))
            .map(|i| i - 1)
            .unwrap_or(entries.len() - 1);

        let text = (start_index..=end_index)
            .filter_map(|i| entries.get(i))
            .filter_map(|entry| {
                if let AgentThreadEntry::AssistantMessage(message) = entry {
                    let text = message
                        .chunks
                        .iter()
                        .filter_map(|chunk| match chunk {
                            AssistantMessageChunk::Message { block, .. } => {
                                let markdown = block.to_markdown(cx);
                                if markdown.trim().is_empty() {
                                    None
                                } else {
                                    Some(markdown)
                                }
                            }
                            AssistantMessageChunk::Thought { .. } => None,
                        })
                        .join("\n\n");

                    if text.is_empty() { None } else { Some(text) }
                } else {
                    None
                }
            })
            .join("\n\n");

        if text.is_empty() { None } else { Some(text) }
    }

    fn is_blocked_on_terminal_command(&self, cx: &App) -> bool {
        let thread = self.thread.read(cx);
        if !matches!(thread.status(), ThreadStatus::Generating) {
            return false;
        }

        let mut has_running_terminal_call = false;

        for entry in thread.entries().iter().rev() {
            match entry {
                AgentThreadEntry::UserMessage(_) => break,
                AgentThreadEntry::ToolCall(tool_call)
                    if matches!(
                        tool_call.status(),
                        ToolCallStatus::InProgress | ToolCallStatus::Pending
                    ) =>
                {
                    if matches!(tool_call.kind(), acp_v2::ToolKind::Execute) {
                        has_running_terminal_call = true;
                    } else {
                        return false;
                    }
                }
                AgentThreadEntry::ToolCall(_)
                | AgentThreadEntry::Elicitation(_)
                | AgentThreadEntry::AssistantMessage(_)
                | AgentThreadEntry::SessionMessage(_)
                | AgentThreadEntry::ContextCompaction(_) => {}
            }
        }

        has_running_terminal_call
    }

    fn render_session_message(
        &self,
        entry_ix: usize,
        message: &acp_thread::SessionMessage,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let own_session_id = self.thread.read(cx).session_id().clone();
        let (icon, direction, participant) = match message.side(&own_session_id) {
            SessionMessageSide::Outgoing { recipient } => (IconName::Send, "To", recipient),
            SessionMessageSide::Incoming { sender } => (IconName::Envelope, "From", sender),
            SessionMessageSide::Unknown => (IconName::Envelope, "Message between sessions", None),
        };
        let participant = participant.map(|session_id| {
            match self.session_participant_label(session_id, cx) {
                Some(label) => div()
                    .debug_selector(move || format!("session-message-participant-{entry_ix}"))
                    .child(
                        Button::new(("session-message-participant", entry_ix), label)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text("Open Session"))
                            .on_click(cx.listener({
                                let session_id = session_id.clone();
                                move |this, _, window, cx| {
                                    this.open_session_message_participant(
                                        entry_ix,
                                        &session_id,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .into_any_element(),
                // The RFD allows messages naming a session this conversation never learned about.
                None => Label::new("Unavailable Session")
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
            }
        });

        v_flex()
            .px_5()
            .py_1p5()
            .w_full()
            .gap_1p5()
            .text_ui(cx)
            .child(
                h_flex()
                    .gap_1p5()
                    .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                    .child(
                        Label::new(direction)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .children(participant),
            )
            .child(
                div()
                    .pl_3()
                    .border_l_2()
                    .border_color(cx.theme().colors().border)
                    .child(self.render_message_content(entry_ix, 0, &message.content, None, window, cx)),
            )
    }

    fn render_acp_subagent_card(
        &self,
        entry_ix: usize,
        card: &AcpSubagentCard,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let subagent = card.subagent.read(cx);
        let subagent_session_id = subagent.session_id().clone();
        let subagent_thread_view = self
            .server_view
            .upgrade()
            .and_then(|server_view| server_view.read(cx).as_connected())
            .and_then(|connected| connected.threads.get(&subagent_session_id));
        let content = self.render_subagent_card(
            self.thread.read(cx).session_id(),
            entry_ix,
            &SubagentCardState::from_acp_subagent(subagent, card.entries),
            subagent_thread_view,
            &self.focus_handle(cx),
            window,
            cx,
        );

        v_flex()
            .mx_5()
            .my_1p5()
            .gap_3()
            .debug_selector(move || format!("subagent-card-{entry_ix}"))
            .child(content)
    }

    /// Opens the other participant of the session message at `entry_ix`, at its view of the
    /// message when the two views are linked.
    fn open_session_message_participant(
        &mut self,
        entry_ix: usize,
        session_id: &acp_v2::SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server_view) = self.server_view.upgrade() else {
            return;
        };
        let participant_view = server_view.read(cx).thread_view(session_id);
        let thread = self.thread.read(cx);
        let linked_entry_ix = participant_view.as_ref().and_then(|participant_view| {
            let Some(AgentThreadEntry::SessionMessage(message)) = thread.entries().get(entry_ix)
            else {
                return None;
            };
            participant_view
                .read(cx)
                .thread
                .read(cx)
                .linked_session_message(message, thread.session_id())
        });
        server_view.update(cx, |view, cx| {
            view.navigate_to_thread(session_id.clone(), window, cx)
        });
        if let Some(participant_view) = participant_view
            && let Some(linked_entry_ix) = linked_entry_ix
        {
            participant_view.update(cx, |view, cx| view.scroll_to_entry(linked_entry_ix, cx));
        }
    }

    /// How this conversation names another of its sessions, or `None` when it has no thread
    /// for that session.
    pub(super) fn session_participant_label(
        &self,
        session_id: &acp_v2::SessionId,
        cx: &App,
    ) -> Option<SharedString> {
        // Read the thread through the conversation rather than its view: an expanded subagent
        // card renders the subagent's entries while the parent's view is being updated.
        let conversation = self.conversation.read(cx);
        let thread = conversation.thread(session_id)?.read(cx);
        Some(if thread.parent_session_id().is_none() {
            "Main Agent".into()
        } else {
            subagent_label(thread)
        })
    }

    fn render_collapsible_command(
        &self,
        group: SharedString,
        is_preview: bool,
        command: Entity<Markdown>,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        // The label's markdown source is a fenced code block (```\n...\n```);
        // strip the fences so the copy button yields just the command text.
        let command_source = command.read(cx).source();
        let command_text = command_source
            .strip_prefix("```\n")
            .and_then(|s| s.strip_suffix("\n```"))
            .unwrap_or(&command_source)
            .to_string();

        let mut style =
            crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx).with_agent_buffer_font(cx);
        style.container_style.text.font_size = Some(rems_from_px(12_f32).into());
        style.container_style.text.line_height = Some(rems_from_px(17_f32).into());
        style.height_is_multiple_of_line_height = true;
        // Soft-wrap the command instead of horizontally scrolling it: the card is
        // narrow, and in scroll mode a long command wraps anyway but its wrapped
        // lines don't pick up the code block's left padding. Wrap mode lays the
        // text out as a normal block inside the padded content box, so every
        // line (wrapped or not) is padded consistently.
        style.code_block_overflow_x_scroll = false;

        let run_command_label = if is_preview {
            Some(
                h_flex().h_6().child(
                    Label::new("Run Command")
                        .buffer_font(cx)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
        } else {
            None
        };
        // Suppress the code block's built-in copy button so we don't stack two
        // copy buttons on top of each other; the outer button below is the one
        // we want, because it copies the unfenced command text.
        let markdown_element = self
            .render_markdown(command, style, cx)
            .code_block_renderer(CodeBlockRenderer::Default {
                copy_button_visibility: CopyButtonVisibility::Hidden,
                wrap_button_visibility: markdown::WrapButtonVisibility::Hidden,
                border: false,
            });
        let copy_button_id = SharedString::from(format!("{group}-copy-command"));
        let copy_button = CopyButton::new(copy_button_id, command_text)
            .tooltip_label("Copy Command")
            .visible_on_hover(group.clone());

        v_flex()
            .group(group)
            .relative()
            .p_1p5()
            .when(is_preview, |this| this.pt_1().children(run_command_label))
            .child(markdown_element)
            .child(div().absolute().top_1().right_1().child(copy_button))
    }

    fn render_terminal_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        terminal: &Entity<acp_thread::Terminal>,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let terminal_data = terminal.read(cx);
        let working_dir = terminal_data.working_dir();
        let started_at = terminal_data.started_at();

        let tool_failed = matches!(
            tool_call.status(),
            ToolCallStatus::Rejected | ToolCallStatus::Canceled | ToolCallStatus::Failed
        );

        let permission_request = tool_call
            .authorization_id()
            .and_then(|id| self.thread.read(cx).permission_request(id));
        let generic_permissions =
            self.render_generic_tool_permissions(active_session_id, tool_call, cx);
        let needs_confirmation = permission_request.is_some() || generic_permissions.is_some();

        let output = terminal_data.output();
        let command_finished = output.is_some()
            && !matches!(
                tool_call.status(),
                ToolCallStatus::InProgress | ToolCallStatus::Pending | ToolCallStatus::Paused
            );
        let truncated_output =
            output.is_some_and(|output| output.original_content_len > output.content.len());
        let output_line_count = output.map(|output| output.content_line_count).unwrap_or(0);

        let command_failed = command_finished
            && output.is_some_and(|output| {
                output
                    .exit_status
                    .exit_code
                    .is_some_and(|exit_code| exit_code != 0)
                    || output.exit_status.signal.is_some()
            });

        let time_elapsed = if let Some(output) = output {
            output.ended_at.duration_since(started_at)
        } else {
            started_at.elapsed()
        };

        let header_group = SharedString::from(format!(
            "terminal-tool-header-group-{}",
            terminal.entity_id()
        ));
        let border_color = cx.theme().colors().border.opacity(0.6);

        let working_dir = working_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "current directory".to_string());

        let command_element = self.render_collapsible_command(
            header_group.clone(),
            false,
            tool_call.label.clone(),
            window,
            cx,
        );

        let is_expanded = self
            .entry_view_state
            .read(cx)
            .is_tool_call_expanded(&tool_call.id);

        let truncated_tooltip = truncated_output.then(|| {
            if let Some(output) = output {
                if output_line_count + 10 > terminal::MAX_SCROLL_HISTORY_LINES {
                    format!(
                        "Output exceeded terminal max lines and was \
                         truncated, the model received the first {}.",
                        format_file_size(output.content.len() as u64, true)
                    )
                } else {
                    format!(
                        "Output is {} long, and to avoid unexpected token usage, \
                         only {} was sent back to the agent.",
                        format_file_size(output.original_content_len as u64, true),
                        format_file_size(output.content.len() as u64, true)
                    )
                }
            } else {
                "Output was truncated".to_string()
            }
        });

        let terminal_view = self
            .entry_view_state
            .read(cx)
            .entry(entry_ix)
            .and_then(|entry| entry.terminal(terminal));

        let is_standalone = layout == ToolCallLayout::Standalone;
        let has_content_below = (is_expanded && terminal_view.is_some()) || needs_confirmation;

        let header = TerminalToolHeader::new(
            terminal.entity_id().to_string(),
            header_group,
            working_dir,
            is_expanded,
        )
       .when(std::env::var_os("ZEPI_ROOT").is_some(), |header| {
            let thread = self.thread.read(cx);
            let title = thread.title().unwrap_or_else(|| "Main agent".into());
            header.owner(
                util::truncate_and_trailoff(&title, 24).to_string(),
                format!("Agent: {title}\nSession: {}\nTerminal: {}\nTool call: {}", thread.session_id(), terminal_data.id(), tool_call.id),
            )
        })
       .rounded_corners(is_standalone, is_standalone && !has_content_below)
        .elapsed(tool_call.duration.unwrap_or(time_elapsed))
        .running(!command_finished && !needs_confirmation)
        .on_toggle_expand(cx.listener({
            let id = tool_call.id.clone();
            move |this, _event, window, cx| {
                this.entry_view_state.update(cx, |state, _cx| {
                    state.toggle_tool_call_expansion(&id);
                });
                this.materialize_tool_call_views(entry_ix, window, cx);
                this.refresh_thread_search(window, cx);
                cx.notify();
            }
        }))
        .when(terminal_data.is_process_backed(), |header| {
            header.on_stop({
                let terminal = terminal.clone();
                cx.listener(move |this, _event, _window, cx| {
                    terminal.update(cx, |terminal, cx| {
                        terminal.stop_by_user(cx);
                    });
                    if AgentSettings::get_global(cx).cancel_generation_on_terminal_stop {
                        this.cancel_generation(cx);
                    }
                })
            })
        })
        .when(terminal_data.can_cancel(), |header| {
            let terminal_id = terminal_data.id().clone();
            header
                .on_stop(cx.listener(move |this, _event, _window, cx| {
                    this.cancel_terminal(terminal_id.clone(), cx);
                }))
                .stop_description("Asks the agent to stop this process. Its output stays here.")
        })
        .when_some(truncated_tooltip, |header, tooltip| {
            header.truncated(tooltip)
        })
        .when(tool_failed || command_failed, |header| {
            header.failed(output.and_then(|output| output.exit_status.exit_code))
        })
        .when_some(tool_call.sandbox_not_applied.as_ref(), |header, reason| {
            header.sandbox_warning(self.sandbox_not_applied_warning(reason, cx))
        })
        .command_slot(command_element);

        let terminal_content = terminal_view.filter(|_| is_expanded).map(|terminal_view| {
            let element = if terminal_view
                .read(cx)
                .content_mode(window, cx)
                .is_scrollable()
            {
                div()
                    .h(rems(18. + TERMINAL_CONTENT_TOP_PADDING))
                    .child(terminal_view)
                    .into_any_element()
            } else {
                terminal_view.into_any_element()
            };

            div()
                .border_t_1()
                .when(tool_failed || command_failed, |card| card.border_dashed())
                .border_color(border_color)
                .rounded_b_md()
                .text_ui_sm(cx)
                .h_full()
                .child(
                    div()
                        .on_action(cx.listener(|_this, _: &NewTerminal, window, cx| {
                            window.dispatch_action(NewThread.boxed_clone(), cx);
                            cx.stop_propagation();
                        }))
                        .child(element),
                )
        });

        v_flex()
            .when(layout == ToolCallLayout::Standalone, |this| {
                this.my_1p5()
                    .mx_5()
                    .border_1()
                    .when(tool_failed || command_failed, |card| card.border_dashed())
                    .border_color(border_color)
                    .rounded_md()
            })
            .overflow_hidden()
            .map(|this| {
                // In the floating row, the header (which shows the full
                // command) scrolls together with the output, so neither can
                // push the permission buttons out of view.
                if layout == ToolCallLayout::Floating {
                    this.child(
                        div()
                            .id(("floating-tool-call-body", terminal.entity_id()))
                            .debug_selector(|| "floating-terminal-tool-call-body".to_string())
                            .max_h_40()
                            .overflow_y_scroll()
                            .child(header)
                            .children(terminal_content),
                    )
                } else {
                    this.child(header).children(terminal_content)
                }
            })
            .when_some(permission_request, |this, request| {
                let is_first = self.is_first_tool_call(active_session_id, &tool_call.id, cx);
                let allow_disabled = self.sandbox_confusables_block_allow(tool_call, cx);
                this.child(self.render_permission_buttons(
                    self.thread.read(cx).session_id().clone(),
                    is_first,
                    request,
                    entry_ix,
                    focus_handle,
                    allow_disabled,
                    cx,
                ))
            })
            .children(
                generic_permissions.filter(|_| tool_call.terminals().next() == Some(terminal)),
            )
            .into_any()
    }

    fn sandbox_not_applied_warning(
        &self,
        reason: &SandboxNotAppliedReason,
        cx: &Context<Self>,
    ) -> TerminalSandboxWarning {
        // (title, detail line, docs section slug)
        let (title, detail, docs_section): (SharedString, SharedString, Option<&'static str>) =
            match reason {
                SandboxNotAppliedReason::CreationFailed(error) => (
                    "Couldn't create a sandbox".into(),
                    error.user_facing_message().into(),
                    Some(error.docs_section()),
                ),
                SandboxNotAppliedReason::DisabledForThisThread => {
                    // The grant only exists because an earlier command failed to
                    // create a sandbox; surface that same explanation here.
                    let thread_error = self.find_thread_sandbox_error(cx);
                    let detail = thread_error
                        .as_ref()
                        .map(|error| {
                            SharedString::from(format!(
                                "Allowed for this thread after the sandbox failed: {}",
                                error.user_facing_message()
                            ))
                        })
                        .unwrap_or_else(|| {
                            "Unsandboxed execution is allowed for the rest of this thread.".into()
                        });
                    let docs_section = thread_error.as_ref().map(|error| error.docs_section());
                    ("Ran without sandbox".into(), detail, docs_section)
                }
            };

        TerminalSandboxWarning {
            title,
            detail,
            docs_url: zed_urls::sandboxing_docs(docs_section, cx).into(),
        }
    }

    /// Find the first terminal tool call in the thread whose sandbox couldn't be
    /// created, so a later "disabled for this thread" warning can reuse the same
    /// explanation of *why* the sandbox failed.
    fn find_thread_sandbox_error(&self, cx: &App) -> Option<acp_thread::SandboxCreationError> {
        self.thread.read(cx).entries().iter().find_map(|entry| {
            if let AgentThreadEntry::ToolCall(tool_call) = entry
                && let Some(SandboxNotAppliedReason::CreationFailed(error)) =
                    &tool_call.sandbox_not_applied
            {
                return Some(error.clone());
            }
            None
        })
    }

    fn is_first_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        tool_call_id: &acp_v2::ToolCallId,
        cx: &App,
    ) -> bool {
        self.conversation
            .read(cx)
            .pending_tool_call(active_session_id, cx)
            .map_or(false, |(pending_session_id, pending_tool_call_id, _)| {
                self.thread.read(cx).session_id() == &pending_session_id
                    && tool_call_id == &pending_tool_call_id
            })
    }

    fn render_any_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let has_terminals = tool_call.terminals().next().is_some();

        // Give every tool-call subtree a unique element-id prefix derived from
        // the globally-unique tool call id and the layout. This single wrapper
        // is what keeps all the `entry_ix`-keyed element ids inside the card
        // collision-free, even when the same tool call is rendered in multiple
        // places at once (inline list + floating awaiting-permission row) or
        // when subagent entries are inlined into the parent view's element tree.
        let container_id = ElementId::Name(SharedString::from(format!(
            "tool-call-{}-{}",
            tool_call.id.0,
            layout.id_str()
        )));

        div()
            .w_full()
            .id(container_id)
            .debug_selector(|| format!("tool-call-{}-{}", tool_call.id.0, layout.id_str()))
            .map(|this| {
                if tool_call.is_subagent() {
                    this.child(
                        self.render_subagent_tool_call(
                            active_session_id,
                            entry_ix,
                            tool_call,
                            tool_call
                                .subagent_session_info
                                .as_ref()
                                .map(|i| i.session_id.clone()),
                            focus_handle,
                            window,
                            cx,
                        ),
                    )
                    .children(self.render_generic_tool_permissions(
                        active_session_id,
                        tool_call,
                        cx,
                    ))
                } else if has_terminals {
                    this.children(tool_call.terminals().map(|terminal| {
                        self.render_terminal_tool_call(
                            active_session_id,
                            entry_ix,
                            terminal,
                            tool_call,
                            focus_handle,
                            layout,
                            window,
                            cx,
                        )
                    }))
                } else {
                    this.child(self.render_tool_call(
                        active_session_id,
                        entry_ix,
                        tool_call,
                        focus_handle,
                        layout,
                        window,
                        cx,
                    ))
                }
            })
    }

    fn render_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        focus_handle: &FocusHandle,
        layout: ToolCallLayout,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let is_zepi = self.agent_id.as_ref() == "zepi-pi";
        let palette = crate::zepi_theme::palette(cx).unwrap_or_default();
        let has_location = tool_call.locations.len() == 1;
        let card_header_id = SharedString::from(format!("inner-tool-call-header-{entry_ix}"));

        let failed_or_canceled = match tool_call.status() {
            ToolCallStatus::Rejected | ToolCallStatus::Canceled | ToolCallStatus::Failed => true,
            _ => false,
        };

        let generic_permissions =
            self.render_generic_tool_permissions(active_session_id, tool_call, cx);
        let needs_confirmation =
            matches!(tool_call.status(), ToolCallStatus::WaitingForConfirmation)
                || generic_permissions.is_some();
        let is_terminal_tool = matches!(tool_call.kind(), acp_v2::ToolKind::Execute);

        let is_edit = matches!(tool_call.kind(), acp_v2::ToolKind::Edit)
            || tool_call.diffs().next().is_some()
            || tool_call
                .content()
                .iter()
                .any(|content| matches!(content, ToolCallContent::DiffPatch { .. }));

        let is_cancelled_edit = is_edit && matches!(tool_call.status(), ToolCallStatus::Canceled);
        let has_diff_changes = is_cancelled_edit
            && tool_call
                .diffs()
                .next()
                .is_some_and(|diff| diff.read(cx).has_changes(cx));
        let (tool_call_output_focus, tool_call_output_focus_handle) = tool_call
            .diffs()
            .next()
            .and_then(|diff| {
                let editor = self
                    .entry_view_state
                    .read(cx)
                    .entry(entry_ix)
                    .and_then(|entry| entry.editor_for_diff(diff))?;
                let has_focus = editor.read(cx).is_focused(window);
                let focus_handle = editor.focus_handle(cx);
                Some((has_focus, focus_handle))
            })
            .unwrap_or((false, focus_handle.clone()));

        let use_card_layout = needs_confirmation || is_edit || is_terminal_tool;

        let has_image_content = tool_call.content().iter().any(|c| c.image().is_some());

        let should_show_raw_input = is_zepi || (!is_terminal_tool && !is_edit && !has_image_content);

        let visible_content: Vec<&ToolCallContent> = tool_call.content().iter().filter(|content| {
            let placeholder = is_zepi
                && tool_call.parent_tool_call_id.is_some()
                && match content {
                    ToolCallContent::ContentBlock { block, .. } => block.as_view().markdown().is_some_and(|markdown| {
                        let source = markdown.read(cx).source().to_string();
                        source.starts_with("Nested call completed.") || source.starts_with("Nested call was interrupted")
                    }),
                    _ => false,
                };
            !placeholder
        }).collect();
        let has_content = !visible_content.is_empty()
            || (should_show_raw_input && tool_call.raw_input.is_some());

        let is_collapsible = has_content && !needs_confirmation;
        let is_open = self
            .entry_view_state
            .read(cx)
            .is_tool_call_content_visible(tool_call)
            || generic_permissions.is_some();

        let input_output_header = |label: SharedString| {
            Label::new(label)
                .size(LabelSize::XSmall)
                .color(Color::Muted)
                .buffer_font(cx)
        };

        let tool_output_display = if is_open {
            match tool_call.status() {
                ToolCallStatus::WaitingForConfirmation => {
                    let confirmation_content = v_flex()
                        .w_full()
                        .children(visible_content.iter().enumerate().map(
                            |(content_ix, content)| {
                                div()
                                    .child(self.render_tool_call_content(
                                        active_session_id,
                                        entry_ix,
                                        content,
                                        content_ix,
                                        tool_call,
                                        use_card_layout,
                                        failed_or_canceled,
                                        focus_handle,
                                        window,
                                        cx,
                                    ))
                                    .into_any_element()
                            },
                        ))
                        .when_some(
                            tool_call.sandbox_authorization_details.as_ref(),
                            |this, details| {
                                this.child(self.render_sandbox_authorization_details(
                                    entry_ix,
                                    &tool_call.id,
                                    details,
                                    window,
                                    cx,
                                ))
                            },
                        )
                        .when_some(
                            tool_call.sandbox_fallback_authorization_details.as_ref(),
                            |this, details| {
                                this.child(
                                    self.render_sandbox_fallback_authorization_details(details, cx),
                                )
                            },
                        )
                        .when(should_show_raw_input, |this| {
                            let is_raw_input_expanded =
                                self.expanded_tool_call_raw_inputs.contains(&tool_call.id);

                            let input_header = if is_raw_input_expanded {
                                "Raw Input:"
                            } else {
                                "View Raw Input"
                            };

                            this.child(
                                v_flex()
                                    .p_2()
                                    .gap_1()
                                    .border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                                    .child(
                                        h_flex()
                                            .id("disclosure_container")
                                            .pl_0p5()
                                            .gap_1()
                                            .justify_between()
                                            .rounded_xs()
                                            .hover(|s| s.bg(cx.theme().colors().element_hover))
                                            .child(input_output_header(input_header.into()))
                                            .child(
                                                Disclosure::new(
                                                    ("raw-input-disclosure", entry_ix),
                                                    is_raw_input_expanded,
                                                )
                                                .opened_icon(IconName::ChevronUp)
                                                .closed_icon(IconName::ChevronDown),
                                            )
                                            .on_click(cx.listener({
                                                let id = tool_call.id.clone();

                                                move |this: &mut Self, _, _, cx| {
                                                    if this
                                                        .expanded_tool_call_raw_inputs
                                                        .contains(&id)
                                                    {
                                                        this.expanded_tool_call_raw_inputs
                                                            .remove(&id);
                                                    } else {
                                                        this.expanded_tool_call_raw_inputs
                                                            .insert(id.clone());
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .when(is_raw_input_expanded, |this| {
                                        this.children(tool_call.raw_input_markdown.clone().map(
                                            |input| {
                                                self.render_markdown(
                                                    input,
                                                    MarkdownStyle::themed(
                                                        MarkdownFont::Agent,
                                                        window,
                                                        cx,
                                                    ),
                                                    cx,
                                                )
                                            },
                                        ))
                                    }),
                            )
                        });

                    confirmation_content.into_any()
                }
                ToolCallStatus::Pending | ToolCallStatus::InProgress
                    if is_edit
                        && tool_call.content().is_empty()
                        && self.as_native_connection(cx).is_some() =>
                {
                    self.render_diff_loading(cx)
                }
                ToolCallStatus::Pending
                | ToolCallStatus::InProgress
                | ToolCallStatus::Paused
                | ToolCallStatus::Completed
                | ToolCallStatus::Failed
                | ToolCallStatus::Canceled => v_flex()
                    .when(should_show_raw_input && is_zepi, |this| {
                        let is_raw_input_expanded =
                            self.expanded_tool_call_raw_inputs.contains(&tool_call.id);
                        this.mt_1p5().w_full().child(
                            v_flex()
                                .ml(rems(0.4))
                                .px_3p5()
                                .pb_1()
                                .gap_1()
                                .border_l_1()
                                .border_color(self.tool_card_border_color(cx))
                                .child(
                                    h_flex()
                                        .id(("zepi-raw-input-disclosure", entry_ix))
                                        .gap_1()
                                        .cursor_pointer()
                                        .rounded_xs()
                                        .hover(|s| s.bg(cx.theme().colors().element_hover))
                                        .child(input_output_header("Raw input".into()))
                                        .child(
                                            Disclosure::new(
                                                ("raw-input-disclosure", entry_ix),
                                                is_raw_input_expanded,
                                            )
                                            .opened_icon(IconName::ChevronUp)
                                            .closed_icon(IconName::ChevronDown),
                                        )
                                        .on_click(cx.listener({
                                            let id = tool_call.id.clone();
                                            move |this: &mut Self, _, _, cx| {
                                                if this.expanded_tool_call_raw_inputs.contains(&id) {
                                                    this.expanded_tool_call_raw_inputs.remove(&id);
                                                } else {
                                                    this.expanded_tool_call_raw_inputs.insert(id.clone());
                                                }
                                                cx.notify();
                                            }
                                        })),
                                )
                                .when(is_raw_input_expanded, |this| {
                                    this.children(tool_call.raw_input_markdown.clone().map(|input| {
                                        div().id(("tool-call-raw-input-markdown", entry_ix)).child(
                                            self.render_markdown(
                                                input,
                                                crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx),
                                                cx,
                                            ),
                                        )
                                    }))
                                }),
                        )
                    })
                    .when(should_show_raw_input && !is_zepi, |this| {
                        this.mt_1p5().w_full().child(
                            v_flex()
                                .ml(rems(0.4))
                                .px_3p5()
                                .pb_1()
                                .gap_1()
                                .border_l_1()
                                .border_color(self.tool_card_border_color(cx))
                                .child(input_output_header("Raw Input:".into()))
                                .children(tool_call.raw_input_markdown.clone().map(|input| {
                                    div().id(("tool-call-raw-input-markdown", entry_ix)).child(
                                        self.render_markdown(
                                            input,
                                            crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx),
                                            cx,
                                        ),
                                    )
                                }))
                                .child(input_output_header("Output:".into())),
                        )
                    })
                    .children(visible_content.iter().enumerate().map(
                        |(content_ix, content)| {
                            let output_id = SharedString::from(format!(
                                "tool-call-output-{entry_ix}-{content_ix}"
                            ));
                            div()
                                .id(output_id.clone())
                                .debug_selector(move || output_id.to_string())
                                .child(self.render_tool_call_content(
                                    active_session_id,
                                    entry_ix,
                                    content,
                                    content_ix,
                                    tool_call,
                                    use_card_layout,
                                    failed_or_canceled,
                                    focus_handle,
                                    window,
                                    cx,
                                ))
                        },
                    ))
                    .when(!use_card_layout, |this| {
                        let button_id =
                            SharedString::from(format!("tool_output-collapse-{:?}", tool_call.id));
                        let tool_call_id = tool_call.id.clone();

                        this.child(
                            div()
                                .ml(rems(0.4))
                                .px_3p5()
                                .pt_2()
                                .border_l_1()
                                .border_color(self.tool_card_border_color(cx))
                                .child(
                                    IconButton::new(button_id, IconName::ChevronUp)
                                        .full_width()
                                        .style(ButtonStyle::Outlined)
                                        .icon_color(Color::Muted)
                                        .on_click(cx.listener({
                                            move |this: &mut Self,
                                                  _,
                                                  window,
                                                  cx: &mut Context<Self>| {
                                                this.entry_view_state.update(cx, |state, _cx| {
                                                    state.collapse_tool_call(&tool_call_id);
                                                });
                                                this.refresh_thread_search(window, cx);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                    })
                    .into_any(),
                ToolCallStatus::Rejected => Empty.into_any(),
            }
            .into()
        } else {
            None
        };

        let permission_buttons = if let Some(request) = tool_call
            .authorization_id()
            .and_then(|id| self.thread.read(cx).permission_request(id))
        {
            Some(self.render_permission_buttons(
                self.thread.read(cx).session_id().clone(),
                self.is_first_tool_call(active_session_id, &tool_call.id, cx),
                request,
                entry_ix,
                focus_handle,
                self.sandbox_confusables_block_allow(tool_call, cx),
                cx,
            ))
        } else {
            None
        };

        let body = v_flex()
            .when_some(tool_call.parent_tool_call_id.as_ref(), |this, parent| {
                let caption = if is_zepi {
                    let name = self.thread.read(cx).entries().iter().find_map(|entry| match entry {
                        AgentThreadEntry::ToolCall(t) if t.id.0.as_ref() == parent.as_ref() =>
                            t.tool_name.clone().or_else(|| t.name.clone()),
                        _ => None,
                    });
                    format!("via {}", name.unwrap_or_else(|| "parent tool".into()))
                } else {
                    format!("Nested tool · {}", parent)
                };
                this.child(Label::new(caption).size(LabelSize::XSmall).color(Color::Muted))
            })
            .map(|this| {
               if is_terminal_tool && !is_zepi {
                    this.child(
                        self.render_collapsible_command(
                            card_header_id.clone(),
                            true,
                            tool_call.label.clone(),
                            window,
                            cx,
                        )
                        .bg(self.tool_card_header_bg(tool_call.status(), cx)),
                    ).when_some(tool_call.duration, |this, duration| {
                        this.child(Label::new(zepi_tool_duration_label(duration))
                            .size(LabelSize::XSmall).color(Color::Muted))
                    })
                } else {
                    this.child(
                        h_flex()
                            .id(("tool-call-header", entry_ix))
                            .debug_selector(move || format!("tool-call-header-{entry_ix}"))
                            .when(is_zepi && is_collapsible, |header| header
                                .cursor_pointer()
                                .hover(|style| style.bg(cx.theme().colors().element_hover))
                                .on_click(cx.listener({
                                    let id = tool_call.id.clone();
                                    move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.entry_view_state.update(cx, |state, _| state.toggle_tool_call_expansion(&id));
                                        this.list_state.remeasure_items(entry_ix..entry_ix + 1);
                                        this.refresh_thread_search(window, cx);
                                        cx.notify();
                                    }
                                })))
                            .group(&card_header_id)
                            .relative()
                            .w_full()
                            .justify_between()
                            .when(use_card_layout, |this| {
                                this.p_0p5()
                                    .rounded_t(rems_from_px(5_f32))
                                    .bg(self.tool_card_header_bg(tool_call.status(), cx))
                            })
                            .when(is_zepi && !use_card_layout, |this| {
                                this.rounded_sm().bg(self.tool_card_header_bg(tool_call.status(), cx))
                            })
                            .child(self.render_tool_call_label(
                                entry_ix,
                                tool_call,
                                is_cancelled_edit,
                                has_diff_changes,
                                use_card_layout,
                                window,
                                cx,
                            ))
                            .child(
                                h_flex()
                                    .flex_none()
                                    .when(is_zepi, |this| this.gap(px(3.)))
                                    .when(!is_zepi, |this| this.gap_2())
                                    // Card rows carry p_0p5 from their header; pad the flat rows by the
                                    // same amount so the columns line up across both layouts.
                                    .when(!use_card_layout, |this| this.pr_0p5())
                                    // Fixed slots keep duration, file icon and status aligned across rows.
                                    .child(
                                        div().when(!is_zepi, |this| this.w(rems_from_px(64_f32))).flex().justify_end().when_some(
                                            tool_call.duration.filter(|duration| !is_zepi || duration.as_secs() >= 1),
                                            |this, duration| {
                                                this.child(Label::new(if is_zepi { duration_alt_display(duration).to_string() } else { zepi_tool_duration_label(duration) })
                                                    .size(LabelSize::XSmall).color(palette.faint.map(Color::Custom).unwrap_or(Color::Muted)))
                                            },
                                        ),
                                    )
                                    .child(
                                        div().when(!is_zepi, |this| this.w(rems_from_px(20_f32))).flex().justify_end().children(
                                            (is_zepi && has_location && self.zepi_location_is_file(&tool_call.locations[0].path, cx)).then(|| {
                                                IconButton::new(("open-tool-file", entry_ix), IconName::File)
                                                    .icon_size(IconSize::Small)
                                                    .visible_on_hover(&card_header_id)
                                                    .tooltip(Tooltip::text("Open File"))
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.open_tool_call_location(entry_ix, 0, window, cx);
                                                    }))
                                            }),
                                        ),
                                    )
                                    .child(div().when(!is_zepi, |this| this.w(rems_from_px(18_f32))).flex().justify_end()
                                    .when(is_collapsible || failed_or_canceled, |this| {
                                        let diff_for_discard = if has_diff_changes
                                            && is_cancelled_edit
                                        {
                                            tool_call.diffs().next().cloned()
                                        } else {
                                            None
                                        };

                                        this.child(
                                            h_flex()
                                                .pr_0p5()
                                                .gap_1()
                                                .when(is_collapsible, |this| {
                                                    this.child(
                                                        Disclosure::new(
                                                            ("expand-output", entry_ix),
                                                            is_open,
                                                        )
                                                        .opened_icon(IconName::ChevronUp)
                                                        .closed_icon(IconName::ChevronDown)
                                                        .visible_on_hover(&card_header_id)
                                                        .on_click(cx.listener({
                                                            let id = tool_call.id.clone();
                                                            move |this: &mut Self,
                                                                  _,
                                                                  window,
                                                                  cx: &mut Context<Self>| {
                                                                cx.stop_propagation();
                                                                this.entry_view_state.update(
                                                                    cx,
                                                                    |state, _cx| {
                                                                        state
                                                                            .toggle_tool_call_expansion(
                                                                                &id,
                                                                            );
                                                                    },
                                                                );
                                                                this.materialize_tool_call_views(entry_ix, window, cx);
                                                                this.refresh_thread_search(window, cx);
                                                                cx.notify();
                                                            }
                                                        })),
                                                    )
                                                })
                                                .when(failed_or_canceled, |this| {
                                                    if is_cancelled_edit && !has_diff_changes {
                                                        this.child(
                                                            div()
                                                                .id(entry_ix)
                                                                .tooltip(Tooltip::text(
                                                                    "Interrupted Edit",
                                                                ))
                                                                .child(
                                                                    Icon::new(IconName::XCircle)
                                                                        .color(Color::Muted)
                                                                        .size(IconSize::Small),
                                                                ),
                                                        )
                                                    } else if is_cancelled_edit {
                                                        this
                                                    } else {
                                                        this.child(
                                                            Icon::new(IconName::Close)
                                                                .color(palette.error.map(Color::Custom).unwrap_or(Color::Error))
                                                                .size(IconSize::Small),
                                                        )
                                                    }
                                                })
                                                .when_some(diff_for_discard, |this, diff| {
                                                    let tool_call_id = tool_call.id.clone();
                                                    let is_discarded = self
                                                        .discarded_partial_edits
                                                        .contains(&tool_call_id);

                                                    this.when(!is_discarded, |this| {
                                                        this.child(
                                                            IconButton::new(
                                                                ("discard-partial-edit", entry_ix),
                                                                IconName::Undo,
                                                            )
                                                            .icon_size(IconSize::Small)
                                                            .tooltip(move |_, cx| {
                                                                Tooltip::with_meta(
                                                                    "Discard Interrupted Edit",
                                                                    None,
                                                                    "You can discard this interrupted partial edit and restore the original file content.",
                                                                    cx,
                                                                )
                                                            })
                                                            .on_click(cx.listener({
                                                                let tool_call_id =
                                                                    tool_call_id.clone();
                                                                move |this, _, _window, cx| {
                                                                   cx.stop_propagation();
                                                                   diff.update(cx, |diff, cx| {
                                                                        diff.discard_partial_edit(cx)
                                                                    });
                                                                    this.discarded_partial_edits
                                                                        .insert(
                                                                            tool_call_id.clone(),
                                                                        );
                                                                    cx.notify();
                                                                }
                                                            })),
                                                        )
                                                    })
                                                }),
                                        )
                                   }))
                                    .when(
                                        tool_call.status() == ToolCallStatus::Paused,
                                        |this| {
                                            this.child(
                                                div()
                                                    .id(("paused-tool-call", entry_ix))
                                                    .pr_0p5()
                                                    .tooltip(Tooltip::text("Paused"))
                                                    .child(
                                                        Icon::new(IconName::DebugPause)
                                                            .color(Color::Muted)
                                                            .size(IconSize::Small),
                                                    ),
                                            )
                                        },
                                    )
                                    .when(tool_call.can_cancel(), |this| {
                                        let tool_call_id = tool_call.id.clone();
                                        this.child(
                                            IconButton::new(
                                                ("stop-tool-call", entry_ix),
                                                IconName::Stop,
                                            )
                                            .icon_size(IconSize::Small)
                                            .icon_color(Color::Error)
                                            .tooltip(Tooltip::text("Stop Tool Call"))
                                            .on_click(cx.listener(
                                                move |this, _, _window, cx| {
                                                    this.cancel_tool_call(
                                                        tool_call_id.clone(),
                                                        cx,
                                                    );
                                                },
                                            )),
                                        )
                                    })
                                    .when(tool_call_output_focus && !is_zepi, |this| {
                                        this.child(
                                            Button::new("open-file-button", "Open File")
                                                .style(ButtonStyle::Outlined)
                                                .label_size(LabelSize::Small)
                                                .key_binding(
                                                    KeyBinding::for_action_in(&OpenExcerpts, &tool_call_output_focus_handle, cx)
                                                        .map(|s| s.size(rems_from_px(12_f32))),
                                                )
                                                .on_click(|_, window, cx| {
                                                    window.dispatch_action(
                                                        Box::new(OpenExcerpts),
                                                        cx,
                                                    )
                                                }),
                                        )
                                    }),
                            )

                    )
                }
            })
            .children(tool_output_display);

        v_flex()
            .map(|this| {
                if matches!(layout, ToolCallLayout::Embedded | ToolCallLayout::Floating) {
                    this
                } else if use_card_layout {
                    this.my_1p5()
                        .rounded_md()
                        .border_1()
                        .when(failed_or_canceled, |this| this.border_dashed())
                        .border_color(self.tool_card_border_color(cx))
                        .bg(cx.theme().colors().editor_background)
                        .overflow_hidden()
                } else {
                    this.my_1()
                }
            })
            .when(layout == ToolCallLayout::Standalone, |this| {
                this.map(|this| {
                    if has_location && !use_card_layout {
                        this.ml_4()
                    } else {
                        this.ml_5()
                    }
                })
                .mr_5()
            })
            .map(|this| {
                if layout == ToolCallLayout::Floating {
                    this.child(
                        div()
                            .id(("floating-tool-call-body", entry_ix))
                            .max_h_40()
                            .overflow_y_scroll()
                            .child(body),
                    )
                } else {
                    this.child(body)
                }
            })
            .children(permission_buttons)
            .children(generic_permissions)
    }

    /// A small "Learn more" link to the sandboxing docs, deep-linked to
    /// `section` when provided. Shared by the sandbox warning and the two
    /// sandbox approval prompts so the user can always reach an explanation of
    /// what they're being asked about.
    fn render_sandbox_docs_link(
        &self,
        id: &'static str,
        section: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let url = zed_urls::sandboxing_docs(section, cx);

        Button::new(id, "View Sandboxing Docs")
            .label_size(LabelSize::Small)
            .color(Color::Muted)
            .end_icon(
                Icon::new(IconName::ArrowUpRight)
                    .color(Color::Muted)
                    .size(IconSize::XSmall),
            )
            .tooltip({
                let url = url.clone();
                move |_, cx| Tooltip::with_meta("Open Docs", None, url.clone(), cx)
            })
            .on_click(move |_, _, cx| cx.open_url(&url))
            .into_any_element()
    }

    fn render_sandbox_authorization_details(
        &self,
        entry_ix: usize,
        tool_call_id: &acp_v2::ToolCallId,
        details: &SandboxAuthorizationDetails,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let has_network = details.network_all_hosts || !details.network_hosts.is_empty();
        let has_write = details.allow_fs_write_all || !details.write_paths.is_empty();
        if !has_network && !has_write && !details.unsandboxed && details.reason.is_empty() {
            return Empty.into_any_element();
        }

        let confusable_findings = if Self::confusable_warning_enabled(cx) {
            Self::sandbox_confusable_findings(details)
        } else {
            Vec::new()
        };

        let network_section = has_network.then(|| {
            let summary = if details.network_all_hosts {
                "any host".to_string()
            } else {
                format!(
                    "{} {}",
                    details.network_hosts.len(),
                    if details.network_hosts.len() == 1 {
                        "host"
                    } else {
                        "hosts"
                    }
                )
            };
            let has_host_list = !details.network_all_hosts && !details.network_hosts.is_empty();
            let is_open = !self
                .collapsed_sandbox_network_details
                .contains(tool_call_id);
            let mut hosts = details.network_hosts.clone();
            hosts.sort();

            v_flex()
                .child(
                    h_flex()
                        .id(("sandbox-network-details-header", entry_ix))
                        // Align text with the allow/deny button icons below,
                        // which sit at p_1 (container) + Base04 (button) ≈ px_2.
                        .px_2()
                        .py_1()
                        .justify_between()
                        .when(has_host_list, |this| {
                            this.cursor_pointer()
                                .hover(|style| style.bg(cx.theme().colors().element_hover))
                                .on_click(cx.listener({
                                    let tool_call_id = tool_call_id.clone();
                                    move |this, _event, _window, cx| {
                                        if this
                                            .collapsed_sandbox_network_details
                                            .remove(&tool_call_id)
                                        {
                                            cx.notify();
                                            return;
                                        }

                                        this.collapsed_sandbox_network_details
                                            .insert(tool_call_id.clone());
                                        cx.notify();
                                    }
                                }))
                        })
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Label::new("Network access")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new("•")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Disabled),
                                )
                                .child(
                                    Label::new(summary)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .when(has_host_list, |this| {
                            this.child(
                                Disclosure::new(("sandbox-network-details", entry_ix), is_open)
                                    .opened_icon(IconName::ChevronUp)
                                    .closed_icon(IconName::ChevronDown),
                            )
                        }),
                )
                .when(has_host_list && is_open, |this| {
                    this.child(v_flex().children(hosts.iter().enumerate().map(
                        |(host_ix, host)| {
                            h_flex()
                                .min_w_0()
                                .px_2()
                                .py_1p5()
                                .bg(cx.theme().colors().editor_background)
                                .when(host_ix < hosts.len() - 1, |this| {
                                    this.border_b_1().border_color(cx.theme().colors().border)
                                })
                                .child(
                                    Label::new(host.clone())
                                        .size(LabelSize::XSmall)
                                        .buffer_font(cx),
                                )
                        },
                    )))
                })
        });

        let write_section = has_write.then(|| {
            let summary = if details.allow_fs_write_all {
                "unrestricted except Git metadata".to_string()
            } else {
                format!(
                    "{} {}",
                    details.write_paths.len(),
                    if details.write_paths.len() == 1 {
                        "path"
                    } else {
                        "paths"
                    }
                )
            };
            let has_path_list = !details.allow_fs_write_all && !details.write_paths.is_empty();
            let is_open = !self
                .collapsed_sandbox_authorization_details
                .contains(tool_call_id);
            let mut paths = details.write_paths.clone();
            // Sort by the path that is actually granted (the resolved canonical
            // when present, else the requested path).
            paths.sort_by(|a, b| a.canonical_or_requested().cmp(b.canonical_or_requested()));

            v_flex()
                .child(
                    h_flex()
                        .id(("sandbox-authorization-details-header", entry_ix))
                        .px_2()
                        .py_1()
                        .justify_between()
                        .when(has_path_list, |this| {
                            this.cursor_pointer()
                                .hover(|style| style.bg(cx.theme().colors().element_hover))
                                .on_click(cx.listener({
                                    let tool_call_id = tool_call_id.clone();
                                    move |this, _event, _window, cx| {
                                        if this
                                            .collapsed_sandbox_authorization_details
                                            .remove(&tool_call_id)
                                        {
                                            cx.notify();
                                            return;
                                        }

                                        this.collapsed_sandbox_authorization_details
                                            .insert(tool_call_id.clone());
                                        cx.notify();
                                    }
                                }))
                        })
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Label::new("Write Access")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                )
                                .child(
                                    Label::new("•")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Disabled),
                                )
                                .child(
                                    Label::new(summary)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        )
                        .when(has_path_list, |this| {
                            this.child(
                                Disclosure::new(
                                    ("sandbox-authorization-details", entry_ix),
                                    is_open,
                                )
                                .opened_icon(IconName::ChevronUp)
                                .closed_icon(IconName::ChevronDown),
                            )
                        }),
                )
                .when(has_path_list && is_open, |this| {
                    this.child(v_flex().children(paths.iter().enumerate().map(
                        |(path_ix, path)| {
                            self.render_sandbox_authorization_path_row(entry_ix, path_ix, path, cx)
                        },
                    )))
                })
        });

        let unsandboxed_section = details.unsandboxed.then(|| {
            h_flex()
                .px_2()
                .py_1()
                .gap_1p5()
                .child(
                    Icon::new(IconName::Warning)
                        .color(Color::Warning)
                        .size(IconSize::Small),
                )
                .child(
                    Label::new("Runs without the OS sandbox")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        });

        let reason_section = (!details.reason.is_empty()).then(|| {
            v_flex()
                .px_2()
                .py_1()
                .gap_0p5()
                .child(
                    Label::new("Reason")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .child(Label::new(details.reason.clone()).size(LabelSize::Small))
        });

        // The command stays in the tool-call title above; here we show what the
        // command is asking for (paths / domains) and the agent's reason.
        v_flex()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .when(!confusable_findings.is_empty(), |this| {
                this.child(self.render_sandbox_confusable_warning(
                    tool_call_id,
                    &confusable_findings,
                    window,
                    cx,
                ))
            })
            .children(network_section)
            .children(write_section)
            .children(unsandboxed_section)
            .children(reason_section)
            .child(
                h_flex()
                    .px_1()
                    .py_0p5()
                    .child(self.render_sandbox_docs_link(
                        "sandbox-authorization-docs-link",
                        None,
                        cx,
                    )),
            )
            .into_any_element()
    }

    /// Scan the hosts and paths in a sandbox escalation request for surprising
    /// Unicode characters (homoglyphs, invisible characters, bidi overrides).
    /// Returns, for each offending value, the display string shown to the user
    /// and the distinct suspicious characters it contains. Hosts are decoded from
    /// Punycode first, so the display string is the Unicode form the user should
    /// scrutinize. Empty when nothing is surprising.
    fn sandbox_confusable_findings(
        details: &SandboxAuthorizationDetails,
    ) -> Vec<(String, Vec<unicode_confusables::SuspiciousChar>)> {
        let mut findings = Vec::new();
        for host in &details.network_hosts {
            let (decoded, suspicious) = unicode_confusables::scan_host(host);
            if !suspicious.is_empty() {
                findings.push((decoded, suspicious));
            }
        }
        for granted in &details.write_paths {
            // Scan both the requested path and the resolved target (when they
            // differ), so a confusable in either the shown request or the real
            // grant destination is surfaced.
            let requested = granted.requested.display().to_string();
            let resolved = granted.canonical_or_requested().display().to_string();
            for display in [requested, resolved]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
            {
                let suspicious = unicode_confusables::scan(&display);
                if !suspicious.is_empty() {
                    findings.push((display, suspicious));
                }
            }
        }
        findings
    }

    /// Whether the surprising-Unicode warning is enabled in settings (on by
    /// default). When off, prompts neither show the banner nor gate their allow
    /// buttons on it.
    fn confusable_warning_enabled(cx: &App) -> bool {
        AgentSettings::get_global(cx)
            .sandbox_permissions
            .warn_confusable_unicode
    }

    /// Whether this tool call's sandbox escalation shows surprising Unicode that
    /// the user hasn't acknowledged yet. While true, the prompt's allow buttons
    /// stay disabled so the user can't grant access to a lookalike target
    /// without first ticking the acknowledgement checkbox.
    fn sandbox_confusables_block_allow(&self, tool_call: &ToolCall, cx: &App) -> bool {
        if !Self::confusable_warning_enabled(cx) {
            return false;
        }
        let Some(details) = tool_call.sandbox_authorization_details.as_ref() else {
            return false;
        };
        if self
            .acknowledged_confusable_warnings
            .contains(&tool_call.id)
        {
            return false;
        }
        !Self::sandbox_confusable_findings(details).is_empty()
    }

    /// Red banner warning that a requested domain or path contains surprising
    /// Unicode characters, with a checkbox the user must tick to unlock the
    /// allow buttons. See [`Self::sandbox_confusables_block_allow`].
    fn render_sandbox_confusable_warning(
        &self,
        tool_call_id: &acp_v2::ToolCallId,
        findings: &[(String, Vec<unicode_confusables::SuspiciousChar>)],
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let acknowledged = self.acknowledged_confusable_warnings.contains(tool_call_id);
        let line_height = window.line_height();

        v_flex()
            .w_full()
            .p_2()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().status().error_border)
            .bg(cx.theme().status().error_background.opacity(0.15))
            .child(
                h_flex()
                    .w_full()
                    .gap_1p5()
                    .items_start()
                    .child(
                        h_flex()
                            .h(line_height)
                            .flex_none()
                            .justify_center()
                            .child(
                                Icon::new(IconName::Warning)
                                    .size(IconSize::Small)
                                    .color(Color::Error),
                            ),
                    )
                    .child(
                        v_flex().min_w_0().flex_1().gap_1().children(findings.iter().map(
                            |(value, suspicious)| {
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        Label::new(format!(
                                            "“{value}” contains potentially surprising Unicode characters"
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Error),
                                    )
                                    .child(v_flex().min_w_0().pl_2().children(
                                        suspicious.iter().map(|character| {
                                            Label::new(format!("• {}", character.description()))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted)
                                                .buffer_font(cx)
                                        }),
                                    ))
                            },
                        )),
                    )
                    .child(
                        IconButton::new("configure-confusable-warning", IconName::Settings)
                            .icon_size(IconSize::Small)
                            .icon_color(Color::Muted)
                            .tooltip(Tooltip::text("Configure unicode confusables warning"))
                            .on_click(|_, window, cx| {
                                window.dispatch_action(
                                    Box::new(zed_actions::OpenSettingsAt {
                                        path: zed_actions::AGENT_SANDBOX_SETTINGS_PATH.to_string(),
                                        target: None,
                                    }),
                                    cx,
                                );
                            }),
                    ),
            )
            .child(
                Checkbox::new(
                    SharedString::from(format!("confusable-ack-{}", tool_call_id.0)),
                    if acknowledged {
                        ToggleState::Selected
                    } else {
                        ToggleState::Unselected
                    },
                )
                .label("I understand and wish to proceed")
                .label_size(LabelSize::Small)
                .on_click(cx.listener({
                    let tool_call_id = tool_call_id.clone();
                    move |this, state: &ToggleState, _window, cx| {
                        if *state == ToggleState::Selected {
                            this.acknowledged_confusable_warnings
                                .insert(tool_call_id.clone());
                        } else {
                            this.acknowledged_confusable_warnings.remove(&tool_call_id);
                        }
                        cx.notify();
                    }
                })),
            )
            .into_any_element()
    }

    fn render_sandbox_fallback_authorization_details(
        &self,
        details: &SandboxFallbackAuthorizationDetails,
        cx: &Context<Self>,
    ) -> AnyElement {
        // The command itself is shown in the tool-call header (a collapsible
        // command), so here we only explain *why* the sandbox couldn't be
        // created — the user needs both to decide whether to run unsandboxed.
        if details.reason.is_empty() {
            return Empty.into_any_element();
        }

        h_flex()
            .p_1p5()
            .gap_1p5()
            .items_start()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .child(
                Icon::new(IconName::Warning)
                    .color(Color::Warning)
                    .size(IconSize::Small),
            )
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        Label::new("Couldn't create a sandbox")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new(details.reason.clone()).size(LabelSize::Small))
                    .child(self.render_sandbox_docs_link(
                        "sandbox-fallback-docs-link",
                        details.docs_section.as_deref(),
                        cx,
                    )),
            )
            .into_any_element()
    }

    fn render_sandbox_authorization_path_row(
        &self,
        entry_ix: usize,
        path_ix: usize,
        granted: &settings::GrantedWritePath,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        // The path that is actually granted is the resolved canonical target.
        // When the request went through a symlink to a *different* target, both
        // paths are shown, each explicitly captioned, so it's unmistakable which
        // string was requested and which location write access is really granted
        // to.
        let granted_path = granted.canonical_or_requested();
        let requested_path = granted.requested.clone();
        // A genuine symlink/junction redirect is just a plain inequality between
        // the request and its resolved canonical.
        let is_redirected = granted
            .resolved
            .as_deref()
            .is_some_and(|resolved| resolved != requested_path.as_path());

        let granted_display = granted_path.display().to_string();
        let requested_display = requested_path.display().to_string();

        let captioned_path = |caption: SharedString, path: String, cx: &Context<Self>| {
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(
                    Label::new(caption)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .child(Label::new(path).size(LabelSize::Small).buffer_font(cx))
        };

        v_flex()
            .id(format!("sandbox-authorization-path-{entry_ix}-{path_ix}"))
            .min_w_0()
            .gap_1()
            .px_2()
            .py_1p5()
            .bg(cx.theme().colors().editor_background)
            .map(|this| {
                if is_redirected {
                    this.child(captioned_path("Source".into(), requested_display, cx))
                        .child(
                            Icon::new(IconName::ArrowDown)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        )
                        .child(captioned_path("Target".into(), granted_display, cx))
                } else {
                    // Not a genuine redirect: show what the user asked for (e.g.
                    // the `C:\...` path), not the internal Linux canonical.
                    this.child(captioned_path("Write Path".into(), requested_display, cx))
                }
            })
            .child(Divider::horizontal())
    }

    fn render_permission_buttons(
        &self,
        session_id: acp_v2::SessionId,
        is_first: bool,
        request: &PermissionRequest,
        entry_ix: usize,
        focus_handle: &FocusHandle,
        // When true, the "allow" choices are disabled (e.g. an unacknowledged
        // surprising-Unicode warning is showing). "Deny"/"Retry" stay enabled.
        allow_disabled: bool,
        cx: &Context<Self>,
    ) -> Div {
        let (Some(options), Some(tool_call_id)) =
            (request.legacy_options(), request.legacy_tool_call_id())
        else {
            return div();
        };
        match options {
            PermissionOptions::Flat(options) => self.render_permission_buttons_flat(
                session_id,
                is_first,
                options,
                entry_ix,
                request.id,
                focus_handle,
                allow_disabled,
                cx,
            ),
            PermissionOptions::Dropdown(choices) => self.render_permission_buttons_with_dropdown(
                is_first,
                choices,
                None,
                entry_ix,
                session_id,
                request.id,
                tool_call_id.clone(),
                focus_handle,
                allow_disabled,
                cx,
            ),
            PermissionOptions::DropdownWithPatterns {
                choices,
                patterns,
                tool_name,
            } => self.render_permission_buttons_with_dropdown(
                is_first,
                choices,
                Some((patterns, tool_name)),
                entry_ix,
                session_id,
                request.id,
                tool_call_id.clone(),
                focus_handle,
                allow_disabled,
                cx,
            ),
        }
    }

    fn render_permission_buttons_with_dropdown(
        &self,
        is_first: bool,
        choices: &[PermissionOptionChoice],
        patterns: Option<(&[PermissionPattern], &str)>,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        tool_call_id: acp_v2::ToolCallId,
        focus_handle: &FocusHandle,
        allow_disabled: bool,
        cx: &Context<Self>,
    ) -> Div {
        let selection = self
            .conversation
            .read(cx)
            .permission_selections
            .get(&request_id);

        let selected_index = selection
            .and_then(|s| s.choice_index())
            .unwrap_or_else(|| choices.len().saturating_sub(1));

        let dropdown_label: SharedString =
            if matches!(selection, Some(PermissionSelection::SelectedPatterns(_))) {
                "Always for selected commands".into()
            } else {
                choices
                    .get(selected_index)
                    .or(choices.last())
                    .map(|choice| choice.label())
                    .unwrap_or_else(|| "Only this time".into())
            };
        let permission_buttons_selector = {
            let session_id = session_id.clone();
            let dropdown_label = dropdown_label.clone();
            move || format!("PERMISSION_BUTTONS-{session_id}-{dropdown_label}")
        };

        let dropdown = if let Some((pattern_list, tool_name)) = patterns {
            self.render_permission_granularity_dropdown_with_patterns(
                choices,
                pattern_list,
                tool_name,
                dropdown_label,
                entry_ix,
                session_id.clone(),
                request_id,
                is_first,
                cx,
            )
        } else {
            self.render_permission_granularity_dropdown(
                choices,
                dropdown_label,
                entry_ix,
                session_id.clone(),
                request_id,
                tool_call_id,
                selected_index,
                is_first,
                cx,
            )
        };

        h_flex()
            .w_full()
            .debug_selector(permission_buttons_selector)
            .p_1()
            .gap_2()
            .justify_between()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        Button::new(("allow-btn", entry_ix), "Allow")
                            .disabled(allow_disabled)
                            .start_icon(
                                Icon::new(IconName::Check)
                                    .size(IconSize::XSmall)
                                    .color(Color::Success),
                            )
                            .label_size(LabelSize::Small)
                            .when(is_first && !allow_disabled, |this| {
                                this.key_binding(
                                    KeyBinding::for_action_in(
                                        &AllowOnce as &dyn Action,
                                        focus_handle,
                                        cx,
                                    )
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                                )
                            })
                            .on_click(cx.listener({
                                let session_id = session_id.clone();
                                move |this, _, window, cx| {
                                    this.authorize_with_granularity(
                                        session_id.clone(),
                                        request_id,
                                        true,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    )
                    .child(
                        Button::new(("deny-btn", entry_ix), "Deny")
                            .start_icon(
                                Icon::new(IconName::Close)
                                    .size(IconSize::XSmall)
                                    .color(Color::Error),
                            )
                            .label_size(LabelSize::Small)
                            .when(is_first, |this| {
                                this.key_binding(
                                    KeyBinding::for_action_in(
                                        &RejectOnce as &dyn Action,
                                        focus_handle,
                                        cx,
                                    )
                                    .map(|kb| kb.size(rems_from_px(12_f32))),
                                )
                            })
                            .on_click(cx.listener({
                                move |this, _, window, cx| {
                                    this.authorize_with_granularity(
                                        session_id.clone(),
                                        request_id,
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            })),
                    ),
            )
            .child(dropdown)
    }

    fn render_permission_granularity_dropdown(
        &self,
        choices: &[PermissionOptionChoice],
        current_label: SharedString,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        tool_call_id: acp_v2::ToolCallId,
        selected_index: usize,
        is_first: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let menu_options: Vec<(usize, SharedString)> = choices
            .iter()
            .enumerate()
            .map(|(i, choice)| (i, choice.label()))
            .collect();

        let permission_dropdown_handle = self.permission_dropdown_handle.clone();

        PopoverMenu::new(("permission-granularity", entry_ix))
            .with_handle(permission_dropdown_handle)
            .trigger(
                Button::new(("granularity-trigger", entry_ix), current_label)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .when(is_first, |this| {
                        this.key_binding(
                            KeyBinding::for_action_in(
                                &crate::OpenPermissionDropdown as &dyn Action,
                                &self.focus_handle(cx),
                                cx,
                            )
                            .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                    }),
            )
            .menu(move |window, cx| {
                let tool_call_id = tool_call_id.clone();
                let session_id = session_id.clone();
                let options = menu_options.clone();

                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for (index, display_name) in options.iter() {
                        let display_name = display_name.clone();
                        let index = *index;
                        let tool_call_id_for_entry = tool_call_id.clone();
                        let session_id = session_id.clone();
                        let is_selected = index == selected_index;
                        menu = menu.toggleable_entry(
                            display_name,
                            is_selected,
                            IconPosition::End,
                            None,
                            move |window, cx| {
                                window.dispatch_action(
                                    SelectPermissionGranularity {
                                        tool_call_id: tool_call_id_for_entry.0.to_string(),
                                        request_id: Some(request_id),
                                        session_id: Some(session_id.0.to_string()),
                                        index,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            },
                        );
                    }

                    menu
                }))
            })
            .into_any_element()
    }

    fn render_permission_granularity_dropdown_with_patterns(
        &self,
        choices: &[PermissionOptionChoice],
        patterns: &[PermissionPattern],
        _tool_name: &str,
        current_label: SharedString,
        entry_ix: usize,
        session_id: acp_v2::SessionId,
        request_id: PermissionRequestId,
        is_first: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let default_choice_index = choices.len().saturating_sub(1);
        let menu_options: Vec<(usize, SharedString)> = choices
            .iter()
            .enumerate()
            .map(|(i, choice)| (i, choice.label()))
            .collect();

        let pattern_options: Vec<(usize, SharedString)> = patterns
            .iter()
            .enumerate()
            .map(|(i, cp)| {
                (
                    i,
                    SharedString::from(format!("Always for `{}` commands", cp.display_name)),
                )
            })
            .collect();

        let permission_dropdown_handle = self.permission_dropdown_handle.clone();
        let conversation = self.conversation.downgrade();

        PopoverMenu::new(("permission-granularity", entry_ix))
            .with_handle(permission_dropdown_handle.clone())
            .anchor(gpui::Anchor::TopRight)
            .attach(gpui::Anchor::BottomRight)
            .trigger(
                Button::new(("granularity-trigger", entry_ix), current_label)
                    .end_icon(
                        Icon::new(IconName::ChevronDown)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .label_size(LabelSize::Small)
                    .when(is_first, |this| {
                        this.key_binding(
                            KeyBinding::for_action_in(
                                &crate::OpenPermissionDropdown as &dyn Action,
                                &self.focus_handle(cx),
                                cx,
                            )
                            .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                    }),
            )
            .menu(move |window, cx| {
                let session_id = session_id.clone();
                let options = menu_options.clone();
                let patterns = pattern_options.clone();
                let conversation = conversation.clone();
                let dropdown_handle = permission_dropdown_handle.clone();

                Some(ContextMenu::build_persistent(
                    window,
                    cx,
                    move |menu, _window, cx| {
                        let mut menu = menu;

                        let selection = conversation.upgrade().and_then(|conversation| {
                            conversation
                                .read(cx)
                                .permission_selections
                                .get(&request_id)
                                .cloned()
                        });

                        let is_pattern_mode =
                            matches!(selection, Some(PermissionSelection::SelectedPatterns(_)));

                        // Granularity choices: "Always for terminal", "Only this time"
                        for (index, display_name) in options.iter() {
                            let display_name = display_name.clone();
                            let index = *index;
                            let session_id = session_id.clone();
                            let is_selected = !is_pattern_mode
                                && selection
                                    .as_ref()
                                    .and_then(|s| s.choice_index())
                                    .map_or(index == default_choice_index, |ci| ci == index);

                            let conversation = conversation.clone();
                            menu = menu.toggleable_entry(
                                display_name,
                                is_selected,
                                IconPosition::End,
                                None,
                                move |_window, cx| {
                                    conversation
                                        .update(cx, |conversation, cx| {
                                            conversation.set_permission_choice(
                                                &session_id,
                                                request_id,
                                                index,
                                                cx,
                                            );
                                        })
                                        .log_err();
                                },
                            );
                        }

                        menu = menu.separator().header("Select Options…");

                        for (pattern_index, label) in patterns.iter() {
                            let label = label.clone();
                            let pattern_index = *pattern_index;
                            let session_id = session_id.clone();
                            let is_checked = selection
                                .as_ref()
                                .is_some_and(|s| s.is_pattern_checked(pattern_index));

                            let conversation = conversation.clone();
                            menu = menu.toggleable_entry(
                                label,
                                is_checked,
                                IconPosition::End,
                                None,
                                move |_window, cx| {
                                    conversation
                                        .update(cx, |conversation, cx| {
                                            conversation.toggle_permission_pattern(
                                                &session_id,
                                                request_id,
                                                pattern_index,
                                                cx,
                                            );
                                        })
                                        .log_err();
                                },
                            );
                        }

                        let any_patterns_checked = selection
                            .as_ref()
                            .is_some_and(|s| s.has_any_checked_patterns());
                        let dropdown_handle = dropdown_handle.clone();
                        menu = menu.custom_row(move |_window, _cx| {
                            div()
                                .py_1()
                                .w_full()
                                .child(
                                    Button::new("apply-patterns", "Apply")
                                        .full_width()
                                        .style(ButtonStyle::Outlined)
                                        .label_size(LabelSize::Small)
                                        .disabled(!any_patterns_checked)
                                        .on_click({
                                            let dropdown_handle = dropdown_handle.clone();
                                            move |_event, _window, cx| {
                                                dropdown_handle.hide(cx);
                                            }
                                        }),
                                )
                                .into_any_element()
                        });

                        menu
                    },
                ))
            })
            .into_any_element()
    }

    fn render_permission_buttons_flat(
        &self,
        session_id: acp_v2::SessionId,
        is_first: bool,
        options: &[acp_v2::PermissionOption],
        entry_ix: usize,
        request_id: PermissionRequestId,
        focus_handle: &FocusHandle,
        allow_disabled: bool,
        cx: &Context<Self>,
    ) -> Div {
        let mut seen_kinds: ArrayVec<acp_v2::PermissionOptionKind, 3, u8> = ArrayVec::new();

        div()
            .p_1()
            .border_t_1()
            .border_color(self.tool_card_border_color(cx))
            .w_full()
            .v_flex()
            .gap_0p5()
            .children(options.iter().map(move |option| {
                let option_id = SharedString::from(option.option_id.0.clone());
                Button::new((option_id, entry_ix), option.name.clone())
                    .map(|this| {
                        // The sandbox-fallback prompt offers a "Retry" option
                        // that re-attempts creating the sandbox; it isn't an
                        // allow/deny choice, so give it its own icon and no
                        // keybinding.
                        let is_retry = option.option_id.0.as_ref()
                            == acp_thread::SANDBOX_FALLBACK_RETRY_OPTION_ID;
                        let (icon, action) = if is_retry {
                            (
                                Icon::new(IconName::RotateCcw)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                                None,
                            )
                        } else {
                            match &option.kind {
                                acp_v2::PermissionOptionKind::AllowOnce => (
                                    Icon::new(IconName::Check)
                                        .size(IconSize::XSmall)
                                        .color(Color::Success),
                                    Some(&AllowOnce as &dyn Action),
                                ),
                                acp_v2::PermissionOptionKind::AllowAlways => (
                                    Icon::new(IconName::CheckDouble)
                                        .size(IconSize::XSmall)
                                        .color(Color::Success),
                                    if option.option_id.0.as_ref()
                                        == acp_thread::SandboxPermission::AllowThread.as_id()
                                    {
                                        None
                                    } else {
                                        Some(&AllowAlways as &dyn Action)
                                    },
                                ),
                                acp_v2::PermissionOptionKind::RejectOnce => (
                                    Icon::new(IconName::Close)
                                        .size(IconSize::XSmall)
                                        .color(Color::Error),
                                    Some(&RejectOnce as &dyn Action),
                                ),
                                acp_v2::PermissionOptionKind::RejectAlways | _ => (
                                    Icon::new(IconName::Close)
                                        .size(IconSize::XSmall)
                                        .color(Color::Error),
                                    None,
                                ),
                            }
                        };

                        // An "allow" choice is disabled while a surprising-Unicode
                        // warning is unacknowledged; "deny"/"retry" stay enabled.
                        let is_allow = matches!(
                            option.kind,
                            acp_v2::PermissionOptionKind::AllowOnce
                                | acp_v2::PermissionOptionKind::AllowAlways
                        ) && !is_retry;
                        let disabled = allow_disabled && is_allow;

                        let this = this.start_icon(icon).disabled(disabled);

                        let Some(action) = action else {
                            return this;
                        };

                        if !is_first || disabled || seen_kinds.contains(&option.kind) {
                            return this;
                        }

                        seen_kinds.push(option.kind.clone()).unwrap();

                        this.key_binding(
                            KeyBinding::for_action_in(action, focus_handle, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                    })
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener({
                        let option_id = option.option_id.clone();
                        let option_kind = option.kind.clone();
                        let session_id = session_id.clone();
                        move |this, _, window, cx| {
                            this.authorize_permission_request(
                                session_id.clone(),
                                request_id,
                                SelectedPermissionOutcome::new(
                                    option_id.clone(),
                                    option_kind.clone(),
                                ),
                                window,
                                cx,
                            );
                        }
                    }))
            }))
    }

    fn render_diff_loading(&self, cx: &Context<Self>) -> AnyElement {
        let bar = |n: u64, width_class: &str| {
            let bg_color = cx.theme().colors().element_active;
            let base = h_flex().h_1().rounded_full();

            let modified = match width_class {
                "w_4_5" => base.w_3_4(),
                "w_1_4" => base.w_1_4(),
                "w_2_4" => base.w_2_4(),
                "w_3_5" => base.w_3_5(),
                "w_2_5" => base.w_2_5(),
                _ => base.w_1_2(),
            };

            modified.with_animation(
                ElementId::Integer(n),
                Animation::new(Duration::from_secs(2)).repeat(),
                move |tab, delta| {
                    let delta = (delta - 0.15 * n as f32) / 0.7;
                    let delta = 1.0 - (0.5 - delta).abs() * 2.;
                    let delta = ease_in_out(delta.clamp(0., 1.));
                    let delta = 0.1 + 0.9 * delta;

                    tab.bg(bg_color.opacity(delta))
                },
            )
        };

        v_flex()
            .p_3()
            .gap_1()
            .rounded_b_md()
            .bg(cx.theme().colors().editor_background)
            .child(bar(0, "w_4_5"))
            .child(bar(1, "w_1_4"))
            .child(bar(2, "w_2_4"))
            .child(bar(3, "w_3_5"))
            .child(bar(4, "w_2_5"))
            .into_any_element()
    }

    fn tool_call_icon_tooltip(
        tool_name: Option<&SharedString>,
        interrupted_edit: bool,
    ) -> Option<SharedString> {
        let tool_name = tool_name.filter(|name| !name.trim().is_empty());
        match (tool_name, interrupted_edit) {
            (Some(name), true) => Some(format!("Interrupted Edit\nTool: {name}").into()),
            (Some(name), false) => Some(format!("Tool: {name}").into()),
            (None, true) => Some("Interrupted Edit".into()),
            (None, false) => None,
        }
    }

    fn render_tool_call_label(
        &self,
        entry_ix: usize,
        tool_call: &ToolCall,
        has_failed: bool,
        has_diff_changes: bool,
        use_card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let is_zepi = self.agent_id.as_ref() == "zepi-pi";
        let input_summary = if is_zepi { zepi_tool_input_summary(tool_call) } else { None };
        let has_location = tool_call.locations.len() == 1;
        let palette = crate::zepi_theme::palette(cx).unwrap_or_default();
        let muted = palette.muted.map(Color::Custom).unwrap_or(Color::Muted);
        let mut title_style = crate::zepi_theme::style_markdown_muted(
            MarkdownStyle::themed(MarkdownFont::Agent, window, cx).with_muted_text(cx), cx,
        );
        title_style.prevent_mouse_interaction = is_zepi || has_location;
        if let Some(color) = palette.tool_title {
            title_style.base_text_style.color = color;
        }
        let is_file = matches!(tool_call.kind(), acp_v2::ToolKind::Edit) && has_location;
        let is_subagent_tool_call = tool_call.is_subagent();

        let file_icon = if has_location {
            FileIcons::get_icon(&tool_call.locations[0].path, cx)
                .map(|from_path| if is_zepi { Icon::from_path(from_path) } else { Icon::from_path(from_path).color(muted) })
                .unwrap_or(Icon::new(IconName::ToolPencil).color(muted))
        } else {
            Icon::new(IconName::ToolPencil).color(muted)
        };

        let icon_color = match tool_call.status() {
            ToolCallStatus::Completed => palette.success,
            ToolCallStatus::Failed | ToolCallStatus::Rejected => palette.error,
            ToolCallStatus::WaitingForConfirmation => palette.warning,
            _ => None,
        }.map(Color::Custom).unwrap_or(muted);
        let interrupted_edit = is_file && has_failed && has_diff_changes;
        let tool_icon = if interrupted_edit {
            div()
                .child(DecoratedIcon::new(
                    file_icon,
                    Some(
                        IconDecoration::new(
                            IconDecorationKind::Triangle,
                            self.tool_card_header_bg(tool_call.status(), cx),
                            cx,
                        )
                        .color(palette.warning.unwrap_or(cx.theme().status().warning))
                        .position(gpui::Point {
                            x: px(-2.),
                            y: px(-2.),
                        }),
                    ),
                ))
                .into_any_element()
        } else if is_file {
            div().child(file_icon).into_any_element()
        } else if is_subagent_tool_call {
            Icon::new(self.agent_icon)
                .size(IconSize::Small)
                .color(icon_color)
                .into_any_element()
        } else {
            Icon::new(match tool_call.kind() {
                acp_v2::ToolKind::Read => IconName::ToolSearch,
                acp_v2::ToolKind::Edit => IconName::ToolPencil,
                acp_v2::ToolKind::Delete => IconName::ToolDeleteFile,
                acp_v2::ToolKind::Move => IconName::ArrowRightLeft,
                acp_v2::ToolKind::Search => IconName::ToolSearch,
                acp_v2::ToolKind::Execute => IconName::ToolTerminal,
                acp_v2::ToolKind::Think => IconName::ToolThink,
                acp_v2::ToolKind::Fetch => IconName::ToolWeb,
                acp_v2::ToolKind::SwitchMode => IconName::ArrowRightLeft,
                _ => IconName::ToolHammer,
            })
            .size(IconSize::Small)
            .color(icon_color)
            .into_any_element()
        };

        h_flex()
            .relative()
            .w_full()
            .h(window.line_height() - px(2.))
            .text_size(self.tool_name_font_size())
            .gap_1p5()
            .when(has_location || use_card_layout, |this| this.px_1())
            .when(has_location && !is_zepi, |this| {
                this.cursor(CursorStyle::PointingHand)
                    .rounded(rems_from_px(3_f32)) // Concentric border radius
                    .hover(|s| s.bg(cx.theme().colors().element_hover.opacity(0.5)))
            })
            .overflow_hidden()
            .child(
                div()
                    .id(("tool-call-icon", entry_ix))
                    .flex_none()
                    .when_some(
                        Self::tool_call_icon_tooltip(
                            tool_call.tool_name.as_ref(),
                            interrupted_edit,
                        ),
                        |this, tooltip| this.tooltip(Tooltip::text(tooltip)),
                    )
                    .child(tool_icon),
            )
            .child(if has_location {
                h_flex()
                    .id(("open-tool-call-location", entry_ix))
                    .w_full()
                    .map(|this| {
                        if use_card_layout {
                            this.text_color(cx.theme().colors().text)
                        } else {
                            this.text_color(cx.theme().colors().text_muted)
                        }
                    })
                    .child(
                        self.render_markdown(
                            tool_call.label.clone(),
                            title_style,
                            cx,
                        ),
                    )
                    .when_some(input_summary.clone(), |row, summary| row.child(
                        div().flex_1().min_w_0().child(
                            Label::new(format!("· {summary}")).size(LabelSize::Small).color(muted).buffer_font(cx).truncate(),
                        ),
                    ))
                    .when(!is_zepi, |label| label
                        .tooltip(Tooltip::text("Go to File"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_tool_call_location(entry_ix, 0, window, cx);
                        })))
                    .into_any_element()
            } else {
                h_flex()
                    .w_full()
                    .child(self.render_markdown(
                        tool_call.label.clone(),
                        title_style,
                        cx,
                    ))
                    .when_some(input_summary.clone(), |row, summary| row.child(
                        div().flex_1().min_w_0().child(
                            Label::new(format!("· {summary}")).size(LabelSize::Small).color(muted).buffer_font(cx).truncate(),
                        ),
                    ))
                    .into_any()
            })
    }

    fn open_tool_call_location(
        &self,
        entry_ix: usize,
        location_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<()> {
        let (tool_call_location, agent_location) = self
            .thread
            .read(cx)
            .entries()
            .get(entry_ix)?
            .location(location_ix)?;

        let project_path = self
            .project
            .upgrade()?
            .read(cx)
            .find_project_path(&tool_call_location.path, cx);

        if self.agent_id.as_ref() == "zepi-pi" {
            AgentDiff::set_active_thread(&self.workspace, self.thread.clone(), window, cx);
        }

        let open_task = self
            .workspace
            .update(cx, |workspace, cx| {
                if let Some(project_path) = project_path {
                    workspace.open_path(project_path, None, true, window, cx)
                } else {
                    workspace.open_abs_path(
                        tool_call_location.path.clone(),
                        OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                }
            })
            .log_err()?;
        window
            .spawn(cx, async move |cx| {
                let item = open_task.await?;

                let Some(active_editor) = item.downcast::<Editor>() else {
                    return anyhow::Ok(());
                };

                active_editor.update_in(cx, |editor, window, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    if snapshot.as_singleton().is_some()
                        && let Some(agent_location) = agent_location
                        && let Some(anchor) = snapshot.anchor_in_excerpt(agent_location.position)
                    {
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_anchor_ranges([anchor..anchor]);
                        })
                    } else {
                        // ACP numbers lines from 1; editor rows start at 0.
                        let row = tool_call_location
                            .line
                            .map_or(0, |line| line.saturating_sub(1));
                        editor.change_selections(Default::default(), window, cx, |selections| {
                            selections.select_ranges([Point::new(row, 0)..Point::new(row, 0)]);
                        })
                    }
                })?;

                anyhow::Ok(())
            })
            .detach_and_log_err(cx);

        None
    }

    fn render_tool_call_content(
        &self,
        session_id: &acp_v2::SessionId,
        entry_ix: usize,
        content: &ToolCallContent,
        context_ix: usize,
        tool_call: &ToolCall,
        card_layout: bool,
        has_failed: bool,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        match content {
            ToolCallContent::Text { markdown, .. } => self.render_markdown_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                card_layout,
                window,
                cx,
            ),
            ToolCallContent::ContentBlock { block, .. } => self.render_output_content_block(
                entry_ix,
                context_ix,
                block.as_view(),
                Some(tool_call),
                None,
                card_layout,
                window,
                cx,
            ),
            ToolCallContent::Diff(diff) | ToolCallContent::LegacyDiff { diff, .. } => {
                self.render_diff_editor(entry_ix, diff, tool_call, has_failed, cx)
            }
            ToolCallContent::Terminal { terminal, .. } => self.render_terminal_tool_call(
                session_id,
                entry_ix,
                terminal,
                tool_call,
                focus_handle,
                ToolCallLayout::Standalone,
                window,
                cx,
            ),
            ToolCallContent::DiffPatch { source, render } => {
                let files = render.files.iter().filter_map(|file| {
                    let change = source.changes.get(file.change_index)?;
                    Some(
                        v_flex()
                            .gap_1()
                            .p_2()
                            .when(context_ix > 0, |this| {
                                this.border_t_1()
                                    .border_color(self.tool_card_border_color(cx))
                            })
                            .child(
                                Label::new(acp_thread::diff_change_label(change))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .when(file.hunks.is_empty(), |this| {
                                this.child(
                                    Label::new("No text preview available")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            })
                            .children(file.hunks.iter().map(|hunk| {
                                v_flex()
                                    .child(
                                        Label::new(hunk.header.clone())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .when_some(
                                        self.entry_view_state.read(cx).entry(entry_ix).and_then(
                                            |entry| entry.editor_for_patch_hunk(&hunk.buffer),
                                        ),
                                        |this, editor| this.child(editor),
                                    )
                            })),
                    )
                });
                v_flex()
                    .children(files)
                    .when(
                        render.files.is_empty() && render.fallback.is_none(),
                        |this| {
                            this.p_2().child(
                                Label::new("No text preview available")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                        },
                    )
                    .when_some(render.fallback.as_ref(), |this, markdown| {
                        this.child(self.render_markdown_output(
                            markdown.clone(),
                            entry_ix,
                            context_ix,
                            tool_call,
                            card_layout,
                            window,
                            cx,
                        ))
                    })
                    .into_any_element()
            }
            ToolCallContent::SessionReference(reference) => {
                self.render_tool_call_session_reference(entry_ix, context_ix, reference, cx)
            }
            ToolCallContent::Other { markdown, .. } => self.render_markdown_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                card_layout,
                window,
                cx,
            ),
        }
    }

    fn render_tool_call_session_reference(
        &self,
        entry_ix: usize,
        context_ix: usize,
        reference: &acp_v2::SessionReference,
        cx: &Context<Self>,
    ) -> AnyElement {
        let element_id = format!("tool-call-session-reference-{entry_ix}-{context_ix}");
        let participant = match self.session_participant_label(&reference.session_id, cx) {
            Some(label) => div()
                .debug_selector({
                    let element_id = element_id.clone();
                    move || element_id
                })
                .child(
                    Button::new(SharedString::from(element_id), label)
                        .label_size(LabelSize::Small)
                        .tooltip(Tooltip::text("Open Session"))
                        .on_click(cx.listener({
                            let session_id = reference.session_id.clone();
                            move |this, _, window, cx| {
                                let Some(server_view) = this.server_view.upgrade() else {
                                    return;
                                };
                                server_view.update(cx, |view, cx| {
                                    view.navigate_to_thread(session_id.clone(), window, cx)
                                });
                            }
                        })),
                )
                .into_any_element(),
            // The reference is display-only, so a session this conversation has no thread for
            // is shown rather than loaded.
            None => Label::new("Unavailable Session")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .into_any_element(),
        };

        h_flex()
            .px_2()
            .py_1()
            .gap_1p5()
            .child(
                Icon::new(IconName::ForwardArrow)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(participant)
            .into_any_element()
    }

    fn render_output_content_block(
        &self,
        entry_ix: usize,
        context_ix: usize,
        content: acp_thread::ContentBlockView<'_>,
        tool_call: Option<&ToolCall>,
        text_color: Option<Hsla>,
        card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(markdown) = content.markdown() {
            if let Some(tool_call) = tool_call {
                self.render_markdown_output(
                    markdown.clone(),
                    entry_ix,
                    context_ix,
                    tool_call,
                    card_layout,
                    window,
                    cx,
                )
            } else {
                let mut style = crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx);
                if let Some(color) = text_color {
                    style.base_text_style.color = color;
                }
                let rendered = self.render_markdown(markdown.clone(), style, cx);
                self.with_chat_bookmark_highlights(rendered, entry_ix, markdown, cx)
                    .into_any()
            }
        } else if let Some((resource, _)) = content.embedded_resource() {
            if tool_call.is_some() {
                self.render_embedded_resource_output(resource, context_ix, card_layout, cx)
            } else {
                self.render_embedded_resource_label(resource)
            }
        } else if let Some(resource_link) = content.resource_link() {
            self.render_resource_link(resource_link, cx)
        } else if let Some((image, _)) = content.image() {
            let location = tool_call.and_then(|tool_call| tool_call.locations.first().cloned());
            self.render_image_output(entry_ix, image.clone(), location, card_layout, cx)
        } else {
            Empty.into_any_element()
        }
    }

    fn render_embedded_resource_output(
        &self,
        resource: &acp_v2::EmbeddedResource,
        context_ix: usize,
        card_layout: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .gap_1()
            .map(|this| {
                if card_layout {
                    this.p_2().when(context_ix > 0, |this| {
                        this.border_t_1()
                            .border_color(self.tool_card_border_color(cx))
                    })
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .child(self.render_embedded_resource_label(resource))
            .into_any_element()
    }

    fn render_embedded_resource_label(&self, resource: &acp_v2::EmbeddedResource) -> AnyElement {
        let uri = match &resource.resource {
            acp_v2::EmbeddedResourceResource::BlobResourceContents(blob) => blob.uri.as_str(),
            acp_v2::EmbeddedResourceResource::TextResourceContents(text) => text.uri.as_str(),
            _ => "",
        };
        if uri.is_empty() {
            Empty.into_any_element()
        } else {
            Label::new(uri.to_string())
                .size(LabelSize::XSmall)
                .color(Color::Muted)
                .into_any_element()
        }
    }

    fn render_resource_link(
        &self,
        resource_link: &acp_v2::ResourceLink,
        cx: &Context<Self>,
    ) -> AnyElement {
        let uri: SharedString = resource_link.uri.clone().into();
        let is_file = resource_link.uri.strip_prefix("file://");

        let Some(project) = self.project.upgrade() else {
            return Empty.into_any_element();
        };

        let label: SharedString = if let Some(abs_path) = is_file {
            // Split off an optional `#L<line>` fragment so the path still resolves.
            let (abs_path, fragment) = abs_path
                .split_once('#')
                .map_or((abs_path, None), |(path, fragment)| (path, Some(fragment)));

            let path_label = if let Some(project_path) = project
                .read(cx)
                .project_path_for_absolute_path(&Path::new(abs_path), cx)
                && let Some(worktree) = project
                    .read(cx)
                    .worktree_for_id(project_path.worktree_id, cx)
            {
                worktree
                    .read(cx)
                    .full_path(&project_path.path)
                    .to_string_lossy()
                    .to_string()
            } else {
                abs_path.to_string()
            };

            match fragment {
                Some(fragment) => format!("{path_label}#{fragment}").into(),
                None => path_label.into(),
            }
        } else {
            uri.clone()
        };

        let button_id = SharedString::from(format!("item-{}", uri));

        div()
            .ml(rems(0.4))
            .pl_2p5()
            .border_l_1()
            .border_color(self.tool_card_border_color(cx))
            .overflow_hidden()
            .child(
                Button::new(button_id, label)
                    .label_size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(true)
                    .when(is_file.is_none(), |this| {
                        this.end_icon(
                            Icon::new(IconName::ArrowUpRight)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .on_click(cx.listener({
                        let workspace = self.workspace.clone();
                        move |_, _, window, cx: &mut Context<Self>| {
                            open_link(uri.clone(), &workspace, window, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    fn render_diff_editor(
        &self,
        entry_ix: usize,
        diff: &Entity<acp_thread::Diff>,
        tool_call: &ToolCall,
        has_failed: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let tool_progress = matches!(
            tool_call.status(),
            ToolCallStatus::InProgress | ToolCallStatus::Pending
        );

        let revealed_diff_editor = if let Some(entry) =
            self.entry_view_state.read(cx).entry(entry_ix)
            && let Some(editor) = entry.editor_for_diff(diff)
            && diff.read(cx).has_revealed_range(cx)
        {
            Some(editor)
        } else {
            None
        };

        let show_top_border = !has_failed || revealed_diff_editor.is_some();

        v_flex()
            .h_full()
            .when(show_top_border, |this| {
                this.border_t_1()
                    .when(has_failed, |this| this.border_dashed())
                    .border_color(self.tool_card_border_color(cx))
            })
            .child(if let Some(editor) = revealed_diff_editor {
                editor.into_any_element()
            } else if tool_progress && self.as_native_connection(cx).is_some() {
                self.render_diff_loading(cx)
            } else {
                Empty.into_any()
            })
            .into_any()
    }

    fn render_markdown_output(
        &self,
        markdown: Entity<Markdown>,
        entry_ix: usize,
        context_ix: usize,
        tool_call: &ToolCall,
        card_layout: bool,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut markdown_style = crate::zepi_theme::style_markdown(MarkdownStyle::themed(MarkdownFont::Agent, window, cx), cx);
        if let Some(color) = crate::zepi_theme::palette(cx).and_then(|p| p.tool_output) {
            markdown_style.base_text_style.color = color;
            markdown_style.code_block.text.color = Some(color);
        }
        let output = self
            .render_numbered_read_file_output(
                markdown.clone(),
                entry_ix,
                context_ix,
                tool_call,
                markdown_style.clone(),
                cx,
            )
            .or_else(|| {
                self.render_zepi_plain_output(markdown.clone(), entry_ix, context_ix, markdown_style.clone(), cx)
            })
            .unwrap_or_else(|| {
                self.render_markdown(markdown, markdown_style, cx)
                    .into_any()
            });

        v_flex()
            .gap_2()
            .map(|this| {
                if card_layout {
                    this.p_2().when(context_ix > 0, |this| {
                        this.border_t_1()
                            .border_color(self.tool_card_border_color(cx))
                    })
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .text_xs()
            .text_color(cx.theme().colors().text_muted)
            .child(output)
            .into_any_element()
    }

    fn zepi_read_language(&self, tool_call: &ToolCall, cx: &Context<Self>) -> Option<Arc<Language>> {
        let path = tool_call.raw_input.as_ref()
            .and_then(|value| value.get("path").or_else(|| value.get("file_path")))
            .and_then(|value| value.as_str())?;
        let registry = self.project.upgrade()?.read(cx).languages().clone();
        let id = registry.language_for_file_path(std::path::Path::new(path))?;
        if let Some(language) = registry.to_vec().into_iter().find(|language| language.id() == id) {
            return Some(language);
        }
        if self.zepi_read_language_loads.borrow_mut().insert(id) {
            cx.spawn(async move |this, cx| {
                let _ = registry.load_language(id).await;
                let _ = this.update(cx, |this, cx| {
                    this.zepi_read_language_loads.borrow_mut().remove(&id);
                    cx.notify();
                });
            })
            .detach();
        }
        None
    }

    fn render_zepi_plain_output(
        &self,
        markdown: Entity<Markdown>,
        entry_ix: usize,
        context_ix: usize,
        markdown_style: MarkdownStyle,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.agent_id.as_ref() != "zepi-pi" {
            return None;
        }
        let source = markdown.read(cx).source().to_string();
        let code = source.trim_end_matches('\n').to_string();
        if code.is_empty() {
            return None;
        }
        Some(render_cat_numbered_code_block(
            ParsedCatNumberedCode { code, first_number: 1, line_count: 0 },
            None,
            markdown_style,
            format!("copy-tool-output-{entry_ix}-{context_ix}"),
            false,
            cx,
        ))
    }

    fn zepi_location_is_file(&self, path: &Path, cx: &App) -> bool {
        if path.is_absolute() {
            return path.is_file();
        }
        let Some(project) = self.project.upgrade() else { return false; };
        let project = project.read(cx);
        project.worktrees(cx).any(|worktree| worktree.read(cx).abs_path().join(path).is_file())
    }

    fn render_numbered_read_file_output(
        &self,
        markdown: Entity<Markdown>,
        entry_ix: usize,
        context_ix: usize,
        tool_call: &ToolCall,
        markdown_style: MarkdownStyle,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let is_read_file = tool_call
            .tool_name
            .as_ref()
            .is_some_and(|tool_name| tool_name.as_ref() == "read_file");
        let is_zepi_read = self.agent_id.as_ref() == "zepi-pi"
            && (tool_call.tool_name.as_ref().is_some_and(|tool_name| tool_name.as_ref() == "read")
                || matches!(tool_call.kind(), acp_v2::ToolKind::Read));
        if !is_read_file && !is_zepi_read {
            return None;
        }

       let markdown = markdown.read(cx);
        let copy_id = format!("copy-read-file-output-{entry_ix}-{context_ix}");
        if let Some(parsed) = parse_cat_numbered_markdown_code_block(markdown.source()) {
            let language = markdown.first_code_block_language();
            return Some(render_cat_numbered_code_block(parsed, language, markdown_style, copy_id, true, cx));
        }
        if !is_zepi_read {
            return None;
        }
        // pi sends read output as plain text; show it as a numbered code block.
        let code = markdown.source().trim_end_matches('\n');
        if code.is_empty() {
            return None;
        }
        let line_count = code.split('\n').count();
        Some(render_cat_numbered_code_block(
            ParsedCatNumberedCode { code: code.to_string(), first_number: 1, line_count },
            self.zepi_read_language(tool_call, cx),
            markdown_style,
            copy_id,
            true,
            cx,
        ))
    }

    fn render_image_output(
        &self,
        entry_ix: usize,
        image: Arc<gpui::Image>,
        location: Option<ToolCallLocation>,
        card_layout: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        v_flex()
            .debug_selector(|| "agent-output-image".into())
            .gap_2()
            .map(|this| {
                if card_layout {
                    this
                } else {
                    this.ml(rems(0.4))
                        .px_3p5()
                        .border_l_1()
                        .border_color(self.tool_card_border_color(cx))
                }
            })
            .when_some(location, |this, _loc| {
                this.child(
                    h_flex().w_full().justify_end().child(
                        Button::new(("go-to-file", entry_ix), "Go to File")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_tool_call_location(entry_ix, 0, window, cx);
                            })),
                    ),
                )
            })
            .child(
                {
                    let (w, h) = zepi_image_size(&image).unwrap_or((640.0, 360.0));
                    let scale = (640.0 / w).min(1.0);
                    img(image)
                        .w(px(w * scale))
                        .h(px(h * scale))
                        .with_fallback(|| {
                            div()
                                .p_2()
                                .child(Label::new("Image no longer available (temporary file was removed)").size(LabelSize::Small).color(Color::Muted))
                                .into_any_element()
                        })
                },
            )
            .into_any_element()
    }

    fn render_subagent_tool_call(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        tool_call: &ToolCall,
        subagent_session_id: Option<acp_v2::SessionId>,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let subagent_thread_view = subagent_session_id.and_then(|session_id| {
            self.server_view
                .upgrade()
                .and_then(|server_view| server_view.read(cx).as_connected())
                .and_then(|connected| connected.threads.get(&session_id))
        });

        let state = SubagentCardState::for_subagent_tool_call(
            tool_call,
            subagent_thread_view.map(|view| view.read(cx).thread.read(cx)),
            cx,
        );
        let content = self.render_subagent_card(
            active_session_id,
            entry_ix,
            &state,
            subagent_thread_view,
            focus_handle,
            window,
            cx,
        );

        v_flex().mx_5().my_1p5().gap_3().child(content)
    }

    fn render_subagent_card(
        &self,
        active_session_id: &acp_v2::SessionId,
        entry_ix: usize,
        state: &SubagentCardState,
        thread_view: Option<&Entity<ThreadView>>,
        focus_handle: &FocusHandle,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let thread = thread_view
            .as_ref()
            .map(|view| view.read(cx).thread.clone());
        let subagent_session_id = thread
            .as_ref()
            .map(|thread| thread.read(cx).session_id().clone());
        let action_log = thread.as_ref().map(|thread| thread.read(cx).action_log());
        let changed_buffers = action_log
            .map(|log| log.read(cx).changed_buffers(cx).collect::<Vec<_>>())
            .unwrap_or_default();

        let files_changed = changed_buffers.len();
        let diff_stats = DiffStats::all_files(changed_buffers, cx);

        let is_failed_or_canceled = state.status.is_failed_or_canceled();

        let model_name = thread_view
            .and_then(|view| view.read(cx).as_native_thread(cx))
            .and_then(|thread| {
                let thread = thread.read(cx);
                let model = thread.model()?;
                Some(model.name().0)
            });
        let detail = state.detail.clone().or(model_name);
        // A running card names the step it is on; its transcript is one click away.
        let activity = thread_view
            .filter(|_| state.status == SubagentStatus::Running)
            .and_then(|view| {
                let view = view.read(cx);
                let entries = view.thread.read(cx).entries().len();
                view.zepi_activity(entries.checked_sub(1)?, cx)
                    .map(|(_, _, steps, preview)| {
                        let steps = if steps == 1 { "step".to_string() } else { format!("{steps} steps") };
                        if preview.is_empty() {
                            format!("Working · {steps}")
                        } else {
                            format!("Working · {steps} · {preview}")
                        }
                    })
            });
        // The state slot never collapses: a live step while running, the outcome afterwards.
        let status_text = if state.status == SubagentStatus::Running {
            activity.map(SharedString::from).or_else(|| state.status_text.clone())
        } else {
            state.status_text.clone()
        };
        let has_status_text = status_text.is_some();
        let thread_title = thread
            .as_ref()
            .and_then(|t| t.read(cx).title())
            .filter(|t| !t.is_empty());

        let has_title = thread_title.is_some() || state.label.is_some();
        let has_no_title_or_canceled = !has_title || is_failed_or_canceled;

        let title = state.title(thread_title);

        let status_icon = format!("status-icon-{}", entry_ix);
        let palette = crate::zepi_theme::palette(cx).unwrap_or_default();
        let diff_stat_id = format!("subagent-diff-{}", entry_ix);

        let icon =
            h_flex().w_4().justify_center().child(match state.status {
                SubagentStatus::Running => SpinnerLabel::new()
                    .size(LabelSize::Small)
                    .into_any_element(),
                SubagentStatus::Canceled => {
                    div()
                        .id(status_icon)
                        .child(Icon::new(IconName::Circle).size(IconSize::Small).color(
                            Color::Custom(cx.theme().colors().icon_disabled.opacity(0.5)),
                        ))
                        .tooltip(Tooltip::text("Subagent Cancelled"))
                        .into_any_element()
                }
                SubagentStatus::Failed => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::Close)
                            .size(IconSize::Small)
                            .color(palette.error.map(Color::Custom).unwrap_or(Color::Error)),
                    )
                    .tooltip(Tooltip::text("Subagent Failed"))
                    .into_any_element(),
                SubagentStatus::Completed => Icon::new(IconName::Check)
                    .size(IconSize::Small)
                    .color(palette.success.map(Color::Custom).unwrap_or(Color::Success))
                    .into_any_element(),
                SubagentStatus::Idle => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::Circle)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text("Subagent idle; outcome unknown"))
                    .into_any_element(),
                SubagentStatus::Unknown => div()
                    .id(status_icon)
                    .child(
                        Icon::new(IconName::CircleHelp)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .tooltip(Tooltip::text("Subagent Status Unknown"))
                    .into_any_element(),
            });

        let tooltip_description: SharedString = state
            .task
            .clone()
            .unwrap_or_else(|| "Open this agent in its own view.".into());
        let description = thread.as_ref().and_then(|thread| {
            let thread = thread.read(cx);
            if thread.connection().description_format()
                != acp_thread::AgentDescriptionFormat::Markdown
            {
                return None;
            }
            thread
                .subagent_association()?
                .description
                .as_ref()
                .filter(|description| !description.is_empty())
        });

        let error_message = state.error.clone();

        v_flex()
            .w_full()
            .rounded_md()
            .border_1()
            .when(has_no_title_or_canceled, |this| this.border_dashed())
            .border_color(self.tool_card_border_color(cx))
            .overflow_hidden()
            .child(
                h_flex()
                    .min_h_8()
                    .when(detail.is_some(), |this| this.min_h_12())
                    .when(has_status_text, |this| this.min_h_16())
                    .items_start()
                    .p_1()
                    .w_full()
                    .justify_between()
                    .when(!has_no_title_or_canceled, |this| {
                        let status = match state.status {
                            SubagentStatus::Completed => ToolCallStatus::Completed,
                            SubagentStatus::Failed => ToolCallStatus::Failed,
                            SubagentStatus::Canceled => ToolCallStatus::Canceled,
                            _ => ToolCallStatus::Pending,
                        };
                        this.bg(self.tool_card_header_bg(status, cx))
                    })
                    .child(
                        h_flex()
                            .id(format!("subagent-title-{}", entry_ix))
                            .px_1()
                            .min_w_0()
                            .w_full()
                            .items_start()
                            .gap_2()
                            .justify_between()
                            .rounded_sm()
                            .overflow_hidden()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .gap_1p5()
                                    .justify_between()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(
                                                h_flex()
                                                    .min_w_0()
                                                    .gap_1p5()
                                                    .child(icon)
                                                    .child(
                                                        Label::new(title.to_string())
                                                            .size(LabelSize::Custom(self.tool_name_font_size()))
                                                            .truncate(),
                                                    ),
                                            )
                                            .when_some(detail, |this, detail| {
                                                this.child(
                                                    Label::new(detail)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                )
                                            })
                                            .when_some(status_text, |this, status_text| {
                                                this.child(
                                                    Label::new(status_text)
                                                        .size(LabelSize::Small)
                                                        .color(Color::Muted)
                                                        .truncate(),
                                                )
                                            }),
                                    )
                                    .when(files_changed > 0, |this| {
                                        this.child(
                                            h_flex()
                                                .flex_none()
                                                .gap_1p5()
                                                .child(
                                                    Label::new(format!(
                                                        "— {} {} changed",
                                                        files_changed,
                                                        if files_changed == 1 {
                                                            "file"
                                                        } else {
                                                            "files"
                                                        }
                                                    ))
                                                    .size(LabelSize::Custom(
                                                        self.tool_name_font_size(),
                                                    ))
                                                    .color(Color::Muted),
                                                )
                                                .child(
                                                    DiffStat::new(
                                                        diff_stat_id.clone(),
                                                        diff_stats.lines_added as usize,
                                                        diff_stats.lines_removed as usize,
                                                    )
                                                    .label_size(LabelSize::Custom(
                                                        self.tool_name_font_size(),
                                                    )),
                                                ),
                                        )
                                    }),
                            )
                            .when(!has_no_title_or_canceled, |this| {
                                this.tooltip(move |_, cx| {
                                    Tooltip::with_meta(
                                        title.to_string(),
                                        None,
                                        tooltip_description.clone(),
                                        cx,
                                    )
                                })
                            }),
                    )
                    .when_some(
                        thread_view.map(|view| {
                            let session_id = view.read(cx).thread.read(cx).session_id().clone();
                            (view.clone(), session_id, state.fullscreen_entry())
                        }),
                        |buttons, (view, session_id, entry)| {
                            buttons.child(
                                div()
                                    .debug_selector(move || {
                                        format!("subagent-fullscreen-{entry_ix}")
                                    })
                                    .child(
                                        IconButton::new(
                                            format!("subagent-open-{entry_ix}"),
                                            IconName::Maximize,
                                        )
                                        .icon_size(IconSize::Small)
                                        .icon_color(Color::Muted)
                                        .tooltip(Tooltip::text("Open Subagent"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_subagent_thread(
                                                session_id.clone(),
                                                entry,
                                                view.clone(),
                                                window,
                                                cx,
                                            );
                                        })),
                                    ),
                            )
                        },
                    )
                    .when(state.can_stop && subagent_session_id.is_some(), |buttons| {
                        buttons.child(
                            div()
                                .debug_selector(move || format!("stop-subagent-{entry_ix}"))
                                .child(
                                    IconButton::new(
                                        format!("stop-subagent-{}", entry_ix),
                                        IconName::Stop,
                                    )
                                    .icon_size(IconSize::Small)
                                    .icon_color(Color::Error)
                                    .tooltip(Tooltip::text("Stop Subagent"))
                                    .when_some(
                                        thread_view
                                            .as_ref()
                                            .map(|view| view.read(cx).thread.clone()),
                                        |this, thread| {
                                            this.on_click(cx.listener(
                                                move |this, _event, _window, cx| {
                                                    telemetry::event!("Subagent Stopped");
                                                    this.cancel_thread(&thread, cx).detach();
                                                },
                                            ))
                                        },
                                    ),
                                ),
                        )
                    }),
            )
            .when_some(description, |this, description| {
                this.child(
                    div()
                        .debug_selector(|| format!("subagent-description-{entry_ix}"))
                        .px_2()
                        .py_1()
                        .text_ui_sm(cx)
                        .text_color(cx.theme().colors().text_muted)
                        .child(markdown::MarkdownLabel(description.clone())),
                )
            })
            .when_some(thread_view, |this, thread_view| {
                // A child waiting for permission is otherwise unanswerable from its card.
                let thread = &thread_view.read(cx).thread;
                let child_session_id = thread.read(cx).session_id();
                let pending = self
                    .conversation
                    .read(cx)
                    .pending_tool_call(child_session_id, cx);
                if state.status == SubagentStatus::Running
                    && let Some((_, tool_call_id, _)) = pending
                    && let Some((call_ix, tool_call)) = thread.read(cx).tool_call(&tool_call_id)
                {
                    this.child(Divider::horizontal().color(DividerColor::Border))
                        .child(thread_view.read(cx).render_any_tool_call(
                            active_session_id,
                            call_ix,
                            tool_call,
                            focus_handle,
                            ToolCallLayout::Embedded,
                            window,
                            cx,
                        ))
                } else {
                    this
                }
            })
            .when_some(error_message, |this, message| {
                this.child(
                    div().px_3().py_2().child(
                        Callout::new()
                            .severity(Severity::Error)
                            .icon(IconName::XCircle)
                            .title(message),
                    ),
                )
            })
            .into_any_element()
    }

    /// Opens the subagent's own thread at the point this card covers.
    fn open_subagent_thread(
        &mut self,
        session_id: acp_v2::SessionId,
        entry_ix: Option<usize>,
        view: Entity<ThreadView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        telemetry::event!("Subagent Maximized");
        self.server_view
            .update(cx, |this, cx| this.navigate_to_thread(session_id, window, cx))
            .ok();
        if let Some(entry_ix) = entry_ix {
            view.update(cx, |view, cx| view.scroll_to_entry(entry_ix, cx));
        }
    }

    fn tool_card_header_bg(&self, status: ToolCallStatus, cx: &Context<Self>) -> Hsla {
        if let Some(p) = crate::zepi_theme::palette(cx) {
            let bg = match status {
                ToolCallStatus::Completed => p.tool_success_bg,
                ToolCallStatus::Failed | ToolCallStatus::Rejected => p.tool_error_bg,
                ToolCallStatus::Canceled => p.card_bg,
                _ => p.tool_pending_bg,
            };
            if let Some(color) = bg.or(p.tool_pending_bg) {
                return color;
            }
        }
        cx.theme()
            .colors()
            .element_background
            .blend(cx.theme().colors().editor_foreground.opacity(0.025))
    }

    fn tool_card_border_color(&self, cx: &Context<Self>) -> Hsla {
        crate::zepi_theme::palette(cx)
            .and_then(|p| p.border_muted.or(p.border))
            .map(|c| c.opacity(0.6))
            .unwrap_or_else(|| cx.theme().colors().border.opacity(0.8))
    }

    fn tool_name_font_size(&self) -> Rems {
        rems_from_px(13_f32)
    }

    fn provider_by_name(name: &SharedString, cx: &App) -> Option<Arc<dyn LanguageModelProvider>> {
        LanguageModelRegistry::read_global(cx)
            .providers()
            .into_iter()
            .find(|provider| provider.name().0 == *name)
    }

    pub(crate) fn render_thread_error(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let callout = match self.thread_error.as_ref()? {
            ThreadError::Other {
                message,
                acp_error_code,
            } => {
                let protocol_version = acp_error_code
                    .as_ref()
                    .and_then(|_| self.thread.read(cx).connection().protocol_version());
                self.render_any_thread_error(message.clone(), protocol_version, window, cx)
            }
            ThreadError::Refusal => self.render_refusal_error(cx),
            ThreadError::DataRetentionConsentRequired => {
                self.render_data_retention_consent_error(cx)
            }
            ThreadError::AuthenticationRequired(error) => {
                self.render_authentication_required_error(error.clone(), cx)
            }
            ThreadError::ZedPaymentRequired => self.render_zed_payment_required_error(cx),
            ThreadError::RateLimitExceeded { provider } => self.render_error_callout(
                "Rate Limit Reached",
                format!(
                    "{provider}'s rate limit was reached. Zed will retry automatically. \
                    You can also wait a moment and try again."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::ServerOverloaded { provider } => self.render_error_callout(
                "Provider Unavailable",
                format!(
                    "{provider}'s servers are temporarily unavailable. Zed will retry \
                    automatically. If the problem persists, check the provider's status page."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::PromptTooLarge => self.render_prompt_too_large_error(cx),
            ThreadError::NoCredentials { provider } => {
                let message = Self::provider_by_name(provider, cx)
                    .map(|provider| provider.missing_credentials_error_message())
                    .unwrap_or_else(|| {
                        format!("No credentials are configured for {provider}.").into()
                    });
                self.render_error_callout("Credentials Missing", message, false, true, cx)
            }
            ThreadError::StreamError { provider } => self.render_error_callout(
                "Connection Interrupted",
                format!(
                    "The connection to {provider}'s API was interrupted. Zed will retry \
                    automatically. If the problem persists, check your network connection."
                )
                .into(),
                true,
                true,
                cx,
            ),
            ThreadError::AuthenticationFailed { provider } => {
                let message = Self::provider_by_name(provider, cx)
                    .map(|provider| provider.authentication_error_message())
                    .unwrap_or_else(|| format!("Could not authenticate with {provider}.").into());
                self.render_error_callout("Authentication Failed", message, false, false, cx)
            }
            ThreadError::PermissionDenied { provider, message } => {
                let message: SharedString = message.clone().unwrap_or_else(|| {
                    format!("{provider} rejected the request due to insufficient permissions.")
                        .into()
                });

                self.render_error_callout("Permission Denied", message, false, false, cx)
            }
            ThreadError::ProviderRejection { message } => {
                self.render_error_callout("Request Failed", message.clone(), true, false, cx)
            }
            ThreadError::MaxOutputTokens => self.render_error_callout(
                "Output Limit Reached",
                "The model stopped because it reached its maximum output length. \
                You can ask it to continue where it left off."
                    .into(),
                false,
                false,
                cx,
            ),
            ThreadError::NoModelSelected => self
                .render_model_not_available_error(cx)
                .unwrap_or_else(|| {
                    self.render_error_callout(
                        "No Model Selected",
                        "Select a model from the model picker below to get started.".into(),
                        false,
                        false,
                        cx,
                    )
                }),
            ThreadError::ApiError { provider } => self.render_error_callout(
                "API Error",
                format!(
                    "{provider}'s API returned an unexpected error. \
                    If the problem persists, try switching models or restarting Zed."
                )
                .into(),
                true,
                true,
                cx,
            ),
        };

        Some(div().child(callout.border_position(self.callout_border_position())))
    }

    fn render_refusal_error(&self, cx: &mut Context<'_, Self>) -> Callout {
        let model_or_agent_name = self.current_model_name(cx);
        let refusal_message = format!(
            "{} refused to respond to this prompt. \
            This can happen when a model believes the prompt violates its content policy \
            or safety guidelines, so rephrasing it can sometimes address the issue.",
            model_or_agent_name
        );

        Callout::new()
            .severity(Severity::Error)
            .title("Request Refused")
            .icon(IconName::XCircle)
            .description(refusal_message.clone())
            .actions_slot(self.create_copy_button(&refusal_message))
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_authentication_required_error(
        &self,
        error: SharedString,
        cx: &mut Context<Self>,
    ) -> Callout {
        Callout::new()
            .severity(Severity::Error)
            .title("Authentication Required")
            .icon(IconName::XCircle)
            .description(error.clone())
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .child(self.authenticate_button(cx))
                    .child(self.create_copy_button(error)),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_zed_payment_required_error(&self, cx: &mut Context<Self>) -> Callout {
        const ERROR_MESSAGE: &str =
            "You reached your free usage limit. Upgrade to Zed Pro for more prompts.";
        const DELTA_PLAN_ERROR_MESSAGE: &str =
            "Your organization is on a Delta plan. Create a new organization to subscribe to Zed.";

        let is_on_delta_plan = matches!(
            self.thread
                .read(cx)
                .project()
                .read(cx)
                .user_store()
                .read(cx)
                .plan(),
            Some(cloud_api_types::Plan::DeltaTrial | cloud_api_types::Plan::DeltaPayAsYouGo)
        );
        let (message, action) = if is_on_delta_plan {
            (
                DELTA_PLAN_ERROR_MESSAGE,
                Button::new("manage_subscription", "Manage Subscription")
                    .label_size(LabelSize::Small)
                    .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.clear_thread_error(cx);
                        cx.open_url(&zed_urls::account_url(cx));
                    }))
                    .into_any_element(),
            )
        } else {
            (ERROR_MESSAGE, self.upgrade_button(cx).into_any_element())
        };

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title("Free Usage Exceeded")
            .description(message)
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .child(action)
                    .child(self.create_copy_button(message)),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_error_callout(
        &self,
        title: &'static str,
        message: SharedString,
        show_retry: bool,
        show_copy: bool,
        cx: &mut Context<Self>,
    ) -> Callout {
        let can_resume = show_retry && self.thread.read(cx).can_retry(cx);
        let show_actions = can_resume || show_copy;

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title(title)
            .description(message.clone())
            .when(show_actions, |callout| {
                callout.actions_slot(
                    h_flex()
                        .gap_0p5()
                        .when(can_resume, |this| this.child(self.retry_button(cx)))
                        .when(show_copy, |this| {
                            this.child(self.create_copy_button(message.clone()))
                        }),
                )
            })
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_model_not_available_error(&self, cx: &mut Context<Self>) -> Option<Callout> {
        let thread = self.as_native_thread(cx)?;

        let has_authenticated_provider =
            LanguageModelRegistry::read_global(cx).has_authenticated_provider(cx);

        let (title, description): (SharedString, SharedString) =
            match thread.read(cx).thread_model() {
                agent::ThreadModel::Ready(_) => return None,
                agent::ThreadModel::Unresolved(selected_model) => {
                    if let Some(provider) = LanguageModelRegistry::global(cx)
                        .read(cx)
                        .provider(&&selected_model.provider)
                    {
                        if !provider.is_authenticated(cx) {
                            (
                                format!("Failed to authenticate with {} provider", provider.name())
                                    .into(),
                                "Open the settings to configure the selected provider".into(),
                            )
                        } else {
                            (
                                format!("Model {} was not found", selected_model.model.0).into(),
                                "You may need to reconfigure authentication for this provider"
                                    .into(),
                            )
                        }
                    } else {
                        (
                            format!("Provider {} was not found", selected_model.provider).into(),
                            "Open the settings to configure providers".into(),
                        )
                    }
                }
                agent::ThreadModel::Unset => {
                    if has_authenticated_provider {
                        (
                            "No model selected".into(),
                            "Choose a different model or configure other providers to get started"
                                .into(),
                        )
                    } else {
                        (
                            "No model selected".into(),
                            "Configure a provider to get started".into(),
                        )
                    }
                }
            };

        let callout = Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title(title)
            .description(description)
            .actions_slot(
                h_flex()
                    .gap_1()
                    .child(self.open_llm_providers_settings_button(cx))
                    .when(has_authenticated_provider, |this| {
                        this.child(self.open_model_selector_button(cx))
                    }),
            )
            .dismiss_action(self.dismiss_error_button(cx));

        Some(callout)
    }

    fn open_llm_providers_settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("configure-llm-provider", "Configure Provider")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(
                    Box::new(zed_actions::OpenSettingsAt {
                        path: "llm_providers".to_string(),
                        target: None,
                    }),
                    cx,
                );
            }))
    }

    fn open_model_selector_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("open-model-selector", "Select Model")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .key_binding(KeyBinding::for_action(&ToggleModelSelector, cx))
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(ToggleModelSelector.boxed_clone(), cx);
            }))
    }

    fn render_prompt_too_large_error(&self, cx: &mut Context<Self>) -> Callout {
        const MESSAGE: &str = "This conversation is too long for the model's context window. \
            Start a new thread or remove some attached files to continue.";

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title("Context Too Large")
            .description(MESSAGE)
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .child(self.new_thread_button(cx))
                    .child(self.create_copy_button(MESSAGE)),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn retry_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("retry", "Retry")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, _, cx| {
                this.retry_generation(cx);
            }))
    }

    fn new_thread_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("new_thread", "New Thread")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener(|this, _, window, cx| {
                this.clear_thread_error(cx);
                window.dispatch_action(NewThread.boxed_clone(), cx);
            }))
    }

    fn upgrade_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("upgrade", "Upgrade")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Tinted(ui::TintColor::Accent))
            .on_click(cx.listener({
                move |this, _, _, cx| {
                    this.clear_thread_error(cx);
                    cx.open_url(&zed_urls::upgrade_to_zed_pro_url(cx));
                }
            }))
    }

    fn authenticate_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("authenticate", "Authenticate")
            .label_size(LabelSize::Small)
            .style(ButtonStyle::Filled)
            .on_click(cx.listener({
                move |this, _, window, cx| {
                    let server_view = this.server_view.clone();

                    this.clear_thread_error(cx);
                    if !this.thread.read(cx).uses_reported_activity()
                        && let Some(message) = this.in_flight_prompt(cx)
                    {
                        if !message.iter().all(acp_thread::content::can_convert_to_v1)
                            || this.message_editor.read(cx).editor().read(cx).read_only(cx)
                        {
                            this.handle_thread_error(
                                anyhow!(
                                    "This saved submission cannot be restored into the composer. The original submission and draft have been kept."
                                ),
                                cx,
                            );
                            return;
                        }
                        if let Some(submission_id) = this.current_submission
                            && this.thread.read(cx).submission(submission_id).is_some_and(
                                |record| {
                                    matches!(
                                        record.state,
                                        SubmissionState::Completed
                                            | SubmissionState::Failed(_)
                                            | SubmissionState::Cancelled
                                    )
                                },
                            )
                        {
                            this.thread.update(cx, |thread, cx| {
                                thread.forget_submission(submission_id, cx);
                            });
                            this.current_submission = None;
                        }
                        this.message_editor.update(cx, |editor, cx| {
                            editor.set_message(message.to_vec(), window, cx);
                        });
                    }
                    let connection = this.thread.read(cx).connection().clone();
                    window.defer(cx, |window, cx| {
                        ConversationView::handle_auth_required(
                            server_view,
                            AuthRequired::new(),
                            connection,
                            None,
                            window,
                            cx,
                        );
                    })
                }
            }))
            .map(|button| {
                div()
                    .debug_selector(|| "authenticate-submission".into())
                    .child(button)
            })
    }

    fn current_model_name(&self, cx: &App) -> SharedString {
        // For native agent (Zed Agent), use the specific model name (e.g., "Claude 3.5 Sonnet")
        // For ACP agents, use the agent name (e.g., "Claude Agent", "Gemini CLI")
        // This provides better clarity about what refused the request
        if self.as_native_connection(cx).is_some() {
            self.model_selector
                .clone()
                .and_then(|selector| selector.read(cx).active_model(cx))
                .map(|model| model.name.clone())
                .unwrap_or_else(|| SharedString::from("The model"))
        } else {
            self.agent_display_name.clone()
        }
    }

    fn render_any_thread_error(
        &mut self,
        error: SharedString,
        protocol_version: Option<ProtocolVersion>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Callout {
        let can_resume = self.thread.read(cx).can_retry(cx);

        let markdown = if let Some(markdown) = &self.thread_error_markdown {
            markdown.clone()
        } else {
            let markdown = agent_error_markdown(error.clone(), protocol_version, cx);
            self.thread_error_markdown = Some(markdown.clone());
            markdown
        };

        let markdown_style =
            crate::zepi_theme::style_markdown_muted(MarkdownStyle::themed(MarkdownFont::Agent, window, cx).with_muted_text(cx), cx);
        let description = self
            .render_markdown(markdown, markdown_style, cx)
            .into_any_element();

        Callout::new()
            .severity(Severity::Error)
            .icon(IconName::XCircle)
            .title("An Error Happened")
            .description_slot(description)
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .when(can_resume, |this| {
                        this.child(
                            IconButton::new("retry", IconName::RotateCw)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Retry Generation"))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.retry_generation(cx);
                                })),
                        )
                    })
                    .child(self.create_copy_button(error.to_string())),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn render_markdown(
        &self,
        markdown: Entity<Markdown>,
        style: MarkdownStyle,
        cx: &App,
    ) -> MarkdownElement {
        let list_state = self.list_state.clone();
        render_agent_markdown(
            markdown,
            style,
            &self.workspace,
            &self.code_span_resolver,
            cx,
        )
        // Zooming a diagram grows/shrinks its block; pause tail-following so the
        // viewport stays put instead of snapping back to the bottom. The list
        // resumes following on its own once the content returns to the bottom.
        .on_mermaid_zoom(move |_window, _cx| {
            list_state.pause_following_tail();
        })
    }

    fn create_copy_button(&self, message: impl Into<String>) -> impl IntoElement {
        let message = message.into();

        CopyButton::new("copy-error-message", message).tooltip_label("Copy Error Message")
    }

    fn dismiss_error_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        IconButton::new("dismiss", IconName::Close)
            .icon_size(IconSize::Small)
            .tooltip(Tooltip::text("Dismiss"))
            .on_click(cx.listener({
                move |this, _, _, cx| {
                    this.clear_thread_error(cx);
                }
            }))
    }

    fn render_resume_notice(_cx: &Context<Self>) -> AnyElement {
        let description = "This agent does not support viewing previous messages. However, your session will still continue from where you last left off.";

        Callout::new()
            .border_position(CalloutBorderPosition::Bottom)
            .severity(Severity::Info)
            .icon(IconName::Info)
            .title("Resumed Session")
            .description(description)
            .into_any_element()
    }

    fn render_codex_windows_warning(&self, cx: &mut Context<Self>) -> Callout {
        Callout::new()
            .border_position(self.callout_border_position())
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title("Codex on Windows")
            .description("For best performance, run Codex in Windows Subsystem for Linux (WSL2)")
            .actions_slot(
                Button::new("open-wsl-modal", "Open in WSL").on_click(cx.listener({
                    move |_, _, _window, cx| {
                        #[cfg(windows)]
                        _window.dispatch_action(
                            zed_actions::wsl_actions::OpenWsl::default().boxed_clone(),
                            cx,
                        );
                        cx.notify();
                    }
                })),
            )
            .dismiss_action(
                IconButton::new("dismiss", IconName::Close)
                    .icon_size(IconSize::Small)
                    .icon_color(Color::Muted)
                    .tooltip(Tooltip::text("Dismiss Warning"))
                    .on_click(cx.listener({
                        move |this, _, _, cx| {
                            this.show_codex_windows_warning = false;
                            cx.notify();
                        }
                    })),
            )
    }

    fn render_zepi_task_state(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.agent_id.as_ref() != "zepi-pi" { return None; }
        let thread = self.thread.read(cx);
        let status = thread.zepi_turn().status;
        let count = thread.pending_review_count(cx);
        // Live progress is already visible in the turn above; keep only the states
        // the turn cannot show: prompts, stops and bad outcomes.
        let palette = crate::zepi_theme::palette(cx).unwrap_or_default();
        let warning = palette.warning.map(Color::Custom).unwrap_or(Color::Warning);
        let label = if thread.is_cancelling() {
            Some(("Stopping · waiting for the current operation", Color::Muted))
        } else if thread.is_waiting_for_confirmation() {
            Some(("Waiting for input", Color::Muted))
        } else {
            match status {
                acp_thread::ZepiTurnStatus::Failed => Some(("Run failed", palette.error.map(Color::Custom).unwrap_or(Color::Error))),
                acp_thread::ZepiTurnStatus::Interrupted => Some(("Outcome unknown", warning)),
                acp_thread::ZepiTurnStatus::Cancelled => Some(("Cancelled", Color::Muted)),
                _ => None,
            }
        };
        if label.is_none() && count == 0 {
            return None;
        }
        let mut row = h_flex().gap_2().px_4().py_1().flex_wrap();
        if let Some((text, color)) = label {
            row = row.child(Label::new(text).size(LabelSize::Small).color(color));
        }
        if count > 0 {
            row = row.child(Label::new(format!("Awaiting review · {count} {}", if count == 1 {"file"} else {"files"})).size(LabelSize::Small).color(warning));
        }
        if status == acp_thread::ZepiTurnStatus::Interrupted {
            row = row.child(Label::new("Check history and changes before sending again.").size(LabelSize::Small).color(Color::Muted));
        }
        Some(row.into_any_element())
    }

    fn render_verification(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let conversation = self.conversation.read(cx);
        let root = self.thread.read(cx).parent_session_id().is_none();
        let threads = conversation.threads.values().filter(|thread| root || **thread == self.thread)
            .map(|thread| thread.read(cx));
        let rows = crate::zepi_verification::rows(threads);
        if rows.is_empty() { return None; }
        let total = rows.len();
        let mut content = v_flex().gap_1().px_4().py_2().border_t_1().border_color(cx.theme().colors().border_variant)
            .child(h_flex().gap_2().child(Button::new("verification-toggle", format!("Verification · {total} {}", if total == 1 {"run"} else {"runs"}))
                .label_size(LabelSize::Small).start_icon(Icon::new(if self.zepi_verification.expanded {IconName::ChevronDown} else {IconName::ChevronRight}))
                .on_click(cx.listener(|this, _, _, cx| {this.zepi_verification.expanded = !this.zepi_verification.expanded; cx.notify();}))));
        let mut results = v_flex().id("verification-results").max_h(px(220.)).overflow_y_scroll().gap_1();
        for (index, row) in rows.into_iter().take(if self.zepi_verification.expanded {total} else {1}).enumerate() {
            let current = self.zepi_verification.freshness(&row.evidence);
            let session_id = row.session_id; let tool_id = row.tool_call_id;
            results = results.child(v_flex().gap_0p5()
                .child(h_flex().gap_2().flex_wrap()
                    .child(Label::new(row.status).size(LabelSize::Small))
                    .child(Label::new(current).size(LabelSize::Small).color(if current == "Inputs changed" {Color::Warning} else {Color::Muted}))
                    .child(Button::new(("verification-output", index), "View Result").label_size(LabelSize::Small)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.thread.read(cx).session_id() == &session_id {
                                this.zepi_reveal_verification(&tool_id, cx);
                            } else if let Some(server) = this.server_view.upgrade() {
                                server.update(cx, |server, cx| {
                                    server.navigate_to_thread(session_id.clone(), window, cx);
                                    if let Some(view) = server.thread_view(&session_id) {
                                        view.update(cx, |view, cx| view.zepi_reveal_verification(&tool_id, cx));
                                    }
                                });
                            }
                        }))))
                .when(self.zepi_verification.expanded, |this| this.child(Label::new(format!("{} · {} · {}", row.source, row.evidence.captured_at, row.evidence.run_id)).size(LabelSize::XSmall).color(Color::Muted))));
        }
        content = content.child(results);
        if self.zepi_verification.expanded {
            content = content.child(Label::new("Results cover captured inputs only. Checks and browser observations do not establish full acceptance. Re-run verification after edits; preview status rechecks available inputs.").size(LabelSize::XSmall).color(Color::Muted));
        }
        Some(content.into_any_element())
    }

    fn zepi_reveal_verification(&mut self, tool_id: &acp_v2::ToolCallId, cx: &mut Context<Self>) {
        if let Some((entry_ix, _)) = self.thread.read(cx).tool_call(tool_id) {
            self.entry_view_state.update(cx, |state, _| state.expand_tool_call(tool_id.clone()));
            self.list_state.scroll_to(ListOffset {item_ix: entry_ix, offset_in_item: px(0.)});
            cx.notify();
        }
    }

    fn render_session_notices(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notices = self.thread.read(cx).notices();
        if notices.is_empty() {
            return None;
        }

        Some(
            crate::ui::session_notice_list("session-notices")
                .debug_selector(|| "session-notices".into())
                .children(notices.iter().map(|(notice_id, notice)| {
                    let notice_id = *notice_id;
                    let thread = self.thread.clone();
                    let focus_handle = self.activation_focus_handle(cx);
                    crate::ui::SessionNotice::new(
                        ("session-notice", notice_id),
                        notice,
                        move |event, window, cx| {
                            thread.update(cx, |thread, cx| {
                                thread.dismiss_notice(notice_id, cx);
                            });
                            if event.is_keyboard() {
                                focus_handle.focus(window, cx);
                            }
                        },
                    )
                }))
                .into_any_element(),
        )
    }

    fn render_skill_loading_issues(&self, cx: &mut Context<Self>) -> Vec<Callout> {
        let border_position = self.callout_border_position();

        let description_warnings = self
            .skill_loading_issues
            .iter()
            .filter(|issue| issue.kind == SkillLoadingIssueKind::DescriptionTooLong)
            .cloned()
            .collect::<Vec<_>>();

        let long_description_warning =
            self.render_skill_description_warnings(description_warnings, cx);

        let other_warnings = self
            .skill_loading_issues
            .iter()
            .filter(|issue| issue.kind != SkillLoadingIssueKind::DescriptionTooLong)
            .enumerate()
            .map(|(index, issue)| {
                let abs_path = issue.path.clone();
                let workspace = self.workspace.clone();
                let path_label = issue.path.display().to_string();
                let target = issue.clone();

                let title = match issue.kind {
                    SkillLoadingIssueKind::LoadFailed => "Skill Failed to Load",
                    SkillLoadingIssueKind::DescriptionTooLong => unreachable!(),
                    SkillLoadingIssueKind::CatalogBudgetExceeded => {
                        "Skill Omitted from Model Catalog"
                    }
                };

                Callout::new()
                    .icon(IconName::Warning)
                    .severity(Severity::Warning)
                    .title(title)
                    .description(format!("{}\n{path_label}", issue.message))
                    .actions_slot(
                        Button::new(("open-skill-file", index), "Open Skill")
                            .style(ButtonStyle::Outlined)
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let abs_path = abs_path.clone();
                                workspace
                                    .update(cx, |workspace, cx| {
                                        workspace
                                            .open_abs_path(
                                                abs_path,
                                                workspace::OpenOptions::default(),
                                                window,
                                                cx,
                                            )
                                            .detach_and_log_err(cx);
                                    })
                                    .ok();
                            })),
                    )
                    .dismiss_action(
                        IconButton::new(("dismiss-skill-issue", index), IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Dismiss"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.skill_loading_issues.retain(|issue| *issue != target);
                                this.dismissed_skill_loading_issues.insert(target.clone());
                                cx.notify();
                            })),
                    )
            })
            .collect::<Vec<_>>();

        long_description_warning
            .into_iter()
            .chain(other_warnings)
            .map(|callout| callout.border_position(border_position))
            .collect()
    }

    fn render_skill_description_warnings(
        &self,
        description_warnings: Vec<SkillLoadingIssue>,
        cx: &mut Context<Self>,
    ) -> Option<Callout> {
        if description_warnings.is_empty() {
            return None;
        }

        let warning_count = description_warnings.len();
        let title = if warning_count == 1 {
            "1 Skill Loaded with a Long Description".to_string()
        } else {
            format!("{warning_count} Skills Loaded with Long Descriptions")
        };

        let rows = description_warnings
            .iter()
            .enumerate()
            .map(|(index, issue)| {
                let abs_path = issue.path.clone();
                let workspace = self.workspace.clone();
                let full_path = issue.path.display().to_string();
                let file_label = skill_issue_file_label(&issue.path);

                ButtonLike::new(("skill-description-warning-file", index))
                    .full_width()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Dash)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(Label::new(file_label).size(LabelSize::Small)),
                    )
                    .tooltip(move |_, cx| {
                        Tooltip::with_meta("Open Skill", None, full_path.clone(), cx)
                    })
                    .on_click(cx.listener(move |_, _, window, cx| {
                        let abs_path = abs_path.clone();
                        workspace
                            .update(cx, |workspace, cx| {
                                workspace
                                    .open_abs_path(
                                        abs_path,
                                        workspace::OpenOptions::default(),
                                        window,
                                        cx,
                                    )
                                    .detach_and_log_err(cx);
                            })
                            .ok();
                    }))
                    .into_any_element()
            })
            .collect::<Vec<_>>();

        let callout = Callout::new()
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title(title)
            .description_slot(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new(format!(
                            "Ensure skill descriptions are at most {MAX_SKILL_DESCRIPTION_LEN} characters; longer ones may consume more model-context tokens."
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .children(rows),
            );

        let targets = description_warnings;

        Some(
            callout.dismiss_action(
                IconButton::new("dismiss-skill-description-warnings", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Dismiss"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.skill_loading_issues
                            .retain(|issue| !targets.contains(issue));
                        for target in &targets {
                            this.dismissed_skill_loading_issues.insert(target.clone());
                        }
                        cx.notify();
                    })),
            ),
        )
    }

    fn render_external_source_prompt_warning(&self, cx: &mut Context<Self>) -> Callout {
        Callout::new()
            .border_position(self.callout_border_position())
            .icon(IconName::Warning)
            .severity(Severity::Warning)
            .title("Review Before Sending")
            .description(if self.external_source_prompt_needs_review {
                "This prompt was pre-filled by an external link. Scroll to the end and read it carefully before you submit it to the model."
            } else {
                "This prompt was pre-filled by an external link. Read it carefully before you submit it to the model."
            })
            .dismiss_action(
                IconButton::new("dismiss-external-source-prompt-warning", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Dismiss Warning"))
                    .on_click(cx.listener({
                        move |this, _, _, cx| {
                            this.show_external_source_prompt_warning = false;
                            cx.notify();
                        }
                    })),
            )
    }

    fn render_multi_root_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        if self.multi_root_callout_dismissed {
            return None;
        }

        if self.as_native_connection(cx).is_some() {
            return None;
        }

        if self
            .thread
            .read(cx)
            .connection()
            .supports_session_additional_directories()
        {
            return None;
        }

        let project = self.project.upgrade()?;
        let worktree_count = project.read(cx).visible_worktrees(cx).count();
        if worktree_count <= 1 {
            return None;
        }

        let work_dirs = self.thread.read(cx).work_dirs()?;
        let active_dir = work_dirs
            .ordered_paths()
            .next()
            .and_then(|p| p.file_name())
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "one folder".to_string());

        Some(
            Callout::new()
                .severity(Severity::Warning)
                .icon(IconName::Warning)
                .title("This agent doesn't currently support multi-root workspaces")
                .description(format!(
                    "It currently only operates by default on \"{}\".",
                    active_dir
                ))
                .border_position(self.callout_border_position())
                .dismiss_action(
                    IconButton::new("dismiss-multi-root-callout", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Dismiss"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.multi_root_callout_dismissed = true;
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_new_version_callout(&self, version: &SharedString, cx: &mut Context<Self>) -> Div {
        let server_view = self.server_view.clone();
        let has_version = !version.is_empty();
        let title = if has_version {
            "New Version Available"
        } else {
            "Agent Update Available"
        };
        let button_label = if has_version {
            format!("Update to v{}", version)
        } else {
            "Reconnect".to_string()
        };

        v_flex().w_full().justify_end().child(
            h_flex()
                .p_2()
                .pr_3()
                .w_full()
                .gap_1p5()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .bg(cx.theme().colors().element_background)
                .child(
                    h_flex()
                        .flex_1()
                        .gap_1p5()
                        .child(
                            Icon::new(IconName::Download)
                                .color(Color::Accent)
                                .size(IconSize::Small),
                        )
                        .child(Label::new(title).size(LabelSize::Small)),
                )
                .child(
                    Button::new("update-button", button_label)
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Tinted(TintColor::Accent))
                        .on_click(move |_, window, cx| {
                            server_view
                                .update(cx, |view, cx| view.reset(window, cx))
                                .ok();
                        }),
                ),
        )
    }

    fn render_token_limit_callout(&self, cx: &mut Context<Self>) -> Option<Callout> {
        if self.token_limit_callout_dismissed || self.as_native_thread(cx).is_none() {
            return None;
        }

        let token_usage = self.thread.read(cx).token_usage()?;

        // When auto-compaction is available (the model's context window is large
        // enough), the thread is compacted automatically before it reaches the
        // limit, so there's no need to warn the user. Models with a context
        // window that's too small can't be auto-compacted, so we fall back to
        // the normal warning.
        if token_usage.max_tokens >= agent::MIN_COMPACTION_CONTEXT_WINDOW {
            return None;
        }

        let ratio = token_usage.ratio();

        let (severity, icon, title) = match ratio {
            acp_thread::TokenUsageRatio::Normal => return None,
            acp_thread::TokenUsageRatio::Warning => (
                Severity::Warning,
                IconName::Warning,
                "Thread reaching the token limit soon",
            ),
            acp_thread::TokenUsageRatio::Exceeded => (
                Severity::Error,
                IconName::XCircle,
                "Thread reached the token limit",
            ),
        };

        let description = "To continue, run /compact or start a new thread and @-mention this one";

        Some(
            Callout::new()
                .border_position(self.callout_border_position())
                .severity(severity)
                .icon(icon)
                .title(title)
                .description(description)
                .actions_slot(
                    h_flex().gap_0p5().child(
                        Button::new("start-new-thread", "Start New Thread")
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let session_id = this.thread.read(cx).session_id().clone();
                                window.dispatch_action(
                                    crate::NewNativeAgentThreadFromSummary {
                                        from_session_id: session_id,
                                    }
                                    .boxed_clone(),
                                    cx,
                                );
                            })),
                    ),
                )
                .dismiss_action(self.dismiss_error_button(cx)),
        )
    }

    /// Returns the model to offer as a downgrade target when the current model
    /// requires data retention consent (e.g. Opus 4.8 for Fable).
    fn data_retention_fallback_model(&self, cx: &App) -> Option<LanguageModel> {
        let thread = self.as_native_thread(cx)?;
        let model = thread.read(cx).model()?.clone();
        let fallback_id = model.refusal_fallback_model_id()?;
        LanguageModelRegistry::read_global(cx)
            .available_models(cx)
            .find(|fallback| {
                fallback.provider_id() == model.provider_id()
                    && fallback.id().0.as_ref() == fallback_id
            })
    }

    fn render_data_retention_consent_error(&self, cx: &mut Context<Self>) -> Callout {
        let fallback_model = self.data_retention_fallback_model(cx);

        Callout::new()
            .severity(Severity::Warning)
            .icon(IconName::Warning)
            .title(format!(
                "Note: {} cannot be offered with Zero Data Retention.",
                self.current_model_name(cx)
            ))
            .description_slot(
                h_flex()
                    .gap_1()
                    .child(
                        Label::new("Anthropic will retain inference logs.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("data-retention-learn-more", "Learn More")
                            .label_size(LabelSize::Small)
                            .on_click(|_, _, cx| {
                                cx.open_url(DATA_RETENTION_LEARN_MORE_URL);
                            }),
                    ),
            )
            .actions_slot(
                h_flex()
                    .gap_0p5()
                    .when_some(fallback_model, |this, fallback| {
                        this.child(
                            Button::new(
                                "switch-data-retention-fallback",
                                format!("Switch to {}", fallback.name().0),
                            )
                            .label_size(LabelSize::Small)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.switch_to_data_retention_fallback_and_resend(cx);
                            })),
                        )
                    })
                    .child(
                        Button::new("accept-data-retention", "Accept")
                            .label_size(LabelSize::Small)
                            .style(ButtonStyle::Tinted(TintColor::Warning))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.accept_data_retention_and_resend(cx);
                            })),
                    ),
            )
            .dismiss_action(self.dismiss_error_button(cx))
    }

    fn accept_data_retention_and_resend(&mut self, cx: &mut Context<Self>) {
        let fs = self.thread.read(cx).project().read(cx).fs().clone();
        // Resume the failed turn only once the in-memory settings reflect
        // consent, otherwise the resent request would be rejected again.
        let completion = update_settings_file_with_completion(fs, cx, |settings, _| {
            settings
                .telemetry
                .get_or_insert_default()
                .anthropic_retention = Some(true);
        });
        cx.spawn(async move |this, cx| {
            completion.await??;
            this.update(cx, |this, cx| this.retry_generation(cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn switch_to_data_retention_fallback_and_resend(&mut self, cx: &mut Context<Self>) {
        let Some(fallback) = self.data_retention_fallback_model(cx) else {
            return;
        };
        let model_id = acp_thread::AgentModelId::new(format!(
            "{}/{}",
            fallback.provider_id().0,
            fallback.id().0
        ));
        let session_id = self.thread.read(cx).session_id().clone();
        let Some(selector) = self
            .thread
            .read(cx)
            .connection()
            .model_selector(&session_id)
        else {
            return;
        };
        let select = selector.select_model(model_id, cx);
        cx.spawn(async move |this, cx| {
            select.await?;
            this.update(cx, |this, cx| this.retry_generation(cx))?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_permission_dropdown(
        &mut self,
        _: &crate::OpenPermissionDropdown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu_handle = self.permission_dropdown_handle.clone();
        window.defer(cx, move |window, cx| {
            menu_handle.toggle(window, cx);
        });
    }

    fn open_add_context_menu(
        &mut self,
        _action: &OpenAddContextMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu_handle = self.add_context_menu_handle.clone();
        window.defer(cx, move |window, cx| {
            menu_handle.toggle(window, cx);
        });
    }

    fn show_thinking_mode_notice(&self, message: &'static str, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            if let Some(workspace) = workspace.upgrade() {
                workspace.update(cx, |workspace, cx| {
                    struct ThinkingModeNotice;
                    workspace.show_toast(
                        workspace::Toast::new(
                            workspace::notifications::NotificationId::unique::<ThinkingModeNotice>(),
                            message,
                        ).autohide(),
                        cx,
                    );
                });
            }
        });
    }

    fn toggle_fast_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(config_options_view) = self.config_options_view.clone() {
            config_options_view.update(cx, |view, cx| view.toggle_fast_mode(window, cx));
            return;
        }

        let Some(thread) = self.as_native_thread(cx).map(|thread| thread.read(cx)) else {
            return;
        };
        let Some(model) = thread.model() else { return };
        let current_speed = thread
            .speed()
            .filter(|speed| model.supports_speed(*speed))
            .unwrap_or_default();
        let new_speed = if current_speed != Speed::Standard {
            Speed::Standard
        } else if model.supports_fast_mode() {
            Speed::Fast
        } else if model.supports_ultrafast_mode {
            Speed::Ultrafast
        } else {
            return;
        };
        if new_speed == Speed::Fast
            && !model.supports_ultrafast_mode
            && self.pending_fast_mode_confirmation(cx).is_some()
        {
            let menu_handle = self.fast_mode_menu_handle.clone();
            window.defer(cx, move |window, cx| {
                menu_handle.toggle(window, cx);
            });
            return;
        }

        self.apply_fast_mode_speed(new_speed, cx);
    }

    fn cycle_response_speed(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx).map(|thread| thread.read(cx)) else {
            return;
        };
        let Some(model) = thread.model() else { return };
        if !model.supports_fast_mode() || !model.supports_ultrafast_mode {
            return;
        }
        match thread.speed() {
            Some(Speed::Fast) => self.apply_fast_mode_speed(Speed::Ultrafast, cx),
            Some(Speed::Ultrafast) => self.apply_fast_mode_speed(Speed::Fast, cx),
            _ => {}
        }
    }

    fn apply_fast_mode_speed(&mut self, speed: Speed, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        let current = thread.read(cx);
        if current.speed() == Some(speed)
            || !current
                .model()
                .is_some_and(|model| model.supports_speed(speed))
        {
            return;
        }
        thread.update(cx, |thread, cx| {
            thread.set_speed(Some(speed), cx);
            thread.save_model_options(cx, move |model| model.speed = Some(speed));
        });
    }

    fn reset_thread_to_defaults(
        &mut self,
        _: &ResetThreadToDefaults,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.as_native_thread(cx) {
            thread.update(cx, |thread, cx| thread.reset_to_defaults(cx));
        }
    }

    fn save_thread_as_defaults(
        &mut self,
        _: &SaveThreadAsDefaults,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(thread) = self.as_native_thread(cx) {
            thread.update(cx, |thread, cx| thread.save_as_defaults(cx));
        }
    }

    pub(super) fn pick_native_agent_thinking_effort(
        &mut self,
        effort: String,
        thread_only: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };
        thread.update(cx, |thread, cx| {
            if thread_only {
                thread.mark_thread_only(cx);
            }
            thread.set_thinking_effort(Some(effort.clone()), cx);
            thread.save_model_options(cx, move |model| model.effort = Some(effort.clone()));
        });
    }

    fn cycle_native_agent_thinking_effort(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.as_native_thread(cx) else {
            return;
        };

        let (effort_levels, current_effort) = {
            let thread_ref = thread.read(cx);
            let Some(model) = thread_ref.model() else {
                return;
            };
            let thinking_enabled = thread_ref.thinking_enabled()
                || !model.supports_disabling_thinking_at_effort(
                    thread_ref.thinking_effort().map(String::as_str),
                );
            if !model.supports_thinking() || !thinking_enabled {
                return;
            }
            let effort_levels = model.supported_effort_levels();
            if effort_levels.is_empty() {
                return;
            }
            let current_effort = thread_ref.thinking_effort().cloned();
            (effort_levels, current_effort)
        };

        let current_index = current_effort.and_then(|current| {
            effort_levels
                .iter()
                .position(|level| level.value == current)
        });
        let next_index = match current_index {
            Some(index) => (index + 1) % effort_levels.len(),
            None => 0,
        };
        let next_effort = effort_levels[next_index].value.to_string();

        thread.update(cx, |thread, cx| {
            thread.set_thinking_effort(Some(next_effort.clone()), cx);
            thread.save_model_options(cx, move |model| model.effort = Some(next_effort.clone()));
        });
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep the message editor's local slash commands in sync with the
        // current availability of feedback/sharing, which can change between
        // renders (settings, connection state, feature flags).
        self.sync_local_commands(cx);

        // Prompts that fit on screen, or come to fit after a resize, never emit
        // a scroll event, so check again once this frame has laid out the
        // message editor.
        if self.external_source_prompt_needs_review {
            cx.on_next_frame(window, |this, _window, cx| {
                this.update_external_source_prompt_review(cx);
            });
        }

        let has_messages = self.has_visible_conversation(cx);
        let list_state = self.list_state.clone();
        let conversation = v_flex()
            .when(self.resumed_without_history, |this| {
                this.child(Self::render_resume_notice(cx))
            })
            .map(|this| {
                if has_messages {
                    self.refresh_chat_bookmarks(cx);
                    let minimap = self.render_chat_minimap(cx);
                    let list = self.render_entries(cx).when(minimap.is_some(), |list| {
                        list.pr(zepi_chat_navigation::MINIMAP_INSET)
                    });
                    this.flex_1()
                        .min_h_0()
                        .relative()
                        .when(workspace::zepi_mode(), |this| this.min_h(px(160.)))
                        .when_some(crate::zepi_theme::palette(cx).and_then(|p| p.page_bg), |this, bg| this.bg(bg))
                        .child(list)
                        .vertical_scrollbar_for(&list_state, window, cx)
                        .children(minimap)
                        .into_any()
                } else if std::env::var_os("ZEPI_ROOT").is_some() {
                    this.flex_1()
                        .min_h_0()
                        .justify_center()
                        .items_center()
                        .px_6()
                        .child(
                            v_flex()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Icon::new(IconName::Thread)
                                                .size(IconSize::Medium)
                                                .color(Color::Muted),
                                        )
                                        .child(
                                            Label::new("What are you working on?")
                                                .size(LabelSize::Large),
                                        ),
                                )
                                .child(
                                    Label::new(
                                        "Describe a task or add context from a file or selection.",
                                    )
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                ),
                        )
                        .into_any()
                } else {
                    this.into_any()
                }
            });

        v_flex()
            .key_context("AcpThread")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                if this.parent_session_id.is_none() {
                    this.cancel_generation(cx);
                }
            }))
            .on_action(cx.listener(
                |this, _: &super::thread_search_bar::DismissThreadSearch, window, cx| {
                    this.close_thread_search(window, cx);
                },
            ))
            // Esc can arrive as `editor::Cancel` from the query editor.
            .on_action(
                cx.listener(|this, _: &editor::actions::Cancel, window, cx| {
                    if !this.close_thread_search(window, cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_action(cx.listener(
                |this, action: &super::thread_search_bar::SelectNextThreadMatch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.select_next_match(action, window, cx));
                    }
                },
            ))
            .on_action(cx.listener(
                |this, action: &super::thread_search_bar::SelectPreviousThreadMatch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.select_prev_match(action, window, cx));
                    }
                },
            ))
            .on_action(
                cx.listener(|this, _: &search::ToggleCaseSensitive, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| {
                            bar.toggle_case_sensitive(&search::ToggleCaseSensitive, window, cx)
                        });
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &search::ToggleWholeWord, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| {
                            bar.toggle_whole_word(&search::ToggleWholeWord, window, cx)
                        });
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &search::ToggleRegex, window, cx| {
                if !this.thread_search_visible {
                    cx.propagate();
                    return;
                }
                if let Some(bar) = this.thread_search_bar.clone() {
                    bar.update(cx, |bar, cx| {
                        bar.toggle_regex(&search::ToggleRegex, window, cx)
                    });
                }
            }))
            .on_action(
                cx.listener(|this, action: &search::FocusSearch, window, cx| {
                    if !this.thread_search_visible {
                        cx.propagate();
                        return;
                    }
                    if let Some(bar) = this.thread_search_bar.clone() {
                        bar.update(cx, |bar, cx| bar.focus_search(action, window, cx));
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &workspace::GoBack, window, cx| {
                if let Some(parent_session_id) = this.thread.read(cx).parent_session_id().cloned() {
                    this.server_view
                        .update(cx, |view, cx| {
                            view.navigate_to_thread(parent_session_id, window, cx);
                        })
                        .ok();
                }
            }))
            .on_action(cx.listener(Self::keep_all))
            .on_action(cx.listener(Self::reject_all))
            .on_action(cx.listener(Self::undo_last_reject))
            .on_action(cx.listener(Self::allow_always))
            .on_action(cx.listener(Self::allow_once))
            .on_action(cx.listener(Self::reject_once))
            .on_action(cx.listener(Self::handle_authorize_tool_call))
            .on_action(cx.listener(Self::handle_select_permission_granularity))
            .on_action(cx.listener(Self::handle_toggle_command_pattern))
            .on_action(cx.listener(Self::open_permission_dropdown))
            .on_action(cx.listener(Self::open_add_context_menu))
            .on_action(cx.listener(Self::scroll_output_page_up))
            .on_action(cx.listener(Self::scroll_output_page_down))
            .on_action(cx.listener(Self::scroll_output_line_up))
            .on_action(cx.listener(Self::scroll_output_line_down))
            .on_action(cx.listener(Self::scroll_output_to_top))
            .on_action(cx.listener(Self::scroll_output_to_bottom))
            .on_action(cx.listener(Self::scroll_output_to_previous_message))
            .on_action(cx.listener(Self::scroll_output_to_next_message))
            .on_action(cx.listener(Self::toggle_search))
            .on_action(cx.listener(|this, _: &ToggleFastMode, window, cx| {
                this.toggle_fast_mode(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CycleResponseSpeed, _, cx| {
                this.cycle_response_speed(cx);
            }))
            .on_action(cx.listener(Self::reset_thread_to_defaults))
            .on_action(cx.listener(Self::save_thread_as_defaults))
            .on_action(cx.listener(|this, _: &ToggleThinkingMode, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    if this.agent_id.as_ref() == "zepi-pi" {
                        this.show_thinking_mode_notice("Wait for the agent to finish before changing thinking mode.", cx);
                    }
                    return;
                }
                if this.agent_id.as_ref() == "zepi-pi" {
                    let changed = this.config_options_view.clone().is_some_and(|view| {
                        view.update(cx, |view, cx| view.toggle_thinking_mode(window, cx))
                    });
                    if !changed {
                        this.show_thinking_mode_notice("This model does not support toggling thinking mode.", cx);
                    }
                    return;
                }
                if let Some(thread) = this.as_native_thread(cx) {
                    thread.update(cx, |thread, cx| {
                        let model_allows_disabling = thread.model().is_none_or(|model| {
                            model.supports_disabling_thinking_at_effort(
                                thread.thinking_effort().map(String::as_str),
                            )
                        });
                        if model_allows_disabling {
                            let enable_thinking = !thread.thinking_enabled();
                            thread.set_thinking_enabled(enable_thinking, cx);
                            thread.save_model_options(cx, move |model| {
                                model.enable_thinking = enable_thinking
                            });
                        }
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &CycleThinkingEffort, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::ThoughtLevel,
                            false,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }
                this.cycle_native_agent_thinking_effort(cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleThinkingEffortMenu, window, cx| {
                    if this.thread.read(cx).status() != ThreadStatus::Idle {
                        return;
                    }
                    if let Some(config_options_view) = this.config_options_view.clone() {
                        let handled = config_options_view.update(cx, |view, cx| {
                            view.toggle_category_picker(
                                acp_v2::SessionConfigOptionCategory::ThoughtLevel,
                                window,
                                cx,
                            )
                        });
                        if handled {
                            return;
                        }
                    }
                    let menu_handle = this.thinking_effort_menu_handle.clone();
                    window.defer(cx, move |window, cx| {
                        menu_handle.toggle(window, cx);
                    });
                }),
            )
            .on_action(cx.listener(|this, _: &SendNextQueuedMessage, window, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.send_queued_message_now(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RemoveFirstQueuedMessage, _, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.remove_from_queue(id, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &EditFirstQueuedMessage, window, cx| {
                if let Some(id) = this.message_queue.first_id() {
                    this.move_queued_message_to_main_editor(id, None, None, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &ToggleSteerFirstQueuedMessage, _, cx| {
                    if this.as_native_thread(cx).is_none() {
                        return;
                    }
                    if let Some(id) = this.message_queue.first_id() {
                        this.toggle_queue_entry_steer(id, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &ClearMessageQueue, _, cx| {
                this.clear_queue(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleProfileSelector, window, cx| {
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.toggle_category_picker(
                            acp_v2::SessionConfigOptionCategory::Mode,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(profile_selector) = this.profile_selector.clone() {
                    profile_selector.read(cx).menu_handle().toggle(window, cx);
                } else if let Some(mode_selector) = this.mode_selector.clone() {
                    mode_selector.read(cx).menu_handle().toggle(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CycleModeSelector, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::Mode,
                            false,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(profile_selector) = this.profile_selector.clone() {
                    profile_selector.update(cx, |profile_selector, cx| {
                        profile_selector.cycle_profile(cx);
                    });
                } else if let Some(mode_selector) = this.mode_selector.clone() {
                    mode_selector.update(cx, |mode_selector, cx| {
                        mode_selector.cycle_mode(window, cx);
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleModelSelector, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.toggle_category_picker(
                            acp_v2::SessionConfigOptionCategory::Model,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(model_selector) = this.model_selector.clone() {
                    model_selector
                        .update(cx, |model_selector, cx| model_selector.toggle(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &CycleFavoriteModels, window, cx| {
                if this.thread.read(cx).status() != ThreadStatus::Idle {
                    return;
                }
                if let Some(config_options_view) = this.config_options_view.clone() {
                    let handled = config_options_view.update(cx, |view, cx| {
                        view.cycle_category_option(
                            acp_v2::SessionConfigOptionCategory::Model,
                            true,
                            window,
                            cx,
                        )
                    });
                    if handled {
                        return;
                    }
                }

                if let Some(model_selector) = this.model_selector.clone() {
                    model_selector.update(cx, |model_selector, cx| {
                        model_selector.cycle_favorite_models(window, cx);
                    });
                }
            }))
            .size_full()
            .children(self.render_subagent_titlebar(cx))
            .when_some(
                self.thread_search_visible
                    .then(|| self.thread_search_bar.clone())
                    .flatten(),
                |this, bar| this.child(bar),
            )
            .when_some(self.zepi_pi_ui.header.as_ref(), |this, lines|
                this.child(div().w_full().px_4().py_2()
                    .when_some(AgentSettings::get_global(cx).max_content_width, |this, width| this.max_w(width).mx_auto())
                    .child(crate::zepi_pi_ui::PiUiState::component("pi-header".into(), lines, cx))))
            .child(conversation)
            .children(self.render_multi_root_callout(cx))
            .children(self.render_activity_bar(window, cx))
            .when_some(self.render_zepi_task_state(cx), |this, state| this.child(state))
            .when_some(self.render_verification(cx), |this, evidence| this.child(evidence))
            .when_some(
                self.render_recoverable_submissions(cx),
                |this, submissions| this.child(submissions),
            )
            .when_some(self.render_session_notices(cx), |this, notices| {
                this.child(notices)
            })
            .when(self.show_external_source_prompt_warning, |this| {
                this.child(self.render_external_source_prompt_warning(cx))
            })
            .when(self.show_codex_windows_warning, |this| {
                this.child(self.render_codex_windows_warning(cx))
            })
            .children(self.render_skill_loading_issues(cx))
            .children(self.render_thread_retry_status_callout(cx))
            .children(self.render_thread_error(window, cx))
            .when_some(
                match has_messages {
                    true => None,
                    false => self.new_server_version_available.clone(),
                },
                |this, version| this.child(self.render_new_version_callout(&version, cx)),
            )
            .children(self.render_token_limit_callout(cx))
            .children(self.render_request_elicitations(cx))
            .when(workspace::zepi_mode(), |this| {
                this.child(self.render_message_editor(window, cx))
            })
    }
}

fn is_end_of_editor_visible(editor: &mut Editor, cx: &mut Context<Editor>) -> bool {
    // Unset until the editor has been laid out, in which case nothing has been
    // seen yet.
    let Some(visible_line_count) = editor.visible_line_count() else {
        return false;
    };

    let scroll_top = editor.scroll_position(cx).y;
    let last_row = f64::from(editor.max_point(cx).row().0);

    // The bottom of the last row is fully on screen once the scroll position
    // reaches `last_row + 1 - visible_line_count`, the same maximum
    // `ScrollManager` clamps to when scrolling past the last line is off.
    // The tolerance absorbs floating point error from storing the position as
    // an anchor row plus an offset.
    const SCROLL_POSITION_TOLERANCE: f64 = 0.01;
    scroll_top + visible_line_count >= last_row + 1.0 - SCROLL_POSITION_TOLERANCE
}

fn chat_filename_matches(pattern: &str, filename: &str) -> bool {
    if filename == pattern {
        return true;
    }
    let Some((prefix, suffix)) = pattern.split_once("...").or_else(|| pattern.split_once('…')) else {
        return false;
    };
    prefix.len() + suffix.len() >= 4
        && filename.len() > prefix.len() + suffix.len()
        && filename.starts_with(prefix)
        && filename.ends_with(suffix)
}

async fn resolve_chat_filename(
    name: PathBuf,
    project: &WeakEntity<Project>,
    cx: &mut gpui::AsyncWindowContext,
) -> Option<ProjectPath> {
    let trees = project.read_with(cx, |project, cx| {
        project.visible_worktrees(cx).map(|tree| {
            let tree = tree.read(cx);
            (tree.id(), tree.abs_path(), tree.snapshot())
        }).collect::<Vec<_>>()
    }).ok()?;
    let mut matches = cx.background_spawn(async move {
        let name = name.to_string_lossy();
        let mut matches = Vec::new();
        for (worktree_id, root, snapshot) in trees {
            for entry in snapshot.files(false, 0) {
                let path = entry.path.as_std_path();
                if path.file_name().and_then(OsStr::to_str)
                    .is_some_and(|file| chat_filename_matches(&name, file))
                {
                    matches.push((root.join(path), ProjectPath { worktree_id, path: entry.path.clone() }));
                }
            }
        }
        matches.sort_by(|a, b| a.0.cmp(&b.0));
        matches
    }).await;
    if matches.len() <= 1 {
        return matches.pop().map(|(_, path)| path);
    }
    let mut pages = matches.chunks(5).peekable();
    while let Some(page) = pages.next() {
        let mut labels = Vec::new();
        let mut details = Vec::new();
        for (index, (path, _)) in page.iter().enumerate() {
            labels.push((index + 1).to_string());
            details.push(format!("{}. {}", index + 1, path.display()));
        }
        if pages.peek().is_some() {
            labels.push("More".into());
        }
        labels.push("Cancel".into());
        let answer = cx.update(|window, cx| {
            let buttons = labels.iter().map(String::as_str).collect::<Vec<_>>();
            window.prompt(gpui::PromptLevel::Info, "Which file should open?", Some(&details.join("\n")), &buttons, cx)
        }).ok()?.await.ok()?;
        if answer == labels.len() - 1 {
            return None;
        }
        if let Some((_, path)) = page.get(answer) {
            return Some(path.clone());
        }
    }
    None
}

pub(crate) fn open_link(
    url: SharedString,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };

    // Exported HTML reports belong to the default browser.
    let lower = url.to_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        cx.open_url(&url);
        return;
    }
    // pi and other ACP agents emit file:/// links to sources; open those in the editor
    let url = if lower.starts_with("file:") {
        let parsed = Url::parse(&url).ok();
        let local = parsed
            .as_ref()
            .and_then(|parsed| parsed.to_file_path().ok())
            .and_then(|path| path.to_str().map(str::to_string));
        match local {
            Some(path) => {
                let fragment = parsed
                    .as_ref()
                    .and_then(|parsed| parsed.fragment().map(str::to_string));
                SharedString::from(match fragment {
                    Some(fragment) => format!("{path}#{fragment}"),
                    None => path,
                })
            }
            None => {
                cx.open_url(&url);
                return;
            }
        }
    } else {
        url
    };

    let path_style = workspace.read(cx).path_style(cx);
    let path_url = url
        .strip_prefix('`')
        .and_then(|path| path.strip_suffix('`'))
        .unwrap_or(&url);
    if let Some((path, fragment)) = file_link_parts(path_url, path_style) {
        if !path.is_empty() {
            let fragment_point = fragment
                .and_then(source_position_from_fragment)
                .map(|(row, column)| Point::new(row, column));
            let candidates = file_link_candidates(path, fragment_point, path_style);
            let project = workspace.read(cx).project().downgrade();
            let Ok((roots, root_names)) = project.read_with(cx, |project, cx| {
                project
                    .visible_worktrees(cx)
                    .filter_map(|worktree| {
                        let worktree = worktree.read(cx);
                        (!worktree.is_single_file())
                            .then(|| (worktree.abs_path(), worktree.root_name().to_owned()))
                    })
                    .unzip::<_, _, Vec<_>, Vec<_>>()
            }) else {
                return;
            };
            let workspace = workspace.downgrade();
            window
                .spawn(cx, async move |cx| {
                    let mut target = None;
                    let mut failures = Vec::new();
                    let short_link = candidates.iter().find_map(|(path, point)| {
                        let point = (*point)?;
                        (path.file_name() == Some(path.as_os_str())
                            && (path.extension().is_some() || path.to_string_lossy().ends_with('…')))
                            .then(|| (path.clone(), point))
                    });
                    'resolve: for (path, point) in candidates {
                        let Ok(project_path) = project.read_with(cx, |project, cx| {
                            project_path_for_file_link(project, &path, cx)
                        }) else {
                            return Ok(());
                        };
                        if let Some(project_path) = project_path {
                            target = Some((
                                ResolvedPath::ProjectPath {
                                    project_path,
                                    is_dir: false,
                                },
                                point,
                            ));
                            break;
                        }
                        let paths = if path_style.has_root(&path)
                            || path.starts_with("~")
                        {
                            vec![path]
                        } else {
                            roots
                                .iter()
                                .zip(&root_names)
                                .flat_map(|(root, root_name)| {
                                    [
                                        path.strip_prefix(root_name.as_std_path()).ok(),
                                        Some(path.as_path()),
                                    ]
                                    .into_iter()
                                    .flatten()
                                    .filter_map(move |path| {
                                        (!path_style.has_root(path)).then(|| path_style.join(root, path))
                                    })
                                })
                                .collect::<Vec<_>>()
                        };
                        for path in paths {
                            let Some(path_string) = path.to_str() else {
                                failures.push(format!("{path:?}: path is not valid UTF-8"));
                                continue;
                            };
                            let Ok(task) = project.update(cx, |project, cx| {
                                project.resolve_abs_file_link(path_string, cx)
                            }) else {
                                return Ok(());
                            };
                            let resolved_path = match task.await {
                                Ok(Some(path)) => path,
                                Ok(None) => {
                                    failures.push(format!("{path:?}: no matching file"));
                                    continue;
                                }
                                Err(error) => {
                                    failures.push(format!("{path:?}: {error:#}"));
                                    continue;
                                }
                            };
                            target = Some((resolved_path, point));
                            break 'resolve;
                        }
                    }
                    if target.is_none() && let Some((name, point)) = short_link {
                        let Some(project_path) = resolve_chat_filename(name, &project, cx).await else {
                            return Ok(());
                        };
                        target = Some((
                            ResolvedPath::ProjectPath { project_path, is_dir: false },
                            Some(point),
                        ));
                    }
                    let Some((target, point)) = target else {
                        let details = if failures.is_empty() {
                            "no candidate file paths".to_string()
                        } else {
                            failures.join("; ")
                        };
                        log::warn!(
                            "Could not resolve agent file link {url:?} against project roots {roots:?}: {details}"
                        );
                        return anyhow::Ok(());
                    };
                    let Some(task) = workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_resolved_path(target, window, cx)
                        })
                        .ok()
                    else {
                        return Ok(());
                    };
                    let item = task.await?;
                    if let Some(point) = point
                        && let Some(editor) = item.downcast::<Editor>()
                    {
                        editor
                            .update_in(cx, |editor, window, cx| {
                                if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                                    let point = buffer
                                        .read(cx)
                                        .snapshot()
                                        .point_from_external_input(point.row, point.column);
                                    editor.go_to_singleton_buffer_point(point, window, cx);
                                }
                            })
                            .ok();
                    }
                    Ok(())
                })
                .detach_and_log_err(cx);
            return;
        }
    }

    if let Some(mention) = MentionUri::parse_hyperlink(&url, path_style).log_err() {
        // Percent escapes in bare paths are ambiguous: prefer the decoded
        // interpretation, falling back to the literal one (e.g. a file
        // actually named `a%20b.rs`) only when the decoded path doesn't
        // resolve in the project but the literal one does.
        let resolves_in_project = |mention: &MentionUri, cx: &App| {
            mention.abs_path().is_some_and(|abs_path| {
                let project = workspace.read(cx).project().read(cx);
                project
                    .find_project_path(abs_path, cx)
                    .is_some_and(|path| project.entry_for_path(&path, cx).is_some())
            })
        };
        let mention = match MentionUri::parse_hyperlink_literal(&url, path_style) {
            Some(literal)
                if !resolves_in_project(&mention, cx) && resolves_in_project(&literal, cx) =>
            {
                literal
            }
            _ => mention,
        };
        workspace.update(cx, |workspace, cx| match mention {
            MentionUri::File { abs_path } => {
                open_abs_path_at_point(workspace, abs_path, None, window, cx);
            }
            MentionUri::PastedImage { .. } => {}
            MentionUri::Directory { abs_path } => {
                let project = workspace.project();
                let Some(entry_id) = project.update(cx, |project, cx| {
                    let path = project.find_project_path(abs_path, cx)?;
                    project.entry_for_path(&path, cx).map(|entry| entry.id)
                }) else {
                    return;
                };

                project.update(cx, |_, cx| {
                    cx.emit(project::Event::RevealInProjectPanel(entry_id));
                });
            }
            MentionUri::Symbol {
                abs_path: path,
                line_range,
                ..
            } => {
                open_abs_path_at_point(
                    workspace,
                    path,
                    Some(Point::new(*line_range.start(), 0)),
                    window,
                    cx,
                );
            }
            MentionUri::Selection {
                abs_path: Some(path),
                line_range,
                column,
            } => {
                open_abs_path_at_point(
                    workspace,
                    path,
                    Some(Point::new(*line_range.start(), column.unwrap_or(0))),
                    window,
                    cx,
                );
            }
            MentionUri::Selection { abs_path: None, .. } => {}
            MentionUri::Thread { id, name } => {
                if let Some(panel) = workspace.panel::<AgentPanel>(cx) {
                    panel.update(cx, |panel, cx| {
                        panel.open_thread(id, None, Some(name.into()), window, cx)
                    });
                }
            }
            MentionUri::Fetch { url } => {
                cx.open_url(url.as_str());
            }
            MentionUri::Diagnostics { .. } => {}
            MentionUri::TerminalSelection { .. } => {}
            MentionUri::GitCommit { .. } | MentionUri::GitDiff { .. } => {}
            MentionUri::MergeConflict { .. } => {}
            MentionUri::Rule { name, .. } => {
                crate::ui::open_migrated_rule(workspace, &name, window, cx);
            }
            MentionUri::Skill {
                skill_file_path, ..
            } => {
                workspace
                    .open_abs_path(
                        skill_file_path,
                        workspace::OpenOptions {
                            focus: Some(true),
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                    .detach_and_log_err(cx);
            }
        })
    } else {
        workspace.update(cx, |workspace, cx| {
            workspace.open_url_or_file(&url, None, window, cx);
        });
    }
}

/// The first markdown heading, used as the collapsed summary of a markdown plan.
fn markdown_plan_heading(source: &str) -> Option<&str> {
    source.lines().find_map(|line| {
        let line = line.trim_start();
        let heading = line.trim_start_matches('#');
        let level = line.len() - heading.len();
        let heading = heading.trim();
        ((1..=6).contains(&level)
            && line[level..].starts_with(char::is_whitespace)
            && !heading.is_empty())
        .then_some(heading)
    })
}

fn file_link_parts(input: &str, path_style: PathStyle) -> Option<(&str, Option<&str>)> {
    let (path, fragment) = input
        .split_once('#')
        .map_or((input, None), |(path, fragment)| (path, Some(fragment)));
    if !path_style.has_root(Path::new(path))
        && let Ok(url) = Url::parse(input)
        && (!url.scheme().contains('.')
            || url.path().trim_matches(':').is_empty()
            || !PathWithPosition::parse_str(path)
                .path
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(url.scheme())))
    {
        return None;
    }
    Some((path, fragment))
}

fn file_link_candidates(
    path: &str,
    fragment_point: Option<Point>,
    path_style: PathStyle,
) -> Vec<(PathBuf, Option<Point>)> {
    if path_style.is_windows() && path_style.has_root(Path::new(path)) {
        return [
            MentionUri::parse_hyperlink(path, path_style).ok(),
            MentionUri::parse_hyperlink_literal(path, path_style),
        ]
        .into_iter()
        .flatten()
        .filter_map(|mention| match mention {
            MentionUri::File { abs_path } => Some((abs_path, fragment_point)),
            MentionUri::Selection {
                abs_path: Some(abs_path),
                line_range,
                column,
            } => Some((
                abs_path,
                Some(
                    fragment_point.unwrap_or(Point::new(*line_range.start(), column.unwrap_or(0))),
                ),
            )),
            _ => None,
        })
        .collect();
    }
    let decoded_path = decode_path_escapes(path);
    let mut candidates = Vec::new();
    for path in std::iter::once(decoded_path.as_ref()).chain((decoded_path != path).then_some(path))
    {
        let path = if path_style.is_windows() {
            PathBuf::from(path.replace('\\', "/"))
        } else {
            PathBuf::from(path)
        };
        candidates.push((path.clone(), fragment_point));
        let position = PathWithPosition::parse_str(&path.to_string_lossy());
        if let Some(row) = position.row.and_then(|row| row.checked_sub(1)) {
            candidates.push((
                position.path,
                Some(fragment_point.unwrap_or(Point::new(
                    row,
                    position.column.unwrap_or(1).saturating_sub(1),
                ))),
            ));
        }
    }
    candidates
}

/// Returns the name of the leading built-in (native-category) slash command —
/// e.g. `compact` for `/compact` or `/compact summarize the API work` — whether
/// or not the user typed any trailing text after it. Built-in commands ignore
/// trailing arguments, so the caller sends the bare command and queues any
/// remainder rather than discarding it. Commands from MCP servers and ACP
/// agents are excluded: their trailing text is a real argument the agent
/// consumes.
///
/// Native commands run a turn that produces its own thread entry, so the typed
/// command is never echoed as a user message (see `send_command_queueing_remainder`).
fn leading_native_command(
    text: &str,
    available_commands: &[acp_v2::AvailableCommand],
) -> Option<String> {
    let rest = text.trim_start().strip_prefix('/')?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    let is_native = available_commands.iter().any(|command| {
        command.name() == name
            && acp_thread::command_category_from_meta(command.meta())
                == Some(acp_thread::CommandCategory::Native)
    });
    is_native.then(|| name.to_string())
}

/// Removes a leading `/command_name` token from `text`, returning the trimmed
/// remainder. Falls back to the trimmed input if the prefix isn't present.
fn strip_leading_command(text: &str, command_name: &str) -> String {
    let trimmed = text.trim_start();
    trimmed
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(command_name))
        .map(|rest| rest.trim_start().to_string())
        .unwrap_or_else(|| trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::MessageContent;
    use gpui::UpdateGlobal;
    use language::LanguageRegistry;
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::{SettingsStore, SplicingVec};
    use std::{
        path::Path,
        sync::{Arc, Once},
    };
    use util::path;
    use util::paths::PathStyle;
    use workspace::MultiWorkspace;

    #[test]
    fn submission_preview_and_copy_separate_attachments_but_not_adjacent_text() {
        let content = [
            "key".into(),
            "board".into(),
            acp_v2::ContentBlock::ResourceLink(acp_v2::ResourceLink::new("file", "file:///file")),
            "work".into(),
            "space".into(),
        ];
        assert_eq!(
            ThreadView::submission_text_parts(&content, " ").collect::<String>(),
            "keyboard file workspace"
        );
        assert_eq!(
            ThreadView::submission_text_parts(&content, "\n").collect::<String>(),
            "keyboard\nfile\nworkspace"
        );
    }

    #[test]
    fn test_reported_activity_completion_status() {
        use acp_v2::StopReason::*;
        for (reason, expected) in [
            (None, "unknown"),
            (
                Some(Other(acp_v2::OtherStopReason::new(
                    "_custom",
                    Default::default(),
                ))),
                "unknown",
            ),
            (Some(EndTurn), "success"),
            (Some(Cancelled), "cancelled"),
            (Some(Refusal), "failure"),
            (Some(MaxTokens), "failure"),
            (Some(MaxTurnRequests), "failure"),
            (Some(Error(acp_v2::ErrorStopReason::new())), "failure"),
        ] {
            assert_eq!(
                ThreadView::activity_completion_status(reason.as_ref()),
                expected
            );
        }
    }

    #[test]
    fn test_tool_call_icon_tooltip() {
        for (name, interrupted_edit, expected) in [
            (None, false, None),
            (Some(" \t\n"), false, None),
            (Some("read_file"), false, Some("Tool: read_file")),
            (
                Some("  mcp__server__**read_file**<raw>  "),
                false,
                Some("Tool:   mcp__server__**read_file**<raw>  "),
            ),
            (None, true, Some("Interrupted Edit")),
            (Some(" \t\n"), true, Some("Interrupted Edit")),
            (
                Some("edit_file"),
                true,
                Some("Interrupted Edit\nTool: edit_file"),
            ),
        ] {
            let name = name.map(SharedString::from);
            assert_eq!(
                ThreadView::tool_call_icon_tooltip(name.as_ref(), interrupted_edit).as_deref(),
                expected,
            );
        }
    }

    #[gpui::test]
    fn test_agent_message_copy_index(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        cx.update(|cx| {
            let language_registry =
                Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
            let mut assistant_message = |chunks: &[(bool, &str)]| {
                AgentThreadEntry::AssistantMessage(AssistantMessage {
                    chunks: chunks
                        .iter()
                        .map(|&(is_thought, text)| {
                            let block = MessageContent::new(
                                acp_v2::ContentBlock::Text(acp_v2::TextContent::new(text)),
                                &language_registry,
                                PathStyle::local(),
                                cx,
                            );
                            let identity = acp_thread::MessageIdentity::Legacy(None);
                            if is_thought {
                                AssistantMessageChunk::Thought {
                                    identity,
                                    meta: None,
                                    block,
                                }
                            } else {
                                AssistantMessageChunk::Message {
                                    identity,
                                    meta: None,
                                    block,
                                }
                            }
                        })
                        .collect(),
                    indented: false,
                    is_subagent_output: false,
                })
            };
            let thought = assistant_message(&[(true, "private thought")]);
            let blank = assistant_message(&[(false, " \n\t")]);
            let first = assistant_message(&[(true, "private thought"), (false, "first part")]);
            let last = assistant_message(&[(false, "last part")]);
            let trailing_thought = assistant_message(&[(true, "another private thought")]);
            let next_turn_thought = assistant_message(&[(true, "next turn private thought")]);
            let next_turn_last = assistant_message(&[(false, "next turn response")]);
            let user = AgentThreadEntry::UserMessage(acp_thread::UserMessage {
                identity: acp_thread::MessageIdentity::Legacy(None),
                meta: None,
                client_id: None,
                is_optimistic: false,
                content: MessageContent::new(
                    acp_v2::ContentBlock::Text(acp_v2::TextContent::new("next prompt")),
                    &language_registry,
                    PathStyle::local(),
                    cx,
                ),
                indented: false,
            });
            let non_message = AgentThreadEntry::Elicitation(ElicitationEntryId("request".into()));

            let entries = vec![
                thought,
                blank,
                first,
                non_message,
                last,
                trailing_thought,
                user,
                next_turn_thought,
                AgentThreadEntry::Elicitation(ElicitationEntryId("next request".into())),
                next_turn_last,
            ];

            for (entries, entry_index, expected_index, expected_text) in [
                (&entries[..0], 0, None, None),
                (&entries[..1], 0, None, None),
                (&entries[1..2], 0, None, None),
                (&entries[..3], 2, Some(2), Some("first part")),
                (&entries[..3], 3, None, None),
                (&entries[..4], 3, Some(2), Some("first part")),
                (&entries[..6], 5, Some(4), Some("first part\n\nlast part")),
                (&entries[..7], 6, None, None),
                (&entries[..9], 8, None, None),
                (&entries[..], 9, Some(9), Some("next turn response")),
                (&entries[..], 5, Some(4), Some("first part\n\nlast part")),
            ] {
                let copy_index = ThreadView::agent_message_copy_index(entries, entry_index, cx);
                assert_eq!(copy_index, expected_index);
                assert_eq!(
                    copy_index
                        .and_then(|index| ThreadView::get_agent_message_content(entries, index, cx))
                        .as_deref(),
                    expected_text,
                );
            }
        });
    }

    fn native_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            acp_thread::meta_with_command_category(acp_thread::CommandCategory::Native),
        ))
    }

    fn mcp_command(name: &str) -> acp_v2::AvailableCommand {
        acp_v2::AvailableCommand::Command(acp_v2::Command::new(name, "").meta(
            acp_thread::meta_with_command_category(acp_thread::CommandCategory::Mcp),
        ))
    }

    #[test]
    fn test_leading_native_command_matches_bare_and_with_remainder() {
        let commands = [native_command("compact"), mcp_command("deploy")];

        // Native command with trailing text.
        assert_eq!(
            leading_native_command("/compact summarize the API work", &commands),
            Some("compact".to_string())
        );
        // Leading/trailing whitespace is tolerated.
        assert_eq!(
            leading_native_command("  /compact   do x  ", &commands),
            Some("compact".to_string())
        );

        // Bare native command (no remainder) is still recognized, so it runs as
        // a command turn (without echoing a user message) rather than being sent
        // to the model as a normal prompt.
        assert_eq!(
            leading_native_command("/compact", &commands),
            Some("compact".to_string())
        );
        assert_eq!(
            leading_native_command("/compact   ", &commands),
            Some("compact".to_string())
        );

        // MCP/ACP commands are not native: their trailing text is a real
        // argument the agent consumes, and they echo as normal user messages.
        assert_eq!(leading_native_command("/deploy prod", &commands), None);
        assert_eq!(leading_native_command("/deploy", &commands), None);

        // Unknown command, or not a slash command at all.
        assert_eq!(leading_native_command("/unknown foo", &commands), None);
        assert_eq!(leading_native_command("just a message", &commands), None);
    }

    #[test]
    fn test_strip_leading_command() {
        assert_eq!(strip_leading_command("/compact do x", "compact"), "do x");
        assert_eq!(
            strip_leading_command("  /compact  do x ", "compact"),
            "do x "
        );
        // No matching prefix: returns the trimmed input unchanged.
        assert_eq!(strip_leading_command("hello", "compact"), "hello");
    }

    #[test]
    fn test_file_link_parts() {
        for (input, expected) in [
            ("src/main.rs:2", Some(("src/main.rs:2", None))),
            ("./tel:123", Some(("./tel:123", None))),
            ("main.rs:2#L3", Some(("main.rs:2", Some("L3")))),
            ("main.rs:2:4#3C2", Some(("main.rs:2:4", Some("3C2")))),
            ("main.rs:0", Some(("main.rs:0", None))),
            ("main.rs:4294967295", Some(("main.rs:4294967295", None))),
            ("main.rs:4294967296", Some(("main.rs:4294967296", None))),
            ("main.rs:2:4294967296", Some(("main.rs:2:4294967296", None))),
            ("custom.proto:123", Some(("custom.proto:123", None))),
            ("main.rs:2:3:4", None),
            ("main.rs:2:", Some(("main.rs:2:", None))),
            ("MAIN.RS:2:", Some(("MAIN.RS:2:", None))),
            ("main.rs:-2", None),
            ("tel:123", None),
            ("custom:123", None),
            ("com.example.viewer:", None),
            ("com.example.viewer::", None),
            ("file:/project/a:2", None),
            ("file:///project/a%3A2", None),
            ("https://example.com/main.rs:2#L3", None),
        ] {
            assert_eq!(file_link_parts(input, PathStyle::Unix), expected, "{input}");
        }
    }

    #[test]
    fn test_file_link_candidates_windows() {
        for (path, expected_path, expected_point) in [
            (
                r"C:\project\main.rs#L2",
                r"C:\project\main.rs",
                Point::new(1, 0),
            ),
            (
                "/C:/project/main.rs#42",
                r"C:\project\main.rs",
                Point::new(41, 0),
            ),
            (
                "/c/project/main.rs:2#L3C4",
                r"C:\project\main.rs",
                Point::new(2, 3),
            ),
            (
                "//server/share/main.rs#42:3",
                r"\\server\share\main.rs",
                Point::new(41, 2),
            ),
            (
                "/C:/project/main.rs:2:4",
                r"C:\project\main.rs",
                Point::new(1, 3),
            ),
            (
                "/c/project/main.rs:2",
                r"C:\project\main.rs",
                Point::new(1, 0),
            ),
            (
                r"C:\project\a%20b.rs:2",
                r"C:\project\a b.rs",
                Point::new(1, 0),
            ),
        ] {
            let (path, fragment) = file_link_parts(path, PathStyle::Windows).unwrap();
            let fragment_point = fragment
                .and_then(source_position_from_fragment)
                .map(|(row, column)| Point::new(row, column));
            let candidates = file_link_candidates(path, fragment_point, PathStyle::Windows);
            assert_eq!(
                candidates.first(),
                Some(&(PathBuf::from(expected_path), Some(expected_point))),
                "{path}"
            );
        }
    }

    #[gpui::test]
    async fn test_open_link_bare_path(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"src": {"main.rs": "first\nsecond\nthird\n"}}),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_weak = workspace.downgrade();

        // Relative path — call from multi_workspace so the inner workspace entity is not locked
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link("src/main.rs".into(), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let active = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("file should be open");
            assert!(*active.path == *"src/main.rs");
        });

        multi_workspace.update_in(cx, |_, window, cx| {
            open_link("src/main.rs#L2".into(), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("file should be open in an editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(editor.selections.newest::<Point>(&snapshot).head().row, 1);
        });

        // Absolute path
        let abs_path: SharedString = path!("/project/src/main.rs").to_string().into();
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link(abs_path, &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let active = workspace
                .active_item(cx)
                .and_then(|item| item.project_path(cx))
                .expect("file should be open");
            assert!(*active.path == *"src/main.rs");
        });
    }

    #[test]
    fn test_chat_filename_ellipsis() {
        assert!(chat_filename_matches("ExportWidget...", "ExportWidgetCommand.cs"));
        assert!(chat_filename_matches("ImportWidget…", "ImportWidgetCommand.cs"));
        assert!(chat_filename_matches("...Validator.cs", "SaveWidgetCommandValidator.cs"));
        assert!(!chat_filename_matches("Foo.cs", "NotFoo.cs"));
        assert!(!chat_filename_matches("...", "Foo.cs"));
    }

    #[gpui::test]
    async fn test_chat_filename_link_disambiguation(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"a": {"Foo.cs": "first\nsecond", "Bar.cs": "one\ntwo"},
                   "b": {"Foo.cs": "first\nsecond"}}),
        ).await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi, cx) = cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi.read_with(cx, |mw, _| mw.workspace().clone());
        for (url, choice, expected) in [
            ("Bar.cs#L2", None, "a/Bar.cs"),
            ("Foo.cs#L2-L3", Some("Cancel"), "a/Bar.cs"),
            ("Foo.cs#L2-L3", Some("2"), "b/Foo.cs"),
        ] {
            multi.update_in(cx, |_, window, cx| open_link(url.into(), &workspace.downgrade(), window, cx));
            cx.run_until_parked();
            if let Some(choice) = choice {
                cx.simulate_prompt_answer(choice);
                cx.run_until_parked();
            }
            let editor = workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).unwrap();
                assert!(*item.project_path(cx).unwrap().path == *expected);
                item.downcast::<Editor>().unwrap()
            });
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                assert_eq!(editor.selections.newest::<Point>(&snapshot).head().row, 1);
            });
        }
    }

    #[gpui::test]
    async fn test_open_link_relative_positions(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.worktree.file_scan_exclusions =
                        Some(SplicingVec::from(vec!["**/excluded.rs".to_string()]));
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "src": {"main.rs": "first\naéøbc\nthird\n", "a": "first\nsecond\n", "excluded.rs": "first\nsecond\n"},
                "main.rs": "first\naéøbc\nthird\n",
                "project": {"src": {"main.rs": "wrong file"}},
                "x.rs": {"x.rs": "first\nsecond\n"},
                "a b.rs": "first\nsecond\n",
                "a%20b.rs": "wrong file",
                "literal%20space.rs": "first\nsecond\n",
                "a%2Fb.rs": "first\nsecond\n",
            }),
        )
        .await;
        fs.insert_tree(path!("/other"), json!({"main.rs": "one\ntwo\n"}))
            .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/project"),
            json!({"literal.rs": "wrong file", "literal.rs:2": "literal file"}),
        )
        .await;

        let project = Project::test(
            fs,
            [path!("/project").as_ref(), path!("/other").as_ref()],
            cx,
        )
        .await;
        let worktree_ids = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .collect::<Vec<_>>()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        for (url, expected_path, expected_point) in [
            (
                "project/src/excluded.rs:2",
                path!("/project/src/excluded.rs"),
                Point::new(1, 0),
            ),
            (
                "src/excluded.rs:2",
                path!("/project/src/excluded.rs"),
                Point::new(1, 0),
            ),
            (
                path!("/project/main.rs#2"),
                path!("/project/main.rs"),
                Point::new(1, 0),
            ),
            (
                path!("/project/main.rs#L3"),
                path!("/project/main.rs"),
                Point::new(2, 0),
            ),
            (
                path!("/project/main.rs#2C4"),
                path!("/project/main.rs"),
                Point::new(1, 5),
            ),
            ("main.rs:2#L3", path!("/project/main.rs"), Point::new(2, 0)),
            (
                "main.rs:3#L2:4",
                path!("/project/main.rs"),
                Point::new(1, 5),
            ),
            ("./src/a:2", path!("/project/src/a"), Point::new(1, 0)),
            ("src/a:2:4", path!("/project/src/a"), Point::new(1, 3)),
            (
                "src/main.rs:2",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:2:4",
                path!("/project/src/main.rs"),
                Point::new(1, 5),
            ),
            (
                "project/src/main.rs:3",
                path!("/project/src/main.rs"),
                Point::new(2, 0),
            ),
            (
                "./src/main.rs:1:2",
                path!("/project/src/main.rs"),
                Point::new(0, 1),
            ),
            ("main.rs:2", path!("/project/main.rs"), Point::new(1, 0)),
            ("main.rs:2:", path!("/project/main.rs"), Point::new(1, 0)),
            ("main.rs(2,4)", path!("/project/main.rs"), Point::new(1, 5)),
            ("other/main.rs:2", path!("/other/main.rs"), Point::new(1, 0)),
            ("x.rs/x.rs:2", path!("/project/x.rs/x.rs"), Point::new(1, 0)),
            ("a%20b.rs:2", path!("/project/a b.rs"), Point::new(1, 0)),
            (
                "literal%20space.rs:2",
                path!("/project/literal%20space.rs"),
                Point::new(1, 0),
            ),
            ("a%2Fb.rs:2", path!("/project/a%2Fb.rs"), Point::new(1, 0)),
            (
                "src/main.rs#L2",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:2:0",
                path!("/project/src/main.rs"),
                Point::new(1, 0),
            ),
            (
                "src/main.rs:4294967295",
                path!("/project/src/main.rs"),
                Point::new(3, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "file:/project/literal.rs:2",
                path!("/project/literal.rs:2"),
                Point::new(0, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "literal.rs:2",
                path!("/project/literal.rs:2"),
                Point::new(0, 0),
            ),
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.opened_url(), None, "{url}");
            let editor = workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).expect("file should be open");
                let project_path = item
                    .project_path(cx)
                    .expect("item should have a project path");
                assert_eq!(
                    project.read(cx).absolute_path(&project_path, cx).as_deref(),
                    Some(Path::new(expected_path)),
                    "{url}"
                );
                item.downcast::<Editor>()
                    .expect("file should be open in an editor")
            });
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                assert_eq!(
                    editor.selections.newest::<Point>(&snapshot).head(),
                    expected_point,
                    "{url}"
                );
            });
            project.read_with(cx, |project, cx| {
                assert_eq!(
                    project
                        .worktrees(cx)
                        .map(|worktree| worktree.read(cx).id())
                        .collect::<Vec<_>>(),
                    worktree_ids,
                    "{url}"
                );
            });
        }
    }

    #[gpui::test]
    async fn test_open_link_external_urls(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"src": {"main.rs": ""}, "tel": "not a phone", "custom": "not a URI handler"}),
        )
        .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/project"),
            json!({"mailto:contact@example.com": "not the email handler"}),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());

        for url in [
            "https://example.com/src/main.rs:2",
            "mailto:contact@example.com",
            "tel:123",
            "custom:123",
            "com.example.viewer:",
            "com.example.viewer::",
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url), &workspace.downgrade(), window, cx);
            });
            cx.run_until_parked();
            assert_eq!(cx.opened_url().as_deref(), Some(url));
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_item(cx).is_none());
            });
        }
        project.read_with(cx, |project, cx| {
            assert_eq!(project.worktrees(cx).count(), 1);
        });
    }

    #[gpui::test]
    async fn test_open_link_percent_escape_disambiguation(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                "a%20b.rs": "literal\nsecond\n",
                "a b.rs": "decoded\nsecond\n",
                "c d.rs": "first\nsecond\n",
                "e%20f.rs": "first\nsecond\n",
            }),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let open_link_and_active_path = |url: String, cx: &mut gpui::VisualTestContext| {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(url.into(), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .and_then(|item| item.project_path(cx))
                    .expect("file should be open")
                    .path
            })
        };

        // Both interpretations exist: the decoded one wins.
        let path = open_link_and_active_path(path!("/project/a%20b.rs").to_string(), cx);
        assert_eq!(*path, *"a b.rs");

        // Only the decoded file exists.
        let path = open_link_and_active_path(path!("/project/c%20d.rs").to_string(), cx);
        assert_eq!(*path, *"c d.rs");

        // Only the literally-named file exists: fall back to it.
        let path = open_link_and_active_path(path!("/project/e%20f.rs").to_string(), cx);
        assert_eq!(*path, *"e%20f.rs");

        let path = open_link_and_active_path("a%20b.rs#L2".to_string(), cx);
        assert_eq!(*path, *"a b.rs");

        let path = open_link_and_active_path("c%20d.rs#L2".to_string(), cx);
        assert_eq!(*path, *"c d.rs");

        let path = open_link_and_active_path("e%20f.rs#L2".to_string(), cx);
        assert_eq!(*path, *"e%20f.rs");
        let editor = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<Editor>())
                .expect("file should be open in an editor")
        });
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(editor.selections.newest::<Point>(&snapshot).head().row, 1);
        });
    }

    #[gpui::test]
    async fn test_file_link_parent_traversal_uses_selected_worktree(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/one"), json!({"two": {"src": "not a directory"}}))
            .await;
        fs.insert_tree(
            path!("/two"),
            json!({"src": {}, "file.rs": "selected file"}),
        )
        .await;
        let project = Project::test(fs, [path!("/one").as_ref(), path!("/two").as_ref()], cx).await;
        let unindexed_buffer = project
            .update(cx, |project, cx| {
                let path = project
                    .project_path_for_absolute_path(Path::new(path!("/one/file.rs")), cx)
                    .unwrap();
                project.open_buffer(path, cx)
            })
            .await
            .unwrap();
        project.read_with(cx, |project, cx| {
            let unindexed_path = project
                .project_path_for_absolute_path(Path::new(path!("/one/file.rs")), cx)
                .unwrap();
            assert!(project.entry_for_path(&unindexed_path, cx).is_none());
            assert_eq!(
                project.get_open_buffer(&unindexed_path, cx).unwrap(),
                unindexed_buffer,
            );
            let expected = project
                .project_path_for_absolute_path(Path::new(path!("/two/file.rs")), cx)
                .unwrap();
            for path in [
                "src/../file.rs",
                "two/src/../file.rs",
                "two/file.rs",
                path!("/two/src/../file.rs"),
            ] {
                assert_eq!(
                    project_path_for_file_link(project, Path::new(path), cx),
                    Some(expected.clone()),
                    "{path}",
                );
            }
        });
    }

    #[gpui::test]
    async fn test_open_link_preserves_project_symlink_buffer(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"sub": {}, "main.rs": "other file"}),
        )
        .await;
        fs.insert_tree(path!("/outside"), json!({"target.rs": "original\n"}))
            .await;
        fs.insert_symlink(
            path!("/project/link.rs"),
            PathBuf::from(path!("/outside/target.rs")),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();
        multi_workspace.update_in(cx, |_, window, cx| {
            open_link(SharedString::from("link.rs"), &workspace_weak, window, cx);
        });
        cx.run_until_parked();
        let original = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        });
        original.update_in(cx, |editor, window, cx| {
            editor.insert("unsaved ", window, cx)
        });

        for excluded in [false, true] {
            if excluded {
                cx.update(|_, cx| {
                    SettingsStore::update_global(cx, |store, cx| {
                        store.update_user_settings(cx, |settings| {
                            settings.project.worktree.file_scan_exclusions =
                                Some(SplicingVec::from(vec![
                                    "**/link.rs".to_string(),
                                    "**/sub".to_string(),
                                ]));
                        });
                    });
                });
                cx.run_until_parked();
                project.read_with(cx, |project, cx| {
                    let path = project
                        .project_path_for_absolute_path(Path::new(path!("/project/link.rs")), cx)
                        .unwrap();
                    assert!(project.entry_for_path(&path, cx).is_none());
                    assert!(project.get_open_buffer(&path, cx).is_some());
                });
            }
            for (url, use_absolute_helper) in [
                ("link.rs", false),
                ("project/link.rs", false),
                (path!("/project/link.rs"), false),
                (path!("/project//link.rs"), false),
                (path!("/project//link.rs"), true),
                (path!("/project/sub/../link.rs"), false),
                ("project/sub/../link.rs#L1", false),
                (path!("/project/sub/../link.rs"), true),
            ] {
                multi_workspace.update_in(cx, |_, window, cx| {
                    open_link(SharedString::from("main.rs"), &workspace_weak, window, cx);
                });
                cx.run_until_parked();
                multi_workspace.update_in(cx, |_, window, cx| {
                    if use_absolute_helper {
                        workspace.update(cx, |workspace, cx| {
                            open_abs_path_at_point(workspace, PathBuf::from(url), None, window, cx);
                        });
                    } else {
                        open_link(SharedString::from(url), &workspace_weak, window, cx);
                    }
                });
                cx.run_until_parked();
                workspace.read_with(cx, |workspace, cx| {
                    let active = workspace
                        .active_item(cx)
                        .unwrap()
                        .downcast::<Editor>()
                        .unwrap();
                    assert_eq!(active.entity_id(), original.entity_id(), "{url}");
                    assert_eq!(active.read(cx).text(cx), "unsaved original\n");
                    assert_eq!(project.read(cx).worktrees(cx).count(), 1);
                });
                assert_eq!(cx.opened_url(), None);
            }
        }
    }

    #[gpui::test]
    async fn test_open_link_does_not_retain_closed_project(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let mut previous_workspace = None;
        for url in [
            format!("{}:2", path!("/outside/notes.md")),
            format!(
                "{}#L2",
                Url::from_file_path(path!("/outside/notes.md")).unwrap()
            ),
        ] {
            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(path!("/project"), json!({"main.rs": ""}))
                .await;
            fs.insert_tree(path!("/outside"), json!({"notes.md": "first\nsecond\n"}))
                .await;
            let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
            let project_weak = project.downgrade();
            let (multi_workspace, window_cx) = cx.add_window_view(|window, cx| {
                MultiWorkspace::test_new(project.clone(), window, cx)
            });
            let multi_workspace_weak = multi_workspace.downgrade();
            let workspace =
                multi_workspace.read_with(window_cx, |workspace, _| workspace.workspace().clone());
            let workspace_weak = workspace.downgrade();
            if let Some(previous_workspace) = previous_workspace.take() {
                window_cx.update(|window, cx| {
                    open_link(
                        SharedString::from("missing.rs:2"),
                        &previous_workspace,
                        window,
                        cx,
                    );
                });
                assert_eq!(window_cx.opened_url(), None);
            }
            drop(project);
            drop(workspace);
            drop(multi_workspace);

            window_cx.update(|window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
                window.remove_window();
            });
            assert!(multi_workspace_weak.upgrade().is_none(), "{url}");
            assert!(workspace_weak.upgrade().is_none(), "{url}");
            assert!(project_weak.upgrade().is_none(), "{url}");
            window_cx.run_until_parked();
            assert_eq!(window_cx.opened_url(), None, "{url}");
            previous_workspace = Some(workspace_weak);
        }
    }

    #[gpui::test]
    async fn test_open_link_out_of_project_path(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({"src": {"main.rs": ""}}))
            .await;
        fs.insert_tree(
            path!("/outside"),
            json!({
                "notes.md": "first\naéøbc\nthird\n",
                "a b.rs": "first\nsecond\n",
                "a%20b.rs": "literal file",
                "literal%20space.rs": "first\nsecond\n",
                "x.rs": {"x.rs": "first\nsecond\n"},
            }),
        )
        .await;

        fs.insert_symlink(
            path!("/outside/notes-link.md"),
            PathBuf::from(path!("/outside/notes.md")),
        )
        .await;
        #[cfg(not(target_os = "windows"))]
        fs.insert_tree(
            path!("/outside"),
            json!({"literal.rs": "base file", "literal.rs:2": "literal file"}),
        )
        .await;

        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let visible_worktree_ids = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).id())
                .collect::<Vec<_>>()
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let workspace_weak = workspace.downgrade();

        let missing_file_uri = Url::from_file_path(path!("/outside/missing.md"))
            .unwrap()
            .to_string();
        for (url, attempted_paths) in [
            (
                "main.rs:2".to_string(),
                vec![
                    PathBuf::from(path!("/project/main.rs:2")),
                    PathBuf::from(path!("/project/main.rs")),
                ],
            ),
            (
                "main.rs:2#L3".to_string(),
                vec![
                    PathBuf::from(path!("/project/main.rs:2")),
                    PathBuf::from(path!("/project/main.rs")),
                ],
            ),
            (
                "crates/editor/src/inlays/inlay_hints.rs:394".to_string(),
                vec![
                    Path::new(path!("/project"))
                        .join("crates/editor/src/inlays/inlay_hints.rs:394"),
                    Path::new(path!("/project")).join("crates/editor/src/inlays/inlay_hints.rs"),
                ],
            ),
            (
                "crates/editor/src/element.rs:608".to_string(),
                vec![
                    Path::new(path!("/project")).join("crates/editor/src/element.rs:608"),
                    Path::new(path!("/project")).join("crates/editor/src/element.rs"),
                ],
            ),
            (missing_file_uri.clone(), Vec::new()),
            (
                "../outside/missing.md:2".to_string(),
                vec![
                    Path::new(path!("/project")).join("../outside/missing.md:2"),
                    Path::new(path!("/project")).join("../outside/missing.md"),
                ],
            ),
            (
                path!("/outside/missing.md").to_string(),
                vec![PathBuf::from(path!("/outside/missing.md"))],
            ),
            (
                path!("/project/src/missing.md").to_string(),
                vec![PathBuf::from(path!("/project/src/missing.md"))],
            ),
            (
                path!("/outside").to_string(),
                vec![PathBuf::from(path!("/outside"))],
            ),
        ] {
            let warnings = FileLinkWarningCapture::new();
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            let expected_warning = if url == missing_file_uri {
                format!(
                    "Could not resolve agent file link {:?} against project roots {:?}: {:?}: no matching file",
                    Path::new(path!("/outside/missing.md")),
                    [Path::new(path!("/project"))],
                    Path::new(path!("/outside/missing.md"))
                )
            } else {
                let failures = attempted_paths
                    .into_iter()
                    .map(|path| format!("{path:?}: no matching file"))
                    .collect::<Vec<_>>()
                    .join("; ");
                format!(
                    "Could not resolve agent file link {url:?} against project roots {:?}: {failures}",
                    [Path::new(path!("/project"))]
                )
            };
            assert_eq!(warnings.take(), [expected_warning], "{url}");
            workspace.read_with(cx, |workspace, cx| {
                assert!(workspace.active_item(cx).is_none());
                assert_eq!(workspace.notification_ids().len(), 0);
                assert_eq!(project.read(cx).worktrees(cx).count(), 1);
            });
            assert_eq!(cx.opened_url(), None);
            assert!(cx.pending_prompt().is_none());
        }

        let file_uri = url::Url::from_file_path(path!("/outside/notes.md")).unwrap();
        let literal_uri = Url::from_file_path(path!("/outside/a%20b.rs")).unwrap();
        let symlink_uri = Url::from_file_path(path!("/outside/notes-link.md")).unwrap();
        let mut opened_worktrees = HashMap::default();
        for (url, expected_path, expected_point) in [
            (
                literal_uri.to_string(),
                path!("/outside/a%20b.rs"),
                Point::new(0, 0),
            ),
            (
                format!("{}:2", path!("/outside/a%20b.rs")),
                path!("/outside/a b.rs"),
                Point::new(1, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                path!("/outside/literal.rs").to_string(),
                path!("/outside/literal.rs"),
                Point::new(0, 0),
            ),
            #[cfg(not(target_os = "windows"))]
            (
                "../outside/literal.rs:2".to_string(),
                path!("/outside/literal.rs:2"),
                Point::new(0, 0),
            ),
            (
                "../outside/notes.md:2:4".to_string(),
                path!("/outside/notes.md"),
                Point::new(1, 5),
            ),
            (
                format!("{}:3", path!("/outside/notes.md")),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
            (
                format!("{file_uri}#L2"),
                path!("/outside/notes.md"),
                Point::new(1, 0),
            ),
            (
                "../outside/notes.md#L3".to_string(),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
            (
                "../outside/a%20b.rs:2".to_string(),
                path!("/outside/a b.rs"),
                Point::new(1, 0),
            ),
            (
                format!("{}:2", path!("/outside/literal%20space.rs")),
                path!("/outside/literal%20space.rs"),
                Point::new(1, 0),
            ),
            (
                "../outside/x.rs/x.rs:2".to_string(),
                path!("/outside/x.rs/x.rs"),
                Point::new(1, 0),
            ),
            (
                format!("{symlink_uri}#L2"),
                path!("/outside/notes.md"),
                Point::new(1, 0),
            ),
            (
                "../outside/notes-link.md:3".to_string(),
                path!("/outside/notes.md"),
                Point::new(2, 0),
            ),
        ] {
            multi_workspace.update_in(cx, |_, window, cx| {
                open_link(SharedString::from(url.clone()), &workspace_weak, window, cx);
            });
            cx.run_until_parked();
            let editor = workspace.read_with(cx, |workspace, cx| {
                let item = workspace.active_item(cx).expect("file should be open");
                let project_path = item.project_path(cx).expect("item should have a path");
                let project = project.read(cx);
                assert_eq!(
                    project.absolute_path(&project_path, cx).as_deref(),
                    Some(Path::new(expected_path)),
                    "{url}"
                );
                assert!(project_path.path.is_empty());
                let worktree = project
                    .worktree_for_id(project_path.worktree_id, cx)
                    .unwrap();
                let worktree = worktree.read(cx);
                assert!(!worktree.is_visible());
                assert!(worktree.is_single_file());
                assert_eq!(worktree.abs_path().as_ref(), Path::new(expected_path));
                if let Some(previous_id) = opened_worktrees.insert(expected_path, worktree.id()) {
                    assert_eq!(previous_id, worktree.id());
                }
                assert_eq!(project.worktrees(cx).count(), 1 + opened_worktrees.len());
                assert_eq!(
                    project
                        .visible_worktrees(cx)
                        .map(|worktree| worktree.read(cx).id())
                        .collect::<Vec<_>>(),
                    visible_worktree_ids
                );
                assert_eq!(workspace.notification_ids().len(), 0);
                item.downcast::<Editor>().expect("should be an editor")
            });
            editor.update_in(cx, |editor, window, cx| {
                let snapshot = editor.snapshot(window, cx);
                assert_eq!(
                    editor.selections.newest::<Point>(&snapshot).head(),
                    expected_point,
                    "{url}"
                );
            });
            assert_eq!(cx.opened_url(), None);
            assert!(cx.pending_prompt().is_none());
        }
    }

    thread_local! {
        static FILE_LINK_WARNINGS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    struct FileLinkWarningCapture {
        previous_level: log::LevelFilter,
    }

    impl FileLinkWarningCapture {
        fn new() -> Self {
            static INSTALL_LOGGER: Once = Once::new();
            INSTALL_LOGGER.call_once(|| {
                log::set_logger(&FileLinkTestLogger)
                    .expect("failed to install file-link test logger");
            });
            let previous_level = log::max_level();
            assert!(FILE_LINK_WARNINGS.replace(Some(Vec::new())).is_none());
            log::set_max_level(previous_level.max(log::LevelFilter::Warn));
            Self { previous_level }
        }

        fn take(&self) -> Vec<String> {
            FILE_LINK_WARNINGS.with_borrow_mut(|warnings| {
                std::mem::take(warnings.as_mut().expect("warning capture should be active"))
            })
        }
    }

    impl Drop for FileLinkWarningCapture {
        fn drop(&mut self) {
            drop(FILE_LINK_WARNINGS.take());
            log::set_max_level(self.previous_level);
        }
    }

    struct FileLinkTestLogger;

    impl log::Log for FileLinkTestLogger {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.level() <= log::max_level()
        }

        fn log(&self, record: &log::Record<'_>) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let captured = FILE_LINK_WARNINGS.with_borrow_mut(|warnings| {
                if record.level() == log::Level::Warn
                    && let Some(warnings) = warnings
                {
                    warnings.push(record.args().to_string());
                    true
                } else {
                    false
                }
            });
            if !captured {
                eprintln!("{} {}: {}", record.level(), record.target(), record.args());
            }
        }

        fn flush(&self) {}
    }

    #[gpui::test]
    async fn test_open_tool_call_location_without_resolved_buffer(cx: &mut gpui::TestAppContext) {
        use agent_client_protocol::v1::schema as acp;

        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({"notes.txt": "first\nsecond\nthird\n"}),
        )
        .await;
        fs.insert_file(
            path!("/project/screenshot.png"),
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01".to_vec(),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |workspace, _| workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = cx.new(|cx| crate::AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let connection = acp_thread::StubAgentConnection::new();
        crate::test_support::open_thread_with_connection(&panel, connection.clone(), cx);
        let session_id = crate::test_support::active_session_id(&panel, cx);
        let thread_view = panel.read_with(cx, |panel, cx| {
            panel.active_thread_view(cx).expect("active thread view")
        });

        let send_read =
            |id: &'static str, path: &str, line: Option<u32>, cx: &mut gpui::VisualTestContext| {
                cx.update(|_window, cx| {
                    connection.send_update(
                        session_id.clone(),
                        acp::SessionUpdate::ToolCall(
                            acp::ToolCall::new(acp::ToolCallId::new(id), "Read")
                                .kind(acp::ToolKind::Read)
                                .locations(vec![acp::ToolCallLocation::new(path).line(line)]),
                        ),
                        cx,
                    );
                });
                thread_view.read_with(cx, |thread_view, cx| {
                    thread_view
                        .thread
                        .read(cx)
                        .tool_call(&acp_v2::ToolCallId::new(id))
                        .expect("tool call")
                        .0
                })
            };
        let open_location = |entry_ix: usize, cx: &mut gpui::VisualTestContext| {
            thread_view.update_in(cx, |thread_view, window, cx| {
                thread_view.open_tool_call_location(entry_ix, 0, window, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_item(cx).expect("location should open")
            })
        };

        let image_ix = send_read("read-image", path!("/project/screenshot.png"), None, cx);
        cx.run_until_parked();
        thread_view.read_with(cx, |thread_view, cx| {
            let (_, resolved) = thread_view.thread.read(cx).entries()[image_ix]
                .location(0)
                .expect("location");
            assert!(resolved.is_none(), "binary files never resolve to a buffer");
        });
        let item = open_location(image_ix, cx);
        cx.read(|cx| {
            assert_eq!(item.tab_content_text(0, cx), "screenshot.png");
            assert!(item.downcast::<Editor>().is_none());
        });

        // Clicking before resolution finishes still opens the reported line.
        let text_ix = send_read("read-text", path!("/project/notes.txt"), Some(2), cx);
        let editor = open_location(text_ix, cx)
            .downcast::<Editor>()
            .expect("text file should open in an editor");
        editor.update_in(cx, |editor, window, cx| {
            let snapshot = editor.snapshot(window, cx);
            assert_eq!(
                editor.selections.newest::<Point>(&snapshot).head(),
                Point::new(1, 0)
            );
        });
    }
}

const FAST_MODE_WARNING_NAMESPACE: &str = "fast-mode-warning-dismissed";

fn fast_mode_warning_id(
    provider_id: &LanguageModelProviderId,
    model_id: &LanguageModelId,
) -> String {
    format!("{}:{}", provider_id.0, model_id.0)
}

fn fast_mode_warning_dismissed(
    provider_id: &LanguageModelProviderId,
    model_id: &LanguageModelId,
    cx: &App,
) -> bool {
    KeyValueStore::global(cx)
        .scoped(FAST_MODE_WARNING_NAMESPACE)
        .read(&fast_mode_warning_id(provider_id, model_id))
        .log_err()
        .flatten()
        .is_some()
}

fn set_fast_mode_warning_dismissed(
    provider_id: &LanguageModelProviderId,
    model_id: &LanguageModelId,
    cx: &mut App,
) {
    let key = fast_mode_warning_id(provider_id, model_id);
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.scoped(FAST_MODE_WARNING_NAMESPACE)
            .write(key, "1".to_string())
            .await
            .log_err();
    })
    .detach();
}

pub(crate) fn reset_fast_mode_warnings(cx: &mut App) {
    let kvp = KeyValueStore::global(cx);
    cx.background_spawn(async move {
        kvp.scoped(FAST_MODE_WARNING_NAMESPACE)
            .delete_all()
            .await
            .log_err();
    })
    .detach();
}
