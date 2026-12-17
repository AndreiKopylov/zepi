use super::{AgentThreadEntry, AssistantMessageChunk, ToolCallStatus};
use acp_thread::MessageContent;
use gpui::{App, Pixels, px};

fn text_lines(text: &str, columns: usize) -> usize {
    let mut in_code = false;
    let mut lines = 0;
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_code = !in_code;
            lines += 1;
        } else if in_code || line.starts_with('|') {
            lines += 1;
        } else {
            lines += line.chars().count().div_ceil(columns).max(1);
        }
    }
    lines
}

pub(super) fn estimate(
    entries: &[AgentThreadEntry],
    width: Pixels,
    rem: Pixels,
    expanded: impl Fn(usize) -> bool,
    cx: &App,
) -> Vec<Pixels> {
    let columns = ((width / rem - 3.) * 2.).max(1.) as usize;
    let content_height = |content: &MessageContent| {
        let lines: usize = content
            .blocks()
            .map(|block| {
                block.text_content(cx).map_or(4, |text| text_lines(text, columns))
            })
            .sum();
        rem * (lines as f32 * 1.5)
    };
    let mut activity = None;
    let mut heights = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let mut height = px(0.);
        // Only the first tool or thought in a turn contributes an Activity header.
        let mut show_activity = || {
            *activity.get_or_insert_with(|| {
                height += rem * 3.25;
                expanded(index)
            })
        };
        match entry {
            AgentThreadEntry::UserMessage(message) => {
                activity = None;
                if !message.content.source_blocks().is_empty() {
                    height += rem * 4. + content_height(&message.content);
                }
            }
            AgentThreadEntry::ToolCall(tool) => {
                if show_activity()
                    || matches!(tool.status(), ToolCallStatus::WaitingForConfirmation { .. })
                {
                    height += rem * 5.;
                }
            }
            AgentThreadEntry::AssistantMessage(message) => {
                let mut body = px(0.);
                for chunk in &message.chunks {
                    let block = match chunk {
                        AssistantMessageChunk::Thought { .. } if !show_activity() => continue,
                        AssistantMessageChunk::Thought { block, .. }
                        | AssistantMessageChunk::Message { block, .. } => block,
                    };
                    if block.visible_content(cx) {
                        body += content_height(block) + rem * 0.75;
                    }
                }
                if body > px(0.) {
                    height += body + rem * 2.;
                }
            }
            _ => height += rem * 8.,
        }
        heights.push(height);
    }
    heights
}

#[cfg(test)]
mod tests {
    use super::*;
    use acp_thread::{AssistantMessage, MessageIdentity};
    use language::LanguageRegistry;
    use std::sync::Arc;
    use util::paths::PathStyle;

    #[gpui::test]
    fn collapsed_activity_keeps_one_header_and_the_visible_reply(cx: &mut gpui::TestAppContext) {
        crate::test_support::init_test(cx);
        cx.update(|cx| {
            let registry = Arc::new(LanguageRegistry::test(cx.background_executor().clone()));
            let reply = AssistantMessageChunk::from_str("reply", &registry, PathStyle::local(), cx);
            let mut thought = || AssistantMessageChunk::Thought {
                identity: MessageIdentity::Legacy(None),
                meta: None,
                block: MessageContent::new("hidden".into(), &registry, PathStyle::local(), cx),
            };
            let message = |chunks| AgentThreadEntry::AssistantMessage(AssistantMessage {
                chunks,
                indented: false,
                is_subagent_output: false,
            });
            let entries = [
                message(vec![thought()]),
                message(vec![thought()]),
                message(vec![thought(), reply]),
            ];
            let heights = estimate(&entries, px(400.), px(16.), |_| false, cx);
            assert!(heights[0] > px(0.));
            assert_eq!(heights[1], px(0.));
            assert!(heights[2] > px(0.));
            let open = estimate(&entries, px(400.), px(16.), |_| true, cx);
            assert!(open[1] > px(0.));
            assert!(open[2] > heights[2]);
        });
    }

    #[test]
    fn estimates_wrapped_prose_but_counts_code_and_table_rows_once() {
        assert_eq!(text_lines("пример\n\nтекст", 6), 3);
        assert_eq!(text_lines("пример\n\nтекст", 3), 5);
        assert_eq!(text_lines("```rs\nlet value = 42;\n```\n| column | value |", 4), 4);
    }
}
