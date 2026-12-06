use std::{cell::Cell, collections::HashMap, ops::Range};

use acp_thread::MessageContentVersion;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ui::ButtonLike;

use super::zepi_chat_navigation::{ACTIVE_MARK_HEIGHT, ACTIVE_MARK_WIDTH, MARK_HEIGHT, MARK_WIDTH};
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

struct ResolvedBookmark {
    bookmark: Bookmark,
    entry: usize,
    markdown: Entity<Markdown>,
    span: Rc<Cell<Option<(Pixels, Pixels)>>>,
}

fn visible_bookmark_top(
    item: gpui::Bounds<Pixels>,
    viewport: gpui::Bounds<Pixels>,
    (top_offset, bottom_offset): (Pixels, Pixels),
) -> Option<Pixels> {
    let top = item.top() + top_offset;
    let bottom = item.top() + bottom_offset;
    (top.max(viewport.top()).max(item.top()) < bottom.min(viewport.bottom()).min(item.bottom()))
        .then_some(top)
}

impl ResolvedBookmark {
    fn visible_top(&self, list: &ListState) -> Option<Pixels> {
        visible_bookmark_top(
            list.bounds_for_item(self.entry)?,
            list.viewport_bounds(),
            self.span.get()?,
        )
    }
}

#[derive(Default)]
pub(super) struct ChatBookmarks {
    session: Option<String>,
    stored: Vec<Bookmark>,
    resolved: Vec<ResolvedBookmark>,
    pinned: Option<Anchor>,
    current: Option<Anchor>,
}

impl ChatBookmarks {
    pub(super) fn entries(&self) -> impl Iterator<Item = usize> + '_ {
        self.resolved.iter().map(|target| target.entry)
    }

    pub(super) fn link(&self, row: usize, label_limit: usize, cx: &App) -> BookmarkLink {
        let target = &self.resolved[row];
        let source = target.markdown.read(cx).source();
        let text = source
            .get(target.bookmark.anchor.range.clone())
            .unwrap_or_default();
        let label: String = text
            .split_whitespace()
            .join(" ")
            .chars()
            .take(label_limit)
            .collect();
        BookmarkLink {
            anchor: target.bookmark.anchor.clone(),
            label: label.into(),
            color: target.bookmark.color.paint(),
        }
    }

    pub(super) fn clear_pin(&mut self) {
        self.pinned = None;
    }

    pub(super) fn pinned_row(&self, list: &ListState) -> Option<usize> {
        let anchor = self.pinned.as_ref()?;
        self.resolved.iter().position(|target| {
            &target.bookmark.anchor == anchor && target.visible_top(list).is_some()
        })
    }

    pub(super) fn visible_rows<'a>(
        &'a self,
        list: &'a ListState,
    ) -> impl Iterator<Item = (usize, Pixels)> + 'a {
        self.resolved
            .iter()
            .enumerate()
            .filter_map(move |(row, target)| Some((row, target.visible_top(list)?)))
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

fn bookmark_sources(thread: &AcpThread) -> impl Iterator<Item = (usize, &str, &Entity<Markdown>)> {
    thread
        .entries()
        .iter()
        .enumerate()
        .flat_map(move |(entry, item)| {
            let chunks = match item {
                AgentThreadEntry::AssistantMessage(message) => message.chunks.as_slice(),
                _ => &[],
            };
            chunks.iter().flat_map(move |chunk| {
                let response = match chunk {
                    AssistantMessageChunk::Message {
                        identity, block, ..
                    } => thread.zepi_saved_message_id(identity).map(|id| (id, block)),
                    _ => None,
                };
                response.into_iter().flat_map(move |(id, block)| {
                    block
                        .markdowns()
                        .filter(move |markdown| !thread.has_pending_markdown_text(markdown))
                        .map(move |markdown| (entry, id, markdown))
                })
            })
        })
}

fn resolve_anchors<'a, T: Clone>(
    bookmarks: &[Bookmark],
    sources: impl Iterator<Item = (&'a str, &'a str, T)>,
) -> Vec<(Bookmark, T)> {
    let mut matched = vec![(false, None); bookmarks.len()];
    for (id, source, target) in sources {
        if !bookmarks
            .iter()
            .any(|bookmark| bookmark.anchor.message_id == id)
        {
            continue;
        }
        let digest: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        for (bookmark, (seen, resolved)) in bookmarks.iter().zip(&mut matched) {
            let anchor = &bookmark.anchor;
            if anchor.message_id == id
                && anchor.source_digest == digest
                && source
                    .get(anchor.range.clone())
                    .is_some_and(|text| !text.is_empty())
            {
                *resolved = (!*seen).then(|| target.clone());
                *seen = true;
            }
        }
    }
    bookmarks
        .iter()
        .zip(matched)
        .filter_map(|(bookmark, (_, target))| Some((bookmark.clone(), target?)))
        .collect()
}

impl ThreadView {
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
                    (target.bookmark.anchor, target.markdown.entity_id()),
                    target.span,
                )
            })
            .collect();
        let stored = &self.chat_bookmarks.stored;
        self.chat_bookmarks.resolved = if stored.is_empty() {
            Vec::new()
        } else {
            resolve_anchors(
                stored,
                bookmark_sources(thread).map(|(entry, id, markdown)| {
                    (id, markdown.read(cx).source().as_ref(), (entry, markdown))
                }),
            )
            .into_iter()
            .map(|(bookmark, (entry, markdown))| ResolvedBookmark {
                span: previous
                    .remove(&(bookmark.anchor.clone(), markdown.entity_id()))
                    .unwrap_or_default(),
                bookmark,
                entry,
                markdown: markdown.clone(),
            })
            .collect()
        };
        self.chat_bookmarks.resolved.sort_by_key(|target| {
            (
                target.entry,
                target.markdown.entity_id(),
                target.bookmark.anchor.range.start,
            )
        });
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
            .filter(|target| &target.markdown == markdown)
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
                                visible_bookmark_top(item, viewport, offsets).is_some()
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
        let thread = self.thread.read(cx);
        let Some((_, id, _)) =
            bookmark_sources(thread).find(|(ix, _, md)| *ix == entry && *md == markdown)
        else {
            return menu;
        };
        let md = markdown.read(cx);
        let selection = md.context_menu_source_range();
        let clicked = md.context_menu_source_index().and_then(|start| {
            let len = md.source().get(start..)?.chars().next()?.len_utf8();
            Some(start..start + len)
        });
        let remove = selection
            .clone()
            .into_iter()
            .chain(clicked)
            .filter_map(|range| Anchor::new(id, md.source(), range))
            .find(|anchor| {
                self.chat_bookmarks.resolved.iter().any(|target| {
                    &target.markdown == markdown && anchor.overlaps(&target.bookmark.anchor)
                })
            });
        let mark = selection.and_then(|range| {
            if md.source().get(range.clone())?.trim().is_empty() {
                return None;
            }
            let anchor = Anchor::new(id, md.source(), range)?;
            let target = Bookmark {
                anchor,
                color: MarkColor::Green,
            };
            let resolved = resolve_anchors(
                std::slice::from_ref(&target),
                bookmark_sources(thread).map(|(_, id, md)| (id, md.read(cx).source().as_ref(), md)),
            );
            resolved.first().filter(|(_, md)| *md == markdown)?;
            Some(target.anchor)
        });
        let session = thread.session_id().to_string();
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
                            .handler(move |_, cx| {
                                thread_view
                                    .update(cx, |view, cx| {
                                        view.edit_chat_bookmark(&session, &anchor, Some(color), cx)
                                    })
                                    .ok();
                            }),
                    )
                })
            })
        })
        .when_some(remove, |menu, anchor| {
            menu.entry("Remove Selection Marks", None, move |_, cx| {
                thread_view
                    .update(cx, |view, cx| {
                        view.edit_chat_bookmark(&session, &anchor, None, cx)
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
        let Some((_, markdown)) = resolve_anchors(
            std::slice::from_ref(&bookmark),
            bookmark_sources(thread)
                .map(|(_, id, md)| (id, md.read(cx).source().as_ref(), md.clone())),
        )
        .pop() else {
            return;
        };
        let Some(mut stored) = read_bookmarks(session, cx).log_err() else {
            return;
        };
        if color.is_some() {
            stored.retain(|stored| stored.anchor != *anchor);
            stored.push(bookmark);
        } else {
            stored.retain(|stored| !stored.anchor.overlaps(anchor));
        }
        markdown.update(cx, |md, cx| md.clear_selection(cx));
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
        let thread = self.thread.read(cx);
        let bookmark = Bookmark {
            anchor: anchor.clone(),
            color: MarkColor::Cyan,
        };
        let Some((_, (entry, markdown))) = resolve_anchors(
            &[bookmark],
            bookmark_sources(thread)
                .map(|(entry, id, md)| (id, md.read(cx).source().as_ref(), (entry, md.clone()))),
        )
        .pop() else {
            return;
        };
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
        markdown.update(cx, |md, cx| {
            md.request_autoscroll_to_source_index(anchor.range.start, cx)
        });
        cx.notify();
    }

    pub(super) fn render_chat_bookmark_mark(
        &self,
        button: ButtonLike,
        marks: &[usize],
        prompts: Vec<(usize, MessageContentVersion, SharedString)>,
        prompt: Option<(gpui::Hsla, bool)>,
        active: Option<usize>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let active = active.filter(|row| marks.contains(row));
        let group: Vec<_> = marks
            .iter()
            .map(|&ix| {
                let mut link = self.chat_bookmarks.link(ix, 62, cx);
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
        let active_color = active.map(|ix| self.chat_bookmarks.resolved[ix].bookmark.color.paint());
        let highlighted = active.is_some() || prompt.is_some_and(|(_, active)| active);
        let mut colors: Vec<_> = prompt.into_iter().map(|(color, _)| color).collect();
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
                    .children(colors.into_iter().map(|color| {
                        div()
                            .flex_1()
                            .h_full()
                            .bg(color)
                            .when(active_color == Some(color), |segment| segment.flex_grow(3.))
                    })),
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
    fn test_zepi_chat_bookmark_visibility_depends_on_fragment_not_reply() {
        let bounds = |top, bottom| {
            gpui::Bounds::from_corners(
                gpui::point(px(0.), px(top)),
                gpui::point(px(100.), px(bottom)),
            )
        };
        let item = bounds(-100., 300.);
        let viewport = bounds(0., 200.);
        assert_eq!(
            visible_bookmark_top(item, viewport, (px(40.), px(100.))),
            None
        );
        assert_eq!(
            visible_bookmark_top(item, viewport, (px(90.), px(110.))),
            Some(px(-10.))
        );
        assert_eq!(
            visible_bookmark_top(item, viewport, (px(300.), px(320.))),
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
        let source = "До\n**важный абзац**\nПосле";
        let start = source.find("важный").unwrap();
        let range = start..start + "важный абзац".len();
        let bookmark = Bookmark {
            anchor: Anchor::new("durable-id", source, range.clone()).unwrap(),
            color: MarkColor::Purple,
        };
        let json = serde_json::to_string(&[bookmark]).unwrap();
        let restored: Vec<Bookmark> = serde_json::from_str(&json).unwrap();
        let resolved = resolve_anchors(
            &restored,
            [("other", source, 0), ("durable-id", source, 3)].into_iter(),
        );
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].1, 3);
        assert_eq!(resolved[0].0.anchor.range, range);
        assert!(resolved[0].0.color == MarkColor::Purple);
        assert!(
            resolve_anchors(&restored, [("durable-id", "Другой ответ", 3)].into_iter()).is_empty()
        );
        assert!(
            resolve_anchors(
                &restored,
                [("durable-id", source, 3), ("durable-id", source, 5)].into_iter()
            )
            .is_empty()
        );
        assert!(Anchor::new("durable-id", source, 1..4).is_none());
    }
}
