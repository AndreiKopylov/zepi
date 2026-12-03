use std::ops::RangeInclusive;

use gridcraft_model::LineInfo;
use ui::ContextMenu;

use super::sheet_structure::LineEdit;
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SheetAxis {
    Row,
    Column,
}

impl SheetAxis {
    pub(super) fn max(self) -> u32 {
        match self {
            Self::Row => MAX_ROWS,
            Self::Column => MAX_COLS,
        }
    }

    fn lines(self, sheet: &Sheet) -> &BTreeMap<u32, LineInfo> {
        match self {
            Self::Row => &sheet.rows,
            Self::Column => &sheet.cols,
        }
    }

    pub(super) fn position(self, sheet: &Sheet, line: u32) -> f64 {
        match self {
            Self::Row => sheet.row_top(line),
            Self::Column => sheet.col_left(line),
        }
    }

    pub(super) fn size(self, sheet: &Sheet, line: u32) -> f32 {
        match self {
            Self::Row => sheet.row_height(line),
            Self::Column => sheet.col_width(line),
        }
    }

    pub(super) fn hit(self, sheet: &Sheet, position: f64) -> Option<u32> {
        let line = match self {
            Self::Row => sheet.row_at(position),
            Self::Column => sheet.col_at(position),
        };
        let line = self.visible_from(sheet, line, 1)?;
        (position < self.position(sheet, line + 1)).then_some(line)
    }

    pub(super) fn visible_from(self, sheet: &Sheet, mut line: u32, step: i32) -> Option<u32> {
        while line < self.max() {
            if self.size(sheet, line) > 0.0 {
                return Some(line);
            }
            line = line.checked_add_signed(step)?;
        }
        None
    }

    pub(super) fn hidden_runs(self, sheet: &Sheet, first: u32, last: u32) -> Vec<RangeInclusive<u32>> {
        let lines = self.lines(sheet);
        let mut runs = Vec::<RangeInclusive<u32>>::new();
        for (&line, _) in lines.range(first.saturating_sub(1)..=last).filter(|(_, info)| info.hidden) {
            if let Some(run) = runs.last_mut().filter(|run| *run.end() + 1 == line) {
                *run = *run.start()..=line;
            } else {
                runs.push(line..=line);
            }
        }
        if let Some(run) = runs.first_mut().filter(|run| *run.start() <= first) {
            let mut start = *run.start();
            for (&line, info) in lines.range(..start).rev() {
                if !info.hidden || line + 1 != start {
                    break;
                }
                start = line;
            }
            *run = start..=*run.end();
        }
        if let Some(run) = runs.last_mut().filter(|run| *run.end() == last) {
            let mut end = *run.end();
            for (&line, info) in lines.range((end + 1)..self.max()) {
                if !info.hidden || line != end + 1 {
                    break;
                }
                end = line;
            }
            *run = *run.start()..=end;
        }
        runs
    }

    fn can_format(self, sheet: &Sheet) -> bool {
        sheet.protection.as_ref().is_none_or(|p| match self {
            Self::Row => p.format_rows,
            Self::Column => p.format_columns,
        })
    }

    fn can_unhide(self, sheet: &Sheet, line: u32, info: &LineInfo) -> bool {
        info.hidden && (self != Self::Row || !sheet.is_row_filtered(line))
    }

    fn visibility_changes(self, sheet: &Sheet, range: RangeInclusive<u32>, hidden: bool) -> Vec<u32> {
        let lines = self.lines(sheet);
        if !hidden {
            return lines.range(range)
                .filter_map(|(&line, info)| self.can_unhide(sheet, line, info).then_some(line))
                .collect();
        }
        range.filter(|&line| !lines.get(&line).is_some_and(|info| info.hidden)).collect()
    }

    pub(super) fn apply_visibility(self, sheet: &mut Sheet, changed: &[u32], hidden: bool) {
        let lines = match self {
            Self::Row => &mut sheet.rows,
            Self::Column => &mut sheet.cols,
        };
        for &line in changed {
            let info = lines.entry(line).or_default();
            info.hidden = hidden;
            if *info == LineInfo::default() {
                lines.remove(&line);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct HeaderSelection {
    pub(super) axis: SheetAxis,
    anchor: u32,
    end: u32,
}

impl HeaderSelection {
    pub(super) fn range(self) -> RangeInclusive<u32> {
        self.anchor.min(self.end)..=self.anchor.max(self.end)
    }

    pub(super) fn contains(self, axis: SheetAxis, line: u32) -> bool {
        self.axis == axis && self.range().contains(&line)
    }
}

impl SheetView {
    pub(super) fn select_header(&mut self, axis: SheetAxis, line: u32, extend: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing {
            self.commit_edit(cx);
        }
        let anchor = self.header_selection
            .filter(|s| extend && s.axis == axis)
            .map_or(line, |s| s.anchor);
        self.header_selection = Some(HeaderSelection { axis, anchor, end: line });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub(super) fn header_menu(
        &mut self,
        axis: SheetAxis,
        line: u32,
        hidden_run: Option<RangeInclusive<u32>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<ContextMenu>> {
        let on_marker = hidden_run.is_some();
        let range = if let Some(range) = hidden_run {
            range
        } else {
            if !self.header_selection.is_some_and(|s| s.contains(axis, line)) {
                self.select_header(axis, line, false, window, cx);
            }
            self.header_selection?.range()
        };
        let sheet = self.worksheet(cx)?;
        let can_format = axis.can_format(sheet);
        let can_hide = can_format && !on_marker;
        let can_show = can_format && axis.lines(sheet).range(range.clone())
            .any(|(&line, info)| axis.can_unhide(sheet, line, info));
        let can_shift = !on_marker && sheet.protection.is_none() && !self.structure_edit_pending;
        if !can_hide && !can_show && !can_shift {
            return None;
        }
        if self.editing {
            self.commit_edit(cx);
        }
        self.refocus_root = false;
        window.focus(&self.focus_handle, cx);
        let view = cx.entity().downgrade();
        let sheet_index = self.sheet;
        Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
            if can_shift {
                let (insert_label, delete_label) = match axis {
                    SheetAxis::Row => ("Insert Rows Above", "Delete Rows"),
                    SheetAxis::Column => ("Insert Columns to the Left", "Delete Columns"),
                };
                for (insert, label) in [(true, insert_label), (false, delete_label)] {
                    let view = view.clone();
                    let range = range.clone();
                    menu = menu.entry(label, None, move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.sheet == sheet_index {
                                this.change_structure(axis, range.clone(), insert, window, cx);
                            }
                        });
                    });
                }
                if can_hide || can_show {
                    menu = menu.separator();
                }
            }
            for (hidden, enabled, label) in [(true, can_hide, "Hide"), (false, can_show, "Unhide")] {
                if enabled {
                    let view = view.clone();
                    let range = range.clone();
                    menu = menu.entry(label, None, move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.sheet == sheet_index {
                                this.change_visibility(axis, range.clone(), hidden, cx);
                            }
                        });
                    });
                }
            }
            menu
        }))
    }

    fn change_structure(&mut self, axis: SheetAxis, range: RangeInclusive<u32>, insert: bool, window: &Window, cx: &mut Context<Self>) {
        if self.structure_edit_pending || self.editing || self.resize.is_some() {
            return;
        }
        let ws = window.root::<Workspace>().flatten();
        let item = self.item.read(cx);
        if risks_data_loss(&item.import_report) {
            self.show_toast(ws, cx, "The workbook was only partially imported. Its rows and columns cannot be shifted safely.".into());
            return;
        }
        let Some(wb) = item.wb.clone() else { return };
        let revision = item.revision.current;
        let stamp = item.loaded_stamp;
        let sheet = self.sheet;
        self.structure_edit_pending = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let start = *range.start();
            let end = if insert { *range.end() } else { start };
            let result = cx.background_executor().spawn(async move {
                LineEdit::new(axis, range, insert)?.prepare(&wb, sheet)
            }).await;
            let _ = this.update(cx, |this, cx| {
                this.structure_edit_pending = false;
                let item = this.item.read(cx);
                if this.sheet != sheet || this.editing || this.resize.is_some()
                    || item.revision.current != revision || item.loaded_stamp != stamp
                {
                    this.show_toast(ws, cx, "The worksheet changed. Nothing was shifted; try again.".into());
                } else {
                    match result {
                        Ok(op) => {
                            this.apply_new_op(op, cx);
                            if !this.search_open {
                                this.header_selection = Some(HeaderSelection { axis, anchor: start, end });
                            }
                        }
                        Err(error) => this.show_toast(ws, cx, format!("Nothing was shifted. {error}")),
                    }
                }
                cx.notify();
            });
        }).detach();
    }

    fn change_visibility(&mut self, axis: SheetAxis, range: RangeInclusive<u32>, hidden: bool, cx: &mut Context<Self>) {
        let Some(sheet) = self.worksheet(cx) else { return };
        if !axis.can_format(sheet) {
            return;
        }
        let lines = axis.visibility_changes(sheet, range, hidden);
        if !lines.is_empty() {
            self.apply_new_op(SheetOp::Visibility { axis, lines, hidden }, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_runs_include_clipped_and_leading_groups() {
        let mut sheet = Sheet::new("Sheet1");
        SheetAxis::Column.apply_visibility(&mut sheet, &[0, 1, 3, 4, 5], true);
        assert_eq!(SheetAxis::Column.hit(&sheet, 0.0), Some(2));
        assert_eq!(SheetAxis::Column.hit(&sheet, sheet.col_left(MAX_COLS)), None);
        assert_eq!(SheetAxis::Column.hidden_runs(&sheet, 2, 4), vec![0..=1, 3..=5]);
        assert_eq!(SheetAxis::Column.hidden_runs(&sheet, 6, 8), vec![3..=5]);
        assert_eq!(SheetAxis::Column.visible_from(&sheet, 5, -1), Some(2));
    }

    #[test]
    fn hiding_and_restoring_a_row_recalculate_subtotal() {
        let mut wb = Workbook::new();
        let sheet = wb.sheet_mut(0).unwrap();
        let total = CellRef::new(0, 1);
        sheet.set_value(CellRef::new(0, 0), Value::Number(2.0));
        sheet.set_value(CellRef::new(1, 0), Value::Number(3.0));
        sheet.set_cell(total, Cell::formula(Formula::new("SUBTOTAL(109,A1:A2)")));
        let entry = SheetHistoryEntry { sheet: 0, op: SheetOp::Visibility { axis: SheetAxis::Row, lines: vec![1], hidden: true } };
        let mut calc = Calc::new();
        calc.rebuild(&wb);
        assert!(entry.apply(&mut wb, &mut calc, true));
        assert_eq!(wb.sheet(0).unwrap().value(total), Value::Number(2.0));
        assert!(entry.apply(&mut wb, &mut calc, false));
        assert_eq!(wb.sheet(0).unwrap().value(total), Value::Number(5.0));
    }

    #[test]
    fn visibility_undo_and_xlsx_round_trip_keep_sizes_and_cells() {
        let mut wb = Workbook::new();
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.cols.insert(2, LineInfo { size: Some(123.0), custom: true, ..LineInfo::default() });
        sheet.rows.insert(3, LineInfo { size: Some(48.0), custom: true, ..LineInfo::default() });
        sheet.set_value(CellRef::new(3, 2), Value::Number(42.0));
        let mut calc = Calc::new();
        for (axis, line) in [(SheetAxis::Column, 2), (SheetAxis::Row, 3)] {
            let entry = SheetHistoryEntry { sheet: 0, op: SheetOp::Visibility { axis, lines: vec![line], hidden: true } };
            let before = axis.size(wb.sheet(0).unwrap(), line);
            assert!(entry.apply(&mut wb, &mut calc, true));
            assert_eq!(axis.size(wb.sheet(0).unwrap(), line), 0.0);
            assert!(entry.apply(&mut wb, &mut calc, false));
            assert_eq!(axis.size(wb.sheet(0).unwrap(), line), before);
            assert!(entry.apply(&mut wb, &mut calc, true));
        }
        let (mut reloaded, _) = read_xlsx(&gridcraft_xlsx::write_xlsx(&wb).unwrap()).unwrap();
        let sheet = reloaded.sheet_mut(0).unwrap();
        assert!(sheet.is_col_hidden(2) && sheet.is_row_hidden(3));
        assert_eq!(sheet.cell(CellRef::new(3, 2)).unwrap().value, Value::Number(42.0));
        SheetAxis::Column.apply_visibility(sheet, &[2], false);
        SheetAxis::Row.apply_visibility(sheet, &[3], false);
        assert!((sheet.col_width(2) - 123.0).abs() < 1.0);
        assert_eq!(sheet.row_height(3), 48.0);
    }
}
