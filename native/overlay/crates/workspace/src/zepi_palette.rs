//! pi TUI theme -> agent panel palette.
//! Loads the pi theme JSON selected in pi settings (ZEPI_PI_CONFIG_DIR/themes/<name>.json)
//! so the GUI agent thread mirrors pi interactive mode.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Instant, UNIX_EPOCH};

use gpui::{App, Hsla, Rgba};
use theme::{Appearance, SystemAppearance};

#[derive(Clone, Default)]
pub struct PiPalette {
    pub text: Option<Hsla>,
    pub muted: Option<Hsla>,
    pub faint: Option<Hsla>,
    pub thinking_levels: HashMap<String, Hsla>,
    pub border: Option<Hsla>,
    pub accent: Option<Hsla>,
    pub border_accent: Option<Hsla>,
    pub border_muted: Option<Hsla>,
    pub success: Option<Hsla>,
    pub error: Option<Hsla>,
    pub warning: Option<Hsla>,
    pub thinking_text: Option<Hsla>,
    pub user_message_text: Option<Hsla>,
    pub page_bg: Option<Hsla>,
    pub user_bg: Option<Hsla>,
    pub card_bg: Option<Hsla>,
    pub selected_bg: Option<Hsla>,
    pub tool_pending_bg: Option<Hsla>,
    pub tool_success_bg: Option<Hsla>,
    pub tool_error_bg: Option<Hsla>,
    pub tool_title: Option<Hsla>,
    pub tool_output: Option<Hsla>,
    pub tool_diff_added: Option<Hsla>,
    pub tool_diff_removed: Option<Hsla>,
    pub tool_diff_context: Option<Hsla>,
    pub md_heading: Option<Hsla>,
    pub md_link: Option<Hsla>,
    pub md_link_url: Option<Hsla>,
    pub md_code_block: Option<Hsla>,
    pub md_list_bullet: Option<Hsla>,
    pub md_code: Option<Hsla>,
    pub md_code_block_border: Option<Hsla>,
    pub md_quote: Option<Hsla>,
    pub md_quote_border: Option<Hsla>,
    pub md_hr: Option<Hsla>,
    pub syntax_comment: Option<Hsla>,
    pub syntax_keyword: Option<Hsla>,
    pub syntax_function: Option<Hsla>,
    pub syntax_variable: Option<Hsla>,
    pub syntax_string: Option<Hsla>,
    pub syntax_number: Option<Hsla>,
    pub syntax_type: Option<Hsla>,
    pub syntax_operator: Option<Hsla>,
    pub syntax_punctuation: Option<Hsla>,
}

struct CacheEntry {
    checked: Instant,
    appearance: Appearance,
    settings_stamp: u64,
    theme_stamp: u64,
    palette: Option<Arc<PiPalette>>,
}

static CACHE: Mutex<Option<CacheEntry>> = Mutex::new(None);

fn file_stamp(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().wrapping_mul(1_000_000_000).wrapping_add(d.subsec_nanos() as u64))
        .unwrap_or(0)
}

fn parse_hex(raw: &str) -> Option<Hsla> {
    let s = raw.trim().trim_start_matches('#');
    let v = u32::from_str_radix(s, 16).ok()?;
    let (r, g, b) = match s.len() {
        6 => ((v >> 16) & 255, (v >> 8) & 255, v & 255),
        3 => (((v >> 8) & 15) * 17, ((v >> 4) & 15) * 17, (v & 15) * 17),
        _ => return None,
    };
    Some(Hsla::from(Rgba { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: 1.0 }))
}

fn theme_name(settings: &Path, cx: &App) -> Option<String> {
    let raw = std::fs::read_to_string(settings).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    active_theme_name(value.get("theme")?.as_str()?, cx).map(str::to_owned)
}

pub fn active_theme_name<'a>(name: &'a str, cx: &App) -> Option<&'a str> {
    let name = name.trim();
    if name.is_empty() || name == "system" {
        return None;
    }
    // pi stores automatic mode as "light/dark"; follow the Zed appearance.
    if let Some((light, dark)) = name.split_once('/') {
        return Some(match SystemAppearance::global(cx).0 {
            Appearance::Dark => dark.trim(),
            Appearance::Light => light.trim(),
        });
    }
    Some(name)
}

fn load_palette(path: &Path) -> Option<Arc<PiPalette>> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let vars: HashMap<String, String> = value
        .get("vars")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    let colors = value.get("colors")?.as_object()?;
    let resolve = |key: &str| -> Option<Hsla> {
        let raw = colors.get(key)?.as_str()?;
        if let Some(hex) = vars.get(raw) {
            return parse_hex(hex);
        }
        parse_hex(raw)
    };
    let export_card = value
        .get("export")
        .and_then(|e| e.get("cardBg"))
        .and_then(|c| c.as_str())
        .and_then(parse_hex);
    let palette = PiPalette {
        text: resolve("text"),
        muted: resolve("muted"),
        faint: resolve("dim").or(resolve("faint")),
        thinking_levels: colors.keys().filter_map(|key| {
            let level = key.strip_prefix("thinking")?;
            (level != "Text").then_some((level.to_ascii_lowercase(), resolve(key)?))
        }).collect(),
        border: resolve("border"),
        accent: resolve("accent"),
        border_accent: resolve("borderAccent"),
        border_muted: resolve("borderMuted"),
        success: resolve("success"),
        error: resolve("error"),
        warning: resolve("warning"),
        thinking_text: resolve("thinkingText"),
        user_message_text: resolve("userMessageText"),
        page_bg: value["export"]["pageBg"].as_str().and_then(parse_hex),
        user_bg: resolve("userMessageBg"),
        card_bg: resolve("userMessageBg").or(export_card),
        selected_bg: resolve("selectedBg"),
        tool_pending_bg: resolve("toolPendingBg"),
        tool_success_bg: resolve("toolSuccessBg"),
        tool_error_bg: resolve("toolErrorBg"),
        tool_title: resolve("toolTitle"),
        tool_output: resolve("toolOutput"),
        tool_diff_added: resolve("toolDiffAdded"),
        tool_diff_removed: resolve("toolDiffRemoved"),
        tool_diff_context: resolve("toolDiffContext"),
        md_heading: resolve("mdHeading"),
        md_link: resolve("mdLink"),
        md_link_url: resolve("mdLinkUrl"),
        md_code_block: resolve("mdCodeBlock"),
        md_list_bullet: resolve("mdListBullet"),
        md_code: resolve("mdCode"),
        md_code_block_border: resolve("mdCodeBlockBorder"),
        md_quote: resolve("mdQuote"),
        md_quote_border: resolve("mdQuoteBorder"),
        md_hr: resolve("mdHr"),
        syntax_comment: resolve("syntaxComment"),
        syntax_keyword: resolve("syntaxKeyword"),
        syntax_function: resolve("syntaxFunction"),
        syntax_variable: resolve("syntaxVariable"),
        syntax_string: resolve("syntaxString"),
        syntax_number: resolve("syntaxNumber"),
        syntax_type: resolve("syntaxType"),
        syntax_operator: resolve("syntaxOperator"),
        syntax_punctuation: resolve("syntaxPunctuation"),
    };
    Some(Arc::new(palette))
}

pub fn palette(cx: &App) -> Option<Arc<PiPalette>> {
    let dir = std::env::var_os("ZEPI_PI_CONFIG_DIR")?;
    let dir = std::path::PathBuf::from(dir);
    let settings = dir.join("settings.json");
    let s_stamp = file_stamp(&settings);
    let appearance = SystemAppearance::global(cx).0;
    let mut cache = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    let fresh = cache
        .as_ref()
        .is_some_and(|c| c.checked.elapsed().as_millis() < 1000 && c.settings_stamp == s_stamp && c.appearance == appearance);
    if fresh {
        return cache.as_ref().and_then(|c| c.palette.clone());
    }
    let name = theme_name(&settings, cx);
    let theme_path = name.map(|n| dir.join("themes").join(format!("{n}.json")));
    let t_stamp = theme_path.as_ref().map(|p| file_stamp(p)).unwrap_or(0);
    let reuse = cache
        .as_ref()
        .filter(|c| c.settings_stamp == s_stamp && c.theme_stamp == t_stamp && c.appearance == appearance)
        .and_then(|c| c.palette.clone());
    let palette = reuse.or_else(|| theme_path.as_ref().and_then(|p| load_palette(p)));
    *cache = Some(CacheEntry {
        checked: Instant::now(),
        appearance,
        settings_stamp: s_stamp,
        theme_stamp: t_stamp,
        palette: palette.clone(),
    });
    palette
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors() {
        let c = parse_hex("#d97757").expect("hex");
        assert!(c.l > 0.0 && c.l < 1.0);
        assert!(parse_hex("nope").is_none());
        assert!(parse_hex("#12345").is_none());
    }
}