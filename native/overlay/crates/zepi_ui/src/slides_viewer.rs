//! Pptx preview: continuous slide tape rasterized by deckcraft (vello_cpu), ctrl+wheel zoom,
//! drag pan on the backdrop, region selection with copy/send, editor-like autohide scrollbar.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use deckcraft_geom::{Affine as DAffine, Point as DPoint};
use deckcraft_model::Presentation;
use deckcraft_render::{RenderOpts, place_slide, render_slide};
use editor::{Editor, EditorEvent, EditorMode};
use gpui::prelude::*;
use gpui::{EntityId, 
    actions, App, AppContext, ClipboardItem, Context, Entity, FocusHandle, ImageFormat,
    Focusable, IntoElement, InteractiveElement, MouseButton, ParentElement, Pixels,
    Point, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, div, img, px,
};
use gpui::{ImageSource, ScrollHandle};
use project::{Project, ProjectEntryId, ProjectPath};
use theme::ActiveTheme;
use ui::{
    ButtonCommon, Clickable, Color, Icon, IconButton, IconName, IconSize, Label,
    LabelCommon, LabelSize, Tooltip, VisibleOnHover,
};
use workspace::item::{ItemBufferKind, Item, ProjectItem, TabContentParams};
use workspace::{Pane, Workspace, register_project_item, register_serializable_item};

actions!(
    office_viewer,
    [
        CopySelection,
        ToggleSearch,
        SearchNext,
        SearchPrev,
        ClearSelection,
        SendSlideText,
        CopyRegionImage,
        SendRegionImage,
        PagePrev,
        PageNext
    ]
);

const BASE_SUPERSAMPLE: f64 = 2.0;
const TAPE_PAD: f32 = 24.0;
const CACHE_CAP: usize = 12;
const ZOOM_MIN: f64 = 0.25;
const ZOOM_MAX: f64 = 4.0;

pub fn init(cx: &mut App) {
    wordcraft_fonts::FontDb::global().load_system_fonts();
    register_project_item::<SlidesView>(cx);
    register_serializable_item::<SlidesView>(cx);
    cx.bind_keys([
        gpui::KeyBinding::new("ctrl-c", CopySelection, Some("OfficeView")),
        gpui::KeyBinding::new("escape", ClearSelection, Some("OfficeView")),
        gpui::KeyBinding::new("ctrl-f", ToggleSearch, Some("OfficeView")),
        gpui::KeyBinding::new("up", PagePrev, Some("OfficeView")),
        gpui::KeyBinding::new("down", PageNext, Some("OfficeView")),
        gpui::KeyBinding::new("enter", SearchNext, Some("OfficeSearch")),
        gpui::KeyBinding::new("shift-enter", SearchPrev, Some("OfficeSearch")),
        gpui::KeyBinding::new("escape", ToggleSearch, Some("OfficeSearch")),
    ]);
}

pub(crate) fn place_region_toolbar(anchor: Point<Pixels>, toolbar: gpui::Div) -> gpui::Div {
    ui::h_flex()
        .absolute()
        .left_0()
        .right(px(16.)) // Keep the scrollbar hit area clear.
        .top(anchor.y)
        .child(div().w(anchor.x.max(px(0.))).min_w_0().flex_shrink_1())
        .child(toolbar.flex_none().max_w_full().flex_wrap())
}

fn raster_for(zoom: f64) -> f64 {
    (((zoom * BASE_SUPERSAMPLE) * 2.0).round() / 2.0).clamp(0.5, 4.0)
}

fn raster_key(zoom: f64) -> u32 {
    (raster_for(zoom) * 2.0) as u32
}

#[derive(Clone)]
struct LineGeom {
    start: usize,
    end: usize,
    top: f64,
    bottom: f64,
    caret_x: Vec<f64>,
}

#[derive(Clone)]
struct ParaGeom {
    text: String,
    lines: Vec<LineGeom>,
}

#[derive(Clone)]
struct TextBlock {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    text: String,
    paras: Vec<ParaGeom>,
    xform: DAffine,
}

#[derive(Clone, Copy)]
struct Hit {
    slide: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

fn slide_blocks(pres: &Presentation, ix: usize) -> Vec<TextBlock> {
    let placed = place_slide(pres, ix);
    let mut out = Vec::new();
    for text in &placed.texts {
        let paras: Vec<ParaGeom> = text
            .body
            .paragraphs
            .iter()
            .enumerate()
            .map(|(pi, para)| ParaGeom {
                text: para.runs.iter().map(|run| run.text.as_str()).collect(),
                lines: text
                    .layout
                    .lines
                    .iter()
                    .filter(|line| line.para == pi)
                    .map(|line| LineGeom {
                        start: line.start,
                        end: line.end,
                        top: line.top,
                        bottom: line.bottom,
                        caret_x: line.caret_x.clone(),
                    })
                    .collect(),
            })
            .filter(|para| !para.text.trim().is_empty())
            .collect();
        let body: String = paras
            .iter()
            .map(|para| para.text.as_str())
            .collect::<Vec<_>>()
            .join("
");
        if body.trim().is_empty() {
            continue;
        }
        let r = text.layout.inner;
        let corners = [
            text.transform * DPoint::new(r.x0, r.y0),
            text.transform * DPoint::new(r.x1, r.y0),
            text.transform * DPoint::new(r.x1, r.y1),
            text.transform * DPoint::new(r.x0, r.y1),
        ];
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for c in corners {
            x0 = x0.min(c.x);
            y0 = y0.min(c.y);
            x1 = x1.max(c.x);
            y1 = y1.max(c.y);
        }
        out.push(TextBlock {
            x0: x0 as f32,
            y0: y0 as f32,
            x1: x1 as f32,
            y1: y1 as f32,
            text: body,
            paras,
            xform: text.transform,
        });
    }
    out
}

pub struct SlidesItem {
    path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    abs_path: PathBuf,
    pub pres: Option<Arc<Presentation>>,
    pub import_error: Option<String>,
    loaded_stamp: Option<crate::office_file::DiskStamp>,
}

fn import_presentation(bytes: &[u8]) -> Result<Arc<Presentation>> {
    let (pres, _warnings) = deckcraft_pptx::import_checked(bytes)?;
    Ok(Arc::new(pres))
}

impl project::ProjectItem for SlidesItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let ext = path
            .path
            .extension()
            .map(|ext| ext.to_ascii_lowercase())
            .or_else(|| {
                project
                    .read(cx)
                    .absolute_path(path, cx)
                    .and_then(|abs| abs.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase()))
            })?;
        if ext != "pptx" {
            return None;
        }
        let abs_path = project.read(cx).absolute_path(path, cx)?;
        let entry_id = project.read(cx).entry_for_path(path, cx).map(|entry| entry.id);
        let path = path.clone();
        let abs_for_err = abs_path.clone();
        Some(cx.spawn(async move |cx| {
            let (attempted, loaded) = cx
                .background_executor()
                .spawn(async move {
                    let attempted = crate::disk_stamp(&abs_path);
                    (attempted, crate::office_file::import_stamped(&abs_path, import_presentation))
                })
                .await;
            let loaded = loaded.and_then(|(imported, stamp)| {
                crate::office_file::check_stamp(&abs_for_err, stamp)?;
                Ok((imported, stamp))
            });
            Ok(match loaded {
                Ok((pres, stamp)) => cx.new(|_| SlidesItem {
                    path,
                    entry_id,
                    abs_path: abs_for_err,
                    pres: Some(pres),
                    import_error: None,
                    loaded_stamp: Some(stamp),
                }),
                Err(error) => cx.new(|_| SlidesItem {
                    path,
                    entry_id,
                    abs_path: abs_for_err,
                    pres: None,
                    import_error: Some(format!("{error:#}")),
                    loaded_stamp: attempted,
                }),
            })
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
struct PanDrag {
    button: MouseButton,
    start_pos: Point<Pixels>,
    start_offset: Point<Pixels>,
}

#[derive(Clone, Copy)]
struct ThumbDrag {
    start_y: Pixels,
    start_top: f32,
    track: f32,
    max: f32,
}

#[derive(Clone, Copy)]
struct Region {
    slide: usize,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    live: bool,
}

impl Region {
    fn norm(&self) -> (f32, f32, f32, f32) {
        (
            self.x0.min(self.x1),
            self.y0.min(self.y1),
            self.x0.max(self.x1),
            self.y0.max(self.y1),
        )
    }
}

pub struct SlidesView {
    item: Entity<SlidesItem>,
    focus_handle: FocusHandle,
    zoom: f64,
    cache: HashMap<(usize, u32), Arc<gpui::Image>>,
    order: Vec<(usize, u32)>,
    pending: Vec<(usize, u32)>,
    blocks: HashMap<usize, Arc<Vec<TextBlock>>>,
    region: Option<Region>,
    pan: Option<PanDrag>,
    thumb_drag: Option<ThumbDrag>,
    scroll_reveal_until: Option<Instant>,
    scroll_timer_armed: bool,
    last_offset: Point<Pixels>,
    search_open: bool,
    search_editor: Option<Entity<Editor>>,
    page_editor: Option<Entity<Editor>>,
    focus_page_on_render: bool,
    focus_search_on_render: bool,
    focus_on_first_render: bool,
    search_query: String,
    hits: Vec<Hit>,
    hit_ix: usize,
    search_gen: u32,
    scroll: ScrollHandle,
    _watch_task: Option<Task<()>>,
    reload_again: bool,
    // previous generation of rasters, shown until the new one is ready (no blink)
    stale: HashMap<(usize, u32), Arc<gpui::Image>>,
    // bumped on every disk reload; keeps gpui image ids unique so the
    // texture cache cannot serve stale pixels after the file changed
    raster_gen: u32,
    image_tag: u32,
}

fn arm_timer(
    view: &Entity<SlidesView>,
    cx: &mut App,
    which: fn(&mut SlidesView) -> &mut Option<Instant>,
    armed: fn(&mut SlidesView) -> &mut bool,
    millis: u64,
) {
    let deadline = Instant::now() + Duration::from_millis(millis);
    let spawn = view
        .update(cx, |this, cx| {
            *which(this) = Some(deadline);
            cx.notify();
            !*armed(this)
        })
        ;
    if !spawn {
        return;
    }
    let _ = view.update(cx, |this, _| *armed(this) = true);
    let weak = view.downgrade();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(millis + 100))
            .await;
        let _ = weak.update(cx, |this, cx| {
            *armed(this) = false;
            let expired = which(this).is_some_and(|deadline| Instant::now() >= deadline);
            if expired {
                *which(this) = None;
                cx.notify();
            }
        });
    })
    .detach();
}

impl SlidesView {
    pub fn new(
        item: Entity<SlidesItem>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            item,
            focus_handle: cx.focus_handle(),
            zoom: 1.0,
            cache: HashMap::default(),
            order: Vec::new(),
            pending: Vec::new(),
            blocks: HashMap::default(),
            region: None,
            pan: None,
            thumb_drag: None,
            scroll_reveal_until: None,
            scroll_timer_armed: false,
            last_offset: gpui::point(px(0.), px(0.)),
            search_open: false,
            search_editor: None,
            page_editor: None,
            focus_page_on_render: false,
            focus_search_on_render: false,
            focus_on_first_render: true,
            search_query: String::new(),
            hits: Vec::new(),
            hit_ix: 0,
            search_gen: 0,
            scroll: ScrollHandle::default(),
            _watch_task: None,
            reload_again: false,
            stale: HashMap::default(),
            raster_gen: 0,
            image_tag: next_image_tag(),
        };
        this.ensure(0, cx);
        // Worktree events can be missed when a writer replaces the file (python-pptx and
        // Office save by rename-over), so the visible file is polled as well.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_secs(2))
                .await;
            let Ok((abs, loaded)) =
                this.read_with(cx, |this, cx| {
                    let item = this.item.read(cx);
                    (item.abs_path.clone(), item.loaded_stamp)
                })
            else {
                break;
            };
            let Some(stamp) = crate::disk_stamp(&abs) else { continue };
            if Some(stamp) != loaded {
                this.update(cx, |this, cx| this.schedule_reload(cx)).ok();
            }
        })
        .detach();
        let entry_id = this.item.read(cx).entry_id;
        let watch_path = this.item.read(cx).path.clone();
        cx.subscribe(&project, move |this, _project, event, cx| {
            let project::Event::WorktreeUpdatedEntries(worktree_id, updates) = event else {
                return;
            };
            // entry id changes when the file is replaced (agent rewrites via rename),
            // so match the relative path inside the same worktree as well
            let touched = updates.iter().any(|(rel_path, id, change)| {
                let relevant = matches!(
                    change,
                    project::PathChange::Updated
                        | project::PathChange::Added
                        | project::PathChange::Loaded
                );
                relevant
                    && (Some(*id) == entry_id
                        || (*worktree_id == watch_path.worktree_id
                            && rel_path.as_ref() == watch_path.path.as_ref()))
            });
            if touched {
                this.schedule_reload(cx);
            }
        })
        .detach();
        this
    }

    /// Debounced reload after the pptx changes on disk (worktree fs watch).
    fn schedule_reload(&mut self, cx: &mut Context<Self>) {
        if self._watch_task.is_some() {
            // file changed again mid-reload - queue another pass
            self.reload_again = true;
            return;
        }
        let abs = self.item.read(cx).abs_path.clone();
        let item = self.item.clone();
        self._watch_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(office_knob("reloadDebounceMs", 600)))
                .await;
            // PowerPoint/OneDrive may hold the file briefly after save - retry
            let mut imported = Err(anyhow::anyhow!("not attempted"));
            for attempt in 0..4u32 {
                if attempt > 0 {
                    cx.background_executor()
                        .timer(Duration::from_millis(400))
                        .await;
                }
                let abs_try = abs.clone();
                imported = cx
                    .background_executor()
                    .spawn(async move { crate::office_file::import_stamped(&abs_try, import_presentation) })
                    .await;
                if imported.is_ok() {
                    break;
                }
                log::warn!(
                    "slides_viewer: reload attempt {attempt} failed: {}",
                    imported.as_ref().err().map(|e| e.to_string()).unwrap_or_default()
                );
            }
            let _ = this.update(cx, |this, cx| {
                this._watch_task = None;
                let mut again = std::mem::take(&mut this.reload_again);
                match imported {
                    Ok((pres, stamp)) if crate::disk_stamp(&abs) == Some(stamp) => {
                        log::info!("slides_viewer: presentation reloaded from disk");
                        item.update(cx, |item, _| {
                            item.pres = Some(pres);
                            item.import_error = None;
                            item.loaded_stamp = Some(stamp);
                        });
                        this.raster_gen = this.raster_gen.wrapping_add(1);
                        this.stale = std::mem::take(&mut this.cache);
                        this.order.clear();
                        this.pending.clear();
                        this.blocks.clear();
                        this.region = None;
                        this.hits.clear();
                        this.hit_ix = 0;
                        this.ensure_visible(cx);
                        if this.search_open {
                            this.recompute_matches(cx);
                        }
                        cx.notify();
                    }
                    Ok(_) => again = true,
                    Err(error) => {
                        log::warn!("slides_viewer: reload failed: {error:#}");
                    }
                }
                if again {
                    this.schedule_reload(cx);
                }
            });
        }));
    }

    fn slide_count(&self, cx: &App) -> usize {
        self.item.read(cx).pres.as_ref().map_or(0, |pres| pres.slides.len())
    }

    fn slide_size_px(&self, cx: &App) -> (f32, f32) {
        let Some(pres) = self.item.read(cx).pres.as_ref() else {
            return (960.0 * self.zoom as f32, 540.0 * self.zoom as f32);
        };
        let size = pres.slide_size;
        (
            size.width as f32 * self.zoom as f32,
            size.height as f32 * self.zoom as f32,
        )
    }

    fn blocks_for(&mut self, ix: usize, cx: &App) -> Arc<Vec<TextBlock>> {
        if let Some(blocks) = self.blocks.get(&ix) {
            return blocks.clone();
        }
        let Some(pres) = self.item.read(cx).pres.clone() else {
            return Arc::new(Vec::new());
        };
        let blocks = Arc::new(slide_blocks(&pres, ix));
        self.blocks.insert(ix, blocks.clone());
        blocks
    }

    fn slide_origin(&self, ix: usize, cx: &App) -> Point<Pixels> {
        let (slide_w, slide_h) = self.slide_size_px(cx);
        let bounds = self.scroll.bounds();
        let offset = self.scroll.offset();
        let content_x = ((f32::from(bounds.size.width) - slide_w) / 2.0).max(0.0);
        let content_y = TAPE_PAD + ix as f32 * (slide_h + slide_gap());
        gpui::point(
            bounds.origin.x + px(content_x) + offset.x,
            bounds.origin.y + px(content_y) + offset.y,
        )
    }

    fn slide_pt(&self, ix: usize, pos: Point<Pixels>, cx: &App) -> (f32, f32) {
        let origin = self.slide_origin(ix, cx);
        (
            f32::from(pos.x - origin.x) / self.zoom as f32,
            f32::from(pos.y - origin.y) / self.zoom as f32,
        )
    }

    fn region_text(&mut self, region: Region, cx: &App) -> String {
        let (x0, y0, x1, y1) = region.norm();
        let blocks = self.blocks_for(region.slide, cx);
        blocks
            .iter()
            .filter(|b| b.x0 < x1 && b.x1 > x0 && b.y0 < y1 && b.y1 > y0)
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn region_image(&self, region: Region, cx: &App) -> Option<gpui::Image> {
        let key = raster_key(self.zoom);
        let image = self.cache.get(&(region.slide, key))?;
        let size = self.item.read(cx).pres.as_ref()?.slide_size;
        crate::crop_office_region(&image.bytes, region.norm(), (size.width, size.height))
    }

    fn source_note(&self, slide: usize, cx: &App) -> String {
        let path = self.item.read(cx).abs_path.display();
        let total = self.slide_count(cx);
        format!("\n[source: {path} | slide {}/{}]", slide + 1, total)
    }

    fn set_zoom(&mut self, zoom: f64, cx: &mut Context<Self>) {
        let zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        if (zoom - self.zoom).abs() < f64::EPSILON {
            return;
        }
        self.zoom = zoom;
        self.region = None;
        cx.notify();
    }

    fn goto_prev(&mut self, cx: &mut Context<Self>) {
        let cur = self.current_index(cx);
        if cur > 0 {
            self.scroll_to_slide(cur - 1, cx);
        }
    }

    fn goto_next(&mut self, cx: &mut Context<Self>) {
        let cur = self.current_index(cx);
        let last = self.slide_count(cx).saturating_sub(1);
        if cur < last {
            self.scroll_to_slide(cur + 1, cx);
        }
    }

    fn current_index(&self, cx: &App) -> usize {
        let count = self.slide_count(cx);
        if count == 0 {
            return 0;
        }
        let (_, h) = self.slide_size_px(cx);
        let step = h + slide_gap();
        if step <= 0.0 {
            return 0;
        }
        let pos = -f32::from(self.scroll.offset().y) - TAPE_PAD;
        ((pos / step).round() as isize).clamp(0, count as isize - 1) as usize
    }

    fn create_page_editor(&self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Editor> {
        let page = (self.current_index(cx) + 1).to_string();
        let buffer = cx.new(|cx| language::Buffer::local(page, cx));
        let buffer = cx.new(|cx| multi_buffer::MultiBuffer::singleton(buffer, cx));
        let editor = cx.new(|cx| Editor::new(EditorMode::SingleLine, buffer, None, window, cx));
        cx.subscribe(&editor, move |this, editor, event: &EditorEvent, cx| {
            match event {
                EditorEvent::BufferEdited => {
                    let text = editor.read(cx).text(cx);
                    if let Ok(n) = text.trim().parse::<usize>() {
                        if n >= 1 {
                            let last = this.slide_count(cx).saturating_sub(1);
                            this.scroll_to_slide((n - 1).min(last), cx);
                        }
                    }
                }
                EditorEvent::Blurred => {
                    this.page_editor = None;
                    cx.notify();
                }
                _ => {}
            }
        })
        .detach();
        editor
    }
    fn scroll_to_slide(&mut self, ix: usize, cx: &mut Context<Self>) {
        let (_, slide_h) = self.slide_size_px(cx);
        let top = TAPE_PAD + ix as f32 * (slide_h + slide_gap());
        self.scroll.set_offset(gpui::point(px(0.), -px(top)));
        self.ensure(ix, cx);
        cx.notify();
    }

    fn recompute_matches(&mut self, cx: &mut Context<Self>) {
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;
        let query = self.search_query.trim().to_lowercase();
        self.hits.clear();
        self.hit_ix = 0;
        if query.is_empty() {
            cx.notify();
            return;
        }
        let pres = self.item.read(cx).pres.clone();
        if pres.is_none() {
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let hits = cx
                .background_executor()
                .spawn(async move {
                  std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let Some(pres) = pres else {
                        return Vec::new();
                    };
                    let mut hits = Vec::new();
                    for slide in 0..pres.slides.len() {
                        for block in slide_blocks(&pres, slide) {
                            for para in &block.paras {
                                for (ms, me) in scan_char_matches(&para.text, &query) {
                                    for line in &para.lines {
                                        let seg_start = ms.max(line.start);
                                        let seg_end = me.min(line.end);
                                        if seg_start >= seg_end {
                                            continue;
                                        }
                                        let caret = |ch: usize| -> f64 {
                                            let idx = (ch - line.start).min(line.caret_x.len().saturating_sub(1));
                                            line.caret_x.get(idx).copied().unwrap_or(0.0)
                                        };
                                        let local = [
                                            DPoint::new(caret(seg_start), line.top),
                                            DPoint::new(caret(seg_end), line.top),
                                            DPoint::new(caret(seg_end), line.bottom),
                                            DPoint::new(caret(seg_start), line.bottom),
                                        ];
                                        let (mut hx0, mut hy0, mut hx1, mut hy1) =
                                            (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
                                        for point in local {
                                            let mapped = block.xform * point;
                                            hx0 = hx0.min(mapped.x);
                                            hy0 = hy0.min(mapped.y);
                                            hx1 = hx1.max(mapped.x);
                                            hy1 = hy1.max(mapped.y);
                                        }
                                        hits.push(Hit {
                                            slide,
                                            x0: hx0 as f32,
                                            y0: hy0 as f32,
                                            x1: hx1 as f32,
                                            y1: hy1 as f32,
                                        });
                                    }
                                }
                            }
                        }
                    }
                    hits
                  }))
                  .unwrap_or_else(|_| {
                    log::error!("slides_viewer: match geometry panicked, dropping hits");
                    Vec::new()
                  })
                })
                .await;
            let _ = this.update(cx, |this, cx| this.finish_matches(generation, hits, cx));
        })
        .detach();
    }

    fn finish_matches(&mut self, generation: u32, hits: Vec<Hit>, cx: &mut Context<Self>) {
        if self.search_gen != generation || !self.search_open {
            return;
        }
        self.hits = hits;
        self.hit_ix = 0;
        if let Some(first) = self.hits.first().map(|hit| hit.slide) {
            self.scroll_to_slide(first, cx);
        }
        cx.notify();
    }

    fn create_search_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = cx.new(|cx| Editor::single_line(window, cx));
        editor.update(cx, |editor, cx| {
            editor.set_placeholder_text("Search in presentation...", window, cx);
        });
        cx.subscribe_in(&editor, window, |this, _editor, event, _window, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                this.sync_query(cx);
            }
        })
        .detach();
        self.search_editor = Some(editor);
    }

    fn sync_query(&mut self, cx: &mut Context<Self>) {
        let query = self
            .search_editor
            .as_ref()
            .map(|editor| editor.read(cx).text(cx))
            .unwrap_or_default();
        if query != self.search_query {
            self.search_query = query;
            self.recompute_matches(cx);
        }
    }

    fn send_slide_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(region) = self.region {
            let text = self.region_text(region, cx);
            if text.trim().is_empty() {
                return;
            }
            let path = self.item.read(cx).abs_path.clone();
            let location = format!("slide {}", region.slide + 1);
            let content = crate::OfficeContent::Selection { path, location, text };
            if crate::send_office_to_agent(content, window, cx) {
                self.region = None;
                cx.notify();
            }
            return;
        }
        let Some(slide) = self.center_slide(cx) else {
            return;
        };
        let blocks = self.blocks_for(slide, cx);
        let text = blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            let note = self.source_note(slide, cx);
            let content = crate::OfficeContent::Text(format!("{text}{note}"));
            crate::send_office_to_agent(content, window, cx);
        }
    }

    pub fn deploy_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let opening = !self.search_open;
        self.search_open = true;
        if self.search_editor.is_none() {
            self.create_search_editor(window, cx);
        }
        if opening {
            self.recompute_matches(cx);
        }
        self.focus_search_on_render = true;
        cx.notify();
    }

    fn copy_region_image(&mut self, cx: &mut Context<Self>) {
        let Some(region) = self.region else {
            return;
        };
        let Some(image) = self.region_image(region, cx) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_image(&image));
    }

    fn send_region_image(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(region) = self.region else {
            return;
        };
        let Some(image) = self.region_image(region, cx) else {
            return;
        };
        let path = self.item.read(cx).abs_path.clone();
        let location = format!("slide {}", region.slide + 1);
        let content = crate::OfficeContent::Image { path, location, image };
        if crate::send_office_to_agent(content, window, cx) {
            self.region = None;
            cx.notify();
        }
    }

    fn step_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        let len = self.hits.len() as isize;
        self.hit_ix = ((self.hit_ix as isize + delta).rem_euclid(len)) as usize;
        self.scroll_to_slide(self.hits[self.hit_ix].slide, cx);
    }

    fn sel_drag_active(&self) -> bool {
        self.pan.is_some()
            || self.thumb_drag.is_some()
            || self.region.is_some_and(|region| region.live)
    }

    fn center_slide(&self, cx: &App) -> Option<usize> {
        let (_, slide_h) = self.slide_size_px(cx);
        let step = slide_h + slide_gap();
        let viewport = self.scroll.bounds().size.height;
        let y = -f32::from(self.scroll.offset().y) + f32::from(viewport) / 2.0;
        centered_slide_index(y, step, self.slide_count(cx))
    }

    fn ensure(&mut self, ix: usize, cx: &mut Context<Self>) {
        let key = raster_key(self.zoom);
        let slot = (ix, key);
        if self.pending.contains(&slot) {
            return;
        }
        if self.cache.contains_key(&slot) {
            self.order.retain(|s| *s != slot);
            self.order.push(slot);
            return;
        }
        if ix >= self.slide_count(cx) {
            return;
        }
        self.pending.push(slot);
        let Some(pres) = self.item.read(cx).pres.clone() else {
            return;
        };
        let raster_gen = self.raster_gen;
        let id_upper = ((self.image_tag as u64 & 0x3FFF) << 48) | ((raster_gen as u64 & 0xFFFF) << 32);
        let view = cx.entity();
        cx.spawn(async move |_this, cx| {
            let rendered = cx
                .background_executor()
                .spawn(async move { rasterize_slide(pres, ix, key, id_upper) })
                .await;
            let _ = cx.update(|cx| {
                let _ = view.update(cx, |this, cx| {
                    this.pending.retain(|pending| pending != &slot);
                    if this.raster_gen != raster_gen {
                        return;
                    }
                    if let Err(error) = &rendered {
                        log::error!("slides_viewer rasterize slide {} failed: {error:#}", slot.0 + 1);
                    }
                    if let Ok(image) = rendered {
                        this.cache.insert(slot, Arc::new(image));
                        this.order.push(slot);
                        let cap = office_knob("raster.cacheCap", CACHE_CAP as u64) as usize;
                        while this.order.len() > cap {
                            let oldest = this.order.remove(0);
                            this.cache.remove(&oldest);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn ensure_visible(&mut self, cx: &mut Context<Self>) {
        let count = self.slide_count(cx);
        if count == 0 {
            return;
        }
        let (_, slide_h) = self.slide_size_px(cx);
        let step = slide_h + slide_gap();
        let viewport = self.scroll.bounds().size.height;
        let offset = -self.scroll.offset().y;
        let first = (f32::from(offset) / step).floor() as isize - 1;
        let visible = (f32::from(viewport) / step).ceil() as isize + 2;
        for ix in first..first + visible {
            if ix >= 0 && (ix as usize) < count {
                self.ensure(ix as usize, cx);
            }
        }
    }
}

// Shared viewer settings live under `zepi.office`.
pub(crate) fn office_knob(key: &str, default: u64) -> u64 {
    office_value(key).and_then(|value| value.as_u64()).unwrap_or(default)
}

pub(crate) fn office_knob_f(key: &str, default: f64) -> f64 {
    office_value(key).and_then(|value| value.as_f64()).unwrap_or(default)
}

// mid-gray reads on both light slides and the dark tape
pub(crate) fn office_thumb_color() -> gpui::Hsla {
    gpui::rgb(0x808080).opacity(0.9).into()
}

// knobs are read on hot paths (wheel, render): cache the parsed settings by mtime
fn office_value(key: &str) -> Option<serde_json_lenient::Value> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(u64, serde_json_lenient::Value)>> = Mutex::new(None);
    let mtime = std::fs::metadata(paths::settings_file())
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64);
    let mut guard = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.as_ref().map_or(true, |(cached, _)| *cached != mtime) {
        let value = std::fs::read_to_string(paths::settings_file())
            .ok()
            .and_then(|content| {
                serde_json_lenient::from_str::<serde_json_lenient::Value>(&content).ok()
            })
            .unwrap_or(serde_json_lenient::Value::Null);
        *guard = Some((mtime, value));
    }
    let (_, root) = guard.as_ref()?;
    let mut cur = root.get("zepi")?.get("office")?;
    for part in key.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur.clone())
}

fn slide_gap() -> f32 {
    office_knob_f("pageGap", 14.0) as f32
}

static RASTER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
// gpui textures are cached globally by Image id, so every view needs its own tag
static IMAGE_TAG: AtomicU32 = AtomicU32::new(0x1234_5678);

fn next_image_tag() -> u32 {
    IMAGE_TAG.fetch_add(1, Ordering::Relaxed)
}

fn rasterize_slide(pres: Arc<Presentation>, index: usize, key: u32, id_upper: u64) -> Result<gpui::Image> {
    let _guard = RASTER_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let rendered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut scale = key as f64 / 2.0;
        let max_pixels = office_knob("raster.maxPixels", 6_000_000) as f64;
        let area = pres.slide_size.width * pres.slide_size.height * scale * scale;
        if area > max_pixels {
            scale *= (max_pixels / area).sqrt();
        }
        let opts = RenderOpts {
            scale,
            threads: 4,
            ..Default::default()
        };
        render_slide(&pres, index, &opts)
    }))
    .map_err(|_| anyhow::anyhow!("deckcraft panicked on slide {}", index + 1))?;
    let rgba = image::RgbaImage::from_raw(rendered.width, rendered.height, rendered.to_straight())
        .ok_or_else(|| anyhow::anyhow!("bad raster size"))?;
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(rgba)
        .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)?;
    Ok(gpui::Image {
        format: ImageFormat::Png,
        bytes,
        id: id_upper | (index as u64 & 0xFF_FFFF) << 8 | key as u64 & 0xFF,
    })
}

impl ProjectItem for SlidesView {
    type Item = SlidesItem;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, cx)
    }
}

impl gpui::EventEmitter<()> for SlidesView {}

impl gpui::Focusable for SlidesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for SlidesView {
    type Event = ();
    fn buffer_kind(&self, _cx: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn for_each_project_item(&self, cx: &App, f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem)) {
        f(self.item.entity_id(), self.item.read(cx));
    }


    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.item
            .read(cx)
            .abs_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Presentation".to_string())
            .into()
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> gpui::AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }
}

impl workspace::item::SerializableItem for SlidesView {
    fn serialized_item_kind() -> &'static str {
        "SlidesView"
    }

    fn cleanup(
        _workspace_id: workspace::WorkspaceId,
        _alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        Task::ready(Ok(()))
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: gpui::WeakEntity<Workspace>,
        workspace_id: workspace::WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let db = SlidesViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let path = match db.get_slide_path(item_id, workspace_id)? {
                Some(path) => path,
                None => anyhow::bail!("no slide path in db"),
            };
            let project_path =
                project.update(cx, |project, cx| project.find_project_path(path, cx));
            let Some(project_path) = project_path else {
                anyhow::bail!("slide path not in project");
            };
            let item_task = cx.update(|_window, cx| {
                use project::ProjectItem as _;
                SlidesItem::try_open(&project, &project_path, cx)
            })?;
            let Some(item_task) = item_task else {
                anyhow::bail!("slides try_open returned none");
            };
            let item = item_task.await?;
            Ok(cx.update(|_window, cx| cx.new(|cx| SlidesView::new(item, project, cx)))?)
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let path = self.item.read(cx).abs_path.clone();
        let db = SlidesViewerDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_slide_path(item_id, workspace_id, path).await
        }))
    }

    fn should_serialize(&self, _event: &()) -> bool {
        true
    }
}

impl gpui::Render for SlidesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(error) = self.item.read(cx).import_error.clone() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(cx.theme().colors().panel_background)
                .child(
                    Icon::new(IconName::FileGeneric)
                        .size(IconSize::XLarge)
                        .color(Color::Muted),
                )
                .child(Label::new("Cannot open this file as a presentation").size(LabelSize::Large))
                .child(
                    div()
                        .max_w(px(560.))
                        .child(Label::new(error).size(LabelSize::Small).color(Color::Muted)),
                )
                .child(
                    Label::new("The file may be corrupted, password-protected, or not a real .pptx")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
        }
        self.ensure_visible(cx);
        let offset = self.scroll.offset();
        if offset != self.last_offset {
            self.last_offset = offset;
            // entity update during paint corrupts gpui state; defer past the frame
            let view = cx.entity();
            cx.defer(move |cx| {
                arm_timer(
                    &view,
                    cx,
                    |this| &mut this.scroll_reveal_until,
                    |this| &mut this.scroll_timer_armed,
                    1200,
                )
            });
        }
        let count = self.slide_count(cx);
        let (slide_w, slide_h) = self.slide_size_px(cx);
        let zoom = self.zoom as f32;
        let border = cx.theme().colors().border;
        let mut selection_bg = cx.theme().players().local().selection;
        // Themes may ship an opaque player selection; keep the overlay see-through.
        selection_bg.a = selection_bg.a.min(0.25);
        let mut region_bubble: Option<gpui::Div> = None;
        let mut tape = ui::v_flex()
            .w(px(slide_w))
            // explicit centering: auto margins overflow differently across taffy versions
            .ml(px(((f32::from(self.scroll.bounds().size.width) - slide_w) / 2.0).max(0.0)))
            .gap(px(slide_gap()))
            .py(px(TAPE_PAD));
        for ix in 0..count {
            let slot = (ix, raster_key(self.zoom));
            let image = self
                .cache
                .get(&slot)
                .or_else(|| self.stale.get(&slot))
                .cloned();
            let mut slide = div()
                .w(px(slide_w))
                .h(px(slide_h))
                .flex_none()
                .relative()
                .shadow_lg()
                .overflow_hidden()
                .cursor_crosshair();
            slide = match image {
                Some(image) => slide.child(img(ImageSource::from(image)).w(px(slide_w)).h(px(slide_h))),
                None => slide.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().panel_background)
                        .child(
                            Label::new(format!("slide {}", ix + 1))
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                ),
            };
            let mut highlights: Vec<((f32, f32, f32, f32), bool)> = Vec::new();
            if let Some(region) = self.region.filter(|r| r.slide == ix) {
                highlights.push((region.norm(), true));
            }
            for (hi, hit) in self.hits.iter().enumerate() {
                if hit.slide == ix {
                    highlights.push(((hit.x0, hit.y0, hit.x1, hit.y1), hi == self.hit_ix));
                }
            }
            for ((x0, y0, x1, y1), current) in highlights {
                slide = slide.child(
                    div()
                        .absolute()
                        .left(px(x0 * zoom))
                        .top(px(y0 * zoom))
                        .w(px((x1 - x0) * zoom))
                        .h(px((y1 - y0) * zoom))
                        .bg(if current {
                            selection_bg
                        } else {
                            cx.theme().colors().search_match_background
                        }),
                );
            }
            let view = cx.entity();
            slide = slide.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                // stop_propagation keeps the tape from panning during region drag,
                // but it also blocks the root focus handler - focus the view here
                cx.stop_propagation();
                let focus = view.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
                let _ = view.update(cx, |this, cx| {
                    let (x, y) = this.slide_pt(ix, event.position, cx);
                    this.region = Some(Region {
                        slide: ix,
                        x0: x,
                        y0: y,
                        x1: x,
                        y1: y,
                        live: true,
                    });
                    cx.notify();
                });
            });
            tape = tape.child(slide);
        }

        let view = cx.entity();
        let mut wrapper = ui::v_flex()
            .cursor_grab()
            .on_scroll({
                let view = view.clone();
                move |event, _, cx| {
                    if !event.modifiers.control {
                        return;
                    }
                    let delta = event.delta.pixel_delta(px(20.)).y;
                    let _ = view.update(cx, |this, cx| {
                        let step = office_knob_f("zoomStep", 10.0) / 100.0;
                    let factor = if f32::from(delta) > 0.0 { 1.0 + step } else { 1.0 / (1.0 + step) };
                        this.set_zoom(this.zoom * factor, cx);
                    });
                    cx.stop_propagation();
                }
            });
        for button in [MouseButton::Left, MouseButton::Right] {
            let view = view.clone();
            wrapper = wrapper.on_mouse_down(button, move |event, _, cx| {
                view.update(cx, |this, cx| {
                    if !this.sel_drag_active() {
                        this.pan = Some(PanDrag {
                            button,
                            start_pos: event.position,
                            start_offset: this.scroll.offset(),
                        });
                        cx.notify();
                    }
                });
            });
        }
        let wrapper = wrapper.child(tape);

        let scroll_area = div()
            .id("slides-scroll")
            .size_full()
            .overflow_scroll()
            .track_scroll(&self.scroll)
            .child(wrapper);

        // editor-like autohide thumb on the right edge
        let thumb = {
            let bounds = self.scroll.bounds().size.height;
            let max = f32::from(self.scroll.max_offset().y);
            let offset_y = f32::from(self.scroll.offset().y);
            let reveal = self
                .scroll_reveal_until
                .is_some_and(|deadline| Instant::now() < deadline)
                || self.thumb_drag.is_some();
            if max > 0.0 && f32::from(bounds) > 0.0 {
                let viewport = f32::from(bounds);
                let ratio = viewport / (viewport + max);
                let thumb_h = (viewport * ratio).max(24.0).min(viewport);
                let progress = (-offset_y / max).clamp(0.0, 1.0);
                let top = progress * (viewport - thumb_h);
                let track = (viewport - thumb_h).max(1.0);
                Some(
                    div()
                        .id("slides-thumb")
                        .absolute()
                        .right(px(0.))
                        .top(px(top))
                        .w(px(15.))
                        .h(px(thumb_h))
                        .cursor_default()
                        .bg(office_thumb_color())
                        .when(!reveal, |this| this.visible_on_hover("slides-thumb-zone"))
                        .on_mouse_down(MouseButton::Left, {
                            let view = view.clone();
                            move |event, _, cx| {
                                cx.stop_propagation();
                                let _ = view.update(cx, |this, cx| {
                                    this.thumb_drag = Some(ThumbDrag {
                                        start_y: event.position.y,
                                        start_top: top,
                                        track,
                                        max,
                                    });
                                    cx.notify();
                                });
                            }
                        }),
                )
            } else {
                None
            }
        };

        if let Some(region) = self.region.filter(|r| !r.live) {
            let origin = self.slide_origin(region.slide, cx);
            let body_origin = self.scroll.bounds().origin;
            let origin = gpui::point(origin.x - body_origin.x, origin.y - body_origin.y);
            let view = cx.entity();
            let mut bubble = ui::h_flex()
                .gap_1()
                .px_1p5()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(border)
                .bg(cx.theme().colors().element_background)
                .shadow_lg()
                .on_mouse_down(MouseButton::Left, |_event, _, cx| {
                    cx.stop_propagation();
                });
            bubble = bubble.child(
                IconButton::new(("region-send-text", region.slide as u64), IconName::ZedAssistant)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Send region text to agent", &SendSlideText, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.send_slide_text(window, cx));
                        }
                    }),
            );
            bubble = bubble.child(
                IconButton::new(("region-send-image", region.slide as u64), IconName::Paperclip)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Send region image to agent", &SendRegionImage, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.send_region_image(window, cx));
                        }
                    }),
            );
            bubble = bubble.child(
                IconButton::new(("region-copy-text", region.slide as u64), IconName::Copy)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Copy text in region", &CopySelection, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| {
                                if let Some(region) = this.region {
                                    let text = this.region_text(region, cx);
                                    cx.notify();
                                    if !text.is_empty() {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                }
                            });
                        }
                    }),
            );
            bubble = bubble.child(
                IconButton::new(("region-copy-image", region.slide as u64), IconName::Image)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Copy region image", &CopyRegionImage, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.copy_region_image(cx));
                        }
                    }),
            );
            region_bubble = Some(place_region_toolbar(
                gpui::point(
                    origin.x + px(region.x1 * zoom) - px(4.),
                    (origin.y + px(region.y1 * zoom) - px(28.)).max(origin.y),
                ),
                bubble,
            ));
        }

        if self.focus_on_first_render {
            self.focus_on_first_render = false;
            let handle = self.focus_handle.clone();
            window.defer(cx, move |window, cx| window.focus(&handle, cx));
        }
        if std::mem::take(&mut self.focus_page_on_render) {
            if let Some(editor) = self.page_editor.clone() {
                let handle = editor.read(cx).focus_handle(cx);
                window.defer(cx, move |window, cx| {
                    window.focus(&handle, cx);
                    editor.update(cx, |e, cx| {
                        e.select_all(&editor::actions::SelectAll, window, cx)
                    });
                });
            }
        }
        if self.focus_search_on_render && self.search_open {
            self.focus_search_on_render = false;
            // focus after the frame: the input element must be painted
            // (registered in the focus tree) before it can take focus
            if let Some(editor) = self.search_editor.clone() {
                let handle = editor.read(cx).focus_handle(cx);
                window.defer(cx, move |window, cx| window.focus(&handle, cx));
            }
        }
        let page_slot = if let Some(editor) = &self.page_editor {
            div().id("page-edit").w(px(28.)).child(editor.clone())
        } else {
            let current = self.current_index(cx) + 1;
            div()
                .id("page-label")
                .cursor_pointer()
                .tooltip(Tooltip::text("Click to jump to a page"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.page_editor = Some(this.create_page_editor(window, cx));
                    this.focus_page_on_render = true;
                    cx.notify();
                }))
                .child(
                    Label::new(SharedString::from(current.to_string()))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        };
        let subheader = ui::h_flex()
            .flex_none()
            .h(px(34.))
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .bg(cx.theme().colors().tab_bar_background)
            .child(
                Label::new(self.tab_content_text(0, cx))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1())
            .child(
                IconButton::new("page-prev", IconName::ChevronUp)
                    .icon_size(IconSize::XSmall)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Previous page", &PagePrev, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.goto_prev(cx));
                        }
                    }),
            )
            .child(page_slot)
            .child(
                Label::new(SharedString::from(format!("/ {}", count)))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(
                IconButton::new("page-next", IconName::ChevronDown)
                    .icon_size(IconSize::XSmall)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Next page", &PageNext, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.goto_next(cx));
                        }
                    }),
            )
            .child(ui::Divider::vertical())
            .child(
                IconButton::new("zoom-out", IconName::Dash)
                    .icon_size(IconSize::XSmall)
                    .tooltip(Tooltip::text("Zoom out"))
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_zoom(this.zoom / 1.25, cx));
                        }
                    }),
            )
            .child(
                div()
                    .id("zoom-reset")
                    .px_1()
                    .cursor_pointer()
                    .tooltip(Tooltip::text("Reset zoom"))
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_zoom(1.0, cx));
                        }
                    })
                    .child(
                        Label::new(SharedString::from(format!("{}%", (self.zoom * 100.0).round() as u32)))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .child(
                IconButton::new("zoom-in", IconName::Plus)
                    .icon_size(IconSize::XSmall)
                    .tooltip(Tooltip::text("Zoom in"))
                    .on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            let _ = view.update(cx, |this, cx| this.set_zoom(this.zoom * 1.25, cx));
                        }
                    }),
            )
            .child(
                IconButton::new("slides-search", IconName::MagnifyingGlass)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Search in presentation", &ToggleSearch, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| {
                                if this.search_open {
                                    this.search_open = false;
                                    this.hits.clear();
                                } else {
                                    this.deploy_search(window, cx);
                                }
                                cx.notify();
                            });
                        }
                    }),
            )
            .child(
                IconButton::new("slides-assist", IconName::ZedAssistant)
                    .icon_size(IconSize::Small)
                    .tooltip({
                        let focus = self.focus_handle.clone();
                        move |_window, cx| {
                            Tooltip::for_action_in("Send slide text to agent", &SendSlideText, &focus, cx)
                        }
                    })
                    .on_click({
                        let view = view.clone();
                        move |_, window, cx| {
                            let _ = view.update(cx, |this, cx| this.send_slide_text(window, cx));
                        }
                    }),
            );

        let match_label = format!(
            "{}/{}",
            if self.hits.is_empty() { 0 } else { self.hit_ix + 1 },
            self.hits.len()
        );
        let search_bar = self.search_open.then(|| {
            let mut bar = ui::h_flex()
                .key_context("OfficeSearch")
                .flex_none()
                .h(px(32.))
                .px_2()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(border)
                .bg(cx.theme().colors().editor_background);
            if let Some(editor) = self.search_editor.clone() {
                bar = bar.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h(px(22.))
                        // root view refocuses itself on left mouse down; without
                        // stopping the bubble the editor loses focus on click
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(editor),
                );
            }
            bar = bar
                .child(
                    Label::new(SharedString::from(match_label))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .child(
                    IconButton::new("search-prev", IconName::ChevronUp)
                        .icon_size(IconSize::XSmall)
                        .tooltip({
                            let focus = self.focus_handle.clone();
                            move |_window, cx| {
                                Tooltip::for_action_in("Previous match", &SearchPrev, &focus, cx)
                            }
                        })
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.step_match(-1, cx);
                                });
                            }
                        }),
                )
                .child(
                    IconButton::new("search-next", IconName::ChevronDown)
                        .icon_size(IconSize::XSmall)
                        .tooltip({
                            let focus = self.focus_handle.clone();
                            move |_window, cx| {
                                Tooltip::for_action_in("Next match", &SearchNext, &focus, cx)
                            }
                        })
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.step_match(1, cx);
                                });
                            }
                        }),
                )
                .child(
                    IconButton::new("search-close", IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.search_open = false;
                                    this.hits.clear();
                                    cx.notify();
                                });
                            }
                        }),
                );
            bar
        });

        let pan_canvas = gpui::canvas(
            |_, _, _| (),
            {
                let view = view.clone();
                move |_, _, window: &mut Window, cx: &mut App| {
                    let active = view.read(cx).sel_drag_active();
                    if !active {
                        return;
                    }
                    window.on_mouse_event({
                        let view = view.clone();
                        move |event: &gpui::MouseMoveEvent, phase, _, cx: &mut App| {
                            if phase != gpui::DispatchPhase::Bubble {
                                return;
                            }
                            let _ = view.update(cx, |this, cx| {
                                if let Some(drag) = this.thumb_drag {
                                    let travelled = f32::from(event.position.y - drag.start_y);
                                    let progress =
                                        ((drag.start_top + travelled) / drag.track).clamp(0.0, 1.0);
                                    this.scroll
                                        .set_offset(gpui::point(px(0.), -px(progress * drag.max)));
                                    cx.notify();
                                    return;
                                }
                                if let Some(region) = this.region.filter(|r| r.live) {
                                    let (x, y) = this.slide_pt(region.slide, event.position, cx);
                                    if let Some(current) = this.region.as_mut() {
                                        current.x1 = x;
                                        current.y1 = y;
                                    }
                                    cx.notify();
                                    return;
                                }
                                if let Some(drag) = this.pan {
                                    if event.pressed_button != Some(drag.button) {
                                        if event.pressed_button.is_none() {
                                            this.pan = None;
                                            cx.notify();
                                        }
                                        return;
                                    }
                                    let max = this.scroll.max_offset();
                                    let current =
                                        drag.start_offset + (event.position - drag.start_pos);
                                    let clamped = gpui::point(
                                        current.x.clamp(-max.x, px(0.)),
                                        current.y.clamp(-max.y, px(0.)),
                                    );
                                    this.scroll.set_offset(clamped);
                                    cx.notify();
                                }
                            });
                        }
                    });
                    window.on_mouse_event({
                        let view = view.clone();
                        move |event: &gpui::MouseUpEvent, phase, _, cx: &mut App| {
                            if phase != gpui::DispatchPhase::Bubble {
                                return;
                            }
                            let _ = view.update(cx, |this, cx| {
                                if this.pan.is_some_and(|pan| pan.button == event.button) {
                                    this.pan = None;
                                }
                                if event.button != MouseButton::Left {
                                    cx.notify();
                                    return;
                                }
                                this.thumb_drag = None;
                                if let Some(region) = this.region.as_mut() {
                                    if region.live {
                                        region.live = false;
                                        let (x0, y0, x1, y1) = region.norm();
                                        let tiny = (x1 - x0) * (this.zoom as f32) < 6.0
                                            || (y1 - y0) * (this.zoom as f32) < 6.0;
                                        if tiny {
                                            this.region = None;
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        }
                    });
                }
            },
        );

        ui::v_flex()
            .size_full()
            .key_context("OfficeView")
            .track_focus(&self.focus_handle)
            .on_mouse_down(MouseButton::Left, {
                let focus = self.focus_handle.clone();
                move |_, window, cx| window.focus(&focus, cx)
            })
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                if let Some(region) = this.region {
                    let text = this.region_text(region, cx);
                    if !text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                this.region = None;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSearch, window, cx| {
                if this.search_open {
                    this.search_open = false;
                    this.hits.clear();
                } else {
                    this.deploy_search(window, cx);
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &PagePrev, _, cx| this.goto_prev(cx)))
            .on_action(cx.listener(|this, _: &PageNext, _, cx| this.goto_next(cx)))
            .on_action(cx.listener(|this, _: &SendSlideText, window, cx| {
                this.send_slide_text(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CopyRegionImage, _, cx| {
                this.copy_region_image(cx);
            }))
            .on_action(cx.listener(|this, _: &SendRegionImage, window, cx| {
                this.send_region_image(window, cx);
            }))
            .on_action(cx.listener(|this, _: &SearchNext, _, cx| {
                this.step_match(1, cx);
            }))
            .on_action(cx.listener(|this, _: &SearchPrev, _, cx| {
                this.step_match(-1, cx);
            }))
            .child(subheader)
            .children(search_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .overflow_hidden()
                    .bg(cx.theme().colors().panel_background)
                    .child(scroll_area)
                    .children(thumb)
                    .children(region_bubble)
                    .child(
                        div()
                            .absolute()
                            .right_0()
                            .top_0()
                            .bottom_0()
                            .w(px(15.))
                            .cursor_default()
                            .group("slides-thumb-zone")
                            .on_mouse_move({
                                let view = view.clone();
                                move |_, _, cx| {
                                    arm_timer(
                                        &view,
                                        cx,
                                        |this| &mut this.scroll_reveal_until,
                                        |this| &mut this.scroll_timer_armed,
                                        1200,
                                    );
                                }
                            }),
                    )

                    .child(pan_canvas),
            )
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct SlidesViewerDb(ThreadSafeConnection);

    impl Domain for SlidesViewerDb {
        const NAME: &str = stringify!(SlidesViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE slides_viewers (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,
                slide_path BLOB,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(SlidesViewerDb, [WorkspaceDb]);

    impl SlidesViewerDb {
        query! {
            pub async fn save_slide_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                slide_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO slides_viewers(item_id, workspace_id, slide_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_slide_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT slide_path
                FROM slides_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

use persistence::SlidesViewerDb;

fn centered_slide_index(y: f32, step: f32, count: usize) -> Option<usize> {
    if count == 0 || !(step > 0.0) {
        return None;
    }
    Some(((y / step).floor() as isize).clamp(0, count as isize - 1) as usize)
}

/// Scan text for an already-lowercased query. Returns (char_start, char_end) per
/// hit: byte offsets for slicing, char counts only for geometry - mixing them
/// panics on multibyte text.
pub(crate) fn scan_char_matches(text: &str, query_lower: &str) -> Vec<(usize, usize)> {
    if query_lower.is_empty() {
        return Vec::new();
    }
    let lower = text.to_lowercase();
    let mut matches = lower.match_indices(query_lower);
    if text.is_ascii() {
        return matches.map(|(start, hit)| (start, start + hit.len())).collect();
    }
    let Some(first) = matches.next() else { return Vec::new() };
    // A single original character can expand into multiple lowercase characters.
    let mut chars = text.chars().enumerate();
    let (mut index, mut end) = (0, 0);
    let mut original_index = |byte: usize| {
        while end <= byte {
            let Some((i, ch)) = chars.next() else { break };
            index = i;
            end += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
        }
        index
    };
    std::iter::once(first).chain(matches).map(|(start, hit)| {
        (original_index(start), original_index(start + hit.len() - 1) + 1)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::{
        Hit, SlidesItem, SlidesView, centered_slide_index, place_region_toolbar, scan_char_matches,
    };
    use gpui::{AppContext, ParentElement, Styled, TestAppContext, div, point, px, size};
    use project::{ProjectPath, WorktreeId};
    use std::{cell::Cell, path::PathBuf, rc::Rc};
    use util::rel_path::RelPath;

    #[gpui::test]
    fn region_toolbar_stays_inside_viewer(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        for (width, anchor, left, right, height) in [
            (320., 50., 50., 146., 20.),
            (240., 230., 128., 224., 20.),
            (80., 75., 0., 64., 40.),
        ] {
            let bounds = Rc::new(Cell::new(None));
            cx.draw(point(px(0.), px(0.)), size(px(width), px(100.)), |_, _| {
                let toolbar = ui::h_flex().children((0..4).map(|_| div().w(px(24.)).h(px(20.))));
                div().size_full().relative().child(
                    place_region_toolbar(point(px(anchor), px(10.)), toolbar)
                        .on_children_prepainted({
                            let bounds = bounds.clone();
                            move |children, _, _| bounds.set(Some(children[1]))
                        }),
                )
            });
            let bounds = bounds.get().unwrap();
            assert_eq!((bounds.left(), bounds.right()), (px(left), px(right)));
            assert_eq!(bounds.size.height, px(height));
        }
    }

    #[test]
    fn ascii_basics() {
        assert_eq!(scan_char_matches("hello world hello", "hello"), [(0, 5), (12, 17)]);
    }

    #[test]
    fn cyrillic_offsets_are_char_based() {
        assert_eq!(scan_char_matches("Hello world, hello!", "hello"), [(0, 5), (13, 18)]);
    }

    #[test]
    fn emoji_offsets() {
        assert_eq!(scan_char_matches("ab🚀ab", "🚀"), [(2, 3)]);
    }

    #[test]
    fn lowercase_can_change_length() {
        assert_eq!(scan_char_matches("İstanbul istanbul", "istanbul"), [(9, 17)]);
        assert_eq!(scan_char_matches("İİ", "i"), [(0, 1), (1, 2)]);
        assert_eq!(scan_char_matches("İ🚀İ", "i\u{307}"), [(0, 1), (2, 3)]);
    }

    #[test]
    fn empty_query_and_no_match() {
        assert!(scan_char_matches("anything", "").is_empty());
        assert!(scan_char_matches("privet_low", "zzz").is_empty());
    }

    #[test]
    fn centered_index_picks_slide_or_none() {
        assert_eq!(centered_slide_index(100.0, 554.0, 0), None);
        assert_eq!(centered_slide_index(100.0, 554.0, 3), Some(0));
        assert_eq!(centered_slide_index(700.0, 554.0, 3), Some(1));
        assert_eq!(centered_slide_index(9999.0, 554.0, 3), Some(2));
        assert_eq!(centered_slide_index(100.0, 0.0, 3), None);
    }

    #[gpui::test]
    fn stale_search_results_do_not_touch_hits(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        let item = cx.update(|_, cx| {
            cx.new(|_| SlidesItem {
                path: ProjectPath {
                    worktree_id: WorktreeId::from_usize(0),
                    path: RelPath::from_unix_str("deck.pptx").unwrap().into(),
                },
                entry_id: None,
                abs_path: PathBuf::from("deck.pptx"),
                pres: None,
                import_error: None,
                loaded_stamp: None,
            })
        });
        let view = cx.update(|_, cx| {
            cx.new(|cx| SlidesView {
                item,
                focus_handle: cx.focus_handle(),
                zoom: 1.0,
                cache: Default::default(),
                order: Vec::new(),
                pending: Vec::new(),
                blocks: Default::default(),
                region: None,
                pan: None,
                thumb_drag: None,
                scroll_reveal_until: None,
                scroll_timer_armed: false,
                last_offset: point(px(0.), px(0.)),
                search_open: true,
                search_editor: None,
                page_editor: None,
                focus_page_on_render: false,
                focus_search_on_render: false,
                focus_on_first_render: false,
                search_query: String::new(),
                hits: Vec::new(),
                hit_ix: 0,
                search_gen: 0,
                scroll: Default::default(),
                _watch_task: None,
                reload_again: false,
                stale: Default::default(),
                raster_gen: 0,
                image_tag: 0,
            })
        });
        let hit = |slide| vec![Hit { slide, x0: 0.0, y0: 0.0, x1: 1.0, y1: 1.0 }];
        cx.update(|_, cx| {
            view.update(cx, |this, cx| {
                this.scroll.set_offset(point(px(0.), px(-7.)));
                this.recompute_matches(cx);
                assert_eq!(this.search_gen, 1);
                this.finish_matches(0, hit(2), cx);
                assert!(this.hits.is_empty());

                this.search_query = "stay".into();
                this.recompute_matches(cx);
                assert_eq!(this.search_gen, 2);
                this.finish_matches(1, hit(2), cx);
                assert!(this.hits.is_empty());

                this.search_open = false;
                this.finish_matches(2, hit(2), cx);
                assert!(this.hits.is_empty());
                assert_eq!(this.scroll.offset().y, px(-7.));

                this.search_open = true;
                this.recompute_matches(cx);
                assert_eq!(this.search_gen, 3);
                this.finish_matches(2, hit(2), cx);
                assert!(this.hits.is_empty());
                assert_eq!(this.scroll.offset().y, px(-7.));

                this.finish_matches(3, hit(3), cx);
                assert_eq!(this.hits[0].slide, 3);
                assert_eq!(this.hit_ix, 0);
                let scrolled = this.scroll.offset().y;
                assert_ne!(scrolled, px(-7.));

                this.recompute_matches(cx);
                assert_eq!(this.search_gen, 4);
                assert!(this.hits.is_empty());
                this.finish_matches(3, hit(2), cx);
                assert!(this.hits.is_empty());
                assert_eq!(this.scroll.offset().y, scrolled);
            });
        });
    }
}
