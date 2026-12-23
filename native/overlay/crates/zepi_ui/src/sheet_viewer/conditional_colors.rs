use gridcraft_core::{CellRef, Value};
use gridcraft_model::sheet::Sheet;
use gridcraft_model::style::{Color, PatternType};
use gridcraft_model::{CfOperator, CfRule, CondFormat};

#[derive(Default)]
pub(super) struct Colors {
    pub fill: Option<Color>,
    pub font: Option<Color>,
}

struct Rule {
    index: usize,
    op: CfOperator,
    a: f64,
    b: Option<f64>,
    colors: Colors,
}

#[derive(Default)]
pub(super) struct ConditionalColors {
    key: Option<(usize, u64, Option<super::WorkbookStamp>)>,
    rules: Vec<Rule>,
}

impl ConditionalColors {
    pub fn prepare(&mut self, sheet: &Sheet, index: usize, revision: u64, stamp: Option<super::WorkbookStamp>) {
        let key = (index, revision, stamp);
        if self.key != Some(key) {
            self.rules = Self::compile(sheet);
            self.key = Some(key);
        }
    }

    fn compile(sheet: &Sheet) -> Vec<Rule> {
        let mut rules = Vec::new();
        for (index, format) in sheet.cond_formats.iter().enumerate() {
            let (op, a, b, style) = match &format.rule {
                CfRule::CellIs { op, a, b, style } => {
                    let Ok(a) = a.parse() else { continue };
                    (*op, a, b.as_ref().and_then(|s| s.parse().ok()), style)
                }
                CfRule::Top10 { bottom, percent, rank, style } => {
                    let Some(cutoff) = rank_cutoff(sheet, format, *bottom, *percent, *rank) else { continue };
                    let op = if *bottom { CfOperator::LessOrEqual } else { CfOperator::GreaterOrEqual };
                    (op, cutoff, None, style)
                }
                _ => continue,
            };
            let colors = Colors {
                fill: (style.fill.pattern == PatternType::Solid).then_some(style.fill.fg),
                font: (style.font.color != Color::Auto).then_some(style.font.color),
            };
            rules.push(Rule { index, op, a, b, colors });
        }
        rules.sort_by_key(|rule| sheet.cond_formats[rule.index].priority);
        rules
    }

    pub fn at(&self, sheet: &Sheet, at: CellRef) -> Colors {
        let mut colors = Colors::default();
        if self.rules.is_empty() {
            return colors;
        }
        let Some(&Value::Number(n)) = sheet.value_ref(at) else { return colors };
        for rule in &self.rules {
            let format = &sheet.cond_formats[rule.index];
            if !format.ranges.iter().any(|r| r.contains(at)) {
                continue;
            }
            let matches = match rule.op {
                CfOperator::Greater => n > rule.a,
                CfOperator::GreaterOrEqual => n >= rule.a,
                CfOperator::Less => n < rule.a,
                CfOperator::LessOrEqual => n <= rule.a,
                CfOperator::Equal => n == rule.a,
                CfOperator::NotEqual => n != rule.a,
                CfOperator::Between => rule.b.is_some_and(|b| (rule.a..=b).contains(&n)),
                CfOperator::NotBetween => rule.b.is_some_and(|b| !(rule.a..=b).contains(&n)),
            };
            if matches {
                colors.fill = colors.fill.or(rule.colors.fill);
                colors.font = colors.font.or(rule.colors.font);
                if format.stop_if_true || (colors.fill.is_some() && colors.font.is_some()) {
                    break;
                }
            }
        }
        colors
    }
}

fn rank_cutoff(sheet: &Sheet, format: &CondFormat, bottom: bool, percent: bool, rank: u32) -> Option<f64> {
    let mut values = Vec::new();
    for (i, range) in format.ranges.iter().enumerate() {
        for (at, cell) in sheet.cells.iter_range(*range) {
            if let Value::Number(n) = cell.value
                && !format.ranges[..i].iter().any(|r| r.contains(at))
            {
                values.push(n);
            }
        }
    }
    for (&at, value) in &sheet.spill {
        if let Value::Number(n) = value
            && format.ranges.iter().any(|r| r.contains(at))
            && sheet.cells.get(at).is_none_or(|cell| cell.value.is_empty() && cell.formula.is_none())
        {
            values.push(*n);
        }
    }
    let len = values.len();
    if len == 0 || rank == 0 {
        return None;
    }
    let count = if percent { (len * rank.min(100) as usize).div_ceil(100) } else { (rank as usize).min(len) };
    let index = if bottom { count - 1 } else { len - count };
    Some(*values.select_nth_unstable_by(index, f64::total_cmp).1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gridcraft_core::RangeRef;
    use gridcraft_model::style::{Fill, Style};

    #[test]
    fn threshold_overrides_top_rank_and_tracks_edits() {
        let mut sheet = Sheet::new("Report");
        let first = CellRef::new(1, 5);
        let second = CellRef::new(2, 5);
        let ranges = vec![RangeRef::new(first, second)];
        let mut green = Style::default();
        green.fill = Fill::solid(Color::Rgb(0xc6efce));
        green.font.color = Color::Rgb(0x006100);
        let mut red = Style::default();
        red.fill = Fill::solid(Color::Rgb(0xffc7ce));
        sheet.cond_formats.push(CondFormat {
            ranges: ranges.clone(), priority: 2, stop_if_true: false,
            rule: CfRule::Top10 { bottom: false, percent: false, rank: 1, style: Box::new(red) },
        });
        sheet.cond_formats.push(CondFormat {
            ranges, priority: 1, stop_if_true: false,
            rule: CfRule::CellIs { op: CfOperator::Greater, a: "70".into(), b: None, style: Box::new(green) },
        });
        sheet.set_value(first, Value::Number(71.0));
        sheet.set_value(second, Value::Number(70.0));
        let mut rules = ConditionalColors::default();
        rules.prepare(&sheet, 0, 0, None);
        assert_eq!(rules.at(&sheet, first).fill, Some(Color::Rgb(0xc6efce)));
        assert_eq!(rules.at(&sheet, first).font, Some(Color::Rgb(0x006100)));
        assert_eq!(rules.at(&sheet, second).fill, None);
        sheet.set_value(first, Value::Number(70.0));
        rules.prepare(&sheet, 0, 1, None);
        assert_eq!(rules.at(&sheet, first).fill, Some(Color::Rgb(0xffc7ce)));
        assert_eq!(rules.at(&sheet, second).fill, Some(Color::Rgb(0xffc7ce)));
    }
}
