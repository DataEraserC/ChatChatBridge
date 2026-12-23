//! 通用信息卡片渲染：文本 fallback 与 PNG 图片。
//!
//! 本 crate 不感知 `/perm` 或任何平台；官方适配器各自依赖并调用，
//! 第三方适配器可以选择使用或完全自行实现。

use ccb_proto::card::{Card, CardSection};
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

pub const DEFAULT_WIDTH: u32 = 720;
pub const DEFAULT_PADDING: u32 = 32;
pub const DEFAULT_FONT_FAMILY: &str = "Sarasa Gothic SC";

/// 目标房间对 `card` 段的渲染模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CardRenderMode {
    #[default]
    Text,
    Image,
}

impl CardRenderMode {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "text" => Ok(Self::Text),
            "image" => Ok(Self::Image),
            other => Err(format!(
                "invalid card render mode {other:?}; expected text or image"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
        }
    }
}

/// 从适配器房间 settings 读取 `card.render`，缺省为 text。
pub fn render_mode_from_settings(settings: &Value) -> Result<CardRenderMode, String> {
    let Some(card) = settings.get("card") else {
        return Ok(CardRenderMode::Text);
    };
    if card.is_null() {
        return Ok(CardRenderMode::Text);
    }
    if let Some(value) = card.as_str() {
        return CardRenderMode::parse(value);
    }
    let object = card
        .as_object()
        .ok_or_else(|| "settings.card must be an object or render mode string".to_string())?;
    if let Some(key) = object.keys().find(|key| key.as_str() != "render") {
        return Err(format!("unknown settings.card field: {key}"));
    }
    match object.get("render") {
        None | Some(Value::Null) => Ok(CardRenderMode::Text),
        Some(Value::String(value)) => CardRenderMode::parse(value),
        Some(_) => Err("settings.card.render must be \"text\" or \"image\"".into()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardRenderOptions {
    pub width: u32,
    pub padding: u32,
    pub font_family: String,
    pub magick_bin: Option<String>,
}

impl Default for CardRenderOptions {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            padding: DEFAULT_PADDING,
            font_family: DEFAULT_FONT_FAMILY.to_string(),
            magick_bin: None,
        }
    }
}

impl CardRenderOptions {
    pub fn from_env() -> Self {
        let mut options = Self::default();
        if let Ok(width) = std::env::var("CCB_CARD_WIDTH")
            && let Ok(width) = width.trim().parse::<u32>()
            && width >= 320
        {
            options.width = width;
        }
        if let Ok(family) = std::env::var("CCB_CARD_FONT_FAMILY") {
            let family = family.trim();
            if !family.is_empty() {
                options.font_family = family.to_string();
            }
        }
        if let Ok(bin) = std::env::var("CCB_CARD_MAGICK_BIN") {
            let bin = bin.trim();
            if !bin.is_empty() {
                options.magick_bin = Some(bin.to_string());
            }
        }
        options
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardRenderError {
    InvalidCard(String),
    MissingRenderer(String),
    RenderFailed(String),
}

impl std::fmt::Display for CardRenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCard(message) => write!(f, "invalid card: {message}"),
            Self::MissingRenderer(message) => write!(f, "card renderer unavailable: {message}"),
            Self::RenderFailed(message) => write!(f, "card render failed: {message}"),
        }
    }
}

impl std::error::Error for CardRenderError {}

/// 规范文本渲染（委托协议层的纯文本 fallback）。
pub fn render_text(card: &Card) -> String {
    card.plain_text()
}

/// 将卡片渲染为 PNG 字节。
pub fn render_png(card: &Card, options: &CardRenderOptions) -> Result<Vec<u8>, CardRenderError> {
    card.validate().map_err(CardRenderError::InvalidCard)?;
    let svg = render_svg(card, options);
    let bin = options
        .magick_bin
        .clone()
        .or_else(resolve_magick_bin)
        .ok_or_else(|| {
            CardRenderError::MissingRenderer(
                "ImageMagick `magick` not found; set CCB_CARD_MAGICK_BIN".into(),
            )
        })?;
    let mut child = Command::new(&bin)
        .args(["-background", "none", "svg:-", "png:-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| CardRenderError::MissingRenderer(format!("spawn {bin}: {error}")))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(svg.as_bytes())
            .map_err(|error| CardRenderError::RenderFailed(format!("write svg: {error}")))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| CardRenderError::RenderFailed(format!("wait {bin}: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CardRenderError::RenderFailed(format!(
            "{bin} exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    if !output.stdout.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(CardRenderError::RenderFailed(
            "renderer output is not PNG".into(),
        ));
    }
    Ok(output.stdout)
}

fn resolve_magick_bin() -> Option<String> {
    for candidate in [
        "/etc/profiles/per-user/nixos/bin/magick",
        "/run/current-system/sw/bin/magick",
    ] {
        if std::path::Path::new(candidate).is_file() {
            return Some(candidate.to_string());
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("magick");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

#[derive(Debug, Clone)]
struct TextLine {
    text: String,
    size: u32,
    bold: bool,
    color: &'static str,
    indent: u32,
}

fn render_svg(card: &Card, options: &CardRenderOptions) -> String {
    let width = options.width.max(320);
    let padding = options.padding.max(16);
    let content_width = width.saturating_sub(2 * (padding + 12));
    let mut lines: Vec<TextLine> = Vec::new();
    let mut gap_before: Vec<u32> = Vec::new();

    push_wrapped(
        &mut lines,
        &mut gap_before,
        0,
        &card.title,
        30,
        true,
        "#1f2328",
        0,
        content_width,
        0,
    );
    if let Some(subtitle) = card
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        push_wrapped(
            &mut lines,
            &mut gap_before,
            0,
            subtitle,
            18,
            false,
            "#57606a",
            0,
            content_width,
            4,
        );
    }
    for section in &card.sections {
        let section_gap = 18;
        match section {
            CardSection::Text { title, text } => {
                if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        title,
                        22,
                        true,
                        "#1f2328",
                        0,
                        content_width,
                        section_gap,
                    );
                }
                for paragraph in text.lines() {
                    let gap = if lines.is_empty() { 0 } else { 4 };
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        paragraph,
                        19,
                        false,
                        "#24292f",
                        0,
                        content_width,
                        gap,
                    );
                }
            }
            CardSection::Fields { title, fields } => {
                if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        title,
                        22,
                        true,
                        "#1f2328",
                        0,
                        content_width,
                        section_gap,
                    );
                }
                for field in fields {
                    let text = format!("{}：{}", field.label.trim(), field.value.trim());
                    let gap = if lines.is_empty() { 0 } else { 4 };
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        &text,
                        19,
                        false,
                        "#24292f",
                        0,
                        content_width,
                        gap,
                    );
                }
            }
            CardSection::List { title, items } => {
                if let Some(title) = title.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        title,
                        22,
                        true,
                        "#1f2328",
                        0,
                        content_width,
                        section_gap,
                    );
                }
                for (index, item) in items.iter().enumerate() {
                    let title_line = format!("• {}", item.title.trim());
                    let gap = if index == 0 && lines.len() == 1 { 0 } else { 6 };
                    push_wrapped(
                        &mut lines,
                        &mut gap_before,
                        0,
                        &title_line,
                        19,
                        true,
                        "#24292f",
                        0,
                        content_width,
                        gap,
                    );
                    if let Some(description) = item
                        .description
                        .as_deref()
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                    {
                        for part in description.lines() {
                            push_wrapped(
                                &mut lines,
                                &mut gap_before,
                                22,
                                part,
                                17,
                                false,
                                "#57606a",
                                0,
                                content_width.saturating_sub(22),
                                0,
                            );
                        }
                    }
                }
            }
        }
    }
    if let Some(footer) = card
        .footer
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        push_wrapped(
            &mut lines,
            &mut gap_before,
            0,
            footer,
            16,
            false,
            "#57606a",
            0,
            content_width,
            18,
        );
    }

    let top = 36u32;
    let bottom = 36u32;
    let mut y = top;
    let mut positions = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let gap = gap_before[index];
        y += gap;
        let line_height = (line.size * 3 / 2).max(24);
        let baseline = y + line.size;
        positions.push((line, baseline));
        y += line_height;
    }
    let content_height = y + bottom;
    let height = content_height.max(120);

    let mut svg = String::new();
    svg.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">"
    ));
    svg.push_str(&format!(
        "<rect x=\"0\" y=\"0\" width=\"{width}\" height=\"{height}\" fill=\"#eef2f6\"/>"
    ));
    svg.push_str(&format!(
        "<rect x=\"12\" y=\"12\" width=\"{}\" height=\"{}\" rx=\"18\" fill=\"#ffffff\" stroke=\"#d0d7de\" stroke-width=\"2\"/>",
        width.saturating_sub(24),
        height.saturating_sub(24)
    ));
    let x_base = padding + 12;
    for (line, baseline) in positions {
        let x = x_base + line.indent;
        let weight = if line.bold { "700" } else { "400" };
        svg.push_str(&format!(
            "<text x=\"{x}\" y=\"{baseline}\" font-family=\"{}\" font-size=\"{}\" font-weight=\"{weight}\" fill=\"{}\" xml:space=\"preserve\">{}</text>",
            xml_escape(&options.font_family),
            line.size,
            line.color,
            xml_escape(&line.text)
        ));
    }
    svg.push_str("</svg>");
    svg
}

#[allow(clippy::too_many_arguments)]
fn push_wrapped(
    lines: &mut Vec<TextLine>,
    gap_before: &mut Vec<u32>,
    indent: u32,
    text: &str,
    size: u32,
    bold: bool,
    color: &'static str,
    extra_indent: u32,
    max_width: u32,
    first_gap: u32,
) {
    let max_width = max_width.saturating_sub(extra_indent).max(80) as f32;
    let wrapped = wrap_text(text, size as f32, max_width);
    for (index, part) in wrapped.into_iter().enumerate() {
        lines.push(TextLine {
            text: part,
            size,
            bold,
            color,
            indent: indent + extra_indent,
        });
        gap_before.push(if index == 0 { first_gap } else { 0 });
    }
}

fn wrap_text(text: &str, font_size: f32, max_width: f32) -> Vec<String> {
    if text.trim().is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_width = 0.0f32;
        for ch in raw.chars() {
            let width = char_width(ch, font_size);
            if !current.is_empty() && current_width + width > max_width {
                lines.push(current.trim_end().to_string());
                current.clear();
                current_width = 0.0;
                if ch.is_whitespace() {
                    continue;
                }
            }
            current.push(ch);
            current_width += width;
        }
        if !current.is_empty() {
            lines.push(current.trim_end().to_string());
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn char_width(ch: char, font_size: f32) -> f32 {
    if ch.is_ascii() {
        if ch.is_ascii_whitespace() {
            font_size * 0.32
        } else if ch.is_ascii_uppercase() || ch.is_ascii_digit() {
            font_size * 0.62
        } else {
            font_size * 0.54
        }
    } else {
        font_size
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ccb_proto::card::{CardField, CardItem};
    use serde_json::json;

    fn sample() -> Card {
        Card::new("权限管理帮助")
            .subtitle("官方权限插件")
            .fields(
                Some("当前上下文"),
                vec![CardField {
                    label: "当前房间".into(),
                    value: "qq:group/973928169".into(),
                }],
            )
            .list(
                Some("指令"),
                vec![CardItem {
                    title: "/perm help".into(),
                    description: Some("显示本帮助。".into()),
                }],
            )
    }

    #[test]
    fn parses_render_mode_settings() {
        assert_eq!(
            render_mode_from_settings(&json!({})).unwrap(),
            CardRenderMode::Text
        );
        assert_eq!(
            render_mode_from_settings(&json!({"card": {"render": "image"}})).unwrap(),
            CardRenderMode::Image
        );
        assert_eq!(
            render_mode_from_settings(&json!({"card": "text"})).unwrap(),
            CardRenderMode::Text
        );
        assert!(render_mode_from_settings(&json!({"card": {"render": "video"}})).is_err());
        assert!(render_mode_from_settings(&json!({"card": {"other": 1}})).is_err());
    }

    #[test]
    fn renders_text_and_rejects_empty_card() {
        let text = render_text(&sample());
        assert!(text.contains("权限管理帮助"));
        assert!(text.contains("当前房间：qq:group/973928169"));
        let mut empty = sample();
        empty.sections.clear();
        assert!(matches!(
            render_png(&empty, &CardRenderOptions::default()),
            Err(CardRenderError::InvalidCard(_))
        ));
    }

    #[test]
    fn renders_png_with_imagemagick() {
        let bytes = render_png(&sample(), &CardRenderOptions::default()).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(bytes.len() > 1000);
    }

    #[test]
    fn missing_renderer_returns_error() {
        let mut options = CardRenderOptions::default();
        options.magick_bin = Some("/definitely/missing/magick".into());
        assert!(matches!(
            render_png(&sample(), &options),
            Err(CardRenderError::MissingRenderer(_))
        ));
    }
}
