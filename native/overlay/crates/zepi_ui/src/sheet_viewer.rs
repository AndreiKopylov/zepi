use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use editor::Editor;
// imports double as the child sheet_render module supply via use super::*
#[allow(unused_imports)]
use gpui::{
    App, AppContext, Context, Entity, EntityId, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, MouseDownEvent, MouseButton, ParentElement, Point,
    KeyDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollEvent, SharedString, Styled,
    Task, Window, actions, div, px,
};
use gridcraft_calc::Calc;
use gridcraft_core::{CellRef, MAX_COLS, MAX_ROWS, RangeRef, Value};
use gridcraft_model::sheet::Sheet;
use gridcraft_model::style::{NumFmt, PatternType, StyleId, StyleTable};
use gridcraft_model::workbook::{RichRun, RichString, Workbook};
use gridcraft_model::{Cell, Formula};
use gridcraft_numfmt::{NumberFormat, format_value};
use gridcraft_xlsx::{ReadReport, XlsxKind, read_xlsx, write_xlsx_as};
use project::{Project, ProjectEntryId, ProjectPath};
use theme::ActiveTheme;
#[allow(unused_imports)]
use ui::{
    ButtonCommon, Clickable, Color as UiColor, Icon, IconButton, IconName, Label, LabelCommon,
    LabelSize, ScrollAxes,
    ScrollableHandle, ScrollbarStyle, Scrollbars, Tooltip, WithScrollbar,
};
use workspace::item::{ItemBufferKind, Item, ProjectItem, SaveOptions, SerializableItem, TabContentParams};
use workspace::notifications::{DetachAndPromptErr, NotificationId};
use workspace::{
    Pane, Toast, Workspace, register_project_item,
    register_serializable_item,
};

use crate::office_file::{WorkbookStamp, read_stamped, save_workbook_atomic};
use crate::sheet_formula::{fill_missing_formulas, recalculate_cells, recalculate_changes, recalculate_row_visibility};
use crate::slides_viewer::{office_knob, office_knob_f, office_thumb_color};

mod conditional_colors;
mod formula_highlights;
mod sheet_headers;
mod sheet_render;
mod sheet_structure;
mod sheet_transfer;

use sheet_headers::{HeaderSelection, SheetAxis};
use sheet_structure::SheetVersion;
use sheet_transfer::{SheetChanges, fill_cells, move_cells, shifted_formula};

actions!(
    sheet_viewer,
    [
        Save,
        ZoomIn,
        ZoomOut,
        EditCell,
        CommitEdit,
        CancelEdit,
        MoveUp,
        MoveDown,
        MoveLeft,
        MoveRight,
        SheetSearch,
        SheetSearchNext,
        SheetSearchPrev,
        SheetCopy,
        SheetCut,
        SheetPaste,
        SheetFillDown,
        SheetFillRight,
        SheetUndo,
        SheetRedo,
        SheetSend,
        SheetEditNewline,
        SheetClear,
        SheetSelectAll,
        SheetZoomReset
    ]
);

const TOP_H: f32 = 22.0;
const LEFT_W: f32 = 46.0;
const ZOOM_MIN: f32 = 0.4;
const ZOOM_MAX: f32 = 4.0;
const SHEET_CLIPBOARD_METADATA: &str = "zepi.sheet.cells/2";
const MAX_SHEET_CLIPBOARD_METADATA_BYTES: usize = 16 * 1024 * 1024;

fn write_workbook_copy(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Err(error) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    Ok(())
}

fn workbook_kind(path: &Path, wb: &Workbook) -> XlsxKind {
    if wb.vba_project.is_some() || path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xlsm"))
    {
        XlsxKind::MacroWorkbook
    } else {
        XlsxKind::Workbook
    }
}

fn risks_data_loss(report: &ReadReport) -> bool {
    // Only notices known not to describe discarded content may allow replacement.
    report.warnings.iter().any(|message| {
        !matches!(message.as_str(), "no styles part" | "macros (VBA project) were kept but not executed")
    })
}

struct LoadedWorkbook {
    wb: Workbook,
    stamp: WorkbookStamp,
    report: ReadReport,
    calc: Calc,
}

fn sheet_font_scale() -> f32 {
    office_knob_f("sheet.fontScale", 4.0 / 3.0) as f32
}

fn load_workbook(path: &Path) -> anyhow::Result<LoadedWorkbook> {
    let (bytes, disk) = read_stamped(path)?;
    let stamp = WorkbookStamp::new(disk, &bytes);
    let (mut wb, report) = read_xlsx(&bytes)?;
    let mut calc = Calc::new();
    if report.xlsx_has_formulas {
        fill_missing_formulas(&mut wb);
        calc.rebuild(&wb);
    }
    if report.xlsx_has_multiline_text || report.xlsx_has_formulas || wb.styles.iter().any(|(_, style)| style.align.wrap) {
        SheetView::autofit_display_rows(&mut wb, sheet_font_scale());
    }
    Ok(LoadedWorkbook { wb, stamp, report, calc })
}

pub fn init(cx: &mut App) {
    register_project_item::<SheetView>(cx);
    register_serializable_item::<SheetView>(cx);
}

fn splice_runs(runs: &mut Vec<RichRun>, old: &str, new: &str) {
    let oc: Vec<char> = old.chars().collect();
    let nc: Vec<char> = new.chars().collect();
    let mut p = 0;
    while p < oc.len() && p < nc.len() && oc[p] == nc[p] { p += 1; }
    let mut s = 0;
    while s < oc.len() - p && s < nc.len() - p && oc[oc.len() - 1 - s] == nc[nc.len() - 1 - s] { s += 1; }
    let mut attrs: Vec<RichRun> = Vec::new();
    for r in runs.iter() { for _ in r.text.chars() { attrs.push(RichRun { text: String::new(), ..r.clone() }); } }
    while attrs.len() < oc.len() { attrs.push(runs.last().cloned().unwrap_or_default()); }
    let ins = if p > 0 { attrs[p - 1].clone() } else { attrs.first().cloned().unwrap_or_default() };
    let mut na: Vec<RichRun> = attrs[..p].to_vec();
    for _ in 0..(nc.len() - p - s) { na.push(ins.clone()); }
    na.extend_from_slice(&attrs[oc.len() - s..]);
    let mut out: Vec<RichRun> = Vec::new();
    let mut cur: Option<RichRun> = None;
    let mut buf = String::new();
    for (ch, at) in nc.iter().zip(na.iter()) {
        let same = cur.as_ref().map(|c| c.bold == at.bold && c.italic == at.italic && c.underline == at.underline && c.strike == at.strike && c.color == at.color && c.size == at.size && c.font == at.font).unwrap_or(false);
        if same { buf.push(*ch); } else { if let Some(c) = cur.take() { if !buf.is_empty() { out.push(RichRun { text: buf.clone(), ..c }); } } buf.clear(); buf.push(*ch); cur = Some(at.clone()); }
    }
    if let Some(c) = cur { if !buf.is_empty() { out.push(RichRun { text: buf, ..c }); } }
    *runs = out;
}

/// 0-based column index to spreadsheet letters (A, B, ..., AA, ...).
fn col_name(col: u32) -> String {
    let mut n = col + 1;
    let mut out = String::new();
    while n > 0 {
        n -= 1;
        out.insert(0, (b'A' + (n % 26) as u8) as char);
        n /= 26;
    }
    out
}

fn cell_ref_text(row: u32, col: u32) -> String {
    format!("{}{}", col_name(col), row + 1)
}

fn theme_tint(rgb: u32, tint: i16) -> u32 {
    let t = f32::from(tint) / 1000.0;
    let map = |c: u32| -> u32 {
        let v = if t > 0.0 {
            c as f32 + (255.0 - c as f32) * t
        } else {
            c as f32 * (1.0 + t)
        };
        v.clamp(0.0, 255.0) as u32
    };
    (map((rgb >> 16) & 0xFF) << 16) | (map((rgb >> 8) & 0xFF) << 8) | map(rgb & 0xFF)
}

fn model_color_hsla(color: &gridcraft_model::style::Color, fallback: Hsla, theme: &[u32; 12]) -> Hsla {
    match color {
        gridcraft_model::style::Color::Rgb(rgb) => gpui::rgb(*rgb).into(),
        gridcraft_model::style::Color::Theme(index, tint) => {
            // shortcut: RGB blend instead of OOXML HSL luminance tint, close enough on screen
            gpui::rgb(theme_tint(theme[usize::from(*index)], *tint)).into()
        }
        gridcraft_model::style::Color::Auto => fallback,
    }
}

/// Parses formula-bar text as a number, boolean, formula, or literal text.
fn parse_cell_text(text: &str, style: StyleId) -> Cell {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Cell {
            value: Value::Empty,
            formula: None,
            style,
        };
    }
    if let Some(formula) = trimmed.strip_prefix('=') {
        return Cell {
            value: Value::Empty,
            formula: Some(Arc::new(Formula::new(formula))),
            style,
        };
    }
    if trimmed.eq_ignore_ascii_case("true") {
        return Cell {
            value: Value::Bool(true),
            formula: None,
            style,
        };
    }
    if trimmed.eq_ignore_ascii_case("false") {
        return Cell {
            value: Value::Bool(false),
            formula: None,
            style,
        };
    }
    if let Ok(number) = trimmed.parse::<f64>() {
        return Cell {
            value: Value::Number(number),
            formula: None,
            style,
        };
    }
    Cell {
        value: Value::Text(Arc::from(trimmed)),
        formula: None,
        style,
    }
}

type ClipboardCell = (Value, Option<String>, Option<String>);
type CellChange = (CellRef, Option<Cell>, Option<Cell>);

fn sheet_clipboard_item(
    text: String,
    sheet: &Sheet,
    styles: &StyleTable,
    range: RangeRef,
    shift_formulas: bool,
) -> anyhow::Result<gpui::ClipboardItem> {
    let cells: Vec<_> = sheet.cells.iter_range(range).filter_map(|(at, cell)| {
        let formula = cell.formula.as_ref().map(|formula| formula.text.as_str());
        let value = if formula.is_some() { Value::Empty } else { cell.value.scalar() };
        if value.is_empty() && formula.is_none() {
            return None;
        }
        let code = styles.get(cell.style).num_fmt.as_str();
        let number_format = ((value.is_number() || formula.is_some()) && valid_clipboard_numfmt(code))
            .then_some(code);
        let value = match value {
            Value::Number(number) if !number.is_finite() => Value::number(number),
            value => value,
        };
        let offset = CellRef::new(at.row - range.start.row, at.col - range.start.col);
        Some((offset, (value, formula, number_format)))
    }).collect();
    let origin = shift_formulas.then_some(range.start);
    let metadata = serde_json::to_string(&(SHEET_CLIPBOARD_METADATA, range.height(), range.width(), cells, origin))?;
    anyhow::ensure!(
        metadata.len() <= MAX_SHEET_CLIPBOARD_METADATA_BYTES,
        "The selection is too large to copy with cell types. Select a smaller range."
    );
    Ok(gpui::ClipboardItem::new_string_with_metadata(text, metadata))
}

fn valid_clipboard_numfmt(code: &str) -> bool {
    !code.is_empty() && !code.eq_ignore_ascii_case("General")
        && code.chars().count() <= gridcraft_numfmt::MAX_FORMAT_CODE_CHARS
}

fn clipboard_cells(
    clip: &gpui::ClipboardItem,
    text_len: usize,
) -> Option<(usize, usize, BTreeMap<CellRef, ClipboardCell>, Option<CellRef>)> {
    let metadata = clip.metadata().filter(|s| s.len() <= MAX_SHEET_CLIPBOARD_METADATA_BYTES)?;
    let (rows, cols, cells, origin) = match serde_json::from_str::<
        (&str, u32, u32, Vec<(CellRef, ClipboardCell)>, Option<CellRef>),
    >(metadata) {
        Ok((SHEET_CLIPBOARD_METADATA, rows, cols, cells, origin)) => (rows, cols, cells, origin),
        _ => match serde_json::from_str(metadata).ok()? {
            ("zepi.sheet.cells/1", rows, cols, cells) => (rows, cols, cells, None),
            _ => return None,
        },
    };
    // The plain TSV has at least one separator between every pair of cells.
    if !(1..=MAX_ROWS).contains(&rows) || !(1..=MAX_COLS).contains(&cols)
        || origin.is_some_and(|at| at.row > MAX_ROWS - rows || at.col > MAX_COLS - cols)
        || u64::from(rows) * u64::from(cols) - 1 > text_len as u64
        || cells.iter().any(|(at, (value, ..))| at.row >= rows || at.col >= cols || matches!(value, Value::Array(_)))
    {
        return None;
    }
    Some((rows as usize, cols as usize, cells.into_iter().collect(), origin))
}

fn paste_formula(body: &str, origin: Option<CellRef>, offset: CellRef, target: CellRef) -> Arc<Formula> {
    let formula = Arc::new(Formula::new(body));
    if let Some(origin) = origin {
        let source = CellRef::new(origin.row + offset.row, origin.col + offset.col);
        shifted_formula(formula, source, target)
    } else {
        formula
    }
}

fn paste_cells(
    sheet: &mut Sheet,
    styles: &mut StyleTable,
    clip: &gpui::ClipboardItem,
    selection: RangeRef,
) -> (Vec<CellChange>, RangeRef, u64) {
    let text = clip.text().unwrap_or_default();
    let typed = clipboard_cells(clip, text.len());
    let plain: Vec<Vec<&str>> = if typed.is_none() {
        text.lines().map(|line| line.trim_end_matches('\r').split('\t').collect()).collect()
    } else {
        Vec::new()
    };
    let input_rows = typed.as_ref().map_or(plain.len(), |(rows, ..)| *rows);
    if input_rows == 0 {
        return (Vec::new(), selection, 0);
    }
    let input_cols = |row: usize| typed.as_ref().map_or_else(|| plain[row].len(), |(_, cols, ..)| *cols);
    let fill = input_rows == 1 && input_cols(0) == 1 && !selection.is_single();
    let start = selection.start;
    let rows = if fill { selection.height() as usize } else { input_rows };
    let room_rows = MAX_ROWS.saturating_sub(start.row) as usize;
    let room_cols = MAX_COLS.saturating_sub(start.col) as usize;
    let mut end = start;
    let mut changes = Vec::new();
    let mut skipped = 0;
    for row in 0..rows {
        let source_row = if fill { 0 } else { row };
        let cols = if fill { selection.width() as usize } else { input_cols(source_row) };
        let kept_cols = if row < room_rows { cols.min(room_cols) } else { 0 };
        skipped += (cols - kept_cols) as u64;
        for col in 0..kept_cols {
            let source_col = if fill { 0 } else { col };
            let at = CellRef::new(start.row + row as u32, start.col + col as u32);
            end.row = at.row;
            end.col = end.col.max(at.col);
            let old = sheet.cell(at).cloned();
            let mut style = sheet.style_id(at);
            let new = if let Some((_, _, cells, origin)) = &typed {
                let offset = CellRef::new(source_row as u32, source_col as u32);
                if let Some((value, formula, code)) = cells.get(&offset) {
                    if (value.is_number() || formula.is_some())
                        && let Some(code) = code.as_deref().filter(|code| valid_clipboard_numfmt(code))
                    {
                        style = styles.derive(style, |style| style.num_fmt = NumFmt::new(code));
                    }
                    Cell {
                        value: value.clone(),
                        formula: formula.as_deref().map(|body| paste_formula(body, *origin, offset, at)),
                        style,
                    }
                } else {
                    Cell { style, ..Cell::default() }
                }
            } else {
                parse_cell_text(plain[source_row][source_col], style)
            };
            if old.is_none() && new.is_blank() {
                continue;
            }
            sheet.set_cell(at, new);
            changes.push((at, old, sheet.cell(at).cloned()));
        }
    }
    (changes, RangeRef::new(start, end), skipped)
}

enum SheetOp {
    Cells(Vec<CellChange>),
    Move(SheetChanges),
    Structure { before: Box<SheetVersion>, after: Box<SheetVersion> },
    Visibility { axis: SheetAxis, lines: Vec<u32>, hidden: bool },
    Col(u32, Option<f32>, Option<f32>),
    Row(u32, Option<f32>, Option<f32>),
}

struct SheetHistoryEntry {
    sheet: usize,
    op: SheetOp,
}

impl SheetHistoryEntry {
    fn apply(&self, wb: &mut Workbook, calc: &mut Calc, forward: bool) -> bool {
        if wb.sheet(self.sheet).is_none() {
            return false;
        }
        match &self.op {
            SheetOp::Cells(changes) => {
                apply_cell_changes(wb.sheet_mut(self.sheet).unwrap(), changes, forward);
                recalculate_cells(calc, wb, self.sheet, changes.iter().map(|c| c.0));
            }
            SheetOp::Move(changes) => {
                if changes.iter().any(|(index, _)| wb.sheet(*index).is_none()) {
                    return false;
                }
                let mut keys = Vec::new();
                for (index, cells) in changes {
                    apply_cell_changes(wb.sheet_mut(*index).unwrap(), cells, forward);
                    keys.extend(cells.iter().map(|c| (*index, c.0)));
                }
                recalculate_changes(calc, wb, &keys);
            }
            SheetOp::Structure { before, after } => {
                let version = if forward { after } else { before };
                version.restore(wb, calc);
            }
            SheetOp::Visibility { axis, lines, hidden } => {
                axis.apply_visibility(wb.sheet_mut(self.sheet).unwrap(), lines, forward == *hidden);
                if *axis == SheetAxis::Row {
                    recalculate_row_visibility(calc, wb);
                }
            }
            SheetOp::Col(idx, old, new) => {
                let info = wb.sheet_mut(self.sheet).unwrap().cols.entry(*idx).or_default();
                info.size = if forward { *new } else { *old };
                info.custom = true;
            }
            SheetOp::Row(idx, old, new) => {
                let info = wb.sheet_mut(self.sheet).unwrap().rows.entry(*idx).or_default();
                info.size = if forward { *new } else { *old };
                info.custom = true;
            }
        }
        true
    }
}

fn apply_cell_changes(sheet: &mut Sheet, changes: &[CellChange], forward: bool) {
    for (at, old, new) in changes {
        let target = if forward { new } else { old };
        sheet.set_cell(*at, target.clone().unwrap_or_default());
    }
}

#[derive(Clone, Default)]
struct SheetScrollHandle(Rc<RefCell<SheetScrollInner>>);

#[derive(Default)]
struct SheetScrollInner {
    offset: Point<Pixels>,
    viewport: gpui::Size<Pixels>,
    max_offset: Point<Pixels>,
    zoom: f32,
    extent_anchor: (f32, f32),
}

impl SheetScrollHandle {
    fn reset(&self) {
        let mut inner = self.0.borrow_mut();
        inner.offset = Point::default();
        inner.extent_anchor = (0.0, 0.0);
    }

    fn reserve_beyond_edge(&self, x: f32, y: f32) -> bool {
        let mut inner = self.0.borrow_mut();
        let old = inner.extent_anchor;
        let zoom = inner.zoom.max(0.1);
        if x > f32::from(inner.max_offset.x) / zoom {
            inner.extent_anchor.0 = old.0.max(x);
        }
        if y > f32::from(inner.max_offset.y) / zoom {
            inner.extent_anchor.1 = old.1.max(y);
        }
        inner.extent_anchor != old
    }

    fn pos(&self) -> (f32, f32) {
        let inner = self.0.borrow();
        let zoom = inner.zoom.max(0.1);
        (-f32::from(inner.offset.x) / zoom, -f32::from(inner.offset.y) / zoom)
    }

    fn set_pos(&self, x: f32, y: f32) {
        let mut inner = self.0.borrow_mut();
        let zoom = inner.zoom.max(0.1);
        let ox = (x * zoom).clamp(0.0, f32::from(inner.max_offset.x));
        let oy = (y * zoom).clamp(0.0, f32::from(inner.max_offset.y));
        inner.offset = Point::new(px(-ox), px(-oy));
    }

    fn set_metrics(&self, viewport: gpui::Size<Pixels>, content: gpui::Size<Pixels>, zoom: f32) {
        let mut inner = self.0.borrow_mut();
        inner.viewport = viewport;
        inner.zoom = zoom;
        inner.max_offset = Point::new(
            px((f32::from(content.width) - f32::from(viewport.width)).max(0.0)),
            px((f32::from(content.height) - f32::from(viewport.height)).max(0.0)),
        );
        let off = inner.offset;
        inner.offset = Point::new(
            px(f32::from(off.x).clamp(-f32::from(inner.max_offset.x), 0.0)),
            px(f32::from(off.y).clamp(-f32::from(inner.max_offset.y), 0.0)),
        );
    }
}

impl ScrollableHandle for SheetScrollHandle {
    fn max_offset(&self) -> Point<Pixels> {
        self.0.borrow().max_offset
    }
    fn set_offset(&self, point: Point<Pixels>) {
        let mut inner = self.0.borrow_mut();
        inner.offset = Point::new(
            px(f32::from(point.x).clamp(-f32::from(inner.max_offset.x), 0.0)),
            px(f32::from(point.y).clamp(-f32::from(inner.max_offset.y), 0.0)),
        );
    }
    fn offset(&self) -> Point<Pixels> {
        self.0.borrow().offset
    }
    fn viewport(&self) -> gpui::Bounds<Pixels> {
        let inner = self.0.borrow();
        gpui::Bounds {
            origin: Point::default(),
            size: inner.viewport,
        }
    }
}

#[derive(Default)]
struct WorkbookRevision {
    current: u64,
    saved: u64,
}

impl WorkbookRevision {
    fn changed(&mut self) {
        self.current += 1;
    }

    fn mark_saved(&mut self, revision: u64) {
        self.saved = revision;
    }

    fn is_dirty(&self) -> bool {
        self.current != self.saved
    }

    fn can_reload(&self, started_at: u64) -> bool {
        self.current == started_at && !self.is_dirty()
    }
}

pub struct SheetItem {
    path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    abs_path: PathBuf,
    wb: Option<Workbook>,
    calc: Calc,
    import_error: Option<String>,
    import_report: ReadReport,
    loaded_stamp: Option<WorkbookStamp>,
    revision: WorkbookRevision,
}

impl project::ProjectItem for SheetItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
        let ext = path
            .path
            .extension()
            .map(|ext| ext.to_ascii_lowercase())
            .or_else(|| {
                project.read(cx).absolute_path(path, cx).and_then(|abs| {
                    abs.extension().map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                })
            })?;
        if !matches!(ext.as_str(), "xlsx" | "xlsm" | "xls") {
            return None;
        }
        let abs_path = project.read(cx).absolute_path(path, cx)?;
        let entry_id = project.read(cx).entry_for_path(path, cx).map(|entry| entry.id);
        let abs_for_read = abs_path.clone();
        let item = cx.new(|cx: &mut Context<SheetItem>| {
            cx.spawn(async move |this, cx| {
                let loaded = cx.background_executor().spawn(async move { load_workbook(&abs_for_read) }).await;
                let _ = this.update(cx, |item, cx| {
                    match loaded {
                        Ok(loaded) => item.install(loaded),
                        Err(error) => item.import_error = Some(format!("{error:#}")),
                    }
                    cx.notify();
                });
            }).detach();
            SheetItem {
                path: path.clone(),
                entry_id,
                abs_path,
                wb: None,
                calc: Calc::new(),
                import_error: None,
                import_report: ReadReport::default(),
                loaded_stamp: None,
                revision: WorkbookRevision::default(),
            }
        });
        Some(Task::ready(Ok(item)))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }

    fn is_dirty(&self) -> bool {
        self.revision.is_dirty()
    }
}

impl SheetItem {
    fn is_loading(&self) -> bool {
        self.wb.is_none() && self.import_error.is_none()
    }

    fn install(&mut self, loaded: LoadedWorkbook) {
        self.wb = Some(loaded.wb);
        self.calc = loaded.calc;
        self.loaded_stamp = Some(loaded.stamp);
        self.import_report = loaded.report;
        self.import_error = None;
    }

    fn content_changed(&mut self, sheet: usize, cells: impl IntoIterator<Item = CellRef>) {
        if let Some(wb) = self.wb.as_mut() {
            recalculate_cells(&mut self.calc, wb, sheet, cells);
        }
        self.revision.changed();
    }
}

struct PendingCut {
    clip: gpui::ClipboardItem,
    sheet: usize,
    range: RangeRef,
    revision: u64,
    stamp: Option<WorkbookStamp>,
}

impl PendingCut {
    fn is_current(&self, item: &SheetItem) -> bool {
        self.revision == item.revision.current && self.stamp == item.loaded_stamp
    }
}

pub struct SheetView {
    item: Entity<SheetItem>,
    focus_handle: FocusHandle,
    sheet: usize,
    scroll: SheetScrollHandle,
    zoom: f32,
    sel_row: u32,
    sel_col: u32,
    anchor: Option<(u32, u32)>,
    header_selection: Option<HeaderSelection>,
    structure_edit_pending: bool,
    pending_cut: Option<PendingCut>,
    conditional_colors: conditional_colors::ConditionalColors,
    drag_select: bool,
    edit_row: u32,
    edit_col: u32,
    resize: Option<(u8, u32, f32, f32)>,
    undo_stack: Vec<SheetHistoryEntry>,
    redo_stack: Vec<SheetHistoryEntry>,
    editing: bool,
    edit_buffer: String,
    edit_caret: usize,
    edit_sel_anchor: Option<usize>,
    edit_undo: Option<(String, usize, Option<usize>, Vec<RichRun>)>,
    search_open: bool,
    search_editor: Option<Entity<Editor>>,
    cell_editor: Option<Entity<Editor>>,
    edit_runs: Vec<RichRun>,
    edit_prev: String,
    focus_search_on_render: bool,
    refocus_root: bool,
    search_matches: Vec<(u32, u32, usize, usize)>,
    search_current: usize,
    search_task: Option<Task<()>>,
    grid_origin: Point<gpui::Pixels>,
    grid_size: Point<gpui::Pixels>,
    watch_task: Option<Task<()>>,
    saving: bool,
    edit_rect_cache: Option<(f32, f32, f32, f32)>,
    caret_on: bool,
    edit_drag: bool,
    edit_layout: Vec<(f32, f32, Vec<(usize, usize, f32, f32, Vec<f32>)>)>,
    edit_origin: std::sync::Arc<std::sync::Mutex<(f32, f32)>>,
    edit_mouse: Option<(f32, f32)>,
    caret_task: Option<Task<()>>,
}



fn cell_matches(hits: &[(u32, u32, usize, usize)], row: u32, col: u32) -> Vec<(usize, usize)> {
    // Gridcraft iterates stored cells in row-major order.
    let first = hits.partition_point(|m| (m.0, m.1) < (row, col));
    hits[first..].iter().take_while(|m| (m.0, m.1) == (row, col)).map(|m| (m.2, m.3)).collect()
}

impl SheetView {
    fn new(item: Entity<SheetItem>, project: &Entity<Project>, restored: Option<usize>, cx: &mut Context<Self>) -> Self {
        let initial_sheet = move |item: &SheetItem| match &item.wb {
            Some(wb) => restored.unwrap_or_else(|| wb.active_sheet()).min(wb.sheets.len().saturating_sub(1)),
            None => restored.unwrap_or(0),
        };
        let sheet = initial_sheet(item.read(cx));
        let mut loading = item.read(cx).is_loading();
        let mut this = Self {
            item,
            focus_handle: cx.focus_handle(),
            sheet,
            scroll: SheetScrollHandle::default(),
            zoom: 1.0,
            sel_row: 0,
            sel_col: 0,
            anchor: None,
            header_selection: None,
            structure_edit_pending: false,
            pending_cut: None,
            conditional_colors: Default::default(),
            drag_select: false,
            edit_row: 0,
            edit_col: 0,
            resize: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            editing: false,
            edit_buffer: String::new(),
            edit_caret: 0,
            edit_sel_anchor: None,
            edit_undo: None,
            search_open: false,
            search_editor: None,
            cell_editor: None,
            edit_runs: Vec::new(),
            edit_prev: String::new(),
            focus_search_on_render: false,
            refocus_root: false,
            search_matches: Vec::new(),
            search_current: 0,
            search_task: None,
            grid_origin: Point::default(),
            grid_size: Point::default(),
            watch_task: None,
            saving: false,
            edit_rect_cache: None,
            caret_on: true,
            edit_drag: false,
            edit_layout: Vec::new(),
            edit_origin: std::sync::Arc::new(std::sync::Mutex::new((0.0, 0.0))),
            edit_mouse: None,
            caret_task: None,
        };
        this.clamp_sel(cx);
        let mut revision = this.item.read(cx).revision.current;
        cx.observe(&this.item, move |this, item, cx| {
            let item = item.read(cx);
            let current = item.revision.current;
            if loading && !item.is_loading() {
                loading = false;
                this.select_sheet(initial_sheet(item), cx);
            }
            if revision != current {
                revision = current;
                if this.search_open {
                    this.recompute_search(false, cx);
                }
            }
        }).detach();
        // Worktree events can be missed when a writer replaces the file (Office and
        // python-pptx save by rename-over), so the visible file is polled as well.
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_secs(2))
                .await;
            if this.update(cx, |this, cx| this.schedule_reload(cx)).is_err() {
                break;
            }
        })
        .detach();
        let entry_id = this.item.read(cx).entry_id;
        let watch_path = this.item.read(cx).path.clone();
        cx.subscribe(&project, move |this, _project, event, cx| {
            let project::Event::WorktreeUpdatedEntries(worktree_id, updates) = event else {
                return;
            };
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

    fn schedule_reload(&mut self, cx: &mut Context<Self>) {
        let item = self.item.read(cx);
        if self.saving || self.editing || self.resize.is_some() || self.watch_task.is_some()
            || item.is_loading() || item.revision.is_dirty()
        {
            return;
        }
        let Some(stamp) = crate::disk_stamp(&item.abs_path) else { return };
        if item.loaded_stamp.is_some_and(|loaded| loaded.disk == stamp) {
            return;
        }
        let abs = item.abs_path.clone();
        let revision = item.revision.current;
        self.watch_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(office_knob("reloadDebounceMs", 600)))
                .await;
            let mut imported = Err(anyhow::anyhow!("not attempted"));
            for attempt in 0..4u32 {
                if attempt > 0 {
                    cx.background_executor().timer(Duration::from_millis(400)).await;
                }
                let abs = abs.clone();
                imported = cx.background_executor().spawn(async move { load_workbook(&abs) }).await;
                if imported.is_ok() {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.watch_task = None;
                if this.saving || this.editing || this.resize.is_some()
                    || !this.item.read(cx).revision.can_reload(revision)
                {
                    return;
                }
                match imported {
                    Ok(loaded) if crate::disk_stamp(&abs) == Some(loaded.stamp.disk) => {
                        this.install_reload(loaded, cx);
                    }
                    Ok(_) => this.schedule_reload(cx),
                    Err(error) => log::warn!("sheet_viewer: reload failed: {error:#}"),
                }
            });
        }));
    }

    fn install_reload(&mut self, loaded: LoadedWorkbook, cx: &mut Context<Self>) {
        let last = loaded.wb.sheets.len().saturating_sub(1);
        self.item.update(cx, |item, cx| {
            item.install(loaded);
            item.revision.mark_saved(item.revision.current);
            cx.notify();
        });
        self.undo_stack.clear();
        self.redo_stack.clear();
        self.select_sheet(self.sheet.min(last), cx);
        if self.search_open {
            self.recompute_search(false, cx);
        }
    }

    fn worksheet<'a>(&self, cx: &'a App) -> Option<&'a Sheet> {
        self.item.read(cx).wb.as_ref()?.sheet(self.sheet)
    }

    fn used_bounds(&self, cx: &App) -> (u32, u32) {
        match self.worksheet(cx).and_then(Sheet::used_range) {
            Some(range) => (range.end.row, range.end.col),
            None => (0, 0),
        }
    }

    fn clamp_sel(&mut self, cx: &App) {
        let Some(sheet) = self.worksheet(cx) else { return };
        let visible = |axis: SheetAxis, line: u32| {
            let line = line.min(axis.max() - 1);
            axis.visible_from(sheet, line, 1).or_else(|| axis.visible_from(sheet, line, -1)).unwrap_or(line)
        };
        self.sel_row = visible(SheetAxis::Row, self.sel_row);
        self.sel_col = visible(SheetAxis::Column, self.sel_col);
        self.anchor = self.anchor.map(|(row, col)| (visible(SheetAxis::Row, row), visible(SheetAxis::Column, col)));
    }

    fn select_sheet(&mut self, sheet: usize, cx: &mut Context<Self>) {
        if self.sheet != sheet {
            self.sheet = sheet;
            if self.search_open {
                self.recompute_search(false, cx);
            }
            self.scroll.reset();
            let (row, col) = self.used_bounds(cx);
            self.sel_row = self.sel_row.min(row);
            self.sel_col = self.sel_col.min(col);
            self.anchor = None;
        }
        self.header_selection = None;
        self.clamp_sel(cx);
        cx.notify();
    }

    fn move_sel(&mut self, dr: i32, dc: i32, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            return;
        }
        let Some(sheet) = self.worksheet(cx) else { return };
        let step = |axis: SheetAxis, line: u32, delta: i32| {
            if delta == 0 {
                return line;
            }
            let next = line.saturating_add_signed(delta).min(axis.max() - 1);
            axis.visible_from(sheet, next, delta).unwrap_or(line)
        };
        let old = (self.sel_row, self.sel_col);
        self.sel_row = step(SheetAxis::Row, old.0, dr);
        self.sel_col = step(SheetAxis::Column, old.1, dc);
        self.header_selection = None;
        if window.modifiers().shift {
            if self.anchor.is_none() {
                self.anchor = Some(old);
            }
        } else {
            self.anchor = Some((self.sel_row, self.sel_col));
        }
        self.reveal_cell(self.sel_row, self.sel_col, cx);
        cx.notify();
    }

    fn active_cell(&self) -> (u32, u32) {
        self.anchor.unwrap_or((self.sel_row, self.sel_col))
    }

    fn sel_range(&self) -> (u32, u32, u32, u32) {
        let (row, col) = self.active_cell();
        (row.min(self.sel_row), row.max(self.sel_row), col.min(self.sel_col), col.max(self.sel_col))
    }

    fn tsv_of_range(&self, r0: u32, r1: u32, c0: u32, c1: u32, cx: &App) -> String {
        let mut lines = Vec::new();
        for row in r0..=r1 {
            let cols: Vec<String> = (c0..=c1).map(|col| self.cell_bar_text(row, col, cx)).collect();
            lines.push(cols.join("\t"));
        }
        lines.join("\n")
    }

    fn send_selection(&self, window: &mut Window, cx: &mut App) {
        if self.header_selection.is_some() { return; }
        let item = self.item.read(cx);
        let Some(sheet) = item.wb.as_ref().and_then(|wb| wb.sheets.get(self.sheet)) else {
            return;
        };
        let (r0, r1, c0, c1) = self.sel_range();
        let range = RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1));
        let location = format!("{}!{range}", sheet.name);
        let path = item.abs_path.clone();
        let text = self.tsv_of_range(r0, r1, c0, c1, cx);
        let content = crate::OfficeContent::Selection { path, location, text };
        crate::send_office_to_agent(content, window, cx);
    }

    fn push_op(&mut self, op: SheetOp) {
        if self.undo_stack.len() >= 200 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(SheetHistoryEntry { sheet: self.sheet, op });
        self.redo_stack.clear();
    }

    fn apply_op(&mut self, entry: &SheetHistoryEntry, cx: &mut Context<Self>, forward: bool) -> bool {
        let applied = self.item.update(cx, |item, cx| {
            let applied = item.wb.as_mut().is_some_and(|wb| entry.apply(wb, &mut item.calc, forward));
            if applied {
                item.revision.changed();
                cx.notify();
            }
            applied
        });
        if applied {
            self.select_sheet(entry.sheet, cx);
        }
        applied
    }

    fn apply_new_op(&mut self, op: SheetOp, cx: &mut Context<Self>) {
        let entry = SheetHistoryEntry { sheet: self.sheet, op };
        if self.apply_op(&entry, cx, true) {
            self.push_op(entry.op);
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(op) = self.undo_stack.pop() else { return };
        self.apply_op(&op, cx, false);
        self.redo_stack.push(op);
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        let Some(op) = self.redo_stack.pop() else { return };
        self.apply_op(&op, cx, true);
        self.undo_stack.push(op);
    }

    fn copy_selection(&mut self, window: &Window, cx: &mut Context<Self>, cut: bool) {
        if self.header_selection.is_some() { return; }
        let item = self.item.read(cx);
        let Some(wb) = item.wb.as_ref() else { return };
        let Some(sheet) = wb.sheets.get(self.sheet) else { return };
        let (r0, r1, c0, c1) = self.sel_range();
        let range = RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1));
        let tsv = self.tsv_of_range(r0, r1, c0, c1, cx);
        match sheet_clipboard_item(tsv, sheet, &wb.styles, range, !cut) {
            Ok(clip) => {
                self.pending_cut = cut.then(|| PendingCut {
                    clip: clip.clone(),
                    sheet: self.sheet,
                    range,
                    revision: item.revision.current,
                    stamp: item.loaded_stamp,
                });
                cx.write_to_clipboard(clip);
                cx.notify();
            }
            Err(error) => self.show_toast(window.root::<Workspace>().flatten(), cx, error.to_string()),
        }
    }

    fn paste_clipboard(&mut self, window: &Window, cx: &mut Context<Self>) -> u64 {
        if self.header_selection.is_some() { return 0; }
        let Some(clip) = cx.read_from_clipboard() else { return 0 };
        let (r0, r1, c0, c1) = self.sel_range();
        let selection = RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1));
        if let Some(cut) = self.pending_cut.as_ref() {
            if cut.clip == clip {
                self.paste_cut(selection.start, window, cx);
                return 0;
            }
            self.pending_cut = None;
            cx.notify();
        }
        let pasted = self.item.update(cx, |item, cx| {
            let wb = item.wb.as_mut()?;
            let sheet = wb.sheets.get_mut(self.sheet).map(Arc::make_mut)?;
            let pasted = paste_cells(sheet, &mut wb.styles, &clip, selection);
            if !pasted.0.is_empty() {
                item.content_changed(self.sheet, pasted.0.iter().map(|c| c.0));
                cx.notify();
            }
            Some(pasted)
        });
        let Some((changes, range, skipped)) = pasted else { return 0 };
        if !changes.is_empty() {
            self.push_op(SheetOp::Cells(changes));
            self.select_pasted_range(range, cx);
        }
        skipped
    }

    fn select_pasted_range(&mut self, range: RangeRef, cx: &mut Context<Self>) {
        self.anchor = Some((range.start.row, range.start.col));
        self.sel_row = range.end.row;
        self.sel_col = range.end.col;
        self.clamp_sel(cx);
        cx.notify();
    }

    fn paste_cut(&mut self, target: CellRef, window: &Window, cx: &mut Context<Self>) {
        let Some(cut) = self.pending_cut.as_ref() else { return };
        let item = self.item.read(cx);
        let result = (|| {
            anyhow::ensure!(cut.sheet == self.sheet, "Cut and paste is only supported within the same sheet.");
            anyhow::ensure!(cut.is_current(item), "The workbook changed after cutting. Cut the selection again.");
            let wb = item.wb.as_ref().ok_or_else(|| anyhow::anyhow!("The cut workbook is no longer available."))?;
            move_cells(wb, self.sheet, cut.range, target)
        })();
        match result {
            Ok((range, changes)) => {
                if !changes.is_empty() {
                    self.apply_new_op(SheetOp::Move(changes), cx);
                }
                self.pending_cut = None;
                cx.write_to_clipboard(gpui::ClipboardItem { entries: Vec::new() });
                self.select_pasted_range(range, cx);
            }
            Err(error) => self.show_toast(window.root::<Workspace>().flatten(), cx, error.to_string()),
        }
    }

    fn fill_selection(&mut self, down: bool, window: &Window, cx: &mut Context<Self>) {
        if self.header_selection.is_some() || self.editing {
            return;
        }
        let Some(sheet) = self.item.read(cx).wb.as_ref().and_then(|wb| wb.sheet(self.sheet)) else { return };
        let (r0, r1, c0, c1) = self.sel_range();
        let range = RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1));
        match fill_cells(sheet, range, down) {
            Ok(changes) if !changes.is_empty() => self.apply_new_op(SheetOp::Cells(changes), cx),
            Ok(_) => {}
            Err(error) => self.show_toast(window.root::<Workspace>().flatten(), cx, error.to_string()),
        }
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        if self.header_selection.is_some() { return; }
        let (r0, r1, c0, c1) = self.sel_range();
        let changes = self.item.update(cx, |item, cx| {
            let Some(sheet) = item.wb.as_mut().and_then(|wb| wb.sheet_mut(self.sheet)) else {
                return Vec::new();
            };
            let range = RangeRef::new(CellRef::new(r0, c0), CellRef::new(r1, c1));
            let changes: Vec<CellChange> = sheet.cells.iter_range(range)
                .map(|(at, cell)| (at, Some(cell.clone()), None))
                .collect();
            if !changes.is_empty() {
                apply_cell_changes(sheet, &changes, true);
                item.content_changed(self.sheet, changes.iter().map(|c| c.0));
                cx.notify();
            }
            changes
        });
        if !changes.is_empty() {
            self.push_op(SheetOp::Cells(changes));
        }
    }

    /// Screen rect of the cell currently being edited, without visibility checks.
    fn edit_cell_rect(&self, cx: &App) -> Option<(f32, f32, f32, f32)> {
        let item = self.item.read(cx);
        let wb = item.wb.as_ref()?;
        let sheet = wb.sheets.get(self.sheet)?;
        let (sx, sy) = self.scroll.pos();
        let left = LEFT_W + (sheet.col_left(self.edit_col) as f32 - sx) * self.zoom;
        let top = TOP_H + (sheet.row_top(self.edit_row) as f32 - sy) * self.zoom;
        let width = sheet.col_width(self.edit_col) * self.zoom;
        let height = sheet.row_height(self.edit_row) * self.zoom;
        Some((left, top, width, height))
    }

    /// Map a click inside the edit overlay to a caret offset using the same wrapped layout as the render.
    fn click_caret(&self, x: f32, y: f32) -> usize {
        let n = self.edit_buffer.chars().count();
        for (ly, lh, words) in &self.edit_layout {
            if y >= *ly && y < *ly + *lh {
                for (cs, ce, wx, ww, xs) in words {
                    if x < *wx {
                        return (*cs).min(n);
                    }
                    if x < *wx + *ww {
                        let rel = x - wx;
                        let mut k = xs.iter().rposition(|&v| v <= rel).unwrap_or(0);
                        if k + 1 < xs.len() && (rel - xs[k]) > (xs[k + 1] - rel) { k += 1; }
                        return (cs + k).min(*ce).min(n);
                    }
                }
                if let Some(last) = words.last() { return last.1.min(n); }
            }
        }
        if y < 0.0 { return 0; }
        n
    }

    fn select_edit_word(&mut self, x: f32, y: f32) -> bool {
        let Some((_, _, spans)) = self.edit_layout.iter().find(|(top, height, _)| y >= *top && y < top + height) else {
            return false;
        };
        let Some((start, _, left, _, xs)) = spans.iter().find(|(_, _, left, width, _)| x >= *left && x < left + width) else {
            return false;
        };
        let Some(index) = xs.windows(2).position(|pair| pair[0] <= x - left && x - left < pair[1]) else {
            return false;
        };
        let Some((anchor, caret)) = edit_word_range(&self.edit_buffer, start + index) else {
            return false;
        };
        self.edit_sel_anchor = Some(anchor);
        self.edit_caret = caret;
        self.edit_drag = false;
        self.edit_mouse = None;
        true
    }

    fn zoom_reset(&mut self, cx: &mut Context<Self>) {
        self.set_zoom(1.0, cx);
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        self.header_selection = None;
        let (last_row, last_col) = self.used_bounds(cx);
        self.anchor = Some((0, 0));
        self.sel_row = last_row;
        self.sel_col = last_col;
        cx.notify();
    }

    fn autofit(&mut self, axis: u8, idx: u32, cx: &mut Context<Self>) {
        let (last_row, last_col) = self.used_bounds(cx);
        let size = if axis == 1 {
            let mut widest = 40.0f32;
            for row in 0..=last_row {
                let len = self.cell_bar_text(row, idx, cx).chars().count() as f32;
                widest = widest.max(len * 8.0 + 12.0);
            }
            widest.min(800.0)
        } else {
            let mut lines = 1.0f32;
            for col in 0..=last_col {
                let len = self.cell_bar_text(idx, col, cx).chars().count() as f32;
                let cap = (self.col_width_at(col, cx) / 8.0).max(4.0);
                lines = lines.max((len / cap).ceil());
            }
            (lines * 20.0 + 8.0).min(600.0)
        };
        let old = self.line_size(axis, idx, cx);
        self.apply_resize(axis, idx, size, cx);
        self.push_op(if axis == 1 { SheetOp::Col(idx, old, Some(size)) } else { SheetOp::Row(idx, old, Some(size)) });
    }

    fn line_size(&self, axis: u8, idx: u32, cx: &App) -> Option<f32> {
        let item = self.item.read(cx);
        let wb = item.wb.as_ref()?;
        let sheet = wb.sheets.get(self.sheet)?;
        if axis == 1 { sheet.cols.get(&idx).and_then(|i| i.size) } else { sheet.rows.get(&idx).and_then(|i| i.size) }
    }

    fn col_width_at(&self, col: u32, cx: &App) -> f32 {
        let item = self.item.read(cx);
        item.wb
            .as_ref()
            .and_then(|wb| wb.sheets.get(self.sheet))
            .map(|sh| sh.col_width(col))
            .unwrap_or(64.0)
    }

    fn apply_resize(&mut self, axis: u8, idx: u32, size: f32, cx: &mut Context<Self>) {
        self.item.update(cx, |item, cx| {
            let Some(wb) = item.wb.as_mut() else { return };
            let Some(arc_sheet) = wb.sheets.get_mut(self.sheet) else { return };
            let sheet = Arc::make_mut(arc_sheet);
            if axis == 0 {
                let info = sheet.rows.entry(idx).or_default();
                info.size = Some(size);
                info.custom = true;
            } else {
                let info = sheet.cols.entry(idx).or_default();
                info.size = Some(size);
                info.custom = true;
            }
            item.revision.changed();
            cx.notify();
        });
    }

    fn set_zoom(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
        cx.notify();
    }

    fn cell_bar_text(&self, row: u32, col: u32, cx: &App) -> String {
        let item = self.item.read(cx);
        let Some(wb) = item.wb.as_ref() else {
            return String::new();
        };
        let Some(sheet) = wb.sheets.get(self.sheet) else {
            return String::new();
        };
        sheet
            .cell(CellRef::new(row, col))
            .map(|cell| cell.bar_text())
            .unwrap_or_default()
    }

    fn bar_text(&self, cx: &App) -> String {
        let (row, col) = self.active_cell();
        self.cell_bar_text(row, col, cx)
    }

    fn toggle_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = !self.search_open;
        if self.search_open {
            if self.search_editor.is_none() {
                let editor = cx.new(|cx| Editor::single_line(window, cx));
                cx.subscribe(&editor, |this, _ed, ev, cx| {
                    if matches!(ev, editor::EditorEvent::BufferEdited) {
                        this.recompute_search(true, cx);
                    }
                }).detach();
                self.search_editor = Some(editor);
            }
            self.focus_search_on_render = true;
            self.recompute_search(true, cx);
        } else {
            self.search_editor = None;
            self.search_matches.clear();
            self.search_task = None;
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn recompute_search(&mut self, jump: bool, cx: &mut Context<Self>) {
        self.search_task = None;
        self.search_matches.clear();
        self.search_current = 0;
        cx.notify();
        let query = self.search_editor.as_ref().map(|e| e.read(cx).text(cx)).unwrap_or_default().trim().to_lowercase();
        if query.is_empty() { return; }
        let sheet = self.sheet;
        let revision = self.item.read(cx).revision.current;
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(150)).await;
            let Ok(Some(snapshot)) = this.update(cx, |this, cx| {
                this.item.read(cx).wb.as_ref()?.sheets.get(sheet).cloned()
            }) else { return };
            let hits = cx.background_executor().spawn(async move {
                let mut hits = Vec::new();
                for (at, cell) in snapshot.cells.iter() {
                    for (start, end) in crate::slides_viewer::scan_char_matches(&cell.bar_text(), &query) {
                        hits.push((at.row, at.col, start, end));
                    }
                }
                hits
            }).await;
            let _ = this.update(cx, |this, cx| {
                this.search_task = None;
                if this.sheet != sheet || this.item.read(cx).revision.current != revision { return; }
                this.search_matches = hits;
                if jump && !this.editing {
                    this.jump_to_match(cx);
                }
                cx.notify();
            });
        }));
    }

    fn step_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.search_matches.len();
        if n == 0 { return; }
        self.search_current = (self.search_current as isize + delta).rem_euclid(n as isize) as usize;
        self.jump_to_match(cx);
        cx.notify();
    }

    fn search_next(&mut self, cx: &mut Context<Self>) { self.step_match(1, cx); }
    fn search_prev(&mut self, cx: &mut Context<Self>) { self.step_match(-1, cx); }

    fn jump_to_match(&mut self, cx: &mut Context<Self>) {
        let Some(&(row, col, _, _)) = self.search_matches.get(self.search_current) else { return };
        self.anchor = None;
        self.sel_row = row;
        self.sel_col = col;
        self.header_selection = None;
        self.reveal_cell(row, col, cx);
    }

    fn reveal_cell(&self, row: u32, col: u32, cx: &App) {
        let Some(sheet) = self.worksheet(cx) else { return };
        let (sx, sy) = self.scroll.pos();
        let view_w = (f32::from(self.grid_size.x) - LEFT_W).max(1.0) / self.zoom;
        let view_h = (f32::from(self.grid_size.y) - TOP_H).max(1.0) / self.zoom;
        let offset = |axis: SheetAxis, line, scroll, viewport| {
            let start = axis.position(sheet, line) as f32;
            let size = axis.size(sheet, line);
            if size > viewport && start <= scroll && scroll < start + size {
                scroll
            } else if start < scroll || size > viewport {
                start
            } else {
                (start + size - viewport).max(scroll)
            }
        };
        self.scroll_to(
            sheet,
            offset(SheetAxis::Column, col, sx, view_w),
            offset(SheetAxis::Row, row, sy, view_h),
        );
    }

    fn start_edit(&mut self, replacement: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if self.header_selection.is_some() || self.editing {
            return;
        }
        let (row, col) = self.active_cell();
        if !self.worksheet(cx).is_some_and(|s| s.row_height(row) > 0.0 && s.col_width(col) > 0.0) {
            return;
        }
        let text = self.bar_text(cx);
        (self.edit_row, self.edit_col) = self.active_cell();
        self.edit_buffer = text.clone();
        self.edit_caret = self.edit_buffer.chars().count();
        self.edit_sel_anchor = None;
        self.caret_on = true;
        self.edit_runs = {
            let item = self.item.read(cx);
            let mut found = None;
            if let Some(wb) = item.wb.as_ref() {
                if let Some(rs) = wb.rich.iter().find(|r| r.text == text) { found = Some(rs.runs.clone()); }
            }
            found.unwrap_or_else(|| vec![RichRun { text: text.clone(), ..Default::default() }])
        };
        self.edit_prev = text.clone();
        self.edit_undo = Some((text, self.edit_caret, self.edit_sel_anchor, self.edit_runs.clone()));
        if let Some(replacement) = replacement {
            self.edit_buffer = replacement.to_owned();
            self.edit_prev = self.edit_buffer.clone();
            self.edit_caret = replacement.chars().count();
            self.edit_runs = vec![RichRun { text: self.edit_buffer.clone(), ..Default::default() }];
        }
        self.edit_layout.clear();
        self.editing = true;
        let fh = self.focus_handle.clone();
        window.on_next_frame(move |window, cx| { window.focus(&fh, cx); });
        cx.notify();
    }

    fn commit_edit(&mut self, cx: &mut Context<Self>) {
        if !self.editing {
            cx.notify();
            return;
        }
        let text = self.edit_buffer.clone();
        self.cell_editor = None;
        self.edit_undo = None;
        self.editing = false;
        self.refocus_root = true;
        self.caret_task = None;
        self.edit_drag = false;
        let item = self.item.clone();
        item.update(cx, |item, cx| {
            let changed = match item.wb.as_mut().and_then(|wb| wb.sheets.get_mut(self.sheet)) {
                Some(arc_sheet) => {
                    let sheet = Arc::make_mut(arc_sheet);
                    let at = CellRef::new(self.edit_row, self.edit_col);
                    let current = sheet.cell(at).map(|cell| cell.bar_text()).unwrap_or_default();
                    if current == text {
                        false
                    } else {
                        let style = sheet.style_id(at);
                        let old = sheet.cell(at).cloned();
                        let new = parse_cell_text(&text, style);
                        sheet.set_cell(at, new.clone());
                        let wb = item.wb.as_mut().unwrap();
                        let has_ov = self.edit_runs.iter().any(|r| r.bold || r.italic || r.underline || r.strike || r.color.is_some() || r.size.is_some() || r.font.is_some());
                        if has_ov && !text.is_empty() && !wb.rich.iter().any(|r| r.text == text) {
                            wb.rich.push(RichString { text: text.clone(), runs: self.edit_runs.clone() });
                        }
                        self.push_op(SheetOp::Cells(vec![(at, old, Some(new))]));
                        item.content_changed(self.sheet, [at]);
                        true
                    }
                }
                None => false,
            };
            if changed {
                cx.notify();
            }
            changed
        });
        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if !self.editing {
            if self.header_selection.take().is_some() {
                cx.notify();
                return;
            }
            if let Some(cut) = self.pending_cut.take() {
                if cx.read_from_clipboard().as_ref() == Some(&cut.clip) {
                    cx.write_to_clipboard(gpui::ClipboardItem { entries: Vec::new() });
                }
                cx.notify();
            }
            return;
        }
        self.cell_editor = None;
        self.edit_undo = None;
        self.edit_buffer.clear();
        self.edit_caret = 0;
        self.edit_sel_anchor = None;
        self.editing = false;
        self.refocus_root = true;
        self.caret_task = None;
        self.edit_drag = false;
        cx.notify();
    }

    fn edit_newline(&mut self, cx: &mut Context<Self>) {
        if self.editing {
            self.edit_insert("\n", cx);
        }
    }

    fn edit_sel_range(&self) -> Option<(usize, usize)> {
        self.edit_sel_anchor.map(|a| (a.min(self.edit_caret), a.max(self.edit_caret))).filter(|(a, b)| a < b)
    }

    fn edit_set_text(&mut self, new: String, caret: usize, anchor: Option<usize>, cx: &mut Context<Self>) {
        splice_runs(&mut self.edit_runs, &self.edit_buffer, &new);
        self.edit_prev = new.clone();
        self.edit_buffer = new;
        self.edit_caret = caret;
        self.edit_sel_anchor = anchor;
        cx.notify();
    }

    fn edit_insert(&mut self, text: &str, cx: &mut Context<Self>) {
        let chars: Vec<char> = self.edit_buffer.chars().collect();
        let n = chars.len();
        let (s, e) = self.edit_sel_range().unwrap_or((self.edit_caret.min(n), self.edit_caret.min(n)));
        let mut nc: Vec<char> = chars[..s].to_vec();
        nc.extend(text.chars());
        nc.extend_from_slice(&chars[e..]);
        let caret = s + text.chars().count();
        self.edit_set_text(nc.into_iter().collect(), caret, None, cx);
    }

    fn edit_delete(&mut self, back: bool, cx: &mut Context<Self>) {
        let chars: Vec<char> = self.edit_buffer.chars().collect();
        let n = chars.len();
        let (s, e, caret) = if let Some((s, e)) = self.edit_sel_range() {
            (s, e, s)
        } else if back {
            let c = self.edit_caret.min(n);
            if c == 0 { return; }
            (c - 1, c, c - 1)
        } else {
            let c = self.edit_caret.min(n);
            if c == n { return; }
            (c, c + 1, c)
        };
        let mut nc: Vec<char> = chars[..s].to_vec();
        nc.extend_from_slice(&chars[e..]);
        self.edit_set_text(nc.into_iter().collect(), caret, None, cx);
    }

    fn edit_move(&mut self, dir: &str, shift: bool, _window: &Window, cx: &mut Context<Self>) {
        let n = self.edit_buffer.chars().count();
        let mut caret = self.edit_caret.min(n);
        let anchor = if shift { self.edit_sel_anchor.or(Some(self.edit_caret)) } else { None };
        let lay = &self.edit_layout;
        let cur = lay.iter().rposition(|(_, _, w)| w.first().map(|f| f.0 <= caret).unwrap_or(false)).unwrap_or(0);
        let line = lay.get(cur).map(|(_, _, words)| words.as_slice()).unwrap_or_default();
        let first = line.first().map(|f| f.0).unwrap_or(0);
        let last = line.last().map(|f| f.1).unwrap_or(n);
        let col = caret.saturating_sub(first);
        match dir {
            "left" => caret = caret.saturating_sub(1),
            "right" => caret = (caret + 1).min(n),
            "home" => caret = first,
            "end" => caret = last,
            "up" => if cur > 0 { let t = &lay[cur - 1].2; let tf = t.first().map(|f| f.0).unwrap_or(0); let tl = t.last().map(|f| f.1).unwrap_or(tf); caret = (tf + col).min(tl); },
            "down" => if cur + 1 < lay.len() { let t = &lay[cur + 1].2; let tf = t.first().map(|f| f.0).unwrap_or(0); let tl = t.last().map(|f| f.1).unwrap_or(tf); caret = (tf + col).min(tl); },
            _ => {}
        }
        self.edit_caret = caret.min(n);
        self.edit_sel_anchor = anchor;
        cx.notify();
    }

    fn sheet_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.focus_handle.is_focused(window) {
            return false;
        }
        if self.editing {
            return self.edit_key(ev, window, cx);
        }
        if let Some(text) = typed_cell_text(ev) {
            self.start_edit(Some(text), window, cx);
            return self.editing;
        }
        false
    }

    fn edit_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let k = &ev.keystroke;
        let m = k.modifiers;
        let key = k.key.as_str();
        if let Some(text) = typed_cell_text(ev) {
            self.edit_insert(text, cx);
            return true;
        }
        if m.control || m.platform {
            match key {
                "a" => { self.edit_sel_anchor = Some(0); self.edit_caret = self.edit_buffer.chars().count(); cx.notify(); return true; }
                "c" | "x" => {
                    if let Some((s, e)) = self.edit_sel_range() {
                        let t: String = self.edit_buffer.chars().skip(s).take(e - s).collect();
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(t));
                        if key == "x" { self.edit_delete(false, cx); }
                    }
                    return true;
                }
                "v" => { if let Some(item) = cx.read_from_clipboard() { if let Some(t) = item.text() { self.edit_insert(&t, cx); } } return true; }
                // Excel-style in-cell Ctrl+Z reverts the whole cell edit in one step
                "z" if !m.shift => {
                    if let Some((text, caret, anchor, runs)) = self.edit_undo.clone() {
                        self.edit_buffer = text.clone();
                        self.edit_prev = text;
                        self.edit_caret = caret;
                        self.edit_sel_anchor = anchor;
                        self.edit_runs = runs;
                        cx.notify();
                    }
                    return true;
                }
                _ => return false,
            }
        }
        match key {
            "enter" | "tab" => { self.commit_edit(cx); true }
            "escape" => { self.cancel_edit(cx); true }
            "backspace" => { self.edit_delete(true, cx); true }
            "delete" => { self.edit_delete(false, cx); true }
            "left" | "right" | "up" | "down" | "home" | "end" => { self.edit_move(key, m.shift, window, cx); true }
            _ => false,
        }
    }

    fn show_toast(&self, ws: Option<Entity<Workspace>>, cx: &mut Context<Self>, message: String) {
        let Some(ws) = ws else { return };
        ws.update(cx, |ws, cx| {
            ws.show_toast(Toast::new(NotificationId::unique::<Self>(), message), cx);
        });
    }

    fn show_import_warnings(&self, window: &mut Window, cx: &mut Context<Self>) {
        let report = &self.item.read(cx).import_report;
        let mut detail = report.warnings.iter().take(8).map(String::as_str)
            .collect::<Vec<_>>().join("\n");
        if report.warnings.len() > 8 {
            detail.push_str(&format!("\n…and {} more.", report.warnings.len() - 8));
        }
        let title = if risks_data_loss(report) {
            "Imported with possible data loss. Use Save a Copy to keep the original."
        } else {
            "Workbook import notes"
        };
        drop(window.prompt(gpui::PromptLevel::Warning, title, Some(&detail), &["OK"], cx));
    }

    fn save_changes(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        if self.saving {
            return Task::ready(Err(anyhow::anyhow!("A workbook save is already in progress. Try again when it finishes.")));
        }
        if self.editing {
            self.commit_edit(cx);
        }
        let item = self.item.read(cx);
        if !item.revision.is_dirty() {
            return Task::ready(Ok(()));
        }
        if risks_data_loss(&item.import_report) {
            return Task::ready(Err(anyhow::anyhow!("This workbook was partially imported. Use Save a Copy to keep your edits without replacing the original.")));
        }
        let (Some(wb), Some(expected)) = (item.wb.as_ref(), item.loaded_stamp) else {
            return Task::ready(Err(anyhow::anyhow!("The workbook has not been loaded.")));
        };
        let kind = workbook_kind(&item.abs_path, wb);
        let wb = wb.clone();
        let abs = item.abs_path.clone();
        let revision = item.revision.current;
        self.saving = true;
        let written = cx.background_executor().spawn(async move {
            save_workbook_atomic(&abs, &write_xlsx_as(&wb, kind)?, expected)
        });
        cx.spawn(async move |this, cx| {
            let written = written.await;
            let still_dirty = this.update(cx, |this, cx| {
                this.saving = false;
                if let Ok(stamp) = &written {
                    this.item.update(cx, |item, cx| {
                        item.loaded_stamp = Some(*stamp);
                        item.revision.mark_saved(revision);
                        cx.notify();
                    });
                }
                cx.notify();
                this.is_dirty(cx)
            })?;
            written?;
            anyhow::ensure!(!still_dirty, "Newer workbook edits are not saved yet. Save again to keep them.");
            Ok(())
        })
    }

    fn save_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            self.commit_edit(cx);
        }
        let item = self.item.read(cx);
        let Some(wb) = item.wb.as_ref() else { return };
        let kind = workbook_kind(&item.abs_path, wb);
        let extension = if kind.is_macro_enabled() { "xlsm" } else { "xlsx" };
        let stem = item.abs_path.file_stem().unwrap_or_default().to_string_lossy();
        let name = format!("{stem} - copy.{extension}");
        let directory = item.abs_path.parent().unwrap_or_else(|| Path::new(""));
        let selected = cx.prompt_for_new_path(directory, Some(&name));
        let wb = wb.clone();
        let ws = window.root::<Workspace>().flatten();
        cx.spawn(async move |this, cx| {
            let Some(mut path) = selected.await?? else { return Ok(()) };
            match path.extension() {
                None => {
                    path.set_extension(extension);
                }
                Some(ext) if !ext.to_str().is_some_and(|ext| ext.eq_ignore_ascii_case(extension)) => {
                    anyhow::bail!("Choose a .{extension} file for the workbook copy.");
                }
                _ => {}
            }
            cx.background_executor().spawn(async move {
                write_workbook_copy(&path, &write_xlsx_as(&wb, kind)?)
            }).await?;
            let _ = this.update(cx, |this, cx| {
                this.show_toast(ws, cx, "Workbook copy saved. This tab still points to the original.".into());
            });
            Ok(())
        })
        .detach_and_prompt_err("Failed to save a copy", window, cx, |err, _, _| Some(format!("{err}")));
    }

    fn autofit_display_rows(wb: &mut Workbook, font_scale: f32) {
        for arc_sheet in wb.sheets.iter_mut() {
            let sheet = Arc::make_mut(arc_sheet);
            let mut computed = BTreeMap::<u32, f32>::new();
            for (at, cell) in sheet.cells.iter() {
                if sheet.rows.get(&at.row).is_some_and(|i| i.custom || i.size.is_some()) {
                    continue;
                }
                let style = wb.styles.get(cell.style);
                let formatted;
                let text: &str = match (&cell.formula, &cell.value) {
                    (None, Value::Text(text)) => text,
                    _ if style.align.wrap || cell.formula.as_ref().is_some_and(|f| f.text.contains('\n')) => {
                        formatted = cell.bar_text();
                        &formatted
                    }
                    _ => continue,
                };
                if text.is_empty() || (!style.align.wrap && !text.contains('\n')) {
                    continue;
                }
                let merge = sheet.merge_at(at);
                if merge.is_some_and(|m| m.start != at) {
                    continue;
                }
                let width = match merge {
                    Some(m) => (sheet.col_left(m.end.col + 1) - sheet.col_left(m.start.col)) as f32,
                    None => sheet.col_width(at.col),
                };
                let fs = style.font.size * font_scale;
                let cw = (fs * 0.5).max(4.0);
                let avail = (width - 8.0).max(cw);
                let mut lines = 0usize;
                for seg in text.split('\n') {
                    let (mut cur, mut n) = (0.0f32, 1usize);
                    for _ in seg.chars() {
                        if cur > 0.0 && cur + cw > avail {
                            n += 1;
                            cur = 0.0;
                        }
                        cur += cw;
                    }
                    lines += n;
                }
                let h = lines as f32 * fs * 1.2 + 4.0;
                if h > sheet.default_row_height {
                    computed.entry(at.row).and_modify(|max| *max = max.max(h)).or_insert(h);
                }
            }
            for (row, h) in computed {
                sheet.rows.entry(row).or_default().size = Some(h);
            }
        }
    }

    fn content_size(&self, sheet: &Sheet, viewport: gpui::Size<Pixels>) -> gpui::Size<Pixels> {
        let used = sheet.used_range().map_or(CellRef::new(0, 0), |range| range.end);
        let (x, y) = self.scroll.0.borrow().extent_anchor;
        let extent = |axis: SheetAxis, last: u32, anchor, viewport: Pixels| {
            let viewport = f32::from(viewport) / self.zoom;
            let used_end = axis.position(sheet, last + 1) as f32;
            let sheet_end = axis.position(sheet, axis.max()) as f32;
            let spare = match axis {
                SheetAxis::Column => sheet.col_width((last + 1).min(MAX_COLS - 1)),
                SheetAxis::Row => viewport,
            };
            px(scroll_extent(used_end, anchor, viewport, spare, sheet_end) * self.zoom)
        };
        gpui::size(
            extent(SheetAxis::Column, used.col, x, viewport.width),
            extent(SheetAxis::Row, used.row, y, viewport.height),
        )
    }

    fn scroll_to(&self, sheet: &Sheet, x: f32, y: f32) {
        if self.scroll.reserve_beyond_edge(x, y) {
            let viewport = self.scroll.viewport().size;
            self.scroll.set_metrics(viewport, self.content_size(sheet, viewport), self.zoom);
        }
        self.scroll.set_pos(x, y);
    }

    fn on_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        if event.modifiers.control {
            let step = office_knob_f("zoomStep", 10.0) as f32 / 100.0;
            let factor = if f32::from(event.delta.pixel_delta(px(1.0)).y) > 0.0 {
                1.0 + step
            } else {
                1.0 / (1.0 + step)
            };
            self.set_zoom(self.zoom * factor, cx);
            return;
        }
        let delta = event.delta.pixel_delta(px(24.0));
        let (dx, dy) = if event.modifiers.shift {
            (f32::from(delta.y), 0.0)
        } else {
            (f32::from(delta.x), f32::from(delta.y))
        };
        if let Some(sheet) = self.worksheet(cx) {
            let (sx, sy) = self.scroll.pos();
            self.scroll_to(sheet, sx - dx / self.zoom, sy - dy / self.zoom);
            cx.notify();
        }
    }

    fn cell_at(&self, pos: Point<gpui::Pixels>, cx: &App) -> Option<(u32, u32)> {
        let item = self.item.read(cx);
        let wb = item.wb.as_ref()?;
        let sheet = wb.sheets.get(self.sheet)?;
        let x = f32::from(pos.x - self.grid_origin.x);
        let y = f32::from(pos.y - self.grid_origin.y);
        if x < LEFT_W || y < TOP_H || x >= f32::from(self.grid_size.x) || y >= f32::from(self.grid_size.y) {
            return None;
        }
        let (sx, sy) = self.scroll.pos();
        let content_x = ((x - LEFT_W) / self.zoom + sx) as f64;
        let content_y = ((y - TOP_H) / self.zoom + sy) as f64;
        Some((
            SheetAxis::Row.hit(sheet, content_y)?,
            SheetAxis::Column.hit(sheet, content_x)?,
        ))
    }
}

fn scroll_extent(used_end: f32, anchor: f32, viewport: f32, spare: f32, sheet_end: f32) -> f32 {
    // Keep the thumb at the end when scrolling into new space instead of adding a viewport.
    (used_end.max(viewport) + spare).max(anchor + viewport).min(sheet_end)
}

fn typed_cell_text(event: &KeyDownEvent) -> Option<&str> {
    let modifiers = event.keystroke.modifiers;
    let alt_gr = modifiers.control && modifiers.alt && event.prefer_character_input;
    if modifiers.platform || ((modifiers.control || modifiers.alt) && !alt_gr) {
        return None;
    }
    event.keystroke.key_char.as_deref().filter(|text| {
        !text.is_empty() && !text.chars().any(char::is_control)
    })
}

impl gpui::EventEmitter<()> for SheetView {}

impl Focusable for SheetView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ProjectItem for SheetView {
    type Item = SheetItem;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, &project, None, cx)
    }
}

impl Item for SheetView {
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
            .unwrap_or_else(|| "Spreadsheet".to_string())
            .into()
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> gpui::AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.item.read(cx).revision.is_dirty()
            || (self.editing && self.edit_undo.as_ref().is_some_and(|(original, ..)| original != &self.edit_buffer))
    }

    fn can_save(&self, cx: &App) -> bool {
        self.item.read(cx).wb.is_some()
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        _project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        self.save_changes(cx)
    }

    fn reload(
        &mut self,
        _project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        if self.saving {
            return Task::ready(Err(anyhow::anyhow!("A workbook save is already in progress.")));
        }
        if self.editing {
            self.cancel_edit(cx);
        }
        self.watch_task.take();
        let item = self.item.read(cx);
        if item.is_loading() {
            return Task::ready(Ok(()));
        }
        let abs = item.abs_path.clone();
        let revision = item.revision.current;
        cx.spawn(async move |this, cx| {
            let path = abs.clone();
            let loaded = cx.background_executor().spawn(async move { load_workbook(&path) }).await?;
            this.update(cx, |this, cx| {
                anyhow::ensure!(
                    !this.saving && !this.editing && this.resize.is_none()
                        && this.item.read(cx).revision.current == revision
                        && crate::disk_stamp(&abs) == Some(loaded.stamp.disk),
                    "The workbook changed while it was being reloaded."
                );
                this.install_reload(loaded, cx);
                Ok(())
            })?
        })
    }
}

impl SerializableItem for SheetView {
    fn serialized_item_kind() -> &'static str {
        "SheetView"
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
        let db = persistence::SheetViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (path, sheet, zoom) = match db.get_sheet(item_id, workspace_id)? {
                Some(row) => row,
                None => anyhow::bail!("no sheet path in db"),
            };
            let project_path =
                project.update(cx, |project, cx| project.find_project_path(path, cx));
            let Some(project_path) = project_path else {
                anyhow::bail!("sheet path not in project");
            };
            let item_task = cx.update(|_window, cx| {
                use project::ProjectItem as _;
                SheetItem::try_open(&project, &project_path, cx)
            })?;
            let Some(item_task) = item_task else {
                anyhow::bail!("sheet try_open returned none");
            };
            let item = item_task.await?;
            Ok(cx.update(|_window, cx| {
                cx.new(|cx| {
                    let mut view = SheetView::new(item, &project, usize::try_from(sheet).ok(), cx);
                    view.zoom = zoom.clamp(ZOOM_MIN as f64, ZOOM_MAX as f64) as f32;
                    view
                })
            })?)
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: workspace::ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        // Session restore saves the tab location, not the workbook edits.
        if closing && self.is_dirty(cx) {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        let path = self.item.read(cx).abs_path.clone();
        let sheet = self.sheet as i64;
        let zoom = self.zoom as f64;
        let db = persistence::SheetViewerDb::global(cx);
        Some(cx.background_spawn(async move {
            db.save_sheet(item_id, workspace_id, path, sheet, zoom).await
        }))
    }

    fn should_serialize(&self, _event: &()) -> bool {
        true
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

    pub struct SheetViewerDb(ThreadSafeConnection);

    impl Domain for SheetViewerDb {
        const NAME: &str = stringify!(SheetViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE sheet_viewers (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,
                sheet_path BLOB,
                sheet INTEGER,
                zoom REAL,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(SheetViewerDb, [WorkspaceDb]);

    impl SheetViewerDb {
        query! {
            pub async fn save_sheet(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                sheet_path: PathBuf,
                sheet: i64,
                zoom: f64
            ) -> Result<()> {
                INSERT OR REPLACE INTO sheet_viewers(item_id, workspace_id, sheet_path, sheet, zoom)
                VALUES (?, ?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_sheet(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<(PathBuf, i64, f64)>> {
                SELECT sheet_path, sheet, zoom
                FROM sheet_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

fn edit_word_range(text: &str, index: usize) -> Option<(usize, usize)> {
    let is_word = |c: &char| c.is_alphanumeric() || *c == '_';
    let (byte, ch) = text.char_indices().nth(index)?;
    if !is_word(&ch) {
        return None;
    }
    let before = text[..byte].chars().rev().take_while(is_word).count();
    let after = text[byte..].chars().take_while(is_word).count();
    Some((index - before, index + after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_word_uses_character_offsets_and_excludes_separators() {
        let text = "Да,\nтест_2!";
        assert_eq!(edit_word_range(text, 0), Some((0, 2)));
        assert_eq!(edit_word_range(text, 3), None);
        assert_eq!(edit_word_range(text, 9), Some((4, 10)));
        assert_eq!(edit_word_range(text, 10), None);
    }

    #[test]
    fn scroll_extent_adds_blank_space_and_stops_at_sheet_end() {
        assert_eq!(scroll_extent(20.0, 0.0, 100.0, 100.0, 1000.0), 200.0);
        assert_eq!(scroll_extent(20.0, 124.0, 100.0, 100.0, 1000.0), 224.0);
        assert_eq!(scroll_extent(500.0, 100.0, 100.0, 100.0, 1000.0), 600.0);
        assert_eq!(scroll_extent(500.0, 100.0, 100.0, 24.0, 1000.0), 524.0);
        assert_eq!(scroll_extent(20.0, 0.0, 100.0, 24.0, 1000.0), 124.0);
        assert_eq!(scroll_extent(500.0, 930.0, 100.0, 100.0, 1000.0), 1000.0);
    }

    #[test]
    fn scrollbar_drag_does_not_open_more_blank_space() {
        let scroll = SheetScrollHandle::default();
        let viewport = gpui::size(px(100.0), px(100.0));
        let update_metrics = || {
            let (x, y) = scroll.0.borrow().extent_anchor;
            let extent = |anchor, spare| px(scroll_extent(20.0, anchor, 100.0, spare, 350.0));
            scroll.set_metrics(viewport, gpui::size(extent(x, 24.0), extent(y, 100.0)), 1.0);
        };

        update_metrics();
        for _ in 0..3 {
            scroll.set_offset(Point::new(px(-400.0), px(-400.0)));
            update_metrics();
            assert_eq!(scroll.pos(), (24.0, 100.0));
        }
        assert!(!scroll.reserve_beyond_edge(24.0, 80.0));
        for y in [124.0, 148.0, 172.0] {
            assert!(scroll.reserve_beyond_edge(24.0, y));
            update_metrics();
            scroll.set_pos(24.0, y);
            assert_eq!(scroll.pos(), (24.0, y));
            assert_eq!(scroll.max_offset(), Point::new(px(24.0), px(y)));
        }

        scroll.set_offset(Point::new(px(-400.0), px(-400.0)));
        update_metrics();
        assert_eq!(scroll.pos(), (24.0, 172.0));
        assert!(scroll.reserve_beyond_edge(24.0, 400.0));
        update_metrics();
        scroll.set_pos(24.0, 400.0);
        assert_eq!(scroll.pos(), (24.0, 250.0));

        scroll.reset();
        update_metrics();
        assert_eq!(scroll.pos(), (0.0, 0.0));
        assert_eq!(scroll.max_offset(), Point::new(px(24.0), px(100.0)));
    }

    #[test]
    fn typing_uses_the_layout_character_without_capturing_shortcuts() {
        let mut event = KeyDownEvent {
            keystroke: gpui::Keystroke {
                key: "z".into(),
                key_char: Some("Я".into()),
                ..Default::default()
            },
            is_held: false,
            prefer_character_input: false,
        };
        assert_eq!(typed_cell_text(&event), Some("Я"));
        event.keystroke.modifiers.control = true;
        assert_eq!(typed_cell_text(&event), None);
        event.keystroke.modifiers.alt = true;
        event.prefer_character_input = true;
        event.keystroke.key_char = Some("@".into());
        assert_eq!(typed_cell_text(&event), Some("@"));
        event.keystroke.modifiers = Default::default();
        event.keystroke.key_char = Some("\r".into());
        assert_eq!(typed_cell_text(&event), None);
    }

    #[test]
    fn col_names_and_refs() {
        assert_eq!(col_name(0), "A");
        assert_eq!(col_name(25), "Z");
        assert_eq!(col_name(26), "AA");
        assert_eq!(col_name(701), "ZZ");
        assert_eq!(col_name(702), "AAA");
        assert_eq!(cell_ref_text(0, 0), "A1");
        assert_eq!(cell_ref_text(99, 26), "AA100");
    }

    #[test]
    fn tint_blends_towards_white_or_black() {
        assert_eq!(theme_tint(0x808080, 0), 0x808080);
        assert_eq!(theme_tint(0x000000, 1000), 0xFFFFFF);
        assert_eq!(theme_tint(0xFFFFFF, -1000), 0x000000);
    }

    #[test]
    fn cell_text_kinds() {
        let d = StyleId::DEFAULT;
        assert!(matches!(parse_cell_text("  ", d).value, Value::Empty));
        assert!(parse_cell_text("=SUM(A1:A2)", d).formula.is_some());
        assert!(matches!(parse_cell_text("TRUE", d).value, Value::Bool(true)));
        assert!(matches!(parse_cell_text("false", d).value, Value::Bool(false)));
        match parse_cell_text("42.5", d).value {
            Value::Number(n) => assert_eq!(n, 42.5),
            other => panic!("expected number, got {other:?}"),
        }
        assert!(matches!(parse_cell_text("hello", d).value, Value::Text(_)));
    }

    #[test]
    fn copied_number_keeps_its_format_without_replacing_destination_style() {
        let mut styles = StyleTable::default();
        let source_style = styles.derive(StyleId::DEFAULT, |style| style.num_fmt = NumFmt::new("#,##0"));
        let target_style = styles.derive(StyleId::DEFAULT, |style| style.font.bold = true);
        let mut source = Sheet::new("Source");
        let start = CellRef::new(2, 2);
        let end = CellRef::new(3, 2);
        source.set_cell(start, parse_cell_text("480123", source_style));
        source.set_cell(end, parse_cell_text("8", StyleId::DEFAULT));
        let clip = sheet_clipboard_item("480123\n8".into(), &source, &styles, RangeRef::new(start, end), true).unwrap();
        assert_eq!(clip.text().as_deref(), Some("480123\n8"));

        let mut target = Sheet::new("Target");
        let at = CellRef::new(0, 0);
        target.set_style(at, target_style);
        let (_, _, skipped) = paste_cells(&mut target, &mut styles, &clip, RangeRef::cell(at));
        assert_eq!(skipped, 0);
        let pasted = target.cell(at).unwrap();
        assert_eq!(pasted.value, Value::Number(480123.0));
        let style = styles.get(pasted.style);
        assert_eq!(style.num_fmt.as_str(), "#,##0");
        assert!(style.font.bold);
        assert_eq!(target.cell(CellRef::new(1, 0)).unwrap().value, Value::Number(8.0));
    }

    #[test]
    fn sheet_copy_keeps_text_literals_and_embedded_separators_in_their_cells() {
        let mut styles = StyleTable::default();
        let mut source = Sheet::new("Source");
        let start = CellRef::new(2, 3);
        let end = CellRef::new(2, 6);
        let values = ["00123", "=SUM(A1:A2)", "TRUE", "  one\ttwo\nthree  "];
        for (col, value) in values.iter().enumerate() {
            source.set_value(CellRef::new(start.row, start.col + col as u32), Value::from(*value));
        }
        let clip = sheet_clipboard_item(values.join("\t"), &source, &styles, RangeRef::new(start, end), true).unwrap();
        let mut target = Sheet::new("Target");
        let at = CellRef::new(0, 0);
        let (changes, range, skipped) = paste_cells(&mut target, &mut styles, &clip, RangeRef::cell(at));
        assert_eq!(changes.len(), values.len());
        assert_eq!(range, RangeRef::new(at, CellRef::new(0, 3)));
        assert_eq!(skipped, 0);
        for (col, value) in values.iter().enumerate() {
            let cell = target.cell(CellRef::new(0, col as u32)).unwrap();
            assert_eq!(cell.value, Value::from(*value));
            assert!(cell.formula.is_none());
        }
    }

    #[test]
    fn pasted_formula_shifts_separately_for_each_cell_in_the_selection() {
        let mut sheet = Sheet::new("Sheet1");
        let mut styles = StyleTable::default();
        let source = CellRef::new(1, 3);
        sheet.set_cell(source, parse_cell_text("=B2-C2", StyleId::DEFAULT));
        let clip = sheet_clipboard_item("=B2-C2".into(), &sheet, &styles, RangeRef::cell(source), true).unwrap();
        let start = CellRef::new(2, 3);
        let end = CellRef::new(4, 3);
        let (changes, _, skipped) = paste_cells(&mut sheet, &mut styles, &clip, RangeRef::new(start, end));
        assert_eq!(skipped, 0);
        assert_eq!(changes.len(), 3);
        for (row, expected) in [(2, "=B3-C3"), (3, "=B4-C4"), (4, "=B5-C5")] {
            assert_eq!(sheet.cell(CellRef::new(row, 3)).unwrap().bar_text(), expected);
        }
    }

    #[test]
    fn pasted_block_uses_the_normalized_selection_start() {
        let a1 = CellRef::new(0, 0);
        let b2 = CellRef::new(1, 1);
        let c3 = CellRef::new(2, 2);
        let clip = gpui::ClipboardItem::new_string("1\t2\n3\t4".into());
        for selection in [RangeRef::new(a1, b2), RangeRef::new(b2, a1)] {
            let mut sheet = Sheet::new("Target");
            let mut styles = StyleTable::default();
            sheet.set_value(c3, Value::Number(99.0));
            let (changes, range, skipped) = paste_cells(&mut sheet, &mut styles, &clip, selection);
            assert_eq!(skipped, 0);
            assert_eq!(changes.len(), 4);
            assert_eq!(range, RangeRef::new(a1, b2));
            assert_eq!(sheet.value(a1), Value::Number(1.0));
            assert_eq!(sheet.value(b2), Value::Number(4.0));
            assert_eq!(sheet.value(c3), Value::Number(99.0));
        }
    }

    #[test]
    fn copying_a_range_preserves_absolute_references_and_cut_keeps_formula_text() {
        let mut sheet = Sheet::new("Sheet1");
        let mut styles = StyleTable::default();
        let start = CellRef::new(2, 2);
        let end = CellRef::new(2, 3);
        let first = "=A1+$B1+C$2+$D$3";
        let second = "=SUM(A1:A2)";
        sheet.set_cell(start, parse_cell_text(first, StyleId::DEFAULT));
        sheet.set_cell(end, parse_cell_text(second, StyleId::DEFAULT));
        let selection = RangeRef::new(start, end);
        let copied = sheet_clipboard_item(format!("{first}\t{second}"), &sheet, &styles, selection, true).unwrap();
        let cut = sheet_clipboard_item(format!("{first}\t{second}"), &sheet, &styles, selection, false).unwrap();
        let dest = CellRef::new(4, 3);
        let next = CellRef::new(4, 4);
        paste_cells(&mut sheet, &mut styles, &copied, RangeRef::cell(dest));
        assert_eq!(sheet.cell(dest).unwrap().bar_text(), "=B3+$B3+D$2+$D$3");
        assert_eq!(sheet.cell(next).unwrap().bar_text(), "=SUM(B3:B4)");
        paste_cells(&mut sheet, &mut styles, &cut, RangeRef::cell(dest));
        assert_eq!(sheet.cell(dest).unwrap().bar_text(), first);
        assert_eq!(sheet.cell(next).unwrap().bar_text(), second);

        let edge = CellRef::new(0, 0);
        paste_cells(&mut sheet, &mut styles, &copied, RangeRef::cell(edge));
        assert_eq!(sheet.cell(CellRef::new(0, 1)).unwrap().bar_text(), "=SUM(#REF!)");
    }

    #[test]
    fn paste_grows_the_used_area_but_clips_at_xlsx_limits() {
        let mut sheet = Sheet::new("Target");
        let mut styles = StyleTable::default();
        let at = CellRef::new(0, 0);
        sheet.set_value(CellRef::new(2, 0), Value::Number(3.0));
        let clip = gpui::ClipboardItem::new_string("001\t2\r\n3\t4\r\n5\t6\r\n7\t8\r\n9\t10\r\n".into());
        let (changes, range, skipped) = paste_cells(&mut sheet, &mut styles, &clip, RangeRef::cell(at));
        assert_eq!(skipped, 0);
        assert_eq!(changes.len(), 10);
        assert_eq!(range.end, CellRef::new(4, 1));
        assert_eq!(sheet.cell(at).unwrap().value, Value::Number(1.0));
        assert_eq!(sheet.cell(range.end).unwrap().value, Value::Number(10.0));

        let edge = CellRef::new(MAX_ROWS - 1, MAX_COLS - 1);
        let (changes, range, skipped) = paste_cells(&mut sheet, &mut styles, &clip, RangeRef::cell(edge));
        assert_eq!(range, RangeRef::cell(edge));
        assert_eq!(changes.len(), 1);
        assert_eq!(skipped, 9);
    }

    #[test]
    fn history_undo_and_redo_affect_only_the_originating_sheet() {
        let mut wb = Workbook::new();
        wb.sheets.push(Arc::new(Sheet::new("Sheet2")));
        let at = CellRef::new(0, 0);
        let old = Cell::value(Value::Number(1.0));
        let new = Cell::value(Value::Number(2.0));
        let other = Cell::value(Value::Number(99.0));
        wb.sheet_mut(0).unwrap().set_cell(at, new.clone());
        wb.sheet_mut(1).unwrap().set_cell(at, other.clone());
        let edit = SheetHistoryEntry {
            sheet: 0,
            op: SheetOp::Cells(vec![(at, Some(old.clone()), Some(new.clone()))]),
        };
        let mut calc = Calc::new();
        assert!(edit.apply(&mut wb, &mut calc, false));
        assert_eq!(wb.sheet(0).unwrap().cell(at), Some(&old));
        assert_eq!(wb.sheet(1).unwrap().cell(at), Some(&other));
        assert!(edit.apply(&mut wb, &mut calc, true));
        assert_eq!(wb.sheet(0).unwrap().cell(at), Some(&new));
        assert_eq!(wb.sheet(1).unwrap().cell(at), Some(&other));
    }

    #[test]
    fn formula_results_follow_edits_paste_and_history_and_are_saved() {
        let mut wb = Workbook::new();
        wb.sheets.push(Arc::new(Sheet::new("Totals")));
        let input = CellRef::new(0, 0);
        let calculated = CellRef::new(0, 1);
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_value(input, Value::Number(2.0));
        sheet.set_cell(calculated, Cell::formula(Formula::new("A1*2")));
        wb.sheet_mut(1).unwrap().set_cell(input, Cell::formula(Formula::new("SUM(Sheet1!B1:B2)")));
        fill_missing_formulas(&mut wb);
        let mut calc = Calc::new();
        calc.rebuild(&wb);
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(4.0));

        wb.sheet_mut(0).unwrap().set_value(input, Value::Number(5.0));
        recalculate_cells(&mut calc, &mut wb, 0, [input]);
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(10.0));

        let clip = gpui::ClipboardItem::new_string("7\t=A1*3".into());
        let (changes, _, skipped) = paste_cells(
            Arc::make_mut(&mut wb.sheets[0]), &mut wb.styles, &clip, RangeRef::cell(input),
        );
        assert_eq!(skipped, 0);
        recalculate_cells(&mut calc, &mut wb, 0, changes.iter().map(|c| c.0));
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(21.0));

        let paste = SheetHistoryEntry { sheet: 0, op: SheetOp::Cells(changes) };
        assert!(paste.apply(&mut wb, &mut calc, false));
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(10.0));
        assert!(paste.apply(&mut wb, &mut calc, true));
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(21.0));

        let bytes = write_xlsx_as(&wb, XlsxKind::Workbook).unwrap();
        let (saved, _) = read_xlsx(&bytes).unwrap();
        let saved_cell = saved.sheet(1).unwrap().cell(input).unwrap();
        assert!(saved_cell.formula.is_some());
        assert_eq!(saved_cell.value, Value::Number(21.0));

        wb.sheet_mut(0).unwrap().set_cell(input, Cell::default());
        recalculate_cells(&mut calc, &mut wb, 0, [input]);
        assert_eq!(wb.sheet(1).unwrap().value(input), Value::Number(0.0));
    }

    #[test]
    fn fill_down_and_right_use_the_edge_cells_and_undo_as_one_operation() {
        let mut wb = Workbook::new();
        let mut calc = Calc::new();
        let b2 = CellRef::new(1, 1);
        let c2 = CellRef::new(1, 2);
        let b3 = CellRef::new(2, 1);
        let c3 = CellRef::new(2, 2);
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_cell(b2, parse_cell_text("=A2+$A$1", StyleId::DEFAULT));
        sheet.set_value(c2, Value::Number(7.0));
        let down = fill_cells(sheet, RangeRef::new(b2, c3), true).unwrap();
        let fill = SheetHistoryEntry { sheet: 0, op: SheetOp::Cells(down) };
        assert!(fill.apply(&mut wb, &mut calc, true));
        assert_eq!(wb.sheet(0).unwrap().cell(b3).unwrap().bar_text(), "=A3+$A$1");
        assert_eq!(wb.sheet(0).unwrap().value(c3), Value::Number(7.0));
        assert!(fill.apply(&mut wb, &mut calc, false));
        assert!(wb.sheet(0).unwrap().cell(b3).is_none());
        assert!(wb.sheet(0).unwrap().cell(c3).is_none());

        let right = fill_cells(wb.sheet(0).unwrap(), RangeRef::new(b2, c2), false).unwrap();
        assert_eq!(right[0].2.as_ref().unwrap().bar_text(), "=B2+$A$1");
    }

    #[test]
    fn cut_moves_once_and_keeps_formulas_and_totals() {
        let mut wb = Workbook::new();
        wb.sheets.push(Arc::new(Sheet::new("Other")));
        let d2 = CellRef::new(1, 3);
        let d3 = CellRef::new(2, 3);
        let d6 = CellRef::new(5, 3);
        let linked = CellRef::new(0, 0);
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_value(CellRef::new(1, 1), Value::Number(50_000.0));
        sheet.set_value(CellRef::new(1, 2), Value::Number(32_000.0));
        sheet.set_cell(d2, parse_cell_text("=B2-C2", StyleId::DEFAULT));
        for (row, profit) in [(2, 26_000.0), (3, 32_000.0), (4, 30_000.0)] {
            sheet.set_value(CellRef::new(row, 3), Value::Number(profit));
        }
        sheet.set_cell(d6, parse_cell_text("=SUM(D2:D5)", StyleId::DEFAULT));
        wb.sheet_mut(1).unwrap().set_cell(linked, parse_cell_text("=Sheet1!$D$2", StyleId::DEFAULT));
        fill_missing_formulas(&mut wb);
        let mut calc = Calc::new();
        calc.rebuild(&wb);
        assert_eq!(wb.sheet(0).unwrap().value(d6), Value::Number(106_000.0));

        let (dest, changes) = move_cells(&wb, 0, RangeRef::cell(d2), d3).unwrap();
        assert_eq!(dest, RangeRef::cell(d3));
        assert_eq!(wb.sheet(0).unwrap().value(d2), Value::Number(18_000.0));
        let cut = SheetHistoryEntry { sheet: 0, op: SheetOp::Move(changes) };
        assert!(cut.apply(&mut wb, &mut calc, true));
        let sheet = wb.sheet(0).unwrap();
        assert!(sheet.cell(d2).is_none());
        assert_eq!(sheet.cell(d3).unwrap().bar_text(), "=B2-C2");
        assert_eq!(sheet.value(d6), Value::Number(80_000.0));
        assert_eq!(wb.sheet(1).unwrap().cell(linked).unwrap().bar_text(), "=Sheet1!$D$3");
        assert!(cut.apply(&mut wb, &mut calc, false));
        assert_eq!(wb.sheet(0).unwrap().value(d6), Value::Number(106_000.0));
        assert_eq!(wb.sheet(1).unwrap().cell(linked).unwrap().bar_text(), "=Sheet1!$D$2");
        assert!(cut.apply(&mut wb, &mut calc, true));
        assert_eq!(wb.sheet(0).unwrap().value(d6), Value::Number(80_000.0));
    }

    #[test]
    fn cut_handles_overlap_and_rejects_clipping() {
        let mut wb = Workbook::new();
        let start = CellRef::new(0, 0);
        let middle = CellRef::new(0, 1);
        let end = CellRef::new(0, 2);
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_value(start, Value::Number(1.0));
        sheet.set_value(middle, Value::Number(2.0));
        let source = RangeRef::new(start, middle);
        assert!(move_cells(&wb, 0, source, CellRef::new(0, MAX_COLS - 1)).is_err());
        let (_, changes) = move_cells(&wb, 0, source, middle).unwrap();
        let cut = SheetHistoryEntry { sheet: 0, op: SheetOp::Move(changes) };
        assert!(cut.apply(&mut wb, &mut Calc::new(), true));
        let sheet = wb.sheet(0).unwrap();
        assert!(sheet.cell(start).is_none());
        assert_eq!(sheet.value(middle), Value::Number(1.0));
        assert_eq!(sheet.value(end), Value::Number(2.0));
    }

    #[test]
    fn search_hits_are_limited_to_the_requested_cell() {
        let hits = [(1, 9, 0, 1), (2, 0, 0, 1), (2, 0, 3, 4), (2, 2, 1, 2)];
        assert_eq!(cell_matches(&hits, 2, 0), [(0, 1), (3, 4)]);
        assert!(cell_matches(&hits, 2, 1).is_empty());
        assert!(cell_matches(&hits, 3, 0).is_empty());
    }

    #[test]
    fn in_flight_save_and_reload_do_not_clear_new_edits() {
        let mut revision = WorkbookRevision::default();
        let reloading = revision.current;
        assert!(revision.can_reload(reloading));

        revision.changed();
        let saving = revision.current;
        revision.changed();
        revision.mark_saved(saving);
        assert!(revision.is_dirty());
        assert!(!revision.can_reload(reloading));
        assert!(!revision.can_reload(revision.current));

        revision.mark_saved(revision.current);
        assert!(!revision.is_dirty());
        assert!(!revision.can_reload(reloading));
        assert!(revision.can_reload(revision.current));
    }

    #[test]
    fn partial_import_blocks_replacement_but_not_informational_notices() {
        let mut report = ReadReport::default();
        report.warnings.push("no styles part".into());
        report.warnings.push("macros (VBA project) were kept but not executed".into());
        assert!(!risks_data_loss(&report));
        report.warnings.push("sheet \"Totals\" could not be read: missing worksheet".into());
        assert!(risks_data_loss(&report));
    }

    #[test]
    fn xlsx_import_detects_formulas_and_explicit_breaks_on_other_sheets() {
        let mut wb = Workbook::new();
        let report = |wb: &Workbook| {
            let bytes = write_xlsx_as(wb, XlsxKind::Workbook).unwrap();
            read_xlsx(&bytes).unwrap().1
        };
        let at = CellRef::new(0, 0);
        wb.sheet_mut(0).unwrap().set_value(at, Value::Number(1.0));
        let plain = report(&wb);
        assert!(!plain.xlsx_has_formulas && !plain.xlsx_has_multiline_text);

        wb.sheets.push(Arc::new(Sheet::new("Details")));
        wb.sheet_mut(1).unwrap().set_cell(at, parse_cell_text("one\ntwo", StyleId::DEFAULT));
        let multiline = report(&wb);
        assert!(!multiline.xlsx_has_formulas && multiline.xlsx_has_multiline_text);

        wb.sheet_mut(1).unwrap().set_cell(at, Cell::formula(Formula::new("1+2")));
        assert!(report(&wb).xlsx_has_formulas);
    }

    #[test]
    fn autofit_visits_only_stored_cells_and_preserves_explicit_row_heights() {
        let mut wb = Workbook::new();
        let mut style = wb.styles.get(StyleId::DEFAULT).clone();
        style.align.wrap = true;
        let wrap = wb.styles.intern(style);
        let sheet = wb.sheet_mut(0).unwrap();
        let last_row = gridcraft_core::MAX_ROWS - 1;
        let last_col = gridcraft_core::MAX_COLS - 1;
        let text = "long text ".repeat(20);
        sheet.set_cell(CellRef::new(last_row, last_col), parse_cell_text(&text, wrap));
        sheet.set_cell(CellRef::new(last_row, 0), parse_cell_text("short", StyleId::DEFAULT));
        sheet.set_cell(CellRef::new(1, 0), parse_cell_text(&text, wrap));
        sheet.rows.entry(1).or_default().size = Some(22.0);
        sheet.set_cell(CellRef::new(2, 0), parse_cell_text("one\ntwo", StyleId::DEFAULT));

        SheetView::autofit_display_rows(&mut wb, 1.25);
        let sheet = wb.sheet(0).unwrap();
        assert_eq!(sheet.rows.len(), 3);
        assert_eq!(sheet.row_height(1), 22.0);
        assert!(sheet.row_height(2) > sheet.default_row_height);
        assert!(sheet.row_height(last_row) > sheet.row_height(2));
    }

    #[test]
    fn workbook_save_replaces_only_the_loaded_version_and_cleans_temp_up() {
        let dir = std::env::temp_dir().join(format!("zepi-sheet-save-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("book.xlsx");
        std::fs::write(&path, b"old").unwrap();
        let original = WorkbookStamp::new(crate::disk_stamp(&path).unwrap(), b"old");
        let saved = save_workbook_atomic(&path, b"new", original).unwrap();
        assert_eq!(crate::disk_stamp(&path), Some(saved.disk));
        assert_eq!(std::fs::read(&path).unwrap(), b"new");

        std::fs::write(&path, b"external edits").unwrap();
        assert!(save_workbook_atomic(&path, b"local edits", saved).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external edits");

        let copy = dir.join("copy.xlsx");
        write_workbook_copy(&copy, b"local edits").unwrap();
        assert!(write_workbook_copy(&path, b"local edits").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"external edits");
        assert_eq!(std::fs::read(&copy).unwrap(), b"local edits");

        std::fs::remove_file(&path).unwrap();
        assert!(save_workbook_atomic(&path, b"local edits", saved).is_err());
        assert!(!path.exists());
        let target = dir.join("locked");
        std::fs::create_dir(&target).unwrap();
        let invalid = WorkbookStamp::new(crate::disk_stamp(&target).unwrap(), b"");
        assert!(save_workbook_atomic(&target, b"new", invalid).is_err());
        assert!(!std::fs::read_dir(&dir).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().starts_with("~$")
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
