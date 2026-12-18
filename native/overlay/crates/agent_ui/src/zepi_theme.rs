use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use gpui::{App, HighlightStyle, TextStyleRefinement, relative};
use markdown::{HeadingLevelStyles, MarkdownStyle};
use theme::{ActiveTheme, SyntaxTheme};
pub use workspace::zepi_palette::{PiPalette, palette};

/// Reads numbers from `zepi.agent` in Zed settings.
fn zed_knob_f(key: &str) -> Option<f32> {
    use std::sync::Mutex;
    // Caches the whole "zepi" object: several knobs read it, a per-value cache would mix them up.
    static KNOB_CACHE: Mutex<Option<(u64, Option<serde_json_lenient::Value>)>> = Mutex::new(None);
    let mtime = std::fs::metadata(paths::settings_file())
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64);
    let mut guard = KNOB_CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if guard.as_ref().map_or(true, |(cached, _)| *cached != mtime) {
        let knobs = std::fs::read_to_string(paths::settings_file())
            .ok()
            .and_then(|raw| serde_json_lenient::from_str::<serde_json_lenient::Value>(&raw).ok())
            .map(|root| root["zepi"].clone());
        *guard = Some((mtime, knobs));
    }
    guard
        .as_ref()
        .and_then(|(_, knobs)| knobs.as_ref())
        .and_then(|knobs| {
            let mut cur = knobs.get("agent")?;
            for part in key.split('.') {
                cur = cur.get(part)?;
            }
            cur.as_f64()
        })
        .map(|v| v as f32)
}

/// Thread markdown line spacing from `zepi.agent.threadLineHeight`.
pub fn thread_line_height() -> f32 {
    zed_knob_f("threadLineHeight").unwrap_or(1.5)
}

/// Composer auto-height cap from `zepi.agent.composer.maxLines`.
pub fn composer_max_lines() -> usize {
    (zed_knob_f("composer.maxLines").unwrap_or(12.0) as usize).clamp(1, 100)
}

/// Initial composer height from `zepi.agent.composer.minLines`.
pub fn composer_min_lines() -> usize {
    (zed_knob_f("composer.minLines").unwrap_or(5.0) as usize).clamp(1, 100)
}

fn pi_style_for(p: &PiPalette, name: &str) -> Option<HighlightStyle> {
    let color = if name == "comment" || name.starts_with("comment.") {
        p.syntax_comment
    } else if matches!(name, "keyword" | "emphasis" | "preproc" | "label") {
        p.syntax_keyword
    } else if matches!(name, "function" | "title" | "constructor") {
        p.syntax_function
    } else if name == "variable" || name.starts_with("variable.") {
        p.syntax_variable
    } else if name == "string" || name.starts_with("string.") || name == "text.literal" {
        p.syntax_string
    } else if matches!(name, "number" | "constant") {
        p.syntax_number
    } else if matches!(name, "type" | "tag" | "attribute") {
        p.syntax_type
    } else if name == "operator" {
        p.syntax_operator
    } else if name == "punctuation" || name.starts_with("punctuation.") {
        p.syntax_punctuation
    } else if matches!(name, "link_text" | "link_uri") {
        p.md_link
    } else {
        None
    };
    color.map(|color| HighlightStyle { color: Some(color), ..Default::default() })
}

// Code block highlight ids are resolved against the global theme and cached per text, so the
// agent syntax theme must reuse the global index order or the colors land on wrong tokens.
static SYNTAX_CACHE: Mutex<Option<(usize, usize, Arc<SyntaxTheme>)>> = Mutex::new(None);

pub fn agent_syntax(cx: &App) -> Option<Arc<SyntaxTheme>> {
    let palette = palette(cx)?;
    let global = cx.theme().syntax().clone();
    let key = (Arc::as_ptr(&global) as usize, Arc::as_ptr(&palette) as usize);
    if let Some((g, pl, theme)) = SYNTAX_CACHE.lock().unwrap_or_else(|p| p.into_inner()).clone() {
        if (g, pl) == key {
            return Some(theme);
        }
    }
    let mut pairs = Vec::new();
    let mut idx = 0usize;
    while let Some(name) = global.get_capture_name(idx) {
        let style = pi_style_for(&palette, name)
            .or_else(|| global.get(idx).cloned())
            .unwrap_or_default();
        pairs.push((name.to_string(), style));
        idx += 1;
    }
    let theme = Arc::new(SyntaxTheme::new(pairs));
    *SYNTAX_CACHE.lock().unwrap_or_else(|p| p.into_inner()) = Some((key.0, key.1, theme.clone()));
    Some(theme)
}

pub fn style_markdown(mut style: MarkdownStyle, cx: &App) -> MarkdownStyle {
    style.paragraph_line_height = relative(thread_line_height()).into();
    let Some(p) = palette(cx) else { return style };
    if let Some(c) = p.text {
        style.base_text_style.color = c;
    }
    if let Some(c) = p.selected_bg {
        style.selection_background_color = c;
    }
    if let Some(c) = p.md_link {
        style.link.color = Some(c);
        if let Some(underline) = style.link.underline.as_mut() {
            underline.color = Some(c.opacity(0.5));
        }
    }
    style.list_marker_color = p.md_list_bullet;
    style.link_url_color = p.md_link_url;
    style.code_block.text.color = p.md_code_block.or(style.code_block.text.color);
    if let Some(c) = p.md_code {
        style.inline_code.color = Some(c);
    }
    if let Some(c) = p.card_bg {
        style.inline_code.background_color = Some(c);
        style.code_block.background = Some(c.into());
    }
    if let Some(c) = p.md_code_block_border {
        style.code_block.border_color = Some(c);
    }
    if let Some(c) = p.md_quote {
        style.block_quote.color = Some(c);
    }
    if let Some(c) = p.md_quote_border {
        style.block_quote_border_color = c;
    }
    if let Some(c) = p.md_hr {
        style.rule_color = c;
    }
    if let Some(c) = p.md_heading {
        let refinement = || {
            TextStyleRefinement {
                color: Some(c),
                ..Default::default()
            }
        };
        style.heading_level_styles = Some(HeadingLevelStyles {
            h1: Some(refinement()),
            h2: Some(refinement()),
            h3: Some(refinement()),
            h4: Some(refinement()),
            h5: Some(refinement()),
            h6: Some(refinement()),
        });
    }
    if let Some(syntax) = agent_syntax(cx) { style.syntax = syntax; }
    style
}

pub fn style_markdown_muted(style: MarkdownStyle, cx: &App) -> MarkdownStyle {
    let mut style = style_markdown(style, cx);
    if let Some(c) = palette(cx).and_then(|p| p.muted) {
        style.base_text_style.color = c;
    }
    style
}
