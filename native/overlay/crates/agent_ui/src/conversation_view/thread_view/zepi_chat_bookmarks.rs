use std::{cell::Cell, collections::HashMap, ops::Range};

use acp_thread::MessageContentVersion;
use editor::{DisplayPoint, MultiBufferOffset, display_map::DisplaySnapshot};
use text::Bias;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ui::ButtonLike;

use super::zepi_chat_navigation::{
    ACTIVE_MARK_HEIGHT, ACTIVE_MARK_WIDTH, MARK_HEIGHT, MARK_WIDTH, navigation_prompt,
};
use super::*;

const NAMESPACE: &str = "zepi-chat-bookmarks-v1";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum MarkColor {
    Cyan,
    Orange,
    Yellow,
    Purple,
    Green,
}

impl MarkColor {
    const ALL: [Self; 5] = [
        Self::Green,
        Self::Orange,
        Self::Yellow,
        Self::Cyan,
        Self::Purple,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Cyan => "Cyan",
            Self::Orange => "Orange",
            Self::Yellow => "Yellow",
            Self::Purple => "Purple",
            Self::Green => "Green",
        }
    }

    fn paint(self) -> gpui::Hsla {
        gpui::rgb(match self {
            Self::Cyan => 0x23bacb,
            Self::Orange => 0xf79245,
            Self::Yellow => 0xd9ba32,
            Self::Purple => 0xad7cf1,
            Self::Green => 0x58b86b,
        })
        .into()
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct Anchor {
    message_id: String,
    source_digest: [u8; 32],
    range: Range<usize>,
}

impl Anchor {
    fn new(message_id: &str, source: &str, range: Range<usize>) -> Option<Self> {
        if source.get(range.clone())?.is_empty() {
            return None;
        }
        Some(Self {
            message_id: message_id.to_owned(),
            source_digest: Sha256::digest(source.as_bytes()).into(),
            range,
        })
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.message_id == other.message_id
            && self.source_digest == other.source_digest
            && self.range.start < other.range.end
            && other.range.start < self.range.end
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Bookmark {
    anchor: Anchor,
    color: MarkColor,
}

#[derive(Clone)]
pub(super) struct BookmarkLink {
    pub(super) anchor: Anchor,
    pub(super) label: SharedString,
    pub(super) color: gpui::Hsla,
}

#[derive(Clone, PartialEq, Eq)]
enum BookmarkTarget {
    Reply(Entity<Markdown>),
    Prompt(Entity<Editor>),
}

impl BookmarkTarget {
    fn entity_id(&self) -> gpui::EntityId {
        match self {
            Self::Reply(markdown) => markdown.entity_id(),
            Self::Prompt(editor) => editor.entity_id(),
        }
    }
}

struct ResolvedBookmark {
    bookmark: Bookmark,
    entry: usize,
    target: BookmarkTarget,
    label: SharedString,
    span: Rc<Cell<Option<(Pixels, Pixels)>>>,
}

fn bookmark_top_in_range(
    item: gpui::Bounds<Pixels>,
    visible_y: Range<Pixels>,
    (top_offset, bottom_offset): (Pixels, Pixels),
) -> Option<Pixels> {
    let top = item.top() + top_offset;
    let bottom = item.top() + bottom_offset;
    (top.max(visible_y.start).max(item.top()) < bottom.min(visible_y.end).min(item.bottom()))
        .then_some(top)
}

impl ResolvedBookmark {
    fn tracking_top(&self, list: &ListState, own_prompt_is_current: bool) -> Option<Pixels> {
        let item = list.bounds_for_item(self.entry)?;
        let viewport = list.viewport_bounds();
        // Keep the passed fragment active until its prompt leaves the viewport.
        let top = if own_prompt_is_current {
            item.top()
        } else {
            viewport.top()
        };
        bookmark_top_in_range(item, top..viewport.bottom(), self.span.get()?)
    }
}

#[derive(Default)]
pub(super) struct ChatBookmarks {
    session: Option<String>,
    stored: Vec<Bookmark>,
    resolved: Vec<ResolvedBookmark>,
    pinned: Option<Anchor>,
    current: Option<Anchor>,
    pending_prompt_jump: Option<Anchor>,
}

impl ChatBookmarks {
    pub(super) fn entries(&self) -> impl Iterator<Item = usize> + '_ {
        self.resolved.iter().map(|target| target.entry)
    }

    pub(super) fn link(&self, row: usize, label_limit: usize) -> BookmarkLink {
        let target = &self.resolved[row];
        BookmarkLink {
            anchor: target.bookmark.anchor.clone(),
            label: target
                .label
                .chars()
                .take(label_limit)
                .collect::<String>()
                .into(),
            color: target.bookmark.color.paint(),
        }
    }

    pub(super) fn clear_pin(&mut self) {
        self.pinned = None;
    }

    pub(super) fn pinned_row(&self, list: &ListState) -> Option<usize> {
        let anchor = self.pinned.as_ref()?;
        self.resolved.iter().position(|target| {
            &target.bookmark.anchor == anchor && target.tracking_top(list, false).is_some()
        })
    }

    pub(super) fn tracking_rows<'a>(
        &'a self,
        list: &'a ListState,
        prompt_entry: Option<usize>,
    ) -> impl Iterator<Item = (usize, usize, Pixels)> + 'a {
        self.resolved
            .iter()
            .enumerate()
            .filter_map(move |(row, target)| {
                let top = target.tracking_top(list, prompt_entry == Some(target.entry))?;
                Some((row, target.entry, top))
            })
    }

    pub(super) fn current_row(&self) -> Option<usize> {
        self.resolved
            .iter()
            .position(|target| Some(&target.bookmark.anchor) == self.current.as_ref())
    }

    pub(super) fn set_current_row(&mut self, row: Option<usize>) {
        self.current = row.map(|row| self.resolved[row].bookmark.anchor.clone());
    }
}

fn read_bookmarks(session: &str, cx: &App) -> anyhow::Result<Vec<Bookmark>> {
    Ok(
        match crate::zepi_session_store::read(NAMESPACE, session, cx)? {
            Some(json) => serde_json::from_str(&json)?,
            None => Vec::new(),
        },
    )
}

#[derive(Clone, Copy)]
struct BookmarkText<'a> {
    text: &'a str,
    prompt_text_ranges: Option<&'a [Range<usize>]>,
}

impl<'a> BookmarkText<'a> {
    fn reply(text: &'a str) -> Self {
        Self {
            text,
            prompt_text_ranges: None,
        }
    }

    fn selected(self, range: &Range<usize>) -> Option<&'a str> {
        if let Some(allowed) = self.prompt_text_ranges
            && !allowed
                .iter()
                .any(|text| text.start <= range.start && range.end <= text.end)
        {
            return None;
        }
        self.text.get(range.clone()).filter(|text| !text.is_empty())
    }
}

fn prompt_matches(editor: &Editor, anchor: &Anchor, cx: &App) -> bool {
    let source = editor.text(cx);
    let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    digest == anchor.source_digest && source.get(anchor.range.clone()).is_some()
}

fn resolve_anchors<'a, T: Clone>(
    bookmarks: &[Bookmark],
    sources: impl Iterator<Item = (&'a str, BookmarkText<'a>, T)>,
) -> Vec<(Bookmark, T, SharedString)> {
    let mut matched = vec![(false, None); bookmarks.len()];
    for (id, source, target) in sources {
        if !bookmarks
            .iter()
            .any(|bookmark| bookmark.anchor.message_id == id)
        {
            continue;
        }
        let digest: [u8; 32] = Sha256::digest(source.text.as_bytes()).into();
        for (bookmark, (seen, resolved)) in bookmarks.iter().zip(&mut matched) {
            let anchor = &bookmark.anchor;
            if anchor.message_id == id
                && anchor.source_digest == digest
                && let Some(text) = source.selected(&anchor.range)
            {
                *resolved = (!*seen).then(|| {
                    let label = text
                        .split_whitespace()
                        .join(" ")
                        .chars()
                        .take(180)
                        .collect::<String>();
                    (target.clone(), label.into())
                });
                *seen = true;
            }
        }
    }
    bookmarks
        .iter()
        .zip(matched)
        .filter_map(|(bookmark, (_, resolved))| {
            let (target, label) = resolved?;
            Some((bookmark.clone(), target, label))
        })
        .collect()
}

impl ThreadView {
    fn bookmark_sources<'a>(
        &'a self,
        cx: &'a App,
        include: impl Fn(usize, &str) -> bool + Copy + 'a,
    ) -> impl Iterator<Item = (&'a str, BookmarkText<'a>, (usize, BookmarkTarget))> + 'a {
        let thread = self.thread.read(cx);
        let views = self.entry_view_state.read(cx);
        let entries = thread.entries().iter().enumerate();
        let prompts = entries.clone().filter_map(move |(entry, item)| {
            let id = thread.zepi_saved_message_id(&item.user_message()?.identity)?;
            if !include(entry, id) {
                return None;
            }
            let content = navigation_prompt(item)?;
            let crate::entry_view_state::Entry::UserMessage {
                editor,
                synced_source_version,
            } = views.entry(entry)?
            else {
                return None;
            };
            if *synced_source_version != content.source_version() {
                return None;
            }
            let editor = editor.read(cx);
            let (text, ranges) = editor.saved_prompt_text()?;
            Some((
                id,
                BookmarkText {
                    text,
                    prompt_text_ranges: Some(ranges),
                },
                (entry, BookmarkTarget::Prompt(editor.editor().clone())),
            ))
        });
        let replies = entries.flat_map(move |(entry, item)| {
            let chunks = match item {
                AgentThreadEntry::AssistantMessage(message) => message.chunks.as_slice(),
                _ => &[],
            };
            chunks.iter().flat_map(move |chunk| {
                let response = match chunk {
                    AssistantMessageChunk::Message {
                        identity, block, ..
                    } => thread
                        .zepi_saved_message_id(identity)
                        .filter(|id| include(entry, id))
                        .map(|id| (id, block)),
                    _ => None,
                };
                response.into_iter().flat_map(move |(id, block)| {
                    block
                        .markdowns()
                        .filter(move |markdown| !thread.has_pending_markdown_text(markdown))
                        .map(move |markdown| {
                            (
                                id,
                                BookmarkText::reply(markdown.read(cx).source().as_ref()),
                                (entry, BookmarkTarget::Reply(markdown.clone())),
                            )
                        })
                })
            })
        });
        prompts.chain(replies)
    }

    fn resolve_chat_bookmarks(
        &self,
        bookmarks: &[Bookmark],
        cx: &App,
    ) -> Vec<(Bookmark, (usize, BookmarkTarget), SharedString)> {
        resolve_anchors(
            bookmarks,
            self.bookmark_sources(cx, |_, id| {
                bookmarks
                    .iter()
                    .any(|bookmark| bookmark.anchor.message_id == id)
            }),
        )
    }

    pub(super) fn refresh_chat_bookmarks(&mut self, cx: &App) {
        if !self.supports_chat_navigation() {
            self.chat_bookmarks = ChatBookmarks::default();
            return;
        }
        let thread = self.thread.read(cx);
        let session = thread.session_id().to_string();
        if self.chat_bookmarks.session.as_ref() != Some(&session) {
            self.chat_bookmarks.stored = read_bookmarks(&session, cx).log_err().unwrap_or_default();
            self.chat_bookmarks.session = Some(session);
        }
        let mut previous: HashMap<_, _> = self
            .chat_bookmarks
            .resolved
            .drain(..)
            .map(|target| {
                (
                    (target.bookmark.anchor, target.target.entity_id()),
                    target.span,
                )
            })
            .collect();
        let stored = &self.chat_bookmarks.stored;
        self.chat_bookmarks.resolved = if stored.is_empty() {
            Vec::new()
        } else {
            self.resolve_chat_bookmarks(stored, cx)
                .into_iter()
                .map(|(bookmark, (entry, target), label)| ResolvedBookmark {
                    span: previous
                        .remove(&(bookmark.anchor.clone(), target.entity_id()))
                        .unwrap_or_default(),
                    bookmark,
                    entry,
                    target,
                    label,
                })
                .collect()
        };
        self.chat_bookmarks.resolved.sort_by_key(|target| {
            (
                target.entry,
                target.target.entity_id(),
                target.bookmark.anchor.range.start,
            )
        });
    }

    pub(super) fn render_prompt_bookmarks(
        &self,
        entry: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.supports_chat_navigation() {
            return None;
        }
        let message_editor = self
            .entry_view_state
            .read(cx)
            .entry(entry)?
            .message_editor()?
            .clone();
        let editor = message_editor.read(cx).editor().clone();
        let mut spans = Vec::new();
        let mut highlights = Vec::new();
        let marks = self.chat_bookmarks.resolved.iter().filter(|target| {
            target.entry == entry && target.target.entity_id() == editor.entity_id()
        });
        let mut source = None;
        for mark in marks {
            let (source, digest) = source.get_or_insert_with(|| {
                let text = editor.read(cx).text(cx);
                let digest: [u8; 32] = Sha256::digest(text.as_bytes()).into();
                (text, digest)
            });
            let anchor = &mark.bookmark.anchor;
            if *digest != anchor.source_digest {
                mark.span.set(None);
                continue;
            }
            let Some(fragment) = source.get(anchor.range.clone()) else {
                continue;
            };
            let Some((last, _)) = fragment.char_indices().next_back() else {
                continue;
            };
            let active = Some(anchor) == self.chat_bookmarks.current.as_ref();
            let jump = (Some(anchor) == self.chat_bookmarks.pending_prompt_jump.as_ref())
                .then(|| anchor.clone());
            highlights.push((
                anchor.range.clone(),
                mark.bookmark
                    .color
                    .paint()
                    .opacity(if active { 0.58 } else { 0.38 }),
            ));
            spans.push((
                anchor.range.start,
                anchor.range.start + last,
                mark.span.clone(),
                jump,
            ));
        }
        message_editor.update(cx, |editor, cx| {
            editor.set_prompt_mark_highlights(highlights, cx)
        });
        if spans.is_empty() {
            return None;
        }
        let list = self.list_state.clone();
        let view = cx.weak_entity();
        Some(
            gpui::canvas(
                move |_, window, cx| {
                    editor.update(cx, |editor, cx| {
                        let Some(bounds) = editor.last_bounds().copied() else {
                            return Vec::new();
                        };
                        let snapshot = editor.snapshot(window, cx);
                        let buffer = snapshot.buffer_snapshot();
                        let line_height = editor
                            .style(cx)
                            .text
                            .line_height_in_pixels(window.rem_size());
                        spans
                            .into_iter()
                            .map(|(start, last, span, jump)| {
                                let top = editor.to_pixel_point(
                                    buffer.anchor_after(MultiBufferOffset(start)),
                                    &snapshot,
                                    window,
                                    cx,
                                );
                                let bottom = editor.to_pixel_point(
                                    buffer.anchor_after(MultiBufferOffset(last)),
                                    &snapshot,
                                    window,
                                    cx,
                                );
                                let edges = top.zip(bottom).map(|(top, bottom)| {
                                    (bounds.top() + top.y, bounds.top() + bottom.y + line_height)
                                });
                                (span, jump, edges)
                            })
                            .collect::<Vec<_>>()
                    })
                },
                move |_, spans, _, cx| {
                    let Some(item) = list.bounds_for_item(entry) else {
                        return;
                    };
                    let viewport = list.viewport_bounds();
                    let mut redraw = false;
                    let mut jump = None;
                    for (span, pending, edges) in spans {
                        let offsets =
                            edges.map(|(top, bottom)| (top - item.top(), bottom - item.top()));
                        redraw |= span.replace(offsets) != offsets;
                        if let Some((anchor, (top, _))) = pending.zip(offsets) {
                            let y = item.top() + top;
                            let offset = (!(viewport.top() <= y && y < viewport.bottom()))
                                .then(|| (top - px(12.)).max(px(0.)));
                            jump = Some((anchor, offset));
                        }
                    }
                    if redraw || jump.is_some() {
                        cx.defer(move |cx| {
                            view.update(cx, |view, cx| {
                                if let Some((anchor, offset)) = jump
                                    && view.chat_bookmarks.pending_prompt_jump.as_ref()
                                        == Some(&anchor)
                                {
                                    view.chat_bookmarks.pending_prompt_jump = None;
                                    if let Some(offset_in_item) = offset {
                                        view.list_state.scroll_to(ListOffset {
                                            item_ix: entry,
                                            offset_in_item,
                                        });
                                    }
                                }
                                cx.notify();
                            })
                            .ok();
                        });
                    }
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .into_any_element(),
        )
    }

    pub(super) fn with_chat_bookmark_highlights(
        &self,
        element: MarkdownElement,
        entry: usize,
        markdown: &Entity<Markdown>,
        cx: &Context<Self>,
    ) -> MarkdownElement {
        let current = self.chat_bookmarks.current.as_ref();
        let mut spans = Vec::new();
        let highlights: Vec<_> = self
            .chat_bookmarks
            .resolved
            .iter()
            .filter(|target| target.target.entity_id() == markdown.entity_id())
            .map(|target| {
                let anchor = Some(&target.bookmark.anchor);
                let active = anchor == current;
                spans.push((
                    target.span.clone(),
                    !active && anchor == self.chat_bookmarks.pinned.as_ref(),
                ));
                (
                    target.bookmark.anchor.range.clone(),
                    target
                        .bookmark
                        .color
                        .paint()
                        .opacity(if active { 0.58 } else { 0.38 }),
                )
            })
            .collect();
        if highlights.is_empty() {
            return element;
        }
        let view = cx.entity().entity_id();
        let list = self.list_state.clone();
        element
            .source_highlights(highlights)
            .on_source_highlight_layout(move |layout, cx| {
                let Some(item) = list.bounds_for_item(entry) else {
                    return;
                };
                let viewport = list.viewport_bounds();
                let mut redraw = false;
                for ((span, waiting_for_jump), bounds) in spans.iter().zip(layout) {
                    let offsets =
                        bounds.map(|(top, bottom)| (top - item.top(), bottom - item.top()));
                    redraw |= span.replace(offsets) != offsets
                        || (*waiting_for_jump
                            && offsets.is_some_and(|offsets| {
                                bookmark_top_in_range(
                                    item,
                                    viewport.top()..viewport.bottom(),
                                    offsets,
                                )
                                .is_some()
                            }));
                }
                if redraw {
                    cx.defer(move |cx| cx.notify(view));
                }
            })
    }

    pub(super) fn chat_bookmark_menu(
        &self,
        menu: ContextMenu,
        entry: usize,
        markdown: &Entity<Markdown>,
        thread_view: WeakEntity<Self>,
        cx: &App,
    ) -> ContextMenu {
        if !self.supports_chat_navigation() {
            return menu;
        }
        let Some((id, source, (_, target))) = self.bookmark_sources(cx, |ix, _| ix == entry).find(
            |(_, _, (_, target))| matches!(target, BookmarkTarget::Reply(md) if md == markdown),
        ) else {
            return menu;
        };
        let md = markdown.read(cx);
        self.bookmark_menu(
            menu,
            (id, source.text, target),
            md.context_menu_source_range(),
            md.context_menu_source_index(),
            thread_view,
            cx,
        )
    }

    pub(crate) fn prompt_bookmark_menu(
        &self,
        menu: ContextMenu,
        entry: usize,
        editor: &Editor,
        point: DisplayPoint,
        snapshot: &DisplaySnapshot,
        thread_view: WeakEntity<Self>,
        cx: &App,
    ) -> ContextMenu {
        if !self.supports_chat_navigation() {
            return menu;
        }
        let Some((id, source, (_, target))) = self
            .bookmark_sources(cx, |ix, _| ix == entry)
            .find(|(_, _, (_, target))| matches!(target, BookmarkTarget::Prompt(_)))
        else {
            return menu;
        };
        if editor.text(cx) != source.text {
            return menu;
        }
        let selection = editor.selections.newest::<MultiBufferOffset>(snapshot);
        let selection = (!selection.is_empty()).then_some(selection.start.0..selection.end.0);
        let clicked = point.to_offset(snapshot, Bias::Left).0;
        self.bookmark_menu(
            menu,
            (id, source.text, target),
            selection,
            Some(clicked),
            thread_view,
            cx,
        )
    }

    fn bookmark_menu(
        &self,
        menu: ContextMenu,
        (id, source, target): (&str, &str, BookmarkTarget),
        selection: Option<Range<usize>>,
        clicked: Option<usize>,
        thread_view: WeakEntity<Self>,
        cx: &App,
    ) -> ContextMenu {
        let clicked = clicked.and_then(|start| {
            let len = source.get(start..)?.chars().next()?.len_utf8();
            Some(start..start + len)
        });
        let remove = selection
            .clone()
            .into_iter()
            .chain(clicked)
            .filter_map(|range| Anchor::new(id, source, range))
            .find(|anchor| {
                self.chat_bookmarks
                    .resolved
                    .iter()
                    .any(|entry| entry.target == target && anchor.overlaps(&entry.bookmark.anchor))
            });
        let mark = selection.and_then(|range| {
            if source.get(range.clone())?.trim().is_empty() {
                return None;
            }
            let bookmark = Bookmark {
                anchor: Anchor::new(id, source, range)?,
                color: MarkColor::Green,
            };
            let resolved = self.resolve_chat_bookmarks(std::slice::from_ref(&bookmark), cx);
            resolved
                .first()
                .filter(|(_, (_, resolved), _)| *resolved == target)?;
            Some(bookmark.anchor)
        });
        let session = self.thread.read(cx).session_id().to_string();
        menu.when_some(mark, |menu, anchor| {
            let thread_view = thread_view.clone();
            let session = session.clone();
            menu.submenu("Mark Selection", move |menu, _, _| {
                MarkColor::ALL.into_iter().fold(menu, |menu, color| {
                    let thread_view = thread_view.clone();
                    let session = session.clone();
                    let anchor = anchor.clone();
                    menu.item(
                        ContextMenuEntry::new(color.name())
                            .icon(IconName::Bookmark)
                            .icon_color(Color::Custom(color.paint()))
                            .handler(move |window, cx| {
                                thread_view
                                    .update(cx, |view, cx| {
                                        view.edit_chat_bookmark(
                                            &session,
                                            &anchor,
                                            Some(color),
                                            window,
                                            cx,
                                        )
                                    })
                                    .ok();
                            }),
                    )
                })
            })
        })
        .when_some(remove, |menu, anchor| {
            menu.entry("Remove Selection Marks", None, move |window, cx| {
                thread_view
                    .update(cx, |view, cx| {
                        view.edit_chat_bookmark(&session, &anchor, None, window, cx)
                    })
                    .ok();
            })
        })
    }

    fn edit_chat_bookmark(
        &mut self,
        session: &str,
        anchor: &Anchor,
        color: Option<MarkColor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let thread = self.thread.read(cx);
        if !self.supports_chat_navigation() || thread.session_id().to_string() != session {
            return;
        }
        let bookmark = Bookmark {
            anchor: anchor.clone(),
            color: color.unwrap_or(MarkColor::Green),
        };
        let Some((_, (_, target), _)) = self
            .resolve_chat_bookmarks(std::slice::from_ref(&bookmark), cx)
            .pop()
        else {
            return;
        };
        if let BookmarkTarget::Prompt(editor) = &target
            && !prompt_matches(editor.read(cx), anchor, cx)
        {
            return;
        }
        let Some(mut stored) = read_bookmarks(session, cx).log_err() else {
            return;
        };
        if color.is_some() {
            stored.retain(|stored| stored.anchor != *anchor);
            stored.push(bookmark);
        } else {
            stored.retain(|stored| !stored.anchor.overlaps(anchor));
        }
        match target {
            BookmarkTarget::Reply(markdown) => {
                markdown.update(cx, |md, cx| md.clear_selection(cx));
            }
            BookmarkTarget::Prompt(editor) => editor.update(cx, |editor, cx| {
                let snapshot = editor.display_snapshot(cx);
                let end = editor
                    .selections
                    .newest::<MultiBufferOffset>(&snapshot)
                    .head();
                editor.change_selections(
                    editor::SelectionEffects::no_scroll(),
                    window,
                    cx,
                    |selections| {
                        selections.select_ranges([end..end]);
                    },
                );
            }),
        }
        self.save_chat_bookmarks(session, stored, cx);
    }

    pub(crate) fn has_chat_bookmarks(&self, cx: &App) -> bool {
        let session = self.thread.read(cx).session_id().to_string();
        read_bookmarks(&session, cx)
            .log_err()
            .is_some_and(|stored| !stored.is_empty())
    }

    pub(crate) fn confirm_remove_chat_bookmarks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_chat_navigation() || !self.has_chat_bookmarks(cx) {
            return;
        }
        let session = self.thread.read(cx).session_id().to_string();
        let confirmation = window.prompt(
            gpui::PromptLevel::Warning,
            "Remove all selection marks?",
            Some("This removes every mark in the current chat. Conversation history is kept."),
            &["Remove All Marks", "Cancel"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if confirmation.await != Ok(0) {
                return;
            }
            let _ = view.update(cx, |view, cx| {
                if view.thread.read(cx).session_id().to_string() == session {
                    view.save_chat_bookmarks(&session, Vec::new(), cx);
                }
            });
        })
        .detach();
    }

    fn save_chat_bookmarks(
        &mut self,
        session: &str,
        stored: Vec<Bookmark>,
        cx: &mut Context<Self>,
    ) {
        let Some(json) = serde_json::to_string(&stored).log_err() else {
            return;
        };
        self.chat_bookmarks.stored = stored;
        let save = crate::zepi_session_store::write(NAMESPACE, session.to_owned(), json, cx);
        cx.spawn(async move |_, _| {
            if let Err(error) = save.await {
                log::error!("Could not save chat marks: {error}");
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn jump_to_chat_bookmark(&mut self, anchor: &Anchor, cx: &mut Context<Self>) {
        let bookmark = Bookmark {
            anchor: anchor.clone(),
            color: MarkColor::Cyan,
        };
        let Some((_, (entry, target), _)) = self.resolve_chat_bookmarks(&[bookmark], cx).pop()
        else {
            return;
        };
        if let BookmarkTarget::Prompt(editor) = &target
            && !prompt_matches(editor.read(cx), anchor, cx)
        {
            return;
        }
        self.chat_navigation.clear_pin();
        self.chat_bookmarks.pinned = Some(anchor.clone());
        self.list_state.pause_following_tail();
        let viewport = self.list_state.viewport_bounds();
        if !self
            .list_state
            .bounds_for_item(entry)
            .is_some_and(|bounds| {
                bounds.top() < viewport.bottom() && bounds.bottom() > viewport.top()
            })
        {
            self.scroll_to_entry(entry, cx);
        }
        self.chat_bookmarks.pending_prompt_jump = None;
        match target {
            BookmarkTarget::Reply(markdown) => markdown.update(cx, |md, cx| {
                md.request_autoscroll_to_source_index(anchor.range.start, cx)
            }),
            BookmarkTarget::Prompt(_) => {
                self.chat_bookmarks.pending_prompt_jump = Some(anchor.clone());
            }
        }
        cx.notify();
    }

    pub(super) fn render_chat_bookmark_mark(
        &self,
        button: ButtonLike,
        marks: &[usize],
        prompts: Vec<(usize, MessageContentVersion, SharedString)>,
        (prompt_color, active_slot): (Option<gpui::Hsla>, bool),
        active: Option<usize>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let active = active.filter(|row| marks.contains(row));
        let group: Vec<_> = marks
            .iter()
            .map(|&ix| {
                let mut link = self.chat_bookmarks.link(ix, 62);
                if active == Some(ix) {
                    link.label = format!("✓ {}", link.label).into();
                }
                link
            })
            .collect();
        let thread_view = cx.weak_entity();
        let label = if group.len() == 1 && prompts.is_empty() {
            group[0].label.clone()
        } else if prompts.is_empty() {
            format!("{} selection marks", group.len()).into()
        } else {
            format!("{} minimap items", group.len() + prompts.len()).into()
        };
        let id = button.id().clone();
        let highlighted = active.is_some() || active_slot;
        let mut colors: Vec<_> = prompt_color.into_iter().collect();
        for mark in &group {
            if !colors.contains(&mark.color) {
                colors.push(mark.color);
            }
        }
        let button = button.aria_label(label).child(
            h_flex().w_full().justify_end().child(
                h_flex()
                    .w(px(if highlighted {
                        ACTIVE_MARK_WIDTH
                    } else {
                        MARK_WIDTH
                    }))
                    .h(px(if highlighted {
                        ACTIVE_MARK_HEIGHT
                    } else {
                        MARK_HEIGHT
                    }))
                    .children(
                        colors
                            .into_iter()
                            .map(|color| div().flex_1().h_full().bg(color)),
                    ),
            ),
        );
        if let ([mark], []) = (group.as_slice(), prompts.as_slice()) {
            let anchor = mark.anchor.clone();
            return button
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    thread_view
                        .update(cx, |view, cx| view.jump_to_chat_bookmark(&anchor, cx))
                        .ok();
                })
                .into_any_element();
        }
        PopoverMenu::new(id)
            .trigger(button)
            .menu(move |window, cx| {
                let group = group.clone();
                let prompts = prompts.clone();
                let thread_view = thread_view.clone();
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let menu = prompts
                        .into_iter()
                        .fold(menu, |menu, (index, version, label)| {
                            let thread_view = thread_view.clone();
                            menu.entry(label, None, move |_, cx| {
                                thread_view
                                    .update(cx, |view, cx| {
                                        view.jump_to_chat_prompt(index, version, cx)
                                    })
                                    .ok();
                            })
                        });
                    group.into_iter().fold(menu, |menu, mark| {
                        let thread_view = thread_view.clone();
                        menu.item(
                            ContextMenuEntry::new(mark.label)
                                .icon(IconName::Bookmark)
                                .icon_color(Color::Custom(mark.color))
                                .handler(move |_, cx| {
                                    thread_view
                                        .update(cx, |view, cx| {
                                            view.jump_to_chat_bookmark(&mark.anchor, cx)
                                        })
                                        .ok();
                                }),
                        )
                    })
                }))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prompt_marks_exclude_attachment_ranges() {
        let source = BookmarkText {
            text: "Café[attachment]After",
            prompt_text_ranges: Some(&[0..5, 17..22]),
        };
        assert_eq!(source.selected(&(0..5)), Some("Café"));
        assert_eq!(source.selected(&(17..22)), Some("After"));
        assert!(source.selected(&(5..17)).is_none());
        assert!(source.selected(&(0..22)).is_none());
    }

    #[test]
    fn test_zepi_chat_bookmark_visibility_depends_on_fragment_not_reply() {
        let bounds = |top, bottom| {
            gpui::Bounds::from_corners(
                gpui::point(px(0.), px(top)),
                gpui::point(px(100.), px(bottom)),
            )
        };
        let item = bounds(-100., 300.);
        let viewport = px(0.)..px(200.);
        assert_eq!(
            bookmark_top_in_range(item, viewport.clone(), (px(40.), px(100.))),
            None
        );
        assert_eq!(
            bookmark_top_in_range(item, viewport.clone(), (px(90.), px(110.))),
            Some(px(-10.))
        );
        assert_eq!(
            bookmark_top_in_range(item, viewport, (px(300.), px(320.))),
            None
        );
        // A clipped mark still replaces its prompt marker but not a mark below the viewport.
        let prompt_range = item.top()..px(200.);
        assert_eq!(
            bookmark_top_in_range(item, prompt_range.clone(), (px(40.), px(100.))),
            Some(px(-60.))
        );
        assert_eq!(
            bookmark_top_in_range(item, prompt_range, (px(300.), px(320.))),
            None
        );
    }

    #[test]
    fn test_zepi_chat_bookmark_removal_matches_all_overlapping_ranges() {
        let source = "alpha beta gamma delta";
        let anchor = |id, source, range| Anchor::new(id, source, range).unwrap();
        let marks = [
            anchor("m", source, 0..5),
            anchor("m", source, 6..10),
            anchor("m", source, 11..16),
            anchor("m", source, 17..22),
            anchor("other", source, 6..10),
            anchor("m", "wrong modification", 6..10),
        ];
        let clicked = anchor("m", source, 8..9);
        let selected = anchor("m", source, 2..11);
        assert_eq!(
            marks
                .iter()
                .map(|mark| clicked.overlaps(mark))
                .collect::<Vec<_>>(),
            [false, true, false, false, false, false]
        );
        assert_eq!(
            marks
                .iter()
                .map(|mark| selected.overlaps(mark))
                .collect::<Vec<_>>(),
            [true, true, false, false, false, false]
        );
    }

    #[test]
    fn test_zepi_chat_bookmark_resolves_only_in_the_original_message_and_source() {
        let source = "Before\n**café note**\nAfter";
        let start = source.find("café").unwrap();
        let range = start..start + "café note".len();
        let bookmark = Bookmark {
            anchor: Anchor::new("durable-id", source, range.clone()).unwrap(),
            color: MarkColor::Purple,
        };
        let json = serde_json::to_string(&[bookmark]).unwrap();
        let restored: Vec<Bookmark> = serde_json::from_str(&json).unwrap();
        let resolved = resolve_anchors(
            &restored,
            [
                ("other", BookmarkText::reply(source), 0),
                ("durable-id", BookmarkText::reply(source), 3),
            ]
            .into_iter(),
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].1, 3);
        assert_eq!(resolved[0].0.anchor.range, range);
        assert!(resolved[0].0.color == MarkColor::Purple);
        assert!(
            resolve_anchors(
                &restored,
                [("durable-id", BookmarkText::reply("Another answer"), 3)].into_iter()
            )
            .is_empty()
        );
        assert!(
            resolve_anchors(
                &restored,
                [
                    ("durable-id", BookmarkText::reply(source), 3),
                    ("durable-id", BookmarkText::reply(source), 5)
                ]
                .into_iter()
            )
            .is_empty()
        );
        assert!(Anchor::new("durable-id", source, 1..4).is_none());
    }
}
