use std::ops::RangeInclusive;

use gridcraft_core::CellError;
use gridcraft_formula::adjust::{Axis, Edit, adjust};
use gridcraft_formula::{Expr, SheetSel};
use gridcraft_model::{CalcMode, DefinedName, LineInfo, Preserved};

use super::*;

#[derive(Clone, Copy)]
pub(super) struct LineEdit {
    axis: SheetAxis,
    at: u32,
    end: u32,
    insert: bool,
}

pub(super) struct SheetVersion {
    sheets: Vec<Arc<Sheet>>,
    names: Vec<DefinedName>,
}

impl SheetVersion {
    fn capture(wb: &Workbook) -> Self {
        Self {
            sheets: wb.sheets.clone(),
            names: wb.names.clone(),
        }
    }

    pub(super) fn restore(&self, wb: &mut Workbook, calc: &mut Calc) {
        wb.sheets.clone_from(&self.sheets);
        wb.names.clone_from(&self.names);
        calc.rebuild(wb);
    }
}

impl LineEdit {
    pub(super) fn new(axis: SheetAxis, range: RangeInclusive<u32>, insert: bool) -> anyhow::Result<Self> {
        let at = *range.start();
        let end = *range.end();
        anyhow::ensure!(
            at <= end && end < axis.max(),
            "The selected lines are outside the sheet."
        );
        anyhow::ensure!(at != 0 || end + 1 < axis.max(), "Select less than the entire sheet.");
        Ok(Self { axis, at, end, insert })
    }

    fn count(self) -> u32 {
        self.end - self.at + 1
    }

    fn index(self, cell: CellRef) -> u32 {
        match self.axis {
            SheetAxis::Row => cell.row,
            SheetAxis::Column => cell.col,
        }
    }

    fn at_index(self, cell: CellRef, index: u32) -> CellRef {
        match self.axis {
            SheetAxis::Row => CellRef::new(index, cell.col),
            SheetAxis::Column => CellRef::new(cell.row, index),
        }
    }

    fn shift_index(self, index: u32) -> Option<u32> {
        if index < self.at {
            Some(index)
        } else if self.insert {
            Some(index + self.count())
        } else if index > self.end {
            Some(index - self.count())
        } else {
            None
        }
    }

    fn shift_cell(self, cell: CellRef) -> Option<CellRef> {
        self.shift_index(self.index(cell))
            .map(|index| self.at_index(cell, index))
    }

    fn span(self, first: u32, last: u32) -> Option<(u32, u32)> {
        if !self.insert && first >= self.at && last <= self.end {
            return None;
        }
        let first = self.shift_index(first).unwrap_or(self.at);
        let last = self
            .shift_index(last)
            .unwrap_or(self.at.saturating_sub(1))
            .min(self.axis.max() - 1);
        (first <= last).then_some((first, last))
    }

    fn range(self, range: RangeRef) -> Option<RangeRef> {
        let (first, last) = self.span(self.index(range.start), self.index(range.end))?;
        Some(RangeRef::new(
            self.at_index(range.start, first),
            self.at_index(range.end, last),
        ))
    }

    fn formula_edit(self) -> Edit {
        let axis = match self.axis {
            SheetAxis::Row => Axis::Rows,
            SheetAxis::Column => Axis::Cols,
        };
        if self.insert {
            Edit::Insert {
                axis,
                at: self.at,
                count: self.count(),
            }
        } else {
            Edit::Delete {
                axis,
                at: self.at,
                count: self.count(),
            }
        }
    }

    pub(super) fn prepare(self, wb: &Workbook, sheet_index: usize) -> anyhow::Result<SheetOp> {
        let target = wb
            .sheet(sheet_index)
            .ok_or_else(|| anyhow::anyhow!("The worksheet is no longer available."))?;
        validate_book(wb, target)?;
        let mut next = wb.clone();
        self.shift_sheet(next.sheet_mut(sheet_index).unwrap())?;
        let edit = self.formula_edit();
        for name in &mut next.names {
            let host = name
                .scope
                .and_then(|index| wb.sheet(index))
                .map_or("", |s| s.name.as_str());
            let expr = gridcraft_formula::parse_name(&name.formula)
                .map_err(|_| anyhow::anyhow!("Cannot adjust the defined name {}.", name.name))?;
            validate_refs(&expr, name.scope.is_none())?;
            let before = gridcraft_formula::print(&expr);
            let after = gridcraft_formula::print(&adjust(expr, host, &target.name, &edit));
            if before != after {
                name.formula = after;
            }
        }
        let names_changed = next.names != wb.names;
        let mut recalc = Vec::new();
        for (index, host) in wb.sheets.iter().enumerate() {
            for (at, cell) in host.cells.iter() {
                let Some(formula) = &cell.formula else { continue };
                let dest = if index == sheet_index {
                    self.shift_cell(at)
                } else {
                    Some(at)
                };
                let Some(dest) = dest else { continue };
                let expr = formula
                    .expr_arc()
                    .ok_or_else(|| anyhow::anyhow!("Cannot adjust the formula in {}!{}.", host.name, at))?;
                validate_refs(&expr, false)?;
                let adjusted = adjust(expr.as_ref().clone(), &host.name, &target.name, &edit);
                let formula_text = gridcraft_formula::print(&adjusted);
                let changed = formula_text != formula.text;
                if changed {
                    let mut cell = cell.clone();
                    cell.formula = Some(Arc::new(Formula {
                        text: formula_text,
                        expr: Some(Arc::new(adjusted)),
                        ..formula.as_ref().clone()
                    }));
                    next.sheet_mut(index).unwrap().cells.set(dest, cell);
                }
                let mut affected = changed || dest != at;
                expr.walk(&mut |node| match node {
                    Expr::Ref(r)
                        if match &r.sheet {
                            SheetSel::Current => index == sheet_index,
                            SheetSel::Named(name) => name.eq_ignore_ascii_case(&target.name),
                            _ => false,
                        } =>
                    {
                        affected |= self.index(r.range().end) >= self.at
                    }
                    Expr::Name(_) => affected |= names_changed,
                    Expr::Call(name, _) => affected |= matches!(name.as_str(), "INDIRECT" | "OFFSET"),
                    _ => {}
                });
                if affected {
                    recalc.push((index, dest));
                }
            }
        }
        if next.calc.mode != CalcMode::Manual && !recalc.is_empty() {
            let before_calc = next.sheets.clone();
            let mut calc = Calc::new();
            calc.rebuild(&next);
            calc.cells_changed(&mut next, &recalc);
            for (index, original) in before_calc.iter().enumerate() {
                let result = &next.sheets[index];
                if Arc::ptr_eq(original, result) {
                    continue;
                }
                for (at, cell) in result
                    .cells
                    .iter()
                    .filter(|(_, c)| c.formula.is_some() && c.value == Value::Error(CellError::Name))
                {
                    anyhow::ensure!(
                        original
                            .cell(at)
                            .is_none_or(|old| old.value.is_empty() || old.value == cell.value),
                        "Cannot recalculate the formula in {}!{} without losing its saved result.",
                        result.name,
                        at,
                    );
                }
            }
        }
        Ok(SheetOp::Structure {
            before: Box::new(SheetVersion::capture(wb)),
            after: Box::new(SheetVersion::capture(&next)),
        })
    }

    fn shift_sheet(self, sheet: &mut Sheet) -> anyhow::Result<()> {
        let lines = if self.axis == SheetAxis::Row {
            &mut sheet.rows
        } else {
            &mut sheet.cols
        };
        let entire_lines = |first, last| match self.axis {
            SheetAxis::Row => RangeRef::rows(first, last),
            SheetAxis::Column => RangeRef::cols(first, last),
        };
        let mut styles = Vec::new();
        if self.insert {
            let limit = self.axis.max() - self.count();
            let edge = lines.range(limit..);
            // A uniform run reaching the edge keeps the same formatting when clipped.
            let can_shift_lines = edge.clone().next().is_none()
                || lines.get(&(limit - 1)).is_some_and(|kept| {
                    edge.map(|(&i, info)| (i, info))
                        .eq((limit..self.axis.max()).map(|i| (i, kept)))
                });
            anyhow::ensure!(
                sheet
                    .cells
                    .iter_range(entire_lines(limit, self.axis.max() - 1))
                    .next()
                    .is_none()
                    && can_shift_lines
                    && !sheet.merges.iter().any(|r| self.index(r.end) >= limit)
                    && !sheet
                        .cell_pictures
                        .keys()
                        .chain(sheet.comments.keys())
                        .chain(sheet.hyperlinks.keys())
                        .any(|&c| self.index(c) >= limit),
                "Insertion would push content or formatting past the edge of the sheet.",
            );
            styles.extend(
                sheet
                    .cells
                    .iter_range(entire_lines(self.at, self.end))
                    .filter_map(|(at, cell)| (cell.style != StyleId::DEFAULT).then_some((at, cell.style))),
            );
        } else {
            sheet.cells.take_range(entire_lines(self.at, self.end));
        }
        let (start, delta) = if self.insert {
            (self.at, i64::from(self.count()))
        } else {
            (self.end + 1, -i64::from(self.count()))
        };
        match self.axis {
            SheetAxis::Row => sheet.cells.shift_rows(start, delta),
            SheetAxis::Column => sheet.cells.shift_cols(start, delta),
        }
        for (at, style) in styles {
            sheet.cells.set(
                at,
                Cell {
                    style,
                    ..Cell::default()
                },
            );
        }
        let old_lines = std::mem::take(lines);
        if self.insert {
            lines.extend(old_lines.range(self.at..=self.end).filter_map(|(&i, info)| {
                let format = LineInfo {
                    size: info.size,
                    custom: self.axis == SheetAxis::Row && info.size.is_some(),
                    style: info.style,
                    ..LineInfo::default()
                };
                (format != LineInfo::default()).then_some((i, format))
            }));
        }
        lines.extend(old_lines.into_iter().filter_map(|(i, v)| {
            let i = self.shift_index(i)?;
            (i < self.axis.max()).then_some((i, v))
        }));
        shift_keys(self, &mut sheet.cell_pictures);
        shift_keys(self, &mut sheet.comments);
        shift_keys(self, &mut sheet.hyperlinks);
        sheet.merges = sheet
            .merges
            .iter()
            .filter_map(|&r| self.range(r))
            .filter(|r| !r.is_single())
            .collect();
        sheet.print.print_area = sheet.print.print_area.and_then(|r| self.range(r));
        let (titles, breaks) = match self.axis {
            SheetAxis::Row => (&mut sheet.print.title_rows, &mut sheet.print.row_breaks),
            SheetAxis::Column => (&mut sheet.print.title_cols, &mut sheet.print.col_breaks),
        };
        *titles = titles.and_then(|(first, last)| self.span(first, last));
        *breaks = breaks
            .iter()
            .filter_map(|&line| self.shift_index(line))
            .filter(|&i| i < self.axis.max())
            .collect();
        if let Some(filter) = sheet.autofilter.as_mut() {
            if let Some(range) = self.range(filter.range) {
                filter.range = range;
            } else {
                sheet.autofilter = None;
            }
        }
        let move_view = |at| {
            self.at_index(
                at,
                self.shift_index(self.index(at))
                    .unwrap_or(self.at)
                    .min(self.axis.max() - 1),
            )
        };
        sheet.view_active = move_view(sheet.view_active);
        sheet.view_top_left = move_view(sheet.view_top_left);
        sheet.freeze = sheet.freeze.and_then(|(row, col)| {
            let i = self.index(CellRef::new(row, col));
            let i = if i <= self.at {
                i
            } else {
                self.shift_index(i).unwrap_or(self.at).min(self.axis.max() - 1)
            };
            let end = self.at_index(CellRef::new(row, col), i);
            (end.row != 0 || end.col != 0).then_some((end.row, end.col))
        });
        Ok(())
    }
}

fn shift_keys<T>(edit: LineEdit, entries: &mut BTreeMap<CellRef, T>) {
    *entries = std::mem::take(entries)
        .into_iter()
        .filter_map(|(c, v)| Some((edit.shift_cell(c)?, v)))
        .collect();
}

fn validate_refs(expr: &Expr, global_name: bool) -> anyhow::Result<()> {
    anyhow::ensure!(
        !expr
            .references()
            .iter()
            .any(|r| matches!(r.sheet, SheetSel::Span(..)) || global_name && r.sheet == SheetSel::Current),
        "This workbook uses 3-D references or workbook-level names with unqualified cell references."
    );
    Ok(())
}

fn validate_book(wb: &Workbook, target: &Sheet) -> anyhow::Result<()> {
    anyhow::ensure!(target.protection.is_none(), "The worksheet is protected.");
    let only_metadata = |kept: &Preserved, slots: &[&str], rel_types: &[&str]| {
        kept.sheets.is_empty()
            && kept.vml.is_none()
            && kept.elements.iter().all(|e| slots.contains(&e.slot.as_str()))
            && kept
                .rels
                .iter()
                .chain(&kept.package_rels)
                .all(|r| rel_types.contains(&r.rel_type.rsplit('/').next().unwrap_or("")))
    };
    anyhow::ensure!(
        wb.vba_project.is_none()
            && wb.macros.is_empty()
            && wb.macros_read.is_empty()
            && wb.macros_unread.is_empty()
            && wb.preserved.as_deref().is_none_or(|p| only_metadata(
                p,
                &["fileVersion", "ext"],
                &["custom-properties"]
            )),
        "This workbook has macros, external links, or embedded objects that cannot be shifted safely."
    );
    // shortcut: skip features with their own cell references until their structural edits are supported.
    for sheet in &wb.sheets {
        anyhow::ensure!(
            sheet.tables.is_empty()
                && sheet.cond_formats.is_empty()
                && sheet.validations.is_empty()
                && sheet.charts.is_empty()
                && sheet.images.is_empty()
                && sheet.shapes.is_empty()
                && sheet.sparklines.is_empty()
                && sheet.pivots.is_empty()
                && sheet.slicers.is_empty()
                && sheet.edit_ranges.is_empty()
                && sheet.spill_ranges.is_empty()
                && sheet.spill.is_empty()
                && !sheet
                    .cells
                    .iter()
                    .any(|(_, c)| c.formula.as_ref().is_some_and(|f| f.array.is_some() || f.dynamic))
                && !sheet.hyperlinks.values().any(|h| !h.external)
                && sheet
                    .preserved
                    .as_deref()
                    .is_none_or(|p| only_metadata(p, &["pageSetup"], &["printerSettings"])),
            "Sheet {} has tables, rules, arrays, internal links, or drawing objects that cannot be shifted safely.",
            sheet.name
        );
    }
    anyhow::ensure!(
        target.autofilter.as_ref().is_none_or(|f| f.criteria.is_empty()),
        "Clear the active filter before inserting or deleting lines."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use gridcraft_model::style::{BorderLine, Borders, Style};

    use super::*;

    fn at(row: u32, col: u32) -> CellRef {
        CellRef::new(row, col)
    }

    #[test]
    fn inserting_columns_shifts_widths_merges_names_and_cross_sheet_references() {
        let mut wb = Workbook::new();
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_value(at(0, 2), Value::Number(10.0));
        sheet.cols.insert(
            1,
            LineInfo {
                size: Some(90.0),
                ..LineInfo::default()
            },
        );
        sheet.cols.insert(
            2,
            LineInfo {
                size: Some(120.0),
                hidden: true,
                ..LineInfo::default()
            },
        );
        sheet.merges.push(RangeRef::new(at(2, 0), at(2, 2)));
        wb.names.push(DefinedName {
            name: "Input".into(),
            scope: None,
            formula: "Sheet1!$C$1".into(),
            comment: String::new(),
            hidden: false,
        });
        let mut other = Sheet::new("Summary");
        other.set_cell(at(0, 0), Cell::formula(Formula::new("Sheet1!$C$1+Input")));
        wb.sheets.push(Arc::new(other));
        let op = LineEdit::new(SheetAxis::Column, 1..=2, true)
            .unwrap()
            .prepare(&wb, 0)
            .unwrap();
        let entry = SheetHistoryEntry { sheet: 0, op };
        let mut calc = Calc::new();
        assert!(entry.apply(&mut wb, &mut calc, true));
        assert!(wb.sheet(0).unwrap().cell(at(0, 2)).is_none());
        assert_eq!(wb.sheet(0).unwrap().value(at(0, 4)), Value::Number(10.0));
        assert_eq!(wb.sheet(0).unwrap().col_width(1), 90.0);
        assert_eq!(wb.sheet(0).unwrap().col_width(2), 120.0);
        assert_eq!(wb.sheet(0).unwrap().cols.get(&4).unwrap().size, Some(120.0));
        assert!(wb.sheet(0).unwrap().is_col_hidden(4));
        assert_eq!(wb.sheet(0).unwrap().merges[0].a1(), "A3:E3");
        assert_eq!(wb.names[0].formula, "Sheet1!$E$1");
        assert_eq!(
            wb.sheet(1).unwrap().cell(at(0, 0)).unwrap().bar_text(),
            "=Sheet1!$E$1+Input"
        );
        assert_eq!(wb.sheet(1).unwrap().value(at(0, 0)), Value::Number(20.0));
        assert!(entry.apply(&mut wb, &mut calc, false));
        assert_eq!(wb.sheet(0).unwrap().value(at(0, 2)), Value::Number(10.0));
        assert_eq!(wb.names[0].formula, "Sheet1!$C$1");
        assert!(entry.apply(&mut wb, &mut calc, true));
        let (reopened, _) = read_xlsx(&gridcraft_xlsx::write_xlsx(&wb).unwrap()).unwrap();
        assert_eq!(reopened.sheet(0).unwrap().value(at(0, 4)), Value::Number(10.0));
        let sheet = reopened.sheet(0).unwrap();
        assert_eq!(sheet.cols[&1].size, sheet.cols[&3].size);
        assert_eq!(sheet.cols[&2].size, sheet.cols[&4].size);
        assert!(!sheet.is_col_hidden(2));
        assert!(sheet.is_col_hidden(4));
    }

    #[test]
    fn inserted_rows_inherit_heights_and_borders_after_reopening() {
        let mut wb = Workbook::new();
        let border = BorderLine::thin();
        let style = wb.styles.intern(Style {
            borders: Borders {
                bottom: border,
                right: border,
                ..Borders::default()
            },
            ..Style::default()
        });
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.rows.insert(
            4,
            LineInfo {
                size: Some(240.0),
                ..LineInfo::default()
            },
        );
        sheet.rows.insert(
            5,
            LineInfo {
                size: Some(60.0),
                hidden: true,
                ..LineInfo::default()
            },
        );
        sheet.set_cell(
            at(4, 0),
            Cell {
                style,
                ..Cell::value(Value::Number(1.0))
            },
        );
        let op = LineEdit::new(SheetAxis::Row, 4..=5, true)
            .unwrap()
            .prepare(&wb, 0)
            .unwrap();
        assert!(SheetHistoryEntry { sheet: 0, op }.apply(&mut wb, &mut Calc::new(), true));
        let (reopened, _) = read_xlsx(&gridcraft_xlsx::write_xlsx(&wb).unwrap()).unwrap();
        let sheet = reopened.sheet(0).unwrap();
        assert_eq!(sheet.row_height(4), 240.0);
        assert_eq!(sheet.row_height(5), 60.0);
        assert!(sheet.rows[&4].custom && sheet.rows[&5].custom);
        assert!(sheet.is_row_hidden(7));
        let inserted = sheet.cell(at(4, 0)).unwrap();
        assert!(inserted.value.is_empty() && inserted.formula.is_none());
        assert_eq!(reopened.styles.get(inserted.style).borders.bottom, border);
        assert_eq!(reopened.styles.get(inserted.style).borders.right, border);
        assert_eq!(sheet.value(at(6, 0)), Value::Number(1.0));
    }

    #[test]
    fn deleting_rows_references_deleted_cells_and_keeps_surviving_values() {
        let mut wb = Workbook::new();
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.set_value(at(0, 0), Value::Number(1.0));
        sheet.set_value(at(1, 0), Value::Number(2.0));
        sheet.set_value(at(2, 0), Value::Number(3.0));
        sheet.set_cell(at(3, 0), Cell::formula(Formula::new("SUM(A1:A3)")));
        sheet.set_cell(at(3, 1), Cell::formula(Formula::new("A2")));
        let op = LineEdit::new(SheetAxis::Row, 1..=1, false)
            .unwrap()
            .prepare(&wb, 0)
            .unwrap();
        assert!(SheetHistoryEntry { sheet: 0, op }.apply(&mut wb, &mut Calc::new(), true));
        let sheet = wb.sheet(0).unwrap();
        assert_eq!(sheet.value(at(1, 0)), Value::Number(3.0));
        assert_eq!(sheet.cell(at(2, 0)).unwrap().bar_text(), "=SUM(A1:A2)");
        assert_eq!(sheet.value(at(2, 0)), Value::Number(4.0));
        assert_eq!(sheet.value(at(2, 1)), Value::Error(CellError::Ref));
    }

    #[test]
    fn deleting_merge_anchor_removes_its_value_and_shrinks_the_merge() {
        let mut wb = Workbook::new();
        let sheet = wb.sheet_mut(0).unwrap();
        let wide_merge = RangeRef::new(at(16, 2), at(16, 4));
        sheet.merges.extend([RangeRef::new(at(15, 2), at(15, 3)), wide_merge]);
        sheet.set_value(at(15, 2), Value::Number(1.0));
        sheet.set_value(at(16, 2), Value::Number(2.0));
        sheet.set_cell(at(15, 4), Cell::formula(Formula::new("C16")));
        let op = LineEdit::new(SheetAxis::Column, 2..=2, false)
            .unwrap()
            .prepare(&wb, 0)
            .unwrap();
        let entry = SheetHistoryEntry { sheet: 0, op };
        let mut calc = Calc::new();
        assert!(entry.apply(&mut wb, &mut calc, true));
        let sheet = wb.sheet(0).unwrap();
        assert_eq!(sheet.merges, vec![RangeRef::new(at(16, 2), at(16, 3))]);
        assert!(sheet.value(at(15, 2)).is_empty());
        assert!(sheet.value(at(16, 2)).is_empty());
        assert_eq!(sheet.value(at(15, 3)), Value::Error(CellError::Ref));
        assert!(entry.apply(&mut wb, &mut calc, false));
        let sheet = wb.sheet(0).unwrap();
        assert_eq!(sheet.merges[1], wide_merge);
        assert_eq!(sheet.value(at(16, 2)), Value::Number(2.0));
    }

    #[test]
    fn insertion_only_clips_uniform_line_formatting_at_the_edge() {
        let mut wb = Workbook::new();
        let style = wb.styles.intern(Style {
            borders: Borders {
                right: BorderLine::thin(),
                ..Borders::default()
            },
            ..Style::default()
        });
        let line = LineInfo {
            style: Some(style),
            ..LineInfo::default()
        };
        let sheet = wb.sheet_mut(0).unwrap();
        sheet.cols.insert(2, line);
        sheet.cols.extend((MAX_COLS - 3..MAX_COLS).map(|i| (i, line)));
        let edit = LineEdit::new(SheetAxis::Column, 2..=2, true).unwrap();
        let op = edit.prepare(&wb, 0).unwrap();
        assert!(SheetHistoryEntry { sheet: 0, op }.apply(&mut wb, &mut Calc::new(), true));
        let sheet = wb.sheet_mut(0).unwrap();
        assert_eq!(sheet.cols[&2], line);
        assert_eq!(sheet.cols[&3], line);
        assert_eq!(sheet.cols.last_key_value(), Some((&(MAX_COLS - 1), &line)));
        sheet.cols.get_mut(&(MAX_COLS - 1)).unwrap().size = Some(120.0);
        assert!(edit.prepare(&wb, 0).is_err());
    }

    #[test]
    fn refusing_a_shift_preserves_edge_cells() {
        let mut wb = Workbook::new();
        wb.sheet_mut(0)
            .unwrap()
            .set_value(at(0, MAX_COLS - 1), Value::Number(1.0));
        let before = wb.clone();
        assert!(
            LineEdit::new(SheetAxis::Column, 1..=1, true)
                .unwrap()
                .prepare(&wb, 0)
                .is_err()
        );
        assert_eq!(wb, before);
    }
}
