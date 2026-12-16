use std::collections::BTreeSet;
use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use image::{ImageFormat, ImageReader, Limits, RgbaImage, imageops};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::export::{self, Kind, Options};
use crate::photocraft::PhotoCraft;
use crate::psd::{MAX_FILE, Psd, Raster, Rect};
use crate::{normalize, read_limited, sha256};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Orientation {
    Landscape,
    Portrait,
}

/// 尺寸是设计像素。缺省横版兼容旧布局，显式宽高使用 PSD 读取器相同的边长与面积预算。
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Canvas {
    #[serde(default, deserialize_with = "present")]
    orientation: Option<Orientation>,
    #[serde(default, deserialize_with = "present")]
    width: Option<i32>,
    #[serde(default, deserialize_with = "present")]
    height: Option<i32>,
}

// 只有缺省字段才能使用基准；上游传入 null 时要求修复规格。
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl Canvas {
    fn resolve(&self) -> Result<Rect> {
        let (width, height) = match (self.width, self.height) {
            (None, None) => match self.orientation.unwrap_or(Orientation::Landscape) {
                Orientation::Landscape => (1920, 1080),
                Orientation::Portrait => (1080, 1920),
            },
            (Some(w), Some(h)) => (w, h),
            _ => bail!("canvas.width 和 canvas.height 必须同时填写"),
        };
        ensure!(width > 0 && height > 0, "画布宽高必须为正整数");
        let matches = match self.orientation {
            Some(Orientation::Portrait) => width < height,
            Some(Orientation::Landscape) => width > height,
            None => true,
        };
        ensure!(matches, "画布方向与策划宽高冲突: {width}×{height}");
        let rect = Rect {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        rect.dimensions().context("画布超出 PSD 可用尺寸")?;
        Ok(rect)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    version: u32,
    #[serde(default)]
    canvas: Canvas,
    layers: Vec<LayerPlan>,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum LayerPlan {
    Group {
        name: String,
        visible: Option<bool>,
        #[serde(default)]
        preview_only: bool,
        children: Vec<LayerPlan>,
    },
    Image {
        name: String,
        visible: Option<bool>,
        #[serde(default)]
        preview_only: bool,
        asset: PathBuf,
        x: i32,
        y: i32,
        size: Option<[u32; 2]>,
    },
    Text {
        name: String,
        visible: Option<bool>,
        #[serde(default)]
        preview_only: bool,
        x: i32,
        y: i32,
        #[serde(rename = "box")]
        text_box: Option<[i32; 2]>,
        text: String,
        font: Option<String>,
        size: f64,
        color: String,
        tracking: Option<i32>,
        leading: Option<f64>,
    },
}

impl LayerPlan {
    fn properties(&self) -> (&str, Option<bool>, bool) {
        match self {
            Self::Group {
                name,
                visible,
                preview_only,
                ..
            }
            | Self::Image {
                name,
                visible,
                preview_only,
                ..
            }
            | Self::Text {
                name,
                visible,
                preview_only,
                ..
            } => (name, *visible, *preview_only),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AssetUse {
    layer: String,
    asset: PathBuf,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    resize: Option<Resize>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Resize {
    source: [u32; 2],
    output: [u32; 2],
    filter: String,
    non_uniform: bool,
}

struct Expected {
    name: String,
    visible: bool,
    kind: ExpectedKind,
}

enum ExpectedKind {
    Group(Vec<Expected>),
    Text {
        text: String,
        font: String,
        size: f64,
        color: [u8; 3],
        tracking: Option<i32>,
        leading: Option<f64>,
    },
    Image(Rect),
}

pub fn executable(explicit: Option<&Path>) -> Result<PathBuf> {
    let configured = std::env::var_os("PHOTOCRAFT_CLI").map(PathBuf::from);
    if let Some(path) = explicit.or(configured.as_deref()) {
        let path = fs::canonicalize(path)
            .with_context(|| format!("找不到 PhotoCraft CLI: {}", path.display()))?;
        ensure!(path.is_file(), "--photocraft 必须指向可执行文件");
        #[cfg(windows)]
        ensure!(
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
            "--photocraft 只接受 .exe，不执行命令脚本"
        );
        return Ok(path);
    }
    let filename = if cfg!(windows) {
        "photocraft-cli.exe"
    } else {
        "photocraft-cli"
    };
    if let Some(path) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(filename))
            .find(|path| path.is_file())
    }) {
        return Ok(fs::canonicalize(path)?);
    }
    bail!("build 需要 PhotoCraft CLI；使用 --photocraft 指定路径，或设置 PHOTOCRAFT_CLI")
}

pub fn package(
    path: &Path,
    stage: &Path,
    bundle: &Path,
    filename: &str,
    executable: &Path,
    asset_root: Option<&Path>,
    options: &Options,
) -> Result<Value> {
    let file_bytes = read_limited(path, 1024 * 1024)?;
    let layout: Layout = serde_json::from_slice(
        file_bytes
            .strip_prefix(b"\xef\xbb\xbf")
            .unwrap_or(&file_bytes),
    )
    .context("读取布局 JSON")?;
    ensure!(layout.version == 1, "布局仅支持 version: 1");
    let mut count = 0;
    let canvas = layout.canvas.resolve()?;
    validate(&layout.layers, "", None, 0, &mut count, canvas)?;
    let input_root =
        fs::canonicalize(asset_root.unwrap_or(path.parent().context("布局缺少父目录")?))
            .context("读取授权素材目录")?;
    ensure!(input_root.is_dir(), "素材根不是目录");
    let work = stage.join("engine");
    fs::create_dir(&work)?;
    let mut client = PhotoCraft::start(executable, &work)?;
    client.request(
        "doc.new",
        json!({"width": canvas.right, "height": canvas.bottom, "resolution": 72, "background": "transparent"}),
    )?;
    let start = client.request("doc.inspect", json!({}))?;
    let blank = start["activeLayer"]
        .as_u64()
        .context("不能定位新文档的空白层")?;
    let mut builder = Builder {
        client,
        canvas,
        root: &input_root,
        work: &work,
        blank,
        serial: 0,
        assets: Vec::new(),
        exclusions: Vec::new(),
    };
    let expected = builder.layers(&layout.layers, "", None, false)?;
    builder
        .client
        .execute("layer.delete", json!({"layer": blank}))?;
    let native_path = work.join("native.psd");
    builder
        .client
        .request("doc.save", json!({"path": native_path}))?;
    let Builder {
        client,
        assets,
        exclusions,
        ..
    } = builder;
    client.close().context("关闭 PhotoCraft 会话")?;
    let original_bytes = read_limited(&native_path, MAX_FILE)?;
    let original = Psd::read(&original_bytes).context("回读 PhotoCraft PSD")?;
    ensure!(
        original.canvas == canvas,
        "生成器画布与布局不一致，期望 {}×{}",
        canvas.right,
        canvas.bottom
    );
    verify_layers(&original, &original.layers, &expected, "")?;
    let stem = filename
        .strip_suffix(".psd")
        .context("生成文件扩展名无效")?;
    let preview = format!("{stem}.png");
    let normalized_path = bundle.join(filename);
    normalize::write(&original, &normalized_path, &bundle.join(&preview))
        .context("规范化新建 PSD")?;
    let normalized_bytes = read_limited(&normalized_path, MAX_FILE)?;
    let normalized = Psd::read(&normalized_bytes).context("回读最终 PSD")?;
    let count =
        normalize::verify(&original, &normalized).context("校验全画布层、文字块、缩略图和像素")?;
    drop(original);
    drop(original_bytes);
    let mut all_excluded = options.exclude.clone();
    all_excluded.extend(exclusions);
    let options = Options {
        exclude: all_excluded,
        ..*options
    };
    let stats = export::digest(&normalized, bundle, filename, &options)?;
    Ok(json!({
        "inputSha256": sha256(&file_bytes), "psdSha256": sha256(&normalized_bytes),
        "writer": {"backend": "photocraft-cli", "executable": executable, "fullCanvasContentLayers": count,
            "canvas": {"width": canvas.right, "height": canvas.bottom, "resolution": 72},
            "thumbnail": {"width": 480, "height": 270, "format": "jpeg", "fit": "contain"}, "preview": preview,
            "layerOrderVerified": true, "tyshAndPixelsPreserved": true},
        "assetRoot": input_root, "assets": assets, "digest": stats,
    }))
}

fn validate(
    layers: &[LayerPlan],
    path: &str,
    parent: Option<&str>,
    depth: usize,
    count: &mut usize,
    canvas: Rect,
) -> Result<()> {
    ensure!(!layers.is_empty(), "布局或组为空: {path:?}");
    ensure!(depth < 24, "布局嵌套最多 24 层");
    let in_text = parent == Some("text");
    let in_button = parent.is_some_and(|name| {
        export::classify(name, true).is_ok_and(|(_, kind)| kind == Kind::Button)
    });
    let mut names = BTreeSet::new();
    for layer in layers {
        *count += 1;
        ensure!(*count <= 256, "单稿最多 256 个布局节点");
        let (name, _, preview_only) = layer.properties();
        let group = matches!(layer, LayerPlan::Group { .. });
        let full_path = join(path, name);
        let (base, kind) =
            export::classify(name, group).with_context(|| format!("布局图层 {full_path:?}"))?;
        export::safe_segment(base).with_context(|| format!("布局图层 {full_path:?}"))?;
        ensure!(
            names.insert(name.to_uppercase()),
            "同组重复图层: {full_path:?}"
        );
        let state = export::button_state(name);
        ensure!(
            !in_button || state.is_some(),
            "按钮组只允许 Normal/Highlighted/Pressed/Disabled: {full_path:?}"
        );
        ensure!(
            !in_text || matches!(layer, LayerPlan::Text { .. }),
            "text 文件夹只允许原生文字: {full_path:?}"
        );
        match layer {
            LayerPlan::Group { children, .. } => {
                ensure!(
                    !matches!(kind, Kind::Text),
                    "文字类型不可用于图组: {full_path:?}"
                );
                ensure!(
                    name != "text" || parent.is_some(),
                    "text 必须属于组件图组: {full_path:?}"
                );
                validate(children, &full_path, Some(name), depth + 1, count, canvas)?;
            }
            LayerPlan::Image { x, y, size, .. } => {
                ensure!(
                    matches!(kind, Kind::Png | Kind::Jpg(_))
                        || (in_button && state.is_some())
                        || (kind == Kind::Unmarked && preview_only),
                    "图片必须有 =PNG/=JPG，或为按钮状态/previewOnly: {full_path:?}"
                );
                check_point(canvas, *x, *y).with_context(|| format!("布局图层 {full_path:?}"))?;
                if let Some([width, height]) = size {
                    bounds(canvas, *x, *y, *width, *height)
                        .with_context(|| format!("布局图层 {full_path:?}"))?;
                }
            }
            LayerPlan::Text {
                x,
                y,
                text_box,
                text,
                font,
                size,
                color,
                tracking,
                leading,
                ..
            } => {
                ensure!(
                    in_text
                        && kind == Kind::Text
                        && (base.starts_with("Txt") || base.starts_with("UInput")),
                    "原生文字须为组件内的 text/Txt…=Text 或 text/UInput…=Text: {full_path:?}"
                );
                check_point(canvas, *x, *y).with_context(|| format!("布局图层 {full_path:?}"))?;
                if let Some([width, height]) = *text_box {
                    bounds(
                        canvas,
                        *x,
                        *y,
                        u32::try_from(width)?,
                        u32::try_from(height)?,
                    )
                    .with_context(|| format!("文字框 {full_path:?}"))?;
                }
                ensure!(
                    !text.trim().is_empty()
                        && text.encode_utf16().count() <= 2048
                        && !text.contains('\0'),
                    "文字为空、含 NUL 或过长: {full_path:?}"
                );
                ensure!(
                    font.as_ref().is_none_or(|name| !name.trim().is_empty()
                        && name.len() <= 128
                        && !name.chars().any(char::is_control)),
                    "字体名无效: {full_path:?}"
                );
                ensure!((0.1..=1296.0).contains(size), "字号超限: {full_path:?}");
                ensure!(
                    tracking.is_none_or(|value| (-1000..=10000).contains(&value)),
                    "字距超限: {full_path:?}"
                );
                ensure!(
                    leading.is_none_or(|value| (0.01..=5000.0).contains(&value)),
                    "行高超限: {full_path:?}"
                );
                parse_color(color).with_context(|| format!("颜色 {full_path:?}"))?;
            }
        }
    }
    ensure!(
        !in_button || names.contains("NORMAL"),
        "按钮缺少 Normal: {path:?}"
    );
    Ok(())
}

struct Builder<'path> {
    client: PhotoCraft,
    canvas: Rect,
    root: &'path Path,
    work: &'path Path,
    blank: u64,
    serial: u32,
    assets: Vec<AssetUse>,
    exclusions: Vec<String>,
}

impl Builder<'_> {
    fn layers(
        &mut self,
        layers: &[LayerPlan],
        path: &str,
        parent: Option<u64>,
        in_button: bool,
    ) -> Result<Vec<Expected>> {
        let mut expected = Vec::new();
        let mut previous = None;
        for layer in layers {
            let (name, visible, preview_only) = layer.properties();
            let path = join(path, name);
            let visible = visible
                .unwrap_or_else(|| !in_button || export::button_state(name) == Some("normal"));
            let item = self
                .layer(layer, name, visible, &path, parent, previous)
                .with_context(|| format!("构建图层 {path:?}"))?;
            previous = Some(item.0);
            expected.push(item.1);
            if preview_only {
                self.exclusions.push(path);
            }
        }
        Ok(expected)
    }

    fn layer(
        &mut self,
        plan: &LayerPlan,
        name: &str,
        visible: bool,
        path: &str,
        parent: Option<u64>,
        previous: Option<u64>,
    ) -> Result<(u64, Expected)> {
        self.client
            .execute("layer.select", json!({"layer": self.blank}))?;
        let (id, kind) = match plan {
            LayerPlan::Group { children, .. } => {
                let id = layer_id(
                    self.client
                        .execute("layer.new.group", json!({"name": name, "mode": "normal"}))?,
                )?;
                self.move_layer(id, parent, previous)?;
                let (_, kind) = export::classify(name, true)?;
                let children = self.layers(children, path, Some(id), kind == Kind::Button)?;
                (id, ExpectedKind::Group(children))
            }
            LayerPlan::Image {
                asset, x, y, size, ..
            } => {
                let asset_path = authorized_asset(self.root, asset)?;
                let bytes = read_limited(&asset_path, 64 * 1024 * 1024)?;
                let (pixels, resize) = source_image(bytes.as_slice(), &asset_path, *size)?;
                let rect = bounds(self.canvas, *x, *y, pixels.width(), pixels.height())?;
                let raster = Raster { rect, pixels }.trim()?.context("素材全透明")?;
                self.serial += 1;
                let image_path = self.work.join(format!("layer-{:04}.png", self.serial));
                export::save_rgba(&image_path, &raster.pixels)?;
                let center = [
                    (f64::from(raster.rect.left) + f64::from(raster.rect.right)) / 2.0,
                    (f64::from(raster.rect.top) + f64::from(raster.rect.bottom)) / 2.0,
                ];
                let placed = self.client.request("doc.place", json!({"path": image_path, "scale": 100, "fit": false, "smartObject": false, "center": center, "frame": false}))?;
                let id = layer_id(placed)?;
                self.client
                    .execute("layer.renameLayer", json!({"layer": id, "name": name}))?;
                self.move_layer(id, parent, previous)?;
                self.assets.push(AssetUse {
                    layer: path.into(),
                    asset: asset_path.strip_prefix(self.root)?.to_owned(),
                    sha256: sha256(&bytes),
                    resize,
                });
                (id, ExpectedKind::Image(raster.rect))
            }
            LayerPlan::Text {
                x,
                y,
                text_box,
                text,
                font,
                size,
                color,
                tracking,
                leading,
                ..
            } => {
                let font = font.as_deref().unwrap_or_else(|| default_font(text));
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                let mut params = json!({"name": name, "x": x, "y": y, "text": text, "font": font, "size": size, "color": color, "align": "left"});
                if let Some([width, height]) = text_box {
                    params["box"] = json!([x, y, width, height]);
                }
                let id = layer_id(self.client.execute("type.create", params)?)?;
                if tracking.is_some() || leading.is_some() {
                    let mut style = json!({"layer": id});
                    if let Some(value) = tracking {
                        style["tracking"] = json!(value);
                    }
                    if let Some(value) = leading {
                        style["leading"] = json!(value);
                    }
                    self.client.execute("type.setStyle", style)?;
                }
                self.move_layer(id, parent, previous)?;
                (
                    id,
                    ExpectedKind::Text {
                        text,
                        font: font.into(),
                        size: *size,
                        color: parse_color(color)?,
                        tracking: *tracking,
                        leading: *leading,
                    },
                )
            }
        };
        if !visible {
            self.client
                .execute("layer.hideLayers", json!({"layer": id}))?;
        }
        Ok((
            id,
            Expected {
                name: name.into(),
                visible,
                kind,
            },
        ))
    }

    fn move_layer(&mut self, id: u64, parent: Option<u64>, previous: Option<u64>) -> Result<()> {
        let (target, position) = if let Some(sibling) = previous {
            (sibling, "above")
        } else if let Some(parent) = parent {
            (parent, "into")
        } else {
            (self.blank, "above")
        };
        self.client.execute(
            "layer.moveTo",
            json!({"layer": id, "target": target, "position": position}),
        )?;
        Ok(())
    }
}

fn verify_layers(
    psd: &Psd<'_>,
    layers: &[crate::psd::Layer],
    expected: &[Expected],
    path: &str,
) -> Result<()> {
    ensure!(
        layers.len() == expected.len(),
        "回读后图层数量不符: {path:?}（实际 {}，计划 {}）",
        layers.len(),
        expected.len()
    );
    for (layer, expected) in layers.iter().zip(expected.iter().rev()) {
        let record = &psd.records[layer.record];
        let path = join(path, &expected.name);
        ensure!(
            record.name == expected.name,
            "图层排序或名称不符: {path:?}，实际 {:?}",
            record.name
        );
        ensure!(
            record.hidden != expected.visible,
            "回读后图层可见性不符: {path:?}"
        );
        match &expected.kind {
            ExpectedKind::Group(children) => {
                ensure!(record.is_group(), "回读层不是图组: {path:?}");
                verify_layers(psd, &layer.children, children, &path)?;
            }
            ExpectedKind::Image(rect) => {
                ensure!(
                    record.is_content() && record.tysh.is_none(),
                    "回读层不是位图: {path:?}"
                );
                let raster = record
                    .rgba()?
                    .trim()?
                    .with_context(|| format!("回读图片全透明: {path:?}"))?;
                ensure!(
                    raster.rect == *rect,
                    "图片放置偏移: {path:?}，期望 {rect:?}，实际 {:?}",
                    raster.rect
                );
            }
            ExpectedKind::Text {
                text,
                font,
                size,
                color,
                tracking,
                leading,
            } => {
                let data = record
                    .text(true)
                    .with_context(|| format!("回读文字 {path:?}"))?;
                let meta =
                    export::text_options(&data, record.opacity, export::Profile::ProjectSafe)
                        .with_context(|| format!("回读文字 {path:?}"))?;
                ensure!(
                    meta.font == *font,
                    "文字 {path:?} 字体不符: 期望 {font:?}，实际 {:?}",
                    meta.font
                );
                ensure!(
                    meta.contents == text.replace('\n', "\r")
                        && (meta.size - size).abs() <= 0.01
                        && meta.color == *color,
                    "回读文案、字号或颜色不符: {path:?}"
                );
                let style = data.style.as_ref().context("缺少字形样式")?;
                if let Some(value) = tracking {
                    ensure!(
                        style.tracking == Some(f64::from(*value)),
                        "回读字距不符: {path:?}"
                    );
                }
                if let Some(value) = leading {
                    ensure!(
                        style.auto_leading != Some(true)
                            && style
                                .leading
                                .is_some_and(|actual| (actual - value).abs() <= 0.01),
                        "回读行高不符: {path:?}"
                    );
                }
                let transform = data.transform.as_deref().context("缺少文字矩阵")?;
                ensure!(
                    transform[..4] == [1.0, 0.0, 0.0, 1.0]
                        && transform[4..]
                            .iter()
                            .all(|value| value.fract().abs() < 1e-8),
                    "文字没有使用整数单位矩阵: {path:?}"
                );
                ensure!(
                    record.rgba()?.trim()?.is_some(),
                    "文字没有缓存像素: {path:?}"
                );
            }
        }
    }
    Ok(())
}

fn layer_id(result: Value) -> Result<u64> {
    result["layer"]
        .as_u64()
        .context("PhotoCraft 没有返回图层 ID")
}

fn authorized_asset(root: &Path, asset: &Path) -> Result<PathBuf> {
    ensure!(
        !asset.as_os_str().is_empty()
            && asset
                .components()
                .all(|part| matches!(part, Component::Normal(name) if name.to_str().is_some_and(|name| !name.contains(':')))),
        "素材只接受授权根内相对路径: {}",
        asset.display()
    );
    let resolved = fs::canonicalize(root.join(asset))
        .with_context(|| format!("找不到素材 {}", asset.display()))?;
    ensure!(
        resolved.starts_with(root) && resolved.is_file(),
        "素材不在授权素材根内: {}",
        asset.display()
    );
    Ok(resolved)
}

fn source_image(
    bytes: &[u8],
    path: &Path,
    size: Option<[u32; 2]>,
) -> Result<(RgbaImage, Option<Resize>)> {
    let format = match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => ImageFormat::Png,
        Some("jpg" | "jpeg") => ImageFormat::Jpeg,
        _ => bail!("素材目前仅支持 PNG/JPEG: {}", path.display()),
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let dimensions = ImageReader::with_format(Cursor::new(bytes), format).into_dimensions()?;
    ensure!(
        u64::from(dimensions.0) * u64::from(dimensions.1) <= 16_777_216,
        "原件像素数超限"
    );
    let pixels = reader
        .decode()
        .with_context(|| format!("解码素材 {}", path.display()))?
        .into_rgba8();
    if let Some([width, height]) = size
        && pixels.dimensions() != (width, height)
    {
        let filter = imageops::FilterType::Lanczos3;
        let resize = Resize {
            source: [pixels.width(), pixels.height()],
            output: [width, height],
            filter: format!("{filter:?}"),
            non_uniform: u64::from(pixels.width()) * u64::from(height)
                != u64::from(pixels.height()) * u64::from(width),
        };
        return Ok((
            imageops::resize(&pixels, width, height, filter),
            Some(resize),
        ));
    }
    Ok((pixels, None))
}

fn check_point(canvas: Rect, x: i32, y: i32) -> Result<()> {
    ensure!(
        (0..canvas.right).contains(&x) && (0..canvas.bottom).contains(&y),
        "定位超出 {}×{}: ({x}, {y})",
        canvas.right,
        canvas.bottom
    );
    Ok(())
}

fn bounds(canvas: Rect, x: i32, y: i32, width: u32, height: u32) -> Result<Rect> {
    check_point(canvas, x, y)?;
    ensure!(
        width > 0
            && height > 0
            && width <= (canvas.right - x) as u32
            && height <= (canvas.bottom - y) as u32,
        "矩形超出画布: ({x}, {y}) {width}×{height}"
    );
    Ok(Rect {
        left: x,
        top: y,
        right: x + width as i32,
        bottom: y + height as i32,
    })
}

fn parse_color(color: &str) -> Result<[u8; 3]> {
    ensure!(
        color.len() == 7
            && color.starts_with('#')
            && color[1..].bytes().all(|byte| byte.is_ascii_hexdigit()),
        "必须是 #RRGGBB"
    );
    Ok([
        u8::from_str_radix(&color[1..3], 16)?,
        u8::from_str_radix(&color[3..5], 16)?,
        u8::from_str_radix(&color[5..7], 16)?,
    ])
}

fn default_font(text: &str) -> &'static str {
    if text
        .chars()
        .any(|character| matches!(character as u32, 0x3400..=0x9fff | 0x20000..=0x323af))
    {
        "MicrosoftYaHei"
    } else {
        "ArialMT"
    }
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.into()
    } else {
        format!("{parent}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_legacy_portrait_custom_and_invalid() {
        let old: Layout =
            serde_json::from_str(include_str!("../examples/Demo.layout.json")).unwrap();
        assert_eq!(
            old.canvas.resolve().unwrap().dimensions().unwrap(),
            (1920, 1080)
        );
        let parse = |data| {
            serde_json::from_value::<Canvas>(data)
                .map_err(anyhow::Error::from)
                .and_then(|c| c.resolve())
        };
        let portrait = parse(json!({"orientation":"portrait"})).unwrap();
        assert_eq!(portrait.dimensions().unwrap(), (1080, 1920));
        assert!(bounds(portrait, 980, 1820, 100, 100).is_ok());
        assert!(bounds(portrait, 980, 1820, 101, 100).is_err());
        assert!(bounds(portrait, 0, 1810, 99, u32::MAX).is_err());
        for (width, height) in [(1280, 720), (1440, 3200), (1024, 1024), (8192, 2048)] {
            let canvas = parse(json!({"width":width, "height":height})).unwrap();
            assert_eq!(canvas.dimensions().unwrap(), (width, height));
        }
        for invalid in [
            json!({"width":0,"height":1}),
            json!({"width":5000,"height":5000}),
            json!({"height":1}),
            json!({"width":null, "height":null}),
            json!({"orientation":null}),
            json!({"width":8193,"height":1}),
            json!({"width":true,"height":640}),
            json!({"width":300,"height":100,"orientation":"portrait"}),
            json!({"orientation":"wrong"}),
        ] {
            assert!(parse(invalid).is_err());
        }
    }
}
