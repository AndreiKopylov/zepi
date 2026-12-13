use std::{cell::Cell, ops::Range, rc::Rc};

use acp_thread::{MessageContent, MessageContentVersion};
use db::kvp::Dismissable;
use gpui::{
    Bounds, DismissEvent, Global, MouseMoveEvent, ScrollStrategy, UniformListScrollHandle,
    uniform_list,
};
use ui::{ListItem, ScrollAxes, Scrollbars};

use super::zepi_chat_bookmarks::BookmarkLink;
use super::*;

const MARK_SPACING: f32 = 10.;
pub(super) const MARK_HEIGHT: f32 = 3.;
pub(super) const MARK_WIDTH: f32 = 10.;
pub(super) const ACTIVE_MARK_WIDTH: f32 = 14.;
pub(super) const ACTIVE_MARK_HEIGHT: f32 = 5.;
const MINIMAP_WIDTH: f32 = 18.;
const MINIMAP_INSET_Y: f32 = 24.;
const MINIMAP_RIGHT: f32 = 14.;
pub(super) const MINIMAP_INSET: Pixels = px(MINIMAP_WIDTH + 7.);

pub(super) struct ChatMinimapHidden(bool);

impl Global for ChatMinimapHidden {}

impl Dismissable for ChatMinimapHidden {
    const KEY: &'static str = "zepi-chat-minimap-hidden";
}

impl ChatMinimapHidden {
    pub(super) fn init(cx: &mut App) {
        if cx.try_global::<Self>().is_none() {
            cx.set_global(Self(Self::dismissed(cx)));
        }
    }

    fn get(cx: &App) -> bool {
        cx.try_global::<Self>().is_some_and(|hidden| hidden.0)
    }
}

#[derive(Default)]
pub(super) struct ChatNavigation {
    highlight: Option<(usize, MessageContentVersion)>,
    _clear_highlight: Option<Task<()>>,
    hovered: Option<MinimapHover>,
    pinned: Option<(usize, MessageContentVersion)>,
    current: Cell<Option<MessageContentVersion>>,
    rail_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    viewport_cache: Cell<f32>,
}

impl ChatNavigation {
    pub(super) fn highlights(&self, index: usize, version: MessageContentVersion) -> bool {
        self.highlight == Some((index, version))
    }

    pub(super) fn clear_pin(&mut self) {
        self.pinned = None;
    }

    fn current_row(
        &self,
        list: &ListState,
        prompts: &[(usize, &MessageContent)],
        pinned: Option<usize>,
    ) -> Option<usize> {
        let current = pinned.or_else(|| {
            if list.is_following_tail() {
                prompts.len().checked_sub(1)
            } else {
                prompt_row_in_viewport(list, prompts)
            }
        });
        if let Some(row) = current {
            self.current.set(Some(prompts[row].1.source_version()));
            return Some(row);
        }
        let version = self.current.get()?;
        prompts
            .iter()
            .position(|(_, content)| content.source_version() == version)
    }
}

fn first_prompt_line(blocks: &[acp_v2::ContentBlock]) -> Option<&str> {
    blocks.iter().find_map(|block| {
        let acp_v2::ContentBlock::Text(text) = block else {
            return None;
        };
        text.text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    })
}

fn is_service_command(line: &str) -> bool {
    // Older pi transcripts show built-in commands as user messages without a role marker.
    matches!(
        line.split_whitespace().next(),
        Some(
            "/agents"
                | "/bug"
                | "/changelog"
                | "/clone"
                | "/compact"
                | "/copy"
                | "/export"
                | "/fork"
                | "/hotkeys"
                | "/import"
                | "/login"
                | "/logout"
                | "/model"
                | "/name"
                | "/new"
                | "/quit"
                | "/reload"
                | "/resume"
                | "/scoped-models"
                | "/session"
                | "/settings"
                | "/share"
                | "/thinking"
                | "/tree"
                | "/trust"
        )
    )
}

pub(super) fn navigation_prompt(entry: &AgentThreadEntry) -> Option<&MessageContent> {
    let content = &entry.user_message()?.content;
    let blocks = content.source_blocks();
    (!blocks.is_empty() && !first_prompt_line(blocks).is_some_and(is_service_command))
        .then_some(content)
}

fn prompts(entries: &[AgentThreadEntry]) -> impl Iterator<Item = (usize, &MessageContent)> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((index, navigation_prompt(entry)?)))
}

fn viewport_reference_y(list: &ListState) -> Pixels {
    let viewport = list.viewport_bounds();
    // The scrollbar can still use a frozen range after the list reaches the bottom.
    if list.is_following_tail() {
        return viewport.bottom();
    }
    let max_offset = list.max_offset_for_scrollbar().y;
    let progress = if max_offset > px(0.) {
        (-list.scroll_px_offset_for_scrollbar().y / max_offset).clamp(0., 1.)
    } else {
        1.
    };
    // Sweep the viewport so scrolling can reach both the first and last prompts.
    viewport.top() + viewport.size.height * progress
}

fn nearer_to_reference(top: Pixels, other: Pixels, reference: Pixels) -> bool {
    if other <= reference {
        other <= top && top <= reference
    } else {
        top < other
    }
}

fn prompt_row_in_viewport(list: &ListState, prompts: &[(usize, &MessageContent)]) -> Option<usize> {
    let viewport = list.viewport_bounds();
    if viewport.size.height <= px(0.) {
        return None;
    }
    let y = viewport_reference_y(list);
    let top_item = list.logical_scroll_top().item_ix;
    let start = prompts.partition_point(|(index, _)| *index < top_item);
    let mut current = None;
    for (row, (index, _)) in prompts.iter().enumerate().skip(start) {
        let Some(bounds) = list.bounds_for_item(*index) else {
            continue;
        };
        if bounds.top() >= viewport.bottom() {
            break;
        }
        if bounds.bottom() <= viewport.top() || bounds.size.height <= px(0.) {
            continue;
        }
        if current.is_some() && bounds.top() > y {
            break;
        }
        current = Some(row);
    }
    current
}

fn prompt_label(blocks: &[acp_v2::ContentBlock]) -> SharedString {
    match first_prompt_line(blocks) {
        Some(line) => line.chars().take(160).collect::<String>().into(),
        None => "Message without text".into(),
    }
}

fn blocks_text(blocks: &[acp_v2::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            acp_v2::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .chars()
        .take(300)
        .collect()
}

fn answer_preview(entries: &[AgentThreadEntry], prompt_index: usize) -> Option<String> {
    entries
        .iter()
        .skip(prompt_index + 1)
        .take_while(|entry| entry.user_message().is_none())
        .find_map(|entry| {
            let AgentThreadEntry::AssistantMessage(message) = entry else {
                return None;
            };
            message.chunks.iter().find_map(|chunk| match chunk {
                AssistantMessageChunk::Message { block, .. } => {
                    let text = blocks_text(block.source_blocks());
                    (!text.is_empty()).then_some(text)
                }
                AssistantMessageChunk::Thought { .. } => None,
            })
        })
}

fn rail_height(count: usize, available: Pixels) -> Pixels {
    let natural = px(count.saturating_sub(1) as f32 * MARK_SPACING + MARK_HEIGHT);
    natural.min(available.max(px(0.)))
}

fn mark_count(count: usize, rail: Pixels) -> usize {
    let capacity = (f32::from(rail) / MARK_SPACING).floor() as usize + 1;
    count.min(capacity)
}

fn mark_index(row: usize, count: usize, marks: usize) -> usize {
    if marks >= count || count <= 1 {
        return row;
    }
    (row as f32 / (count - 1) as f32 * (marks - 1) as f32).round() as usize
}

fn mark_top(mark: usize, marks: usize, rail: Pixels) -> Pixels {
    if marks <= 1 {
        return px(0.);
    }
    let usable = f32::from((rail - px(MARK_HEIGHT)).max(px(0.)));
    px(usable * mark as f32 / (marks - 1) as f32)
}

// Grouped marks still resolve one prompt, so a dense rail keeps every prompt reachable.
fn row_from_pointer(pointer_y: Pixels, rail_top: Pixels, rail: Pixels, count: usize) -> usize {
    if count <= 1 || rail <= px(0.) {
        return 0;
    }
    let progress = (f32::from(pointer_y - rail_top) / f32::from(rail)).clamp(0., 1.);
    ((progress * (count - 1) as f32).round() as usize).min(count - 1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinimapHover {
    Prompt(usize),
    BookmarkSlot(usize),
}

fn minimap_hover_at(
    pointer_y: Pixels,
    bounds: Bounds<Pixels>,
    prompt_rows: &[Option<usize>],
    bookmark_slots: &[bool],
    hit_height: Pixels,
) -> Option<MinimapHover> {
    let y = pointer_y - bounds.top();
    let rail = bounds.size.height;
    let mark_count = bookmark_slots.len();
    let slot = row_from_pointer(
        y - px(MARK_HEIGHT / 2.),
        px(0.),
        rail - px(MARK_HEIGHT),
        mark_count,
    );
    let center = mark_top(slot, mark_count, rail) + px(MARK_HEIGHT / 2.);
    if bookmark_slots.get(slot) == Some(&true)
        && y >= center - hit_height / 2.
        && y <= center + hit_height / 2.
    {
        return Some(MinimapHover::BookmarkSlot(slot));
    }
    let row = row_from_pointer(y, px(0.), rail, prompt_rows.len());
    prompt_rows
        .get(row)
        .copied()
        .flatten()
        .map(MinimapHover::Prompt)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MinimapRow {
    Prompt(usize),
    Bookmark(usize),
}

fn minimap_rows(
    prompts: impl Iterator<Item = Option<usize>>,
    bookmarks: impl Iterator<Item = usize>,
) -> Vec<MinimapRow> {
    let mut rows: Vec<_> = prompts
        .enumerate()
        .filter_map(|(row, entry)| Some((entry?, MinimapRow::Prompt(row))))
        .chain(
            bookmarks
                .enumerate()
                .map(|(row, entry)| (entry, MinimapRow::Bookmark(row))),
        )
        .collect();
    rows.sort_by_key(|(entry, _)| *entry);
    rows.into_iter().map(|(_, row)| row).collect()
}

fn minimap_units(
    rows: &[MinimapRow],
    bookmark_entries: &[usize],
    capacity: usize,
    is_prompt: impl Fn(usize) -> bool,
) -> Vec<Range<usize>> {
    let group = |dense| {
        let mut units: Vec<Range<usize>> = Vec::new();
        for (index, &row) in rows.iter().enumerate() {
            if let Some(previous) = units.last_mut()
                && let (MinimapRow::Bookmark(bookmark), MinimapRow::Bookmark(last)) =
                    (row, rows[previous.end - 1])
                && bookmark_entries[bookmark] == bookmark_entries[last]
                && (dense || is_prompt(bookmark_entries[bookmark]))
            {
                previous.end += 1;
            } else {
                units.push(index..index + 1);
            }
        }
        units
    };
    let units = group(false);
    if units.len() > capacity {
        group(true)
    } else {
        units
    }
}

fn minimap_preview(
    title: impl Into<SharedString>,
    body: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> Div {
    let colors = cx.theme().colors();
    let surface = colors.elevated_surface_background;
    let background = gpui::hsla(
        surface.h,
        surface.s,
        if surface.l < 0.5 {
            (surface.l + 0.08).min(1.)
        } else {
            (surface.l - 0.08).max(0.)
        },
        surface.a,
    );
    // A fixed position keeps the preview steady while sweeping the rail.
    v_flex()
        .absolute()
        .top_0()
        .bottom_0()
        .right_full()
        .mr_2()
        .w(px(320.))
        .justify_center()
        .child(
            v_flex()
                .w_full()
                .gap_1()
                .p_3()
                .rounded_lg()
                .elevation_3(cx)
                .bg(background)
                .border_color(colors.border)
                .child(Label::new(title).size(LabelSize::Small).color(Color::Muted))
                .children(body),
        )
}

enum NavigationItem {
    Prompt {
        entry: usize,
        version: MessageContentVersion,
        number: usize,
        label: SharedString,
    },
    Bookmark(BookmarkLink),
}

struct ChatNavigationPopup {
    thread: WeakEntity<ThreadView>,
    rows: Vec<NavigationItem>,
    prompt_count: usize,
    selected: usize,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
}

impl ChatNavigationPopup {
    fn new(thread: &Entity<ThreadView>, cx: &mut Context<Self>) -> Self {
        let view = thread.read(cx);
        let prompts: Vec<_> = prompts(view.thread.read(cx).entries()).collect();
        let order = minimap_rows(
            prompts.iter().map(|(entry, _)| Some(*entry)),
            view.chat_bookmarks.entries(),
        );
        let current = view
            .chat_bookmarks
            .current_row()
            .map(MinimapRow::Bookmark)
            .or_else(|| {
                let version = view.chat_navigation.current.get()?;
                prompts
                    .iter()
                    .position(|(_, content)| content.source_version() == version)
                    .map(MinimapRow::Prompt)
            });
        let selected = order
            .iter()
            .position(|row| Some(*row) == current)
            .unwrap_or_else(|| order.len().saturating_sub(1));
        let rows: Vec<_> = order
            .into_iter()
            .map(|row| match row {
                MinimapRow::Prompt(row) => {
                    let (entry, content) = prompts[row];
                    NavigationItem::Prompt {
                        entry,
                        version: content.source_version(),
                        number: row + 1,
                        label: prompt_label(content.source_blocks()),
                    }
                }
                MinimapRow::Bookmark(row) => {
                    NavigationItem::Bookmark(view.chat_bookmarks.link(row, 180))
                }
            })
            .collect();
        let scroll = UniformListScrollHandle::new();
        if !rows.is_empty() {
            scroll.scroll_to_item_strict(selected, ScrollStrategy::Center);
        }
        Self {
            thread: thread.downgrade(),
            rows,
            prompt_count: prompts.len(),
            selected,
            focus: cx.focus_handle(),
            scroll,
        }
    }

    fn select(&mut self, row: usize, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.selected = row.min(self.rows.len() - 1);
            self.scroll
                .scroll_to_item(self.selected, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn jump(&self, row: usize, cx: &mut Context<Self>) {
        if let Some(item) = self.rows.get(row)
            && let Some(thread) = self.thread.upgrade()
        {
            thread.update(cx, |view, cx| match item {
                NavigationItem::Prompt { entry, version, .. } => {
                    view.jump_to_chat_prompt(*entry, *version, cx)
                }
                NavigationItem::Bookmark(link) => view.jump_to_chat_bookmark(&link.anchor, cx),
            });
            cx.emit(DismissEvent);
        }
    }

    fn render_row(&self, row: usize, cx: &Context<Self>) -> ListItem {
        let (badge, label, description) = match &self.rows[row] {
            NavigationItem::Prompt { number, label, .. } => (
                Label::new(number.to_string())
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .into_any_element(),
                label,
                format!("Prompt {number}: {label}"),
            ),
            NavigationItem::Bookmark(link) => (
                Icon::new(IconName::Bookmark)
                    .size(IconSize::Small)
                    .color(Color::Custom(link.color))
                    .into_any_element(),
                &link.label,
                format!("Selection mark: {}", link.label),
            ),
        };
        let selected = row == self.selected;
        ListItem::new(row)
            .inset(true)
            .height(px(26.))
            .toggle_state(selected)
            .aria_role(gpui::Role::MenuItem)
            .aria_label(description)
            .when(selected, |item| item.aria_active_descendant())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.jump(row, cx);
            }))
            .start_slot(
                h_flex()
                    .flex_none()
                    .w(px(25.))
                    .justify_center()
                    .child(badge),
            )
            .child(
                Label::new(label.clone())
                    .size(LabelSize::Small)
                    .flex_1()
                    .truncate(),
            )
    }
}

impl Focusable for ChatNavigationPopup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DismissEvent> for ChatNavigationPopup {}

impl Render for ChatNavigationPopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        v_flex()
            .id("zepi-chat-navigation-popup")
            .key_context("menu")
            .role(gpui::Role::Menu)
            .aria_label("Chat Navigation")
            .track_focus(&self.focus)
            .w(px(380.).min((viewport.width - px(24.)).max(px(0.))))
            .overflow_hidden()
            .elevation_2(cx)
            .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.jump(this.selected, cx)))
            .on_action(cx.listener(|this, _: &menu::SelectFirst, _, cx| this.select(0, cx)))
            .on_action(cx.listener(|this, _: &menu::SelectLast, _, cx| this.select(usize::MAX, cx)))
            .on_action(
                cx.listener(|this, _: &menu::SelectNext, _, cx| this.select(this.selected + 1, cx)),
            )
            .on_action(cx.listener(|this, _: &menu::SelectPrevious, _, cx| {
                this.select(this.selected.saturating_sub(1), cx);
            }))
            .child(
                h_flex()
                    .flex_none()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().colors().border)
                    .px_3()
                    .py_2()
                    .child(Label::new("Chat Navigation").weight(gpui::FontWeight::SEMIBOLD))
                    .child(
                        Label::new(format!(
                            "Prompts {} · Marks {}",
                            self.prompt_count,
                            self.rows.len() - self.prompt_count,
                        ))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .map(|this| {
                if self.rows.is_empty() {
                    this.child(
                        div()
                            .px_3()
                            .py_2()
                            .child(Label::new("No prompts or marks yet").color(Color::Muted)),
                    )
                } else {
                    this.child(
                        v_flex()
                            .max_h(px(420.).min(viewport.height * 0.6))
                            .overflow_hidden()
                            .child(
                                uniform_list(
                                    "zepi-chat-navigation-rows",
                                    self.rows.len(),
                                    cx.processor(|this, range: Range<usize>, _, cx| {
                                        range.map(|row| this.render_row(row, cx)).collect()
                                    }),
                                )
                                .with_sizing_behavior(gpui::ListSizingBehavior::Infer)
                                .w_full()
                                .min_h_0()
                                .flex_grow_1()
                                .track_scroll(&self.scroll),
                            )
                            .custom_scrollbars(
                                Scrollbars::new(ScrollAxes::Vertical)
                                    .tracked_scroll_handle(&self.scroll),
                                window,
                                cx,
                            ),
                    )
                }
            })
    }
}

impl ThreadView {
    pub(crate) fn supports_chat_navigation(&self) -> bool {
        self.agent_id.as_ref() == "zepi-pi" && self.parent_session_id.is_none()
    }

    pub(crate) fn chat_minimap_menu_label(cx: &App) -> &'static str {
        if ChatMinimapHidden::get(cx) {
            "Show Chat Minimap"
        } else {
            "Hide Chat Minimap"
        }
    }

    pub(crate) fn toggle_chat_minimap(cx: &mut App) {
        let hidden = !ChatMinimapHidden::get(cx);
        cx.set_global(ChatMinimapHidden(hidden));
        ChatMinimapHidden::set_dismissed(hidden, cx);
    }

    pub(crate) fn render_chat_navigation_button(
        thread: &Entity<Self>,
        cx: &App,
    ) -> Option<impl IntoElement + use<>> {
        if !thread.read(cx).supports_chat_navigation() {
            return None;
        }
        let id = ("zepi-chat-navigation", thread.entity_id());
        let thread = thread.downgrade();
        Some(
            PopoverMenu::new(id)
                .anchor(gpui::Anchor::TopRight)
                .trigger_with_tooltip(
                    IconButton::new("zepi-chat-navigation-toggle", IconName::ListTree)
                        .icon_size(IconSize::Small)
                        .tab_index(0isize)
                        .aria_label("Chat Navigation"),
                    Tooltip::text("Chat Navigation"),
                )
                .menu(move |_, cx| {
                    let thread = thread.upgrade()?;
                    Some(cx.new(|cx| ChatNavigationPopup::new(&thread, cx)))
                }),
        )
    }

    pub(super) fn render_chat_minimap(&mut self, cx: &mut Context<Self>) -> Option<Div> {
        if !self.supports_chat_navigation() || ChatMinimapHidden::get(cx) {
            self.chat_bookmarks.clear_pin();
            self.chat_bookmarks.set_current_row(None);
            return None;
        }
        let available =
            (self.list_state.viewport_bounds().size.height - px(2. * MINIMAP_INSET_Y)).max(px(0.));
        // The list measures its viewport during prepaint, so the first frame needs a redraw.
        if self.chat_navigation.viewport_cache.get() != f32::from(available) {
            self.chat_navigation
                .viewport_cache
                .set(f32::from(available));
            cx.notify();
        }
        let entries = self.thread.read(cx).entries();
        let prompts: Vec<_> = prompts(entries).collect();
        let count = prompts.len();
        let bookmark_entries: Vec<_> = self.chat_bookmarks.entries().collect();
        let rows = minimap_rows(
            prompts.iter().map(|(entry, _)| {
                bookmark_entries
                    .binary_search(entry)
                    .is_err()
                    .then_some(*entry)
            }),
            bookmark_entries.iter().copied(),
        );
        if rows.len() < 2 && bookmark_entries.is_empty() {
            return None;
        }
        // A jumped prompt stays current while it is on screen, even when the whole chat fits.
        let pinned = self.chat_navigation.pinned.and_then(|(index, version)| {
            let unchanged = entries
                .get(index)
                .and_then(navigation_prompt)
                .is_some_and(|content| content.source_version() == version);
            let on_screen = self.list_state.item_is_above_viewport(index) == Some(false)
                && self.list_state.item_is_below_viewport(index) == Some(false);
            (unchanged && on_screen)
                .then(|| prompts.iter().position(|(entry, _)| *entry == index))
                .flatten()
        });
        let current = self
            .chat_navigation
            .current_row(&self.list_state, &prompts, pinned);
        let viewport = self.list_state.viewport_bounds();
        let visible_prompt = current.and_then(|row| {
            let entry = prompts[row].0;
            let bounds = self.list_state.bounds_for_item(entry)?;
            (bounds.bottom() > viewport.top()
                && bounds.top() < viewport.bottom()
                && bounds.size.height > px(0.))
            .then_some((entry, bounds.top()))
        });
        let active_bookmark = if pinned.is_some() {
            None
        } else {
            self.chat_bookmarks
                .pinned_row(&self.list_state)
                .or_else(|| {
                    let reference = viewport_reference_y(&self.list_state);
                    self.chat_bookmarks
                        .tracking_rows(&self.list_state, visible_prompt.map(|(entry, _)| entry))
                        .filter(|&(_, entry, top)| {
                            visible_prompt.is_none_or(|(prompt, prompt_top)| {
                                entry == prompt || nearer_to_reference(top, prompt_top, reference)
                            })
                        })
                        .reduce(|current, next| {
                            if nearer_to_reference(next.2, current.2, reference) {
                                next
                            } else {
                                current
                            }
                        })
                        .map(|(row, _, _)| row)
                        .or_else(|| {
                            if visible_prompt.is_none() && !self.list_state.is_following_tail() {
                                self.chat_bookmarks.current_row()
                            } else {
                                None
                            }
                        })
                })
        };
        self.chat_bookmarks.set_current_row(active_bookmark);
        let capacity = mark_count(rows.len(), rail_height(rows.len(), available));
        let units = minimap_units(&rows, &bookmark_entries, capacity, |entry| {
            prompts
                .binary_search_by_key(&entry, |(entry, _)| *entry)
                .is_ok()
        });
        let rail = rail_height(units.len(), available);
        let marks = mark_count(units.len(), rail);
        let mut slots = vec![(Vec::new(), Vec::new()); marks];
        let mut prompt_marks = vec![None; count];
        let current_entry = current
            .filter(|_| active_bookmark.is_none())
            .map(|row| prompts[row].0);
        let mut current_mark = None;
        for (unit, targets) in units.iter().enumerate() {
            let mark = mark_index(unit, units.len(), marks);
            for &target in &rows[targets.clone()] {
                let entry = match target {
                    MinimapRow::Prompt(prompt) => {
                        slots[mark].0.push(prompt);
                        prompt_marks[prompt] = Some(mark);
                        prompts[prompt].0
                    }
                    MinimapRow::Bookmark(bookmark) => {
                        slots[mark].1.push(bookmark);
                        bookmark_entries[bookmark]
                    }
                };
                if current_entry == Some(entry) {
                    current_mark = Some(mark);
                }
            }
        }
        let pointer_rows: Vec<_> = units
            .iter()
            .map(|targets| match &rows[targets.clone()] {
                [MinimapRow::Prompt(row)]
                    if prompt_marks[*row].is_some_and(|mark| slots[mark].1.is_empty()) =>
                {
                    Some(*row)
                }
                _ => None,
            })
            .collect();
        let bookmark_slots: Vec<_> = slots.iter().map(|(_, rows)| !rows.is_empty()).collect();
        let hovered = match self.chat_navigation.hovered {
            Some(MinimapHover::Prompt(row))
                if prompt_marks
                    .get(row)
                    .and_then(|&mark| mark)
                    .is_some_and(|mark| slots[mark].1.is_empty()) =>
            {
                Some(row)
            }
            _ => None,
        };
        let hovered_mark = hovered.and_then(|row| prompt_marks[row]);
        let hit_height = if marks > 1 {
            ((rail - px(MARK_HEIGHT)) / (marks - 1) as f32).min(px(MARK_SPACING))
        } else {
            px(MARK_SPACING)
        };
        let colors = cx.theme().colors();
        let accent = colors.border_focused;
        let muted = colors.text_muted.opacity(0.65);
        let preview = match self.chat_navigation.hovered {
            Some(MinimapHover::BookmarkSlot(slot)) if bookmark_slots.get(slot) == Some(&true) => {
                let (prompt_rows, bookmark_rows) = &slots[slot];
                let items = prompt_rows.len() + bookmark_rows.len();
                let title = if items == 1 {
                    "Selection Mark".to_owned()
                } else if prompt_rows.is_empty() {
                    format!("{items} Selection Marks")
                } else {
                    format!("{items} Items on This Marker")
                };
                let body = bookmark_rows
                    .iter()
                    .take(3)
                    .map(|&row| {
                        let mark = self.chat_bookmarks.link(row, 180);
                        h_flex()
                            .gap_2()
                            .child(
                                Icon::new(IconName::Bookmark)
                                    .size(IconSize::Small)
                                    .color(Color::Custom(mark.color)),
                            )
                            .child(Label::new(mark.label).flex_1().line_clamp(if items == 1 {
                                3
                            } else {
                                1
                            }))
                            .into_any_element()
                    })
                    .chain((items > 1).then(|| {
                        Label::new("Click to choose an item")
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .into_any_element()
                    }));
                Some(minimap_preview(title, body, cx))
            }
            Some(MinimapHover::Prompt(row)) if hovered == Some(row) => {
                let (index, content) = prompts[row];
                let body = std::iter::once(
                    Label::new(blocks_text(content.source_blocks()))
                        .line_clamp(3)
                        .into_any_element(),
                )
                .chain(answer_preview(entries, index).map(|text| {
                    Label::new(text)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(2)
                        .into_any_element()
                }));
                Some(minimap_preview(
                    format!("Prompt {} of {}", row + 1, count),
                    body,
                    cx,
                ))
            }
            _ => None,
        };
        let rail_bounds = self.chat_navigation.rail_bounds.clone();
        let list = self.list_state.clone();
        let scroll_top = list.logical_scroll_top();
        let view = cx.entity_id();
        Some(
            v_flex()
                .absolute()
                .top(px(MINIMAP_INSET_Y))
                .bottom(px(MINIMAP_INSET_Y))
                .right(px(MINIMAP_RIGHT))
                .w(px(MINIMAP_WIDTH))
                .justify_center()
                .child(
                    v_flex()
                        .id("zepi-chat-minimap-rail")
                        .relative()
                        .w_full()
                        .h(rail)
                        .block_mouse_except_scroll()
                        .cursor_pointer()
                        .child(
                            gpui::canvas(
                                move |bounds, _, cx| {
                                    rail_bounds.set(Some(bounds));
                                    if list.is_following_tail()
                                        && list.logical_scroll_top() != scroll_top
                                    {
                                        cx.defer(move |cx| cx.notify(view));
                                    }
                                },
                                |_, _, _, _| {},
                            )
                            .size_full()
                            .absolute()
                            .top_0()
                            .left_0(),
                        )
                        .on_mouse_move(cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
                            // Drags (panel resize, scrollbar, selection) must not open the preview.
                            if event.pressed_button.is_some() {
                                if view.chat_navigation.hovered.take().is_some() {
                                    cx.notify();
                                }
                                return;
                            }
                            view.hover_chat_minimap(
                                event.position.y,
                                &pointer_rows,
                                &bookmark_slots,
                                hit_height,
                                cx,
                            );
                        }))
                        .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                            if !hovered && view.chat_navigation.hovered.take().is_some() {
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(|view, _, _, cx| {
                            cx.stop_propagation();
                            view.jump_to_hovered_chat_prompt(cx);
                        }))
                        .children(slots.into_iter().enumerate().map(
                            |(mark, (prompt_rows, bookmark_rows))| {
                                let active =
                                    current_mark == Some(mark) || hovered_mark == Some(mark);
                                let top = mark_top(mark, marks, rail);
                                let prompt_color = if active { accent } else { muted };
                                if bookmark_rows.is_empty() {
                                    let height = if active {
                                        ACTIVE_MARK_HEIGHT
                                    } else {
                                        MARK_HEIGHT
                                    };
                                    return div()
                                        .absolute()
                                        .right(px(1.))
                                        .top(top - px((height - MARK_HEIGHT) / 2.))
                                        .h(px(height))
                                        .w(px(if active {
                                            ACTIVE_MARK_WIDTH
                                        } else {
                                            MARK_WIDTH
                                        }))
                                        .bg(prompt_color)
                                        .into_any_element();
                                }
                                let mixed = !prompt_rows.is_empty();
                                let items = prompt_rows
                                    .into_iter()
                                    .map(|row| {
                                        let (index, content) = prompts[row];
                                        (
                                            index,
                                            content.source_version(),
                                            prompt_label(content.source_blocks()),
                                        )
                                    })
                                    .collect();
                                let button = ButtonLike::new(("chat-minimap-mark", mark))
                                    .style(ButtonStyle::Transparent)
                                    .size(ButtonSize::None)
                                    .width(px(MINIMAP_WIDTH))
                                    .height(hit_height.into())
                                    .tab_index(0isize);
                                div()
                                    .id(("chat-minimap-mark-hit", mark))
                                    .absolute()
                                    .right_0()
                                    .top(top - (hit_height - px(MARK_HEIGHT)) / 2.)
                                    .on_click(|_, _, cx| cx.stop_propagation())
                                    .child(self.render_chat_bookmark_mark(
                                        button,
                                        &bookmark_rows,
                                        items,
                                        (mixed.then_some(prompt_color), active),
                                        active_bookmark,
                                        cx,
                                    ))
                                    .into_any_element()
                            },
                        ))
                        .children(preview),
                ),
        )
    }

    fn hover_chat_minimap(
        &mut self,
        pointer_y: Pixels,
        prompt_rows: &[Option<usize>],
        bookmark_slots: &[bool],
        hit_height: Pixels,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.chat_navigation.rail_bounds.get() else {
            return;
        };
        let hovered = minimap_hover_at(pointer_y, bounds, prompt_rows, bookmark_slots, hit_height);
        if self.chat_navigation.hovered != hovered {
            self.chat_navigation.hovered = hovered;
            cx.notify();
        }
    }

    fn jump_to_hovered_chat_prompt(&mut self, cx: &mut Context<Self>) {
        let Some(MinimapHover::Prompt(row)) = self.chat_navigation.hovered else {
            return;
        };
        let target = prompts(self.thread.read(cx).entries())
            .nth(row)
            .map(|(index, content)| (index, content.source_version()));
        if let Some((index, version)) = target {
            self.jump_to_chat_prompt(index, version, cx);
        }
    }

    pub(in crate::conversation_view) fn jump_to_chat_prompt(
        &mut self,
        index: usize,
        version: MessageContentVersion,
        cx: &mut Context<Self>,
    ) {
        let is_current = self
            .thread
            .read(cx)
            .entries()
            .get(index)
            .and_then(navigation_prompt)
            .is_some_and(|content| content.source_version() == version);
        if !is_current {
            return;
        }
        self.chat_bookmarks.clear_pin();
        self.chat_navigation.highlight = Some((index, version));
        self.chat_navigation.pinned = Some((index, version));
        let viewport = self.list_state.viewport_bounds();
        if let Some(bounds) = self.list_state.bounds_for_item(index)
            && bounds.bottom() > viewport.top()
            && bounds.top() < viewport.bottom()
            && bounds.size.height <= viewport.size.height
        {
            if bounds.top() < viewport.top() || bounds.bottom() > viewport.bottom() {
                self.list_state.pause_following_tail();
                self.list_state.scroll_to_reveal_item(index);
            }
            cx.notify();
        } else {
            self.scroll_to_entry(index, cx);
        }
        self.chat_navigation._clear_highlight = Some(cx.spawn(async move |view, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(850))
                .await;
            let _ = view.update(cx, |view, cx| {
                view.chat_navigation.highlight = None;
                cx.notify();
            });
        }));
    }

    #[cfg(test)]
    pub(in crate::conversation_view) fn chat_prompt_is_highlighted(
        &self,
        index: usize,
        version: MessageContentVersion,
    ) -> bool {
        self.chat_navigation.highlights(index, version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_label_uses_first_nonblank_line() {
        let blocks = [acp_v2::ContentBlock::Text(acp_v2::TextContent::new(
            "\n  First prompt  \nSecond line",
        ))];
        assert_eq!(prompt_label(&blocks).as_ref(), "First prompt");
        assert_eq!(prompt_label(&[]).as_ref(), "Message without text");
    }

    #[test]
    fn navigation_excludes_known_service_commands_only() {
        for command in ["/clone", "/fork id", "/compact summarize this"] {
            assert!(is_service_command(command));
        }
        for prompt in [
            "/skill:review look at this",
            "/compactness",
            "Explain /compact",
        ] {
            assert!(!is_service_command(prompt));
        }
    }

    #[test]
    fn test_zepi_chat_minimap_interleaves_bookmarks_and_prompts() {
        use MinimapRow::{Bookmark, Prompt};
        assert_eq!(
            minimap_rows([1, 4, 9].into_iter().map(Some), [2, 2, 6, 10].into_iter()),
            [
                Prompt(0),
                Bookmark(0),
                Bookmark(1),
                Prompt(1),
                Bookmark(2),
                Prompt(2),
                Bookmark(3)
            ],
        );
    }

    #[test]
    fn test_minimap_groups_prompt_marks_even_when_reply_marks_fit_separately() {
        use MinimapRow::{Bookmark, Prompt};
        let entries = [4, 4, 6, 6];
        let rows = minimap_rows([Some(1), None, Some(9)].into_iter(), entries.into_iter());
        assert_eq!(
            rows,
            [
                Prompt(0),
                Bookmark(0),
                Bookmark(1),
                Bookmark(2),
                Bookmark(3),
                Prompt(2)
            ],
        );
        assert_eq!(
            minimap_units(&rows, &entries, 5, |entry| entry == 4),
            [0..1, 1..3, 3..4, 4..5, 5..6],
        );
    }

    #[test]
    fn test_zepi_minimap_hover_uses_bookmark_hit_bounds() {
        let bounds = Bounds::from_corners(
            gpui::point(px(0.), px(100.)),
            gpui::point(px(18.), px(133.)),
        );
        let hover = |y| {
            minimap_hover_at(
                px(y),
                bounds,
                &[Some(0), None, Some(1), None],
                &[false, true, false, true],
                px(8.),
            )
        };
        assert_eq!(hover(101.5), Some(MinimapHover::Prompt(0)));
        assert_eq!(hover(106.), None);
        assert_eq!(hover(108.), Some(MinimapHover::BookmarkSlot(1)));
        assert_eq!(hover(121.5), Some(MinimapHover::Prompt(1)));
        assert_eq!(hover(131.5), Some(MinimapHover::BookmarkSlot(3)));
    }

    #[test]
    fn test_zepi_dense_minimap_groups_bookmarks_by_answer_first() {
        let entries = [2, 2, 4, 4];
        let rows = minimap_rows([1, 3, 5].into_iter().map(Some), entries.into_iter());
        assert_eq!(
            minimap_units(&rows, &entries, rows.len(), |_| false).len(),
            rows.len(),
        );
        assert_eq!(
            minimap_units(&rows, &entries, 5, |_| false),
            [0..1, 1..3, 3..4, 4..6, 6..7]
        );
    }

    #[test]
    fn test_zepi_minimap_reference_prefers_the_last_visible_target_it_reached() {
        let reference = px(100.);
        assert!(nearer_to_reference(px(80.), px(40.), reference));
        assert!(!nearer_to_reference(px(125.), px(80.), reference));
        assert!(nearer_to_reference(px(115.), px(125.), reference));
        assert!(nearer_to_reference(px(90.), px(115.), reference));
        assert!(!nearer_to_reference(px(40.), px(80.), reference));
    }

    #[test]
    fn minimap_fills_the_rail_and_groups_only_when_it_must() {
        assert_eq!(rail_height(2, px(600.)), px(13.));
        assert_eq!(rail_height(400, px(600.)), px(600.));
        assert_eq!(mark_count(20, px(400.)), 20);
        assert_eq!(mark_count(400, px(400.)), 41);
        assert_eq!(mark_index(0, 400, 41), 0);
        assert_eq!(mark_index(399, 400, 41), 40);
        assert_eq!(mark_index(7, 20, 20), 7);
    }

    #[test]
    fn grouped_marks_still_resolve_every_prompt() {
        let (count, rail) = (400, px(400.));
        let marks = mark_count(count, rail);
        for row in 0..count {
            let mark = mark_index(row, count, marks);
            let y = mark_top(mark, marks, rail);
            let resolved = row_from_pointer(px(100.) + y, px(100.), rail, count);
            assert_eq!(mark_index(resolved, count, marks), mark, "row {row}");
        }
        assert_eq!(row_from_pointer(px(0.), px(100.), rail, count), 0);
        assert_eq!(row_from_pointer(px(900.), px(100.), rail, count), count - 1);
        assert_eq!(row_from_pointer(px(0.), px(0.), px(0.), count), 0);
    }

    #[gpui::test]
    fn minimap_tracks_visible_prompts(cx: &mut gpui::TestAppContext) {
        struct PromptViewport(ListState);

        impl Render for PromptViewport {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                list(self.0.clone(), |_, _, _| {
                    div().h(px(30.)).into_any_element()
                })
                .size_full()
            }
        }

        let cx = cx.add_empty_window();
        let draw = |count, height, scroll: usize, cx: &mut gpui::VisualTestContext| {
            let state = ListState::new(count, gpui::ListAlignment::Top, px(0.))
                .with_uniform_item_height(px(30.))
                .measure_all();
            state.scroll_to(ListOffset {
                item_ix: scroll / 30,
                offset_in_item: px((scroll % 30) as f32),
            });
            cx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(100.), px(height)),
                |_, cx| cx.new(|_| PromptViewport(state.clone())).into_any_element(),
            );
            state
        };
        let content = MessageContent::default();
        for (count, height, scroll, expected) in [
            (4, 90., 0, 0),
            (4, 90., 12, 1),
            (4, 90., 18, 2),
            (4, 90., 30, 3),
            (8, 120., 89, 5),
            (8, 120., 91, 6),
            (8, 120., 120, 7),
        ] {
            let state = draw(count, height, scroll, cx);
            let prompts: Vec<_> = (0..count).map(|index| (index, &content)).collect();
            assert_eq!(prompt_row_in_viewport(&state, &prompts), Some(expected));
        }

        let navigation = ChatNavigation::default();
        let second = MessageContent::default();
        let prompts = [(0, &content), (7, &second)];
        for (scroll, expected) in [(45, None), (110, Some(1)), (45, Some(1)), (15, Some(0))] {
            let state = draw(12, 120., scroll, cx);
            assert_eq!(navigation.current_row(&state, &prompts, None), expected);
        }
    }

    #[gpui::test]
    fn minimap_reaches_the_last_visible_mark_before_scrollbar_release(cx: &mut gpui::TestAppContext) {
        let state = ListState::new(12, gpui::ListAlignment::Top, px(0.))
            .with_estimated_item_height(px(90.));
        state.set_follow_mode(gpui::FollowMode::Tail);
        let cx = cx.add_empty_window();
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(100.), px(120.)),
                |_, _| list(state.clone(), |_, _, _| div().h(px(30.)).into_any_element()).size_full(),
            );
        };
        draw(cx);
        state.scrollbar_drag_started();
        let frozen_end = state.max_offset_for_scrollbar().y;
        state.set_offset_from_scrollbar(gpui::point(px(0.), px(0.)));
        draw(cx);
        state.set_offset_from_scrollbar(gpui::point(px(0.), -frozen_end));
        draw(cx);

        let viewport = state.viewport_bounds();
        assert!(state.is_scrollbar_dragging());
        assert_eq!(-state.scroll_px_offset_for_scrollbar().y, frozen_end);
        assert!(nearer_to_reference(
            viewport.bottom() - px(2.),
            viewport.top() + px(15.),
            viewport_reference_y(&state),
        ));
        state.scrollbar_drag_ended();
        assert!(-state.scroll_px_offset_for_scrollbar().y < frozen_end);
    }

    #[gpui::test]
    fn navigation_popup_opens_at_the_bottom_when_the_last_row_is_selected(
        cx: &mut gpui::TestAppContext,
    ) {
        crate::conversation_view::tests::init_test(cx);
        let (popup, cx) = cx.add_window_view(|_, cx| {
            let version = MessageContent::default().source_version();
            let scroll = UniformListScrollHandle::new();
            scroll.scroll_to_item_strict(45, ScrollStrategy::Center);
            ChatNavigationPopup {
                thread: WeakEntity::new_invalid(),
                rows: (0..46)
                    .map(|row| NavigationItem::Prompt {
                        entry: row,
                        version,
                        number: row + 1,
                        label: "Prompt".into(),
                    })
                    .collect(),
                prompt_count: 46,
                selected: 45,
                focus: cx.focus_handle(),
                scroll,
            }
        });
        cx.draw(
            gpui::point(px(0.), px(0.)),
            gpui::size(px(800.), px(600.)),
            |_, _| popup.clone().into_any_element(),
        );
        popup.read_with(cx, |popup, _| {
            assert_eq!(popup.scroll.is_scrolled_to_end(), Some(true));
        });
    }
}
