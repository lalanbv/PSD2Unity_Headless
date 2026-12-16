use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::Path;

use ag_psd::psd::{
    Color, Justification, LayerTextData, Orientation, TextShapeType, TextStyle, WarpStyle,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::ValueEnum;
use image::{
    ExtendedColorType, ImageEncoder, Rgb, RgbImage, RgbaImage, codecs::jpeg::JpegEncoder,
    codecs::png::PngEncoder,
};
use serde::Serialize;
use serde::ser::SerializeMap;

use crate::effects::TextStroke;
use crate::photoshop::{Rendering, Requests};
use crate::psd::{Layer, Psd, Raster, Record, Rect};

const MAX_WORK_PIXELS: u64 = 512 * 1024 * 1024;
pub const FONT_HEADER: &str =
    "Please copy these fonts to your project's assets folder, and rename them exactly as below:";

#[derive(Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum Profile {
    #[default]
    ProjectSafe,
    ProjectComplete,
    DigestResourceNames,
    DigestJsxbin,
}

impl Profile {
    pub fn id(self) -> &'static str {
        match self {
            Self::ProjectSafe => "project-safe",
            Self::ProjectComplete => "project-complete",
            Self::DigestResourceNames => "digest-resource-names",
            Self::DigestJsxbin => "digest-jsxbin",
        }
    }

    pub fn is_digest(self) -> bool {
        matches!(self, Self::DigestResourceNames | Self::DigestJsxbin)
    }

    pub fn is_complete(self) -> bool {
        self == Self::ProjectComplete
    }
}

#[derive(Default)]
pub struct Options {
    pub profile: Profile,
    pub use_smart_object_cache: bool,
    pub keep_root: bool,
    pub exclude: Vec<String>,
}

impl Options {
    fn is_excluded(&self, path: &str) -> bool {
        self.exclude.iter().any(|exclude| exclude == path)
    }

    // A marked reference can accompany content in an untagged legacy layout.
    pub fn has_marked_content(&self, psd: &Psd<'_>, layers: &[Layer], parent: &str) -> bool {
        layers.iter().any(|layer| {
            let record = &psd.records[layer.record];
            let path = join(parent, &record.name);
            !record.hidden
                && !is_reference(&record.name)
                && !self.is_excluded(&path)
                && (classify_for(&record.name, record.is_group(), self.profile)
                    .is_ok_and(|(_, kind, _)| !matches!(kind, Kind::Group | Kind::Unmarked))
                    || self.has_marked_content(psd, &layer.children, &path))
        })
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub nodes: usize,
    pub images: usize,
    pub text_layers: usize,
    pub buttons: usize,
    pub button_states: usize,
    pub fonts: Vec<String>,
    pub diagnostics: Vec<Diagnostic>,
    pub unity_canvas_wrapper: bool,
}

#[derive(Debug)]
pub struct LayerErrors(Vec<(String, anyhow::Error)>);

impl LayerErrors {
    pub fn can_render_with_photoshop(&self) -> bool {
        !self.0.is_empty()
            && self
                .0
                .iter()
                .all(|(_, error)| error.is::<PhotoshopRequired>())
    }
}

impl std::fmt::Display for LayerErrors {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "本稿有 {} 处图层导出错误", self.0.len())?;
        for (path, error) in &self.0 {
            write!(formatter, "\n  - 图层 {path:?} {error:#}")?;
        }
        Ok(())
    }
}

impl std::error::Error for LayerErrors {}

#[derive(Debug)]
struct PhotoshopRequired;

impl std::fmt::Display for PhotoshopRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("可使用 --photoshop 渲染")
    }
}

#[derive(Debug)]
struct PixelBudgetExceeded;

impl std::fmt::Display for PixelBudgetExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("单稿导出像素处理预算超限")
    }
}

impl std::error::Error for PixelBudgetExceeded {}

#[derive(Debug)]
pub struct NoExportableLayers;

impl std::fmt::Display for NoExportableLayers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("没有可导出的 UI 图层，请检查可见性和 =PNG/=Text/=Button 命名")
    }
}

impl std::error::Error for NoExportableLayers {}

#[derive(Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    pub layer: String,
    pub message: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Group,
    Png,
    Jpg(u8),
    Text,
    Button,
    Unmarked,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Group => "group",
            Self::Png => "png",
            Self::Jpg(_) => "jpg",
            Self::Text => "text",
            Self::Button => "button",
            Self::Unmarked => "unmarked",
        }
    }

    fn asset_suffixes(self, states: &[&str]) -> Vec<String> {
        match self {
            Self::Png | Self::Jpg(_) => vec![format!(".{}", self.label())],
            Self::Button => states
                .iter()
                .map(|state| format!("--{state}.png"))
                .collect(),
            _ => Vec::new(),
        }
    }
}

pub fn classify(name: &str, group: bool) -> Result<(&str, Kind)> {
    let (name, kind, _) = classify_for(name, group, Profile::ProjectSafe)?;
    Ok((name, kind))
}

type LayoutOptions = Vec<(&'static str, Axes)>;

#[derive(Serialize, Debug, PartialEq, Eq)]
struct Axes {
    x: &'static str,
    y: &'static str,
}

fn classify_for(name: &str, group: bool, profile: Profile) -> Result<(&str, Kind, LayoutOptions)> {
    let fallback = if group { Kind::Group } else { Kind::Unmarked };
    let Some((base, suffix)) = name.rsplit_once('=') else {
        return Ok((name, fallback, Vec::new()));
    };
    let (tag, raw_options) = match suffix
        .strip_suffix(']')
        .and_then(|suffix| suffix.split_once('['))
    {
        Some((tag, options)) => (tag, Some(options)),
        None => (suffix, None),
    };
    let tag = if profile.is_complete() {
        tag.trim()
    } else {
        tag
    }
    .to_ascii_lowercase();
    let kind = match tag.as_str() {
        "png" => Kind::Png,
        "jpg" => Kind::Jpg(12),
        "text" => Kind::Text,
        "button" => Kind::Button,
        "toggle" | "scrollview" if group && profile.is_complete() => Kind::Group,
        _ => match tag.strip_prefix("jpg:") {
            Some(quality)
                if !quality.is_empty() && quality.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                Kind::Jpg(
                    quality
                        .parse::<u8>()
                        .ok()
                        .filter(|quality| *quality <= 12)
                        .unwrap_or(12),
                )
            }
            _ => return Ok((name, fallback, Vec::new())),
        },
    };
    ensure!(
        !base.is_empty() || (profile.is_complete() && kind == Kind::Text && !group),
        "缺少节点名"
    );
    Ok((base, kind, parse_layout_options(raw_options, profile)?))
}

fn parse_layout_options(raw: Option<&str>, profile: Profile) -> Result<LayoutOptions> {
    let mut options: LayoutOptions = Vec::new();
    if let Some(raw) = raw {
        for entry in raw.to_ascii_lowercase().split(',') {
            let (key, value) = entry.split_once(':').context("图层选项必须是 key:value")?;
            let value = if profile.is_digest() {
                let value = value.split(':').next().unwrap_or_default();
                ensure!(!key.is_empty() && !value.is_empty(), "图层选项缺少键或值");
                if !matches!(key, "anchor" | "pivot") {
                    continue;
                }
                value
            } else {
                value
            };
            let key = match key {
                "anchor" => "anchor",
                "pivot" => "pivot",
                _ => bail!("不支持图层选项 {key:?}"),
            };
            ensure!(value.len() == 2, "{key} 值无效: {value:?}");
            let axes = value.as_bytes();
            let horizontal = match axes[0] {
                b'l' => "left",
                b'c' => "center",
                b'r' => "right",
                b's' if key == "anchor" => "stretch",
                _ => bail!("{key} 水平方向无效: {value:?}"),
            };
            let vertical = match axes[1] {
                b't' => "top",
                b'm' => "middle",
                b'b' => "bottom",
                b's' if key == "anchor" => "stretch",
                _ => bail!("{key} 垂直方向无效: {value:?}"),
            };
            let axes = Axes {
                x: horizontal,
                y: vertical,
            };
            if let Some((_, previous)) = options.iter_mut().find(|(name, _)| *name == key) {
                ensure!(profile.is_digest(), "重复图层选项 {key}");
                *previous = axes;
            } else {
                options.push((key, axes));
            }
        }
    }
    Ok(options)
}

pub fn safe_segment(segment: &str) -> Result<()> {
    check_segment(segment, 250)
}

pub fn check_segment(segment: &str, max_units: usize) -> Result<()> {
    let device = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let numbered_device = ["COM", "LPT"].into_iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    ensure!(
        !segment.is_empty()
            && segment.encode_utf16().count() <= max_units
            && segment.trim() == segment
            && !segment.starts_with('.')
            && !segment.ends_with(['.', '~'])
            && !segment
                .chars()
                .any(|character| character.is_control() || "\\/:*?\"<>|%".contains(character))
            && !matches!(
                device.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !numbered_device,
        "Windows 文件名不合法或过长: {segment:?}"
    );
    Ok(())
}

pub fn is_reference(name: &str) -> bool {
    name.to_ascii_lowercase()
        .strip_prefix("reference")
        .is_some_and(|tail| {
            tail.is_empty()
                || tail.starts_with(['=', ' ', '_', '-'])
                || tail.as_bytes()[0].is_ascii_digit()
        })
}

fn resource_segment(name: &str, kind: Kind, profile: Profile) -> Result<String> {
    let sanitized;
    let name = if profile.is_digest() {
        sanitized = name.replace(['\\', '/', ':', '*', '?', '"', '<', '>', '|', '%'], "");
        sanitized.as_str()
    } else {
        safe_segment(name)?;
        name
    };
    let segment = if profile != Profile::DigestJsxbin && matches!(kind, Kind::Png | Kind::Jpg(_)) {
        name.strip_prefix("Img")
            .map(|name| {
                name.trim_matches(|character: char| character.is_whitespace() || character == '.')
            })
            .filter(|name| !name.is_empty())
            .unwrap_or(name)
    } else {
        name
    };
    if profile.is_complete() {
        Ok(project_name(segment))
    } else if profile.is_digest() && segment.encode_utf16().count() > 250 {
        let truncated: Vec<_> = segment.encode_utf16().take(250).collect();
        let segment =
            String::from_utf16(&truncated).context("Digest 截断位置切断了 Unicode 字符")?;
        safe_segment(&segment)?;
        Ok(segment)
    } else {
        safe_segment(segment)?;
        Ok(segment.into())
    }
}

fn project_name(name: &str) -> String {
    if safe_segment(name).is_ok() {
        return name.to_owned();
    }
    let mut result = String::new();
    for character in name
        .trim_matches(|c: char| c.is_whitespace() || c == '.')
        .chars()
    {
        if result.encode_utf16().count() + character.len_utf16() > 220 {
            break;
        }
        result.push(
            if character.is_control() || "\\/:*?\"<>|%".contains(character) {
                '_'
            } else {
                character
            },
        );
    }
    let result = result.trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '~'));
    if result.is_empty() {
        "Layer".into()
    } else if safe_segment(result).is_err() {
        format!("_{result}")
    } else {
        result.to_owned()
    }
}

fn unique_project_name(name: String, kind: Kind, names: &mut BTreeSet<String>) -> String {
    for number in 1.. {
        let candidate = if number == 1 {
            name.clone()
        } else if let Some(base) = name.strip_suffix("Array") {
            format!("{base}_{number}Array")
        } else {
            format!("{name}_{number}")
        };
        let imported = if kind == Kind::Button && !candidate.starts_with("Btn") {
            format!("Btn{candidate}")
        } else {
            candidate.clone()
        };
        if names.insert(imported.to_uppercase()) {
            return candidate;
        }
    }
    unreachable!()
}

pub fn button_state(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "normal" => Some("normal"),
        "highlighted" => Some("highlighted"),
        "pressed" => Some("pressed"),
        "disabled" => Some("disabled"),
        _ => None,
    }
}

fn group_component(name: &str, source: &str) -> Option<&'static str> {
    let tag = source.rsplit_once('=').map_or("", |(_, tag)| tag);
    let tag = tag.split('[').next().unwrap_or_default().trim();
    if tag.eq_ignore_ascii_case("Toggle") {
        Some("toggle")
    } else if tag.eq_ignore_ascii_case("ScrollView") {
        Some("scrollView")
    } else if name
        .strip_prefix("Tog")
        .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_uppercase() || c == '_'))
    {
        Some("toggleGroup")
    } else {
        None
    }
}

// Identify the authored conventions from PSD groups. Folder IDs and storage paths
// are unrelated to the format, and both conventions can occur in the same batch.
pub fn has_project_components(psd: &Psd<'_>) -> bool {
    fn marked_group(psd: &Psd<'_>, layers: &[Layer]) -> bool {
        layers.iter().any(|layer| {
            let record = &psd.records[layer.record];
            if !record.is_group() || record.hidden || is_reference(&record.name) {
                return false;
            }
            let name = record.name.split('=').next().unwrap_or_default().trim();
            group_component(name, &record.name).is_some() || marked_group(psd, &layer.children)
        })
    }
    marked_group(psd, &psd.layers)
        || psd.layers.iter().any(|layer| {
            let root = &psd.records[layer.record];
            root.is_group()
                && !root.hidden
                && root
                    .name
                    .strip_prefix("Panel")
                    .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_uppercase()))
        })
}

fn panel_name(path: &str) -> Option<&str> {
    path.split_once('/')
        .and_then(|(root, _)| root.strip_prefix("Panel"))
        .filter(|name| name.starts_with(|c: char| c.is_ascii_uppercase()))
}

fn scroll_widget_name(path: &str, name: &str) -> bool {
    name.strip_prefix("Widget")
        .and_then(|name| name.strip_suffix("Item"))
        .is_some_and(|name| Some(name) == panel_name(path))
}

// Preserve alternate states only under an explicitly authored list template.
fn is_scroll_widget(path: &str) -> bool {
    let Some((parent, name)) = path.rsplit_once('/') else {
        return false;
    };
    let Some((_, scroll)) = parent
        .strip_suffix("/Viewport/Content")
        .and_then(|path| path.rsplit_once('/'))
    else {
        return false;
    };
    scroll_widget_name(path, name) && group_component(scroll, scroll) == Some("scrollView")
}

fn widget_state_group(name: &str) -> bool {
    name.strip_prefix("Rt")
        .and_then(|name| name.strip_suffix("State"))
        .is_some_and(|name| name.starts_with(|c: char| c.is_ascii_uppercase()))
}

fn toggle_state_layer(name: &str) -> bool {
    let name = name
        .split('=')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        "on" | "off" | "c_select" | "c_gouxuan1" | "c_gouxuan2"
    ) || [
        "normal",
        "selected",
        "selectedoutline",
        "checked",
        "unchecked",
        "highlighted",
        "disabled",
    ]
    .iter()
    .any(|state| name.ends_with(state))
}

pub struct TextOptions {
    opacity: f64,
    pub contents: String,
    pub font: String,
    pub size: f64,
    pub color: [u8; 3],
    rich_contents: Option<String>,
    stroke: Option<TextStroke>,
    horizontal_alignment: Option<&'static str>,
    line_height: Option<f64>,
    no_wrap: bool,
}

fn digest_text_font<'text>(
    text: &'text LayerTextData,
    style: &'text TextStyle,
) -> Result<&'text str> {
    let runs = text.style_runs.as_deref().unwrap_or_default();
    let font = runs
        .first()
        .and_then(|run| run.style.font.as_ref())
        .or(style.font.as_ref())
        .context("缺少 PostScript 字体名")?;
    if runs.is_empty() {
        return Ok(&font.name);
    }

    let mut units = text.text.encode_utf16();
    for run in runs {
        ensure!(
            (1.0..=text.text.len() as f64).contains(&run.length) && run.length.fract() == 0.0,
            "文字样式段长度无效"
        );
        ensure!(
            run.style.font_size.is_none()
                && run.style.fill_color.is_none()
                && run.style.fill_flag.is_none()
                && run.style.stroke_flag.is_none(),
            "暂不支持字号、填充或描边混排"
        );
        let run_font = run
            .style
            .font
            .as_ref()
            .or(style.font.as_ref())
            .context("文字样式段缺少字体")?;
        for _ in 0..run.length as usize {
            let unit = units.next().context("文字样式段超出文本范围")?;
            ensure!(
                run_font.name == font.name || matches!(unit, 0x000a | 0x000d | 0x2028 | 0x2029),
                "暂不支持可见字符使用不同字体"
            );
        }
    }
    ensure!(units.next().is_none(), "文字样式段未覆盖全部文本");
    Ok(&font.name)
}

fn text_color(color: &Color) -> Result<[u8; 3]> {
    let rgb = match color {
        Color::Rgb(color) => [color.r, color.g, color.b],
        Color::Rgba(color) if color.a >= 254.999 => [color.r, color.g, color.b],
        _ => bail!("暂不支持非 RGB 或半透明文字填充"),
    };
    ensure!(
        rgb.iter()
            .all(|value| value.is_finite() && (0.0..=255.0).contains(value)),
        "RGB 色值无效"
    );
    Ok(rgb.map(|value| value.round() as u8))
}

#[derive(Clone, Copy)]
struct TextAppearance<'style> {
    font: &'style str,
    size: f64,
    color: [u8; 3],
}

fn text_appearance<'style>(
    run: &'style TextStyle,
    shared: &'style TextStyle,
    font: &'style str,
    scale: f64,
) -> Result<TextAppearance<'style>> {
    ensure!(
        run.fill_flag.or(shared.fill_flag) != Some(false)
            && run.stroke_flag.or(shared.stroke_flag) != Some(true),
        "暂不支持无填充或字形描边，请使用文字图层外描边样式"
    );
    ensure!(
        !font.trim().is_empty() && !font.chars().any(char::is_control),
        "PostScript 字体名无效"
    );
    let size =
        (run.font_size.or(shared.font_size).context("缺少字号")? * scale * 100.0).round() / 100.0;
    ensure!(size.is_finite() && size > 0.0, "字号无效");
    let color = text_color(
        run.fill_color
            .as_ref()
            .or(shared.fill_color.as_ref())
            .context("缺少文字填充色")?,
    )?;
    Ok(TextAppearance { font, size, color })
}

fn project_text<'text>(
    text: &'text LayerTextData,
    shared: &'text TextStyle,
    scale: f64,
) -> Result<(TextAppearance<'text>, Option<String>)> {
    let resolve = |run: &'text TextStyle| -> Result<_> {
        let font = run
            .font
            .as_ref()
            .or(shared.font.as_ref())
            .context("缺少 PostScript 字体名")?;
        text_appearance(run, shared, &font.name, scale)
    };
    let runs = text.style_runs.as_deref().unwrap_or_default();
    if runs.is_empty() {
        return Ok((resolve(shared)?, None));
    }

    let mut characters = text.text.char_indices().peekable();
    let mut fragments = Vec::new();
    let mut base: Option<TextAppearance<'_>> = None;
    let mut start = 0;
    for run in runs {
        ensure!(
            (1.0..=text.text.len() as f64).contains(&run.length) && run.length.fract() == 0.0,
            "文字样式段长度无效"
        );
        let mut units = run.length as usize;
        let mut visible = false;
        while units > 0 {
            let (_, character) = characters.next().context("文字样式段超出文本范围")?;
            units = units
                .checked_sub(character.len_utf16())
                .context("文字样式段切断了 Unicode 字符")?;
            visible |= !matches!(character, '\r' | '\n' | '\u{2028}' | '\u{2029}');
        }
        let end = characters
            .peek()
            .map_or(text.text.len(), |(index, _)| *index);
        let color = if visible {
            let appearance = resolve(&run.style)?;
            let base = base.get_or_insert(appearance);
            ensure!(
                appearance.font == base.font && appearance.size == base.size,
                "暂不支持可见字符混用字体或字号"
            );
            (appearance.color != base.color).then_some(appearance.color)
        } else {
            None
        };
        fragments.push((&text.text[start..end], color));
        start = end;
    }
    ensure!(characters.next().is_none(), "文字样式段未覆盖全部文本");
    let base = match base {
        Some(appearance) => appearance,
        None => resolve(shared)?,
    };
    if fragments.iter().all(|(_, color)| color.is_none()) {
        return Ok((base, None));
    }
    ensure!(
        !text.text.contains('<'),
        "混色文字含 Unity 富文本标记字符 '<'，请拆成独立文字层"
    );
    let mut rich = String::with_capacity(text.text.len());
    let mut active = None;
    for (fragment, color) in fragments {
        if color != active {
            if active.is_some() {
                rich.push_str("</color>");
            }
            if let Some([r, g, b]) = color {
                rich.push_str(&format!("<color=#{r:02X}{g:02X}{b:02X}>"));
            }
            active = color;
        }
        rich.push_str(fragment);
    }
    if active.is_some() {
        rich.push_str("</color>");
    }
    Ok((base, Some(rich.replace('\n', "\r"))))
}

fn project_text_alignment(text: &LayerTextData) -> Option<&'static str> {
    let shared = text
        .paragraph_style
        .as_ref()
        .and_then(|style| style.justification);
    let mut paragraphs = text
        .paragraph_style_runs
        .iter()
        .flatten()
        .map(|run| run.style.justification.or(shared));
    let justification = paragraphs.next().unwrap_or(shared)?;
    if paragraphs.any(|value| value != Some(justification)) {
        return None;
    }
    match justification {
        Justification::Left => Some("left"),
        Justification::Center => Some("center"),
        Justification::Right => Some("right"),
        _ => None,
    }
}

fn project_text_line_height(
    text: &LayerTextData,
    shared: &TextStyle,
    size: f64,
    scale: f64,
) -> Option<f64> {
    if !text.text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        return None;
    }
    let paragraph_default = text
        .paragraph_style
        .as_ref()
        .and_then(|style| style.auto_leading);
    let mut paragraphs = text
        .paragraph_style_runs
        .iter()
        .flatten()
        .map(|run| run.style.auto_leading.or(paragraph_default));
    let auto_factor = paragraphs.next().unwrap_or(paragraph_default);
    if paragraphs.any(|value| value != auto_factor) {
        return None;
    }
    let resolve_height = |style: &TextStyle| {
        let leading = style.leading.or(shared.leading);
        let auto = style
            .auto_leading
            .or(shared.auto_leading)
            .unwrap_or(leading.is_none());
        if auto {
            auto_factor.map(|factor| factor * size)
        } else {
            leading.map(|value| value * scale)
        }
    };
    let mut heights = text
        .style_runs
        .iter()
        .flatten()
        .map(|run| resolve_height(&run.style));
    let height = heights.next().unwrap_or_else(|| resolve_height(shared))?;
    if heights.any(|value| value != Some(height)) || !height.is_finite() || height <= 0.0 {
        return None;
    }
    Some(height)
}

pub fn text_options(text: &LayerTextData, opacity: u8, profile: Profile) -> Result<TextOptions> {
    ensure!(
        text.orientation != Some(Orientation::Vertical)
            && text
                .warp
                .as_ref()
                .and_then(|warp| warp.style)
                .is_none_or(|style| style == WarpStyle::None),
        "暂不支持竖排或变形文字"
    );
    let style = text.style.as_ref().context("缺少文字样式")?;
    let transform = text.transform.as_deref().context("缺少文字变换")?;
    ensure!(
        transform.len() == 6
            && transform.iter().all(|value| value.is_finite())
            && transform[0] > 0.0
            && transform[1].abs() < 1e-8
            && transform[2].abs() < 1e-8
            && transform[3] > 0.0,
        "暂不支持旋转、倾斜或翻转文字"
    );
    let (appearance, rich_contents) = if profile.is_digest() {
        let font = digest_text_font(text, style)?;
        (text_appearance(style, style, font, transform[3])?, None)
    } else {
        project_text(text, style, transform[3])?
    };
    let opacity = if profile.is_digest() {
        let scale = match opacity {
            0..=2 => 1e15,
            3..=25 => 1e14,
            _ => 1e13,
        };
        (f64::from(opacity) * 100.0 / 255.0 * scale).round() / scale
    } else {
        (f64::from(opacity) * 10000.0 / 255.0).round() / 100.0
    };
    Ok(TextOptions {
        opacity,
        contents: text.text.replace('\n', "\r"),
        font: appearance.font.into(),
        size: appearance.size,
        color: appearance.color,
        rich_contents,
        stroke: None,
        horizontal_alignment: if profile.is_digest() {
            None
        } else {
            project_text_alignment(text)
        },
        line_height: if profile.is_digest() {
            None
        } else {
            project_text_line_height(text, style, appearance.size, transform[3])
        },
        no_wrap: !profile.is_digest() && text.shape_type == Some(TextShapeType::Point),
    })
}

#[derive(Default)]
enum LayerOptions {
    #[default]
    None,
    Jpg(u8),
    Text(TextOptions),
    Button {
        states: Vec<&'static str>,
        paths: BTreeMap<&'static str, String>,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScrollLayout {
    columns: usize,
    step_x: i32,
    step_y: i32,
    direction: &'static str,
}

#[derive(Default)]
struct NodeOptions {
    layout: LayoutOptions,
    layer: LayerOptions,
    component: Option<&'static str>,
    scroll_layout: Option<ScrollLayout>,
    exact_layout: bool,
    hidden_state: bool,
}

impl Serialize for NodeOptions {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct TextColor {
            red: u8,
            green: u8,
            blue: u8,
        }

        let mut map = serializer.serialize_map(None)?;
        for (key, axes) in &self.layout {
            map.serialize_entry(key, axes)?;
        }
        if let Some(component) = self.component {
            map.serialize_entry("uiComponent", component)?;
        }
        if let Some(layout) = &self.scroll_layout {
            map.serialize_entry("scrollLayout", layout)?;
        }
        if self.exact_layout {
            map.serialize_entry("psdCoordinates", &true)?;
        }
        if self.hidden_state {
            map.serialize_entry("hiddenState", &true)?;
        }
        match &self.layer {
            LayerOptions::None => {}
            LayerOptions::Jpg(quality) => map.serialize_entry("jpgQuality", quality)?,
            LayerOptions::Button { states, paths } => {
                map.serialize_entry("buttonStates", states)?;
                if !paths.is_empty() {
                    map.serialize_entry("buttonStatePaths", paths)?;
                }
            }
            LayerOptions::Text(text) => {
                let [red, green, blue] = text.color;
                map.serialize_entry("opacity", &text.opacity)?;
                map.serialize_entry("textContents", &text.contents)?;
                map.serialize_entry("textFont", &text.font)?;
                map.serialize_entry("textSize", &text.size)?;
                map.serialize_entry("textColor", &TextColor { red, green, blue })?;
                if let Some(contents) = &text.rich_contents {
                    map.serialize_entry("textRichContents", contents)?;
                }
                if let Some(stroke) = &text.stroke {
                    map.serialize_entry("textStroke", stroke)?;
                }
                if let Some(alignment) = text.horizontal_alignment {
                    map.serialize_entry("textHorizontalAlignment", alignment)?;
                }
                if let Some(height) = text.line_height {
                    map.serialize_entry("textLineHeight", &height)?;
                }
                if text.no_wrap {
                    map.serialize_entry("textNoWrap", &true)?;
                }
            }
        }
        map.end()
    }
}

struct Node {
    name: String,
    kind: Kind,
    relative: String,
    rect: Rect,
    bounds: Option<Rect>,
    options: NodeOptions,
    children: Vec<Node>,
}

impl Serialize for Node {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Offset {
            left: i32,
            top: i32,
        }

        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("name", &self.name)?;
        map.serialize_entry("type", self.kind.label())?;
        map.serialize_entry("options", &self.options)?;
        if let Some(rect) = self.bounds {
            map.serialize_entry(
                "offset",
                &Offset {
                    left: rect.left,
                    top: rect.top,
                },
            )?;
            map.serialize_entry("size", &size(rect))?;
        }
        map.serialize_entry("relativePath", &self.relative)?;
        map.serialize_entry("children", &self.children)?;
        map.end()
    }
}

#[derive(Serialize)]
struct Size {
    width: i32,
    height: i32,
}

// Project the reference layer's alpha onto both axes. Fully transparent gutters
// give candidate cell edges without interpreting the content of individual items.
fn measure_scroll_layout(template: Rect, reference: &Raster) -> Option<ScrollLayout> {
    let mut columns = vec![false; reference.pixels.width() as usize];
    let mut rows = vec![false; reference.pixels.height() as usize];
    for (x, y, pixel) in reference.pixels.enumerate_pixels() {
        if pixel[3] != 0 {
            columns[x as usize] = true;
            rows[y as usize] = true;
        }
    }
    let (columns, step_x) = scroll_axis(
        &columns,
        reference.rect.left,
        template.left..template.right,
        false,
    )?;
    let (rows, step_y) = scroll_axis(
        &rows,
        reference.rect.top,
        template.top..template.bottom,
        true,
    )?;
    if columns.len() == 1 && rows.len() == 1 {
        return None;
    }

    // Some repeated states occupy a shorter rectangle than the template. Each
    // populated cell must start on the grid and span a full axis, with regular
    // spans already established across the reference as a whole.
    let mut at_end = false;
    for (row, y) in rows.iter().enumerate() {
        for (column, x) in columns.iter().enumerate() {
            let cell = Rect {
                left: x.start,
                top: y.start,
                right: x.end,
                bottom: y.end,
            };
            let observed = reference_cell_bounds(reference, cell);
            if row == 0 && column == 0 {
                if observed.is_some() {
                    return None;
                }
                continue;
            }
            if observed.is_none() && row + 1 == rows.len() {
                at_end = true;
                continue;
            }
            let bounds = observed?;
            if at_end
                || bounds.left != cell.left
                || bounds.top != cell.top
                || (bounds.right != cell.right && bounds.bottom != cell.bottom)
            {
                return None;
            }
        }
    }
    Some(ScrollLayout {
        columns: columns.len(),
        step_x,
        step_y,
        direction: if rows.len() == 1 {
            "horizontal"
        } else {
            "vertical"
        },
    })
}

fn scroll_axis(
    occupied: &[bool],
    origin: i32,
    template: Range<i32>,
    allow_clipped_last: bool,
) -> Option<(Vec<Range<i32>>, i32)> {
    let mut spans = Vec::new();
    let mut start = origin;
    for run in occupied.chunk_by(|a, b| a == b) {
        let end = start + run.len() as i32;
        if run[0] {
            spans.push(start..end);
        }
        start = end;
    }
    let first = spans.first()?;
    if first != &template {
        if first.start <= template.end {
            return None;
        }
        spans.insert(0, template.clone());
    }
    let size = template.end - template.start;
    let step = spans
        .get(1)
        .map_or(size, |next| next.start - template.start);
    for (index, span) in spans.iter().enumerate() {
        let span_size = span.end - span.start;
        let clipped_last =
            allow_clipped_last && index >= 2 && index + 1 == spans.len() && span_size < size;
        if span.start != template.start + index as i32 * step
            || (span_size != size && !clipped_last)
        {
            return None;
        }
    }
    Some((spans, step))
}

fn reference_cell_bounds(reference: &Raster, cell: Rect) -> Option<Rect> {
    let area = reference.rect;
    let mut bounds = None;
    for y in cell.top.max(area.top)..cell.bottom.min(area.bottom) {
        for x in cell.left.max(area.left)..cell.right.min(area.right) {
            if reference
                .pixels
                .get_pixel((x - area.left) as u32, (y - area.top) as u32)[3]
                == 0
            {
                continue;
            }
            let pixel = Rect {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            };
            bounds = Some(bounds.map_or(pixel, |rect: Rect| rect.union(pixel)));
        }
    }
    bounds
}

fn size(rect: Rect) -> Size {
    Size {
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    }
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let file = File::create(path).with_context(|| format!("写入 {}", path.display()))?;
    write_json_to(file, value)
}

pub fn write_json_to(output: impl Write, value: &impl Serialize) -> Result<()> {
    let mut file = BufWriter::new(output);
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(())
}

pub fn digest(psd: &Psd<'_>, directory: &Path, filename: &str, options: &Options) -> Result<Stats> {
    digest_with_rendering(psd, directory, filename, options, None, None)
}

pub fn digest_with_rendering(
    psd: &Psd<'_>,
    directory: &Path,
    filename: &str,
    options: &Options,
    requests: Option<&Requests>,
    rendering: Option<&Rendering>,
) -> Result<Stats> {
    let assets = directory.join(format!("{filename}-assets"));
    let mut digester = Digester {
        psd,
        assets: &assets,
        options,
        stats: Stats::default(),
        errors: Vec::new(),
        files: BTreeMap::new(),
        folders: BTreeMap::new(),
        group_bounds: Vec::new(),
        remaining_pixels: MAX_WORK_PIXELS,
        requests,
        rendering,
    };
    if !options.exclude.is_empty() {
        let mut paths = BTreeMap::new();
        collect_paths(psd, &psd.layers, "", &mut paths);
        for path in &options.exclude {
            ensure!(
                paths.get(path).copied() == Some(1),
                "--exclude 图层路径不存在或不唯一: {path:?}"
            );
        }
    }
    let infer = options.profile.is_complete() && !options.has_marked_content(psd, &psd.layers, "");
    if infer {
        digester.warn(
            "infer_untagged_document",
            "",
            "从未标记旧稿的可见图层推断图片和文字",
        );
    }
    let mut children = digester.walk(&psd.layers, "", "", infer, false);
    if !digester.errors.is_empty() {
        return Err(LayerErrors(digester.errors).into());
    }
    if children.is_empty() && !options.profile.is_digest() {
        return Err(NoExportableLayers.into());
    }
    if !options.profile.is_complete() && (children.len() != 1 || children[0].kind != Kind::Group) {
        if options.profile.is_digest() || options.keep_root {
            digester.warn(
                "unity_direct_children",
                "",
                "两项目当前导入器会把每个根直接子节点强制设为画布大小",
            );
        } else {
            digester.stats.unity_canvas_wrapper = true;
            digester.warn(
                "unity_canvas_wrapper",
                "",
                "仅在 JSON 增加 PsdCanvas 包装；PSD 图层树与切图路径不变",
            );
            children = vec![Node {
                name: "PsdCanvas".into(),
                kind: Kind::Group,
                relative: "PsdCanvas".into(),
                rect: psd.canvas,
                bounds: Some(psd.canvas),
                options: NodeOptions::default(),
                children,
            }];
        }
    }
    #[derive(Serialize)]
    struct Root {
        #[serde(rename = "type")]
        kind: &'static str,
        options: NodeOptions,
        size: Size,
        children: Vec<Node>,
    }

    let structure = directory.join(format!("{filename}-structure.json"));
    let root = Root {
        kind: "root",
        options: NodeOptions {
            exact_layout: options.profile.is_complete(),
            ..NodeOptions::default()
        },
        size: size(psd.canvas),
        children,
    };
    if options.profile.is_digest() {
        crate::digest_json::write(BufWriter::new(File::create(&structure)?), &root)?;
    } else {
        write_json(&structure, &serde_json::to_value(&root)?)?;
    }
    if !digester.stats.fonts.is_empty() {
        fs::write(
            directory.join(format!("{filename}-fonts.txt")),
            format!(
                "{FONT_HEADER}\r\n\r\n{}\r\n",
                digester.stats.fonts.join("\r\n")
            ),
        )?;
    }
    for diagnostic in &digester.stats.diagnostics {
        if matches!(
            diagnostic.code,
            "skipped_reference" | "smart_object_cache" | "vector_shape_cache"
        ) {
            eprintln!("  警告: 图层 {:?} {}", diagnostic.layer, diagnostic.message);
        }
    }
    let stats = digester.stats;
    Ok(stats)
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}/{name}")
    }
}

fn collect_paths(
    psd: &Psd<'_>,
    layers: &[Layer],
    parent: &str,
    paths: &mut BTreeMap<String, usize>,
) {
    for layer in layers {
        let path = join(parent, &psd.records[layer.record].name);
        *paths.entry(path.clone()).or_default() += 1;
        collect_paths(psd, &layer.children, &path, paths);
    }
}

struct Digester<'psd, 'data> {
    psd: &'psd Psd<'data>,
    assets: &'psd Path,
    options: &'psd Options,
    stats: Stats,
    errors: Vec<(String, anyhow::Error)>,
    files: BTreeMap<String, String>,
    folders: BTreeMap<String, String>,
    group_bounds: Vec<GroupBounds>,
    remaining_pixels: u64,
    requests: Option<&'psd Requests>,
    rendering: Option<&'psd Rendering>,
}

struct Siblings<'path> {
    source_parent: &'path str,
    resource_parent: &'path str,
    names: BTreeSet<String>,
    paths: SiblingPaths,
}

#[derive(Default)]
struct SiblingPaths {
    nodes: BTreeSet<(&'static str, String)>,
    assets: BTreeSet<String>,
    group_directories: BTreeSet<String>,
    button_directories: BTreeSet<String>,
}

impl SiblingPaths {
    fn reserve(
        &mut self,
        segment: String,
        kind: Kind,
        states: &[&str],
        profile: Profile,
        named_button: bool,
    ) -> Result<String> {
        let suffixes = if profile != Profile::DigestJsxbin {
            kind.asset_suffixes(states)
        } else {
            Vec::new()
        };
        for number in 1.. {
            let candidate = if number == 1 {
                segment.clone()
            } else {
                format!("{segment} ({number})")
            };
            let key = (
                kind.label(),
                if profile.is_complete() {
                    candidate.to_uppercase()
                } else {
                    candidate.clone()
                },
            );
            if self.nodes.contains(&key) {
                continue;
            }
            let directory = candidate.to_lowercase();
            if (named_button
                && (self.group_directories.contains(&directory)
                    || self.button_directories.contains(&directory)
                    || self.assets.contains(&directory)))
                || (kind == Kind::Group && self.button_directories.contains(&directory))
            {
                continue;
            }
            let files = suffixes
                .iter()
                .map(|suffix| format!("{candidate}{suffix}").to_lowercase())
                .collect::<Vec<_>>();
            if files.iter().any(|file| {
                self.assets.contains(file)
                    || self.button_directories.contains(file)
                    || (profile.is_complete() && self.group_directories.contains(file))
            }) || (profile.is_complete()
                && kind == Kind::Group
                && self.assets.contains(&directory))
            {
                continue;
            }
            check_segment(&candidate, 255)?;
            self.nodes.insert(key);
            self.assets.extend(files);
            if named_button {
                self.button_directories.insert(directory);
            } else if kind == Kind::Group {
                self.group_directories.insert(directory);
            }
            return Ok(candidate);
        }
        unreachable!()
    }
}

#[derive(Default)]
struct GroupBounds {
    completed: Option<Rect>,
    digest: Option<Rect>,
}

impl Digester<'_, '_> {
    fn charge_pixels(&mut self, rect: Rect) -> Result<()> {
        let (width, height) = rect.dimensions()?;
        self.remaining_pixels = self
            .remaining_pixels
            .checked_sub(u64::from(width) * u64::from(height))
            .ok_or(PixelBudgetExceeded)?;
        Ok(())
    }

    fn warn(&mut self, code: &'static str, layer: &str, message: impl Into<String>) {
        self.stats.diagnostics.push(Diagnostic {
            code,
            layer: layer.into(),
            message: message.into(),
        });
    }

    fn layer_error(&mut self, path: &str, error: anyhow::Error) {
        self.errors.push((path.to_owned(), error));
    }

    fn excluded(&mut self, path: &str, record: &Record<'_>) -> bool {
        if !self.options.is_excluded(path) {
            return false;
        }
        self.warn(
            "excluded_layer",
            path,
            "层仍保留在 PSD 中，不进入 Unity 导出包",
        );
        if !record.hidden && is_reference(&record.name) {
            self.warn("skipped_reference", path, "可见参考层已按排除设置跳过");
        }
        true
    }

    fn has_clipping(&self, layers: &[Layer], parent: &str, recursive: bool) -> bool {
        layers.iter().any(|layer| {
            let record = &self.psd.records[layer.record];
            let path = join(parent, &record.name);
            !record.hidden
                && !self.options.is_excluded(&path)
                && (record.clipping
                    || (recursive && self.has_clipping(&layer.children, &path, true)))
        })
    }

    fn walk(
        &mut self,
        layers: &[Layer],
        parent: &str,
        resource_parent: &str,
        infer: bool,
        toggle: bool,
    ) -> Vec<Node> {
        let mut nodes = Vec::new();
        let mut siblings = Siblings {
            source_parent: parent,
            resource_parent,
            names: BTreeSet::new(),
            paths: SiblingPaths::default(),
        };
        let scroll_widget = self.options.profile.is_complete() && is_scroll_widget(parent);
        for (index, layer) in layers.iter().enumerate() {
            let record = &self.psd.records[layer.record];
            let path = join(parent, &record.name);
            let state = toggle && toggle_state_layer(&record.name) && !is_reference(&record.name);
            let hidden_state = record.hidden
                && (state
                    || (scroll_widget && record.is_group() && widget_state_group(&record.name)));
            if self.excluded(&path, record) || (record.hidden && !hidden_state) {
                continue;
            }
            let node = match self.node(
                layer,
                &path,
                &mut siblings,
                &layers[index + 1..],
                infer || state,
                hidden_state,
            ) {
                Ok(Some(node)) => node,
                Ok(None) => continue,
                Err(error) => {
                    self.layer_error(&path, error);
                    continue;
                }
            };
            if self.options.profile == Profile::ProjectSafe
                && !siblings.names.insert(node.name.to_uppercase())
            {
                self.layer_error(&path, anyhow!("同级节点名称冲突"));
                continue;
            }
            if let (Some(group), Some(rect)) = (self.group_bounds.last_mut(), node.bounds) {
                group.completed = Some(
                    group
                        .completed
                        .map_or(rect, |completed| completed.union(rect)),
                );
            }
            self.stats.nodes += 1;
            nodes.push(node);
        }
        nodes
    }

    fn update_digest_bounds(&mut self, mut child: Rect) {
        for group in self.group_bounds.iter_mut().rev() {
            let union = group
                .completed
                .map_or(child, |completed| completed.union(child));
            if ![union.left, union.top, union.right, union.bottom].contains(&0) {
                group.digest = Some(union);
            }
            let Some(bounds) = group.digest else { break };
            child = bounds;
        }
    }

    fn node(
        &mut self,
        layer: &Layer,
        path: &str,
        siblings: &mut Siblings<'_>,
        below: &[Layer],
        infer: bool,
        hidden_state: bool,
    ) -> Result<Option<Node>> {
        let record = &self.psd.records[layer.record];
        let profile = self.options.profile;
        let (base, mut kind, layout) = classify_for(&record.name, record.is_group(), profile)?;
        let unnamed_text = profile.is_complete()
            && kind == Kind::Text
            && !record.is_group()
            && base.trim().is_empty();
        let legacy_name;
        let base = if unnamed_text {
            ensure!(record.tysh.is_some(), "缺少节点名，图层没有可编辑文字数据");
            legacy_name = match record.layer_id.filter(|id| *id > 0) {
                Some(id) => format!("LegacyTextLayer{id}"),
                None => format!("LegacyTextRecord{}", layer.record),
            };
            legacy_name.as_str()
        } else {
            base
        };
        let mut component = None;
        let mut editable_text = None;
        if profile.is_complete() {
            if infer && kind == Kind::Unmarked && !is_reference(&record.name) {
                kind = if record.tysh.is_some() {
                    Kind::Text
                } else {
                    Kind::Png
                };
                self.warn(
                    "inferred_layer_type",
                    path,
                    format!("按 {} 导出可见层", kind.label()),
                );
            }
            if kind == Kind::Group {
                component = group_component(base, &record.name);
                if component.is_none()
                    && (self.has_clipping(&layer.children, path, false)
                        || record.check_renderable().is_err())
                {
                    kind = Kind::Png;
                    self.warn(
                        "composited_group",
                        path,
                        "将依赖组内合成的图层导出为一张 Sprite",
                    );
                }
            }
            if kind == Kind::Text {
                match self.editable_text(record, base) {
                    Ok(text) => editable_text = Some(text),
                    Err(error) => {
                        kind = Kind::Png;
                        self.warn("rasterized_text", path, format!("保留文字像素：{error:#}"));
                    }
                }
            }
        }
        if kind == Kind::Unmarked {
            if is_reference(&record.name) {
                self.warn(
                    "skipped_reference",
                    path,
                    "可见参考层缺少导出标记，已跳过。需要导出时请添加 =PNG 等标记",
                );
            } else {
                self.warn(
                    "unmarked_layer",
                    path,
                    "无可识别导出后缀，按 Digest 规则跳过",
                );
            }
            return Ok(None);
        }
        let mut name = base.replace(['{', '}', '|'], "_");
        if profile.is_complete() {
            name = unique_project_name(project_name(&name), kind, &mut siblings.names);
            if unnamed_text {
                self.warn(
                    "unnamed_legacy_text",
                    path,
                    format!("旧稿文字缺少节点名，导出节点名为 {name:?}"),
                );
            } else if name != base {
                self.warn(
                    "normalized_node_name",
                    path,
                    format!("导出节点名为 {name:?}"),
                );
            }
        }
        let segment = resource_segment(&name, kind, profile)?;
        let mut named_states = BTreeMap::new();
        let states = if kind == Kind::Button && profile != Profile::DigestJsxbin {
            if record.is_group() {
                layer
                    .children
                    .iter()
                    .filter_map(|child| {
                        let name = &self.psd.records[child.record].name;
                        let state = self.state(name)?;
                        let state_path = join(path, name);
                        if self.options.is_excluded(&state_path) {
                            return None;
                        }
                        if let Some(stem) = self.button_state_image_name(child, &state_path) {
                            named_states.insert(state, stem);
                        }
                        Some(state)
                    })
                    .collect::<Vec<_>>()
            } else {
                vec!["normal"]
            }
        } else {
            Vec::new()
        };
        // Reserve the legacy state names as well, so unrelated cuts keep their existing paths.
        let segment =
            siblings
                .paths
                .reserve(segment, kind, &states, profile, !named_states.is_empty())?;
        let relative = join(siblings.resource_parent, &segment);
        let button_paths = if named_states.is_empty() {
            BTreeMap::new()
        } else {
            states
                .into_iter()
                .map(|state| {
                    let path = named_states.get(state).map_or_else(
                        || legacy_button_filename(&relative, state),
                        |stem| format!("{relative}/{state}/{stem}.png"),
                    );
                    (state, path)
                })
                .collect()
        };
        let mut options = NodeOptions {
            layout,
            component,
            hidden_state,
            ..NodeOptions::default()
        };
        let mut children = Vec::new();
        let mut digest_rect = None;
        let rect = match kind {
            Kind::Group => {
                if component.is_none() && record.name.contains('=') {
                    self.warn(
                        "unity_group_only",
                        path,
                        "按普通组导出，Unity 不会自动安装后缀对应的组件",
                    );
                }
                if profile.is_digest() {
                    self.group_bounds.push(GroupBounds::default());
                }
                let infer_children = infer
                    || (profile.is_complete()
                        && (matches!(component, Some("toggle" | "scrollView"))
                            || self.has_clipping(&layer.children, path, true))
                        && !self
                            .options
                            .has_marked_content(self.psd, &layer.children, path));
                children = self.walk(
                    &layer.children,
                    path,
                    &relative,
                    infer_children,
                    component == Some("toggle"),
                );
                if profile.is_digest() {
                    digest_rect = self
                        .group_bounds
                        .pop()
                        .context("缺少 Digest 组状态")?
                        .digest;
                }
                record.check_renderable()?;
                if component == Some("scrollView") {
                    options.scroll_layout = self.expand_scroll_view(layer, path, &mut children)?;
                }
                // Hidden template states are available to Unity without growing the authored slot.
                let scroll_widget = profile.is_complete() && is_scroll_widget(path);
                let rect = children
                    .iter()
                    .filter(|node| !scroll_widget || !node.options.hidden_state)
                    .map(|node| node.rect)
                    .reduce(Rect::union);
                let Some(rect) = rect else {
                    self.warn("empty_group", path, "空导出组已剪除");
                    return Ok(None);
                };
                if profile.is_digest() && digest_rect != Some(rect) {
                    self.warn(
                        "digest_legacy_group_bounds",
                        path,
                        "按原脚本保留零坐标导致的缺失或旧组边界；项目导入建议用 project-safe",
                    );
                }
                rect
            }
            Kind::Text => {
                let (text, rect) = match editable_text {
                    Some(text) => text,
                    None => self.editable_text(record, &name)?,
                };
                if !self.stats.fonts.contains(&text.font) {
                    self.stats.fonts.push(text.font.clone());
                }
                options.layer = LayerOptions::Text(text);
                self.stats.text_layers += 1;
                rect
            }
            Kind::Png | Kind::Jpg(_) => {
                ensure!(
                    !profile.is_digest() || matches!(kind, Kind::Png),
                    "离线无法复现 Photoshop JPEG 编码，请用 Photoshop 或 project-safe 近似质量导出"
                );
                let error_count = self.errors.len();
                let raster = self.render_cut(layer, path, below, siblings.source_parent, infer)?;
                if self.errors.len() != error_count {
                    return Ok(None);
                }
                if raster.is_none() && profile.is_complete() {
                    self.warn("empty_layer", path, "图层没有非透明像素");
                    return Ok(None);
                }
                let raster = raster.context("图层没有非透明像素")?;
                if record.is_group() && !profile.is_complete() {
                    self.warn(
                        "group_composite",
                        path,
                        "使用 Rust 普通 Alpha 合成；不保证与 Photoshop 逐像素一致",
                    );
                }
                let filename = format!("{relative}.{}", kind.label());
                let destination = self.asset(&filename, path)?;
                if let Kind::Jpg(quality) = kind {
                    options.layer = LayerOptions::Jpg(quality);
                    self.warn(
                        "jpeg_approximation",
                        path,
                        "JPG 以白底压平，质量近似映射，不保证与 Photoshop JPEG 相同",
                    );
                    save_jpg(&destination, &raster.pixels, quality)?;
                } else {
                    save_rgba(&destination, &raster.pixels)?;
                }
                self.stats.images += 1;
                raster.rect
            }
            Kind::Button => {
                let Some((rect, states)) = self.button(layer, path, &relative, &button_paths)?
                else {
                    return Ok(None);
                };
                options.layer = LayerOptions::Button {
                    states,
                    paths: button_paths,
                };
                self.stats.buttons += 1;
                rect
            }
            Kind::Unmarked => unreachable!(),
        };
        if kind != Kind::Group {
            self.update_digest_bounds(rect);
            digest_rect = Some(rect);
        }
        Ok(Some(Node {
            name,
            kind,
            relative,
            rect,
            bounds: if profile.is_digest() {
                digest_rect
            } else {
                Some(rect)
            },
            options,
            children,
        }))
    }

    // Reference1 contributes the size of the designed viewport, even when its
    // pixels are excluded from the Unity package. PSD group bounds may be full-canvas.
    fn expand_scroll_view(
        &mut self,
        layer: &Layer,
        path: &str,
        children: &mut [Node],
    ) -> Result<Option<ScrollLayout>> {
        let find_group = |layers: &[Layer], name: &str| {
            layers.iter().position(|layer| {
                let record = &self.psd.records[layer.record];
                record.is_group() && !record.hidden && record.name == name
            })
        };
        let Some(viewport_index) = find_group(&layer.children, "Viewport") else {
            return Ok(None);
        };
        let source_viewport = &layer.children[viewport_index];
        let Some(content_index) = find_group(&source_viewport.children, "Content") else {
            return Ok(None);
        };
        let source_content = &source_viewport.children[content_index];
        let Some(viewport) = children
            .iter_mut()
            .find(|node| node.name == "Viewport" && node.kind == Kind::Group)
        else {
            return Ok(None);
        };
        let Some(content) = viewport
            .children
            .iter_mut()
            .find(|node| node.name == "Content" && node.kind == Kind::Group)
        else {
            return Ok(None);
        };
        let template_rect =
            if source_viewport.children.len() == 1 && source_content.children.len() == 2 {
                content
                    .children
                    .iter()
                    .find(|node| node.kind == Kind::Group && scroll_widget_name(path, &node.name))
                    .map(|template| template.rect)
            } else {
                None
            };
        let mut layout = None;
        let mut rect = content.rect;
        for reference in &source_content.children {
            let record = &self.psd.records[reference.record];
            if record.hidden
                || record.is_group()
                || !is_reference(&record.name)
                || record.check_raster_renderable(false).is_err()
            {
                continue;
            }
            self.charge_pixels(record.rect)?;
            if let Some(raster) = record
                .rendered()
                .with_context(|| format!("读取视口参考层 {:?}", record.name))?
            {
                rect = rect.union(raster.rect);
                if record.name.eq_ignore_ascii_case("Reference1=PNG")
                    && let Some(template) = template_rect
                {
                    layout = measure_scroll_layout(template, &raster);
                }
            }
        }
        if rect != content.rect {
            self.warn(
                "viewport_preview_bounds",
                path,
                "视口边界根据样板及参考层的像素范围计算",
            );
            content.rect = rect;
            content.bounds = Some(rect);
            viewport.rect = viewport.rect.union(rect);
            viewport.bounds = Some(viewport.rect);
        }
        Ok(layout)
    }

    fn editable_text(&mut self, record: &Record<'_>, name: &str) -> Result<(TextOptions, Rect)> {
        let profile = self.options.profile;
        ensure!(!record.is_group(), "=Text 不可用于图组");
        let stroke = record.text_stroke(!profile.is_digest())?;
        let text = record.text(!profile.is_digest())?;
        let mut text = text_options(&text, record.opacity, profile)?;
        ensure!(
            !name.contains("Input") || (stroke.is_none() && text.rich_contents.is_none()),
            "输入框暂不支持混色或文字图层描边"
        );
        text.stroke = stroke;
        self.charge_pixels(record.rect)?;
        Ok((text, record.text_bounds()?.context("文字无可用缓存像素")?))
    }

    fn state(&self, name: &str) -> Option<&'static str> {
        let name = if self.options.profile.is_complete() {
            let name = name.trim();
            name.rsplit_once('=')
                .filter(|(_, suffix)| suffix.trim().eq_ignore_ascii_case("png"))
                .map_or(name, |(base, _)| base.trim())
        } else {
            name
        };
        button_state(name)
    }

    fn render_cut(
        &mut self,
        layer: &Layer,
        path: &str,
        below: &[Layer],
        parent: &str,
        infer: bool,
    ) -> Result<Option<Raster>> {
        let record = &self.psd.records[layer.record];
        let result = (|| {
            if self.options.profile.is_complete()
                && let Some(color) = record.shape_cache_color()?
            {
                self.charge_pixels(record.rect)?;
                let raster = record.rendered_shape_cache(self.psd.canvas, color)?;
                self.warn(
                    "vector_shape_cache",
                    path,
                    "已使用 PSD 保存的纯色形状像素缓存",
                );
                return Ok(raster);
            }
            self.render(layer, path, None)
        })();
        let error = match result {
            Err(error)
                if self.options.profile.is_complete() && !error.is::<PixelBudgetExceeded>() =>
            {
                error
            }
            result => return result,
        };
        if let Some(rendering) = self.rendering {
            let raster = rendering.raster(layer.record)?;
            if let Some(raster) = &raster {
                self.charge_pixels(raster.rect)?;
            }
            self.warn(
                if record.backdrop_blend || record.clipping {
                    "photoshop_backdrop"
                } else {
                    "photoshop_layer"
                },
                path,
                format!("已用 Photoshop 保留图层画面：{error:#}"),
            );
            return Ok(raster);
        }
        let Some(requests) = self.requests else {
            return Err(error);
        };
        let mut backdrop = Vec::new();
        let mut excluded = BTreeSet::new();
        self.collect_render_exclusions(&layer.children, path, &mut excluded)?;
        if record.backdrop_blend || record.clipping {
            for candidate in below {
                let background = &self.psd.records[candidate.record];
                let candidate_path = join(parent, &background.name);
                if background.hidden || self.options.is_excluded(&candidate_path) {
                    continue;
                }
                let kind = classify_for(
                    &background.name,
                    background.is_group(),
                    self.options.profile,
                )?
                .1;
                if infer || kind != Kind::Unmarked {
                    backdrop.push(background.layer_id.context("底图缺少 Photoshop 图层 ID")?);
                    self.collect_render_exclusions(
                        &candidate.children,
                        &candidate_path,
                        &mut excluded,
                    )?;
                } else if record.clipping && !background.clipping {
                    bail!("剪贴蒙版的基底层不在导出范围：{candidate_path}");
                }
            }
            ensure!(
                !backdrop.is_empty(),
                "混合图层缺少参与导出的底图：{error:#}"
            );
        }
        requests.add(
            layer.record,
            record
                .layer_id
                .with_context(|| format!("缺少 Photoshop 图层 ID：{error:#}"))?,
            backdrop,
            excluded,
        );
        Err(error).context(PhotoshopRequired)
    }

    fn collect_render_exclusions(
        &self,
        layers: &[Layer],
        parent: &str,
        excluded: &mut BTreeSet<i32>,
    ) -> Result<()> {
        for layer in layers {
            let record = &self.psd.records[layer.record];
            let path = join(parent, &record.name);
            if self.options.is_excluded(&path) {
                if !record.hidden {
                    excluded.insert(record.layer_id.context("排除层缺少 Photoshop 图层 ID")?);
                }
            } else if !record.hidden {
                self.collect_render_exclusions(&layer.children, &path, excluded)?;
            }
        }
        Ok(())
    }

    fn render(
        &mut self,
        layer: &Layer,
        path: &str,
        base: Option<Raster>,
    ) -> Result<Option<Raster>> {
        let record = &self.psd.records[layer.record];
        if !record.is_group() {
            record.check_raster_renderable(self.options.use_smart_object_cache)?;
            self.charge_pixels(record.rect)?;
            if let Some(mask) = record.active_mask_rect() {
                self.charge_pixels(mask)?;
            }
            let raster = record.rendered().with_context(|| {
                if record.smart_object {
                    "解码智能对象像素缓存"
                } else {
                    "渲染像素层"
                }
            })?;
            if record.smart_object {
                ensure!(raster.is_some(), "智能对象的像素缓存没有可见像素");
                self.warn(
                    "smart_object_cache",
                    path,
                    "已使用 PSD 内保存的智能对象像素缓存。请用 Photoshop 核对缓存是否与所需画面一致",
                );
            }
            return match (base, raster) {
                (Some(base), Some(raster)) => {
                    self.charge_pixels(base.rect.union(raster.rect))?;
                    Ok(Some(base.overlay(raster)?))
                }
                (base, raster) => Ok(base.or(raster)),
            };
        }
        let mut result = base;
        for child in layer.children.iter().rev() {
            let child_record = &self.psd.records[child.record];
            let child_path = join(path, &child_record.name);
            if !self.excluded(&child_path, child_record) && !child_record.hidden {
                result = match self.render(child, &child_path, result) {
                    Ok(raster) => raster,
                    Err(error) if self.options.profile.is_complete() => {
                        return Err(error).with_context(|| format!("合成图层 {child_path:?}"));
                    }
                    Err(error) => {
                        self.layer_error(&child_path, error);
                        None
                    }
                };
            }
        }
        record.check_renderable()?;
        Ok(result)
    }

    // Only a single visible, explicitly named PNG supplies an unambiguous source filename.
    fn button_state_image_name(&self, layer: &Layer, path: &str) -> Option<String> {
        let profile = self.options.profile;
        let mut visible = layer.children.iter().filter_map(|child| {
            let record = &self.psd.records[child.record];
            (!record.hidden && !self.options.is_excluded(&join(path, &record.name)))
                .then_some(record)
        });
        let image = visible.next()?;
        if visible.next().is_some() || image.is_group() || image.tysh.is_some() {
            return None;
        }
        let (stem, Kind::Png, _) = classify_for(&image.name, false, profile).ok()? else {
            return None;
        };
        let stem =
            resource_segment(&stem.replace(['{', '}', '|'], "_"), Kind::Png, profile).ok()?;
        check_segment(
            &format!("{stem}.png"),
            if profile.is_digest() { 255 } else { 250 },
        )
        .ok()?;
        Some(stem)
    }

    fn button(
        &mut self,
        layer: &Layer,
        path: &str,
        relative: &str,
        button_paths: &BTreeMap<&str, String>,
    ) -> Result<Option<(Rect, Vec<&'static str>)>> {
        let record = &self.psd.records[layer.record];
        if !record.is_group() {
            ensure!(
                self.options.profile != Profile::DigestJsxbin,
                "=Button 必须是图组。请建立同名图组，把常态图层放入其中并命名为 Normal"
            );
            ensure!(
                record.tysh.is_none(),
                "单层按钮需要像素内容。请把可编辑按钮文字放在独立的 =Text 层中"
            );
            let raster = self
                .render_cut(layer, path, &[], "", false)?
                .context("按钮 Normal 状态无非透明像素")?;
            let destination = self.asset(&legacy_button_filename(relative, "normal"), path)?;
            save_rgba(&destination, &raster.pixels)?;
            self.stats.button_states += 1;
            self.warn("single_layer_button", path, "单层按钮已导出为 Normal 状态");
            return Ok(Some((raster.rect, vec!["normal"])));
        }
        let error_count = self.errors.len();
        if let Err(error) = record.check_renderable() {
            self.layer_error(path, error);
        }
        let mut seen_states = BTreeSet::new();
        let mut rasters = Vec::new();
        let mut total_pixels = 0u64;
        let mut has_visible_state = false;
        for child in &layer.children {
            let record = &self.psd.records[child.record];
            let child_path = join(path, &record.name);
            if self.excluded(&child_path, record) {
                continue;
            }
            let Some(state) = self.state(&record.name) else {
                let message = "请将文案和独立图标移到按钮组外";
                if self.options.profile.is_digest() {
                    self.layer_error(
                        &child_path,
                        anyhow!("Digest 按钮内存在非状态图层。{message}"),
                    );
                } else if !record.hidden && is_reference(&record.name) {
                    self.warn(
                        "skipped_reference",
                        &child_path,
                        "按钮内的可见参考层已跳过。需要导出时请移到按钮组外",
                    );
                } else {
                    self.warn("button_ignored_child", &child_path, message);
                }
                continue;
            };
            if !seen_states.insert(state) {
                self.layer_error(
                    &child_path,
                    anyhow!("重复按钮状态 {state}。每种状态应只有一层"),
                );
                continue;
            }
            has_visible_state |= !record.hidden;
            let state_errors = self.errors.len();
            let raster = match self.render_cut(child, &child_path, &[], path, false) {
                Ok(_) if self.errors.len() != state_errors => continue,
                Ok(Some(raster)) => raster,
                Ok(None) => {
                    self.layer_error(&child_path, anyhow!("按钮状态 {state} 无非透明像素"));
                    continue;
                }
                Err(error) => {
                    self.layer_error(&child_path, error);
                    continue;
                }
            };
            if record.is_group() {
                self.warn(
                    "group_composite",
                    &child_path,
                    "按钮状态组使用 Rust 普通 Alpha 合成",
                );
            }
            total_pixels += u64::from(raster.pixels.width()) * u64::from(raster.pixels.height());
            ensure!(total_pixels <= 16_777_216, "单按钮状态总像素超限");
            rasters.push((state, raster));
        }
        if !seen_states.contains("normal") {
            self.layer_error(
                path,
                anyhow!("按钮缺少 Normal 状态。请添加名为 Normal 的常态图层"),
            );
        } else if self.options.profile.is_digest() && !has_visible_state {
            self.layer_error(
                path,
                anyhow!("Digest 按钮没有可见状态。请至少显示一个状态图层"),
            );
        }
        if self.errors.len() != error_count {
            return Ok(None);
        }
        let rect = rasters
            .iter()
            .map(|(_, raster)| raster.rect)
            .reduce(Rect::union)
            .context("按钮状态为空")?;
        if rasters.iter().any(|(_, raster)| raster.rect != rect) {
            ensure!(
                !self.options.profile.is_digest(),
                "Digest 按钮状态边界不一致。请将各状态对齐到相同的画布位置和尺寸"
            );
            self.warn(
                "button_union_bounds",
                path,
                "状态按画布绝对坐标补透明边到同一框，区别于原 JSX 的逐状态左上对齐",
            );
        }
        let mut states = Vec::with_capacity(rasters.len());
        for (state, raster) in rasters {
            if raster.rect != rect {
                self.charge_pixels(rect)?;
            }
            let legacy;
            let filename = match button_paths.get(state) {
                Some(filename) => filename,
                None => {
                    legacy = legacy_button_filename(relative, state);
                    &legacy
                }
            };
            let destination = self.asset(filename, path)?;
            save_rgba(&destination, &raster.pad(rect)?.pixels)?;
            self.stats.button_states += 1;
            states.push(state);
        }
        Ok(Some((rect, states)))
    }

    fn asset(&mut self, filename: &str, layer: &str) -> Result<std::path::PathBuf> {
        let mut prefix = String::new();
        let mut parts = filename.split('/').peekable();
        while let Some(part) = parts.next() {
            check_segment(
                part,
                if self.options.profile.is_digest() {
                    255
                } else {
                    250
                },
            )?;
            prefix = join(&prefix, part);
            let key = prefix.to_uppercase();
            if let Some(previous) = self.files.get(&key) {
                bail!("切图路径冲突: {prefix:?}，图层 {previous:?} 与 {layer:?}");
            }
            if parts.peek().is_some() {
                let existing = self.folders.entry(key).or_insert_with(|| prefix.clone());
                ensure!(
                    existing == &prefix,
                    "大小写不同的切图目录冲突: {prefix:?}, {existing:?}"
                );
            } else {
                ensure!(
                    !self.folders.contains_key(&key),
                    "切图路径与目录冲突: {prefix:?}"
                );
                self.files.insert(key, layer.into());
            }
        }
        let path = self.assets.join(filename);
        fs::create_dir_all(path.parent().context("切图路径没有父目录")?)?;
        Ok(path)
    }
}

pub fn legacy_button_filename(relative: &str, state: &str) -> String {
    format!("{relative}--{state}.png")
}

pub fn save_rgba(path: &Path, source: &RgbaImage) -> Result<()> {
    save_png(
        path,
        source.as_raw(),
        source.width(),
        source.height(),
        ExtendedColorType::Rgba8,
    )
}

pub fn save_png(
    path: &Path,
    source: &[u8],
    width: u32,
    height: u32,
    color: ExtendedColorType,
) -> Result<()> {
    let mut file = BufWriter::new(File::create(path)?);
    PngEncoder::new(&mut file).write_image(source, width, height, color)?;
    file.flush()?;
    Ok(())
}

fn save_jpg(path: &Path, source: &RgbaImage, quality: u8) -> Result<()> {
    let quality = if quality == 0 {
        100
    } else {
        (25 + u16::from(quality) * 75 / 12) as u8
    };
    let rgb = RgbImage::from_fn(source.width(), source.height(), |col, row| {
        let [red, green, blue, alpha] = source.get_pixel(col, row).0;
        Rgb([red, green, blue].map(|color| {
            ((u16::from(color) * u16::from(alpha) + 255 * (255 - u16::from(alpha)) + 127) / 255)
                as u8
        }))
    });
    let mut file = BufWriter::new(File::create(path)?);
    JpegEncoder::new_with_quality(&mut file, quality).encode_image(&rgb)?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ag_psd::psd::{Font, TextStyleRun};

    #[test]
    fn scroll_widget_states_require_the_authored_template_hierarchy() {
        assert!(is_scroll_widget(
            "PanelBounty/SVTasks=ScrollView/Viewport/Content/WidgetBountyItem"
        ));
        assert!(!is_scroll_widget(
            "PanelBounty/SVTasks=ScrollView/Viewport/Content/Item1"
        ));
        assert!(!is_scroll_widget(
            "PanelBounty/SVTasks/Viewport/Content/WidgetBountyItem"
        ));
        assert!(!is_scroll_widget(
            "PanelBounty/SVTasks=ScrollView/Viewport/Content/WidgetOtherItem"
        ));
        assert!(widget_state_group("RtClaimTaskState"));
        assert!(!widget_state_group("Reference1"));
    }

    #[test]
    fn scroll_layout_recovers_gutters_and_rejects_an_occupied_template_slot() {
        let template = Rect {
            left: 40,
            top: 20,
            right: 44,
            bottom: 24,
        };
        let reference_rect = Rect {
            left: 40,
            top: 20,
            right: 56,
            bottom: 31,
        };
        let mut reference = Raster {
            rect: reference_rect,
            pixels: RgbaImage::new(16, 11),
        };
        let opaque = image::Rgba([0, 0, 0, 255]);
        for y in [0, 7] {
            for x in [0, 6, 12] {
                if x != 0 || y != 0 {
                    let height = if x == 6 && y == 0 { 3 } else { 4 };
                    for dy in 0..height {
                        for dx in 0..4 {
                            reference.pixels.put_pixel(x + dx, y + dy, opaque);
                        }
                    }
                }
            }
        }
        let options = NodeOptions {
            scroll_layout: measure_scroll_layout(template, &reference),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(options).unwrap()["scrollLayout"],
            serde_json::json!({"columns": 3, "stepX": 6, "stepY": 7, "direction": "vertical"})
        );
        reference.pixels.put_pixel(0, 0, opaque);
        assert_eq!(measure_scroll_layout(template, &reference), None);
        reference.pixels.put_pixel(0, 0, image::Rgba([0; 4]));
        reference.pixels.put_pixel(4, 7, opaque);
        assert_eq!(measure_scroll_layout(template, &reference), None);
        reference.pixels.put_pixel(4, 7, image::Rgba([0; 4]));
        for x in 6..10 {
            reference.pixels.put_pixel(x, 0, image::Rgba([0; 4]));
        }
        assert_eq!(measure_scroll_layout(template, &reference), None);
    }

    #[test]
    fn scroll_layout_measures_first_to_second_slot_in_a_single_row() {
        let template = Rect {
            left: 40,
            top: 20,
            right: 44,
            bottom: 24,
        };
        let reference = Raster {
            rect: Rect {
                left: 46,
                top: 20,
                right: 50,
                bottom: 24,
            },
            pixels: RgbaImage::from_pixel(4, 4, image::Rgba([0, 0, 0, 255])),
        };
        assert_eq!(
            measure_scroll_layout(template, &reference),
            Some(ScrollLayout {
                columns: 2,
                step_x: 6,
                step_y: 4,
                direction: "horizontal",
            })
        );
    }

    #[test]
    fn digest_accepts_alternate_font_only_on_line_breaks() {
        let primary = TextStyle {
            font: Some(Font {
                name: "ArialMT".into(),
                script: None,
                font_type: None,
                synthetic: None,
            }),
            ..Default::default()
        };
        let fallback = TextStyle {
            font: Some(Font {
                name: "AdobeHeitiStd-Regular".into(),
                script: None,
                font_type: None,
                synthetic: None,
            }),
            ..Default::default()
        };
        let mut text = LayerTextData {
            text: "A\u{2028}汉😀".into(),
            style_runs: Some(vec![
                TextStyleRun {
                    length: 1.0,
                    style: primary.clone(),
                },
                TextStyleRun {
                    length: 1.0,
                    style: fallback,
                },
                TextStyleRun {
                    length: 3.0,
                    style: primary,
                },
            ]),
            ..Default::default()
        };
        let shared = TextStyle::default();
        assert_eq!(digest_text_font(&text, &shared).unwrap(), "ArialMT");
        text.text = "AB汉😀".into();
        assert!(digest_text_font(&text, &shared).is_err());
    }

    #[test]
    fn digest_names_only_strip_the_final_image_prefix() {
        assert_eq!(
            resource_segment("ImgKnightArray", Kind::Png, Profile::ProjectSafe).unwrap(),
            "KnightArray"
        );
        assert_eq!(
            resource_segment("ImgKnightArray", Kind::Group, Profile::ProjectSafe).unwrap(),
            "ImgKnightArray"
        );
        assert_eq!(
            resource_segment("ImgImgIcon", Kind::Png, Profile::ProjectSafe).unwrap(),
            "ImgIcon"
        );
        assert_eq!(
            resource_segment("c_shared", Kind::Png, Profile::ProjectSafe).unwrap(),
            "c_shared"
        );
        assert!(resource_segment("ImgNUL", Kind::Png, Profile::ProjectSafe).is_err());
        assert!(safe_segment("../image").is_err());
        assert!(safe_segment("COM¹.png").is_err());
    }

    #[test]
    fn tags_keep_unknown_groups_and_extract_anchor_and_pivot() {
        let (name, kind, options) = classify_for(
            "ImgTitle=PNG[anchor:lt,pivot:cm]",
            false,
            Profile::ProjectSafe,
        )
        .unwrap();
        assert_eq!(name, "ImgTitle");
        assert!(kind == Kind::Png);
        assert_eq!(
            options,
            vec![
                (
                    "anchor",
                    Axes {
                        x: "left",
                        y: "top"
                    }
                ),
                (
                    "pivot",
                    Axes {
                        x: "center",
                        y: "middle"
                    }
                )
            ]
        );
        let (name, kind) = classify("SVList=ScrollView", true).unwrap();
        assert_eq!(name, "SVList=ScrollView");
        assert!(kind == Kind::Group);
    }
}
