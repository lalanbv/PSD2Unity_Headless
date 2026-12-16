use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Read};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use serde_json::Value;

use crate::{export, is_link, psd::MAX_FILE, read_limited};

const STRUCTURE_LIMIT: u64 = 16 * 1024 * 1024;
const FONTS_LIMIT: u64 = 1024 * 1024;
const IMAGE_LIMIT: u64 = 128 * 1024 * 1024;
type Sprites = BTreeMap<String, (u32, u32)>;

pub fn compare(reference: &Path, candidate: &Path, bytes: bool) -> Result<usize> {
    let reference =
        fs::canonicalize(reference).with_context(|| format!("参考 PSD {}", reference.display()))?;
    let candidate = fs::canonicalize(candidate)
        .with_context(|| format!("待验收 PSD {}", candidate.display()))?;
    ensure!(reference != candidate, "请提供两个独立包目录中的同名 PSD");
    let filename = reference
        .file_name()
        .and_then(|name| name.to_str())
        .context("PSD 文件名无效")?;
    ensure!(
        candidate.file_name() == reference.file_name() && crate::has_suffix(&reference, ".psd"),
        "必须使用同名 PSD，三件套按完整 PSD 文件名追加后缀"
    );
    ensure!(
        files_equal(&reference, &candidate, MAX_FILE)?,
        "两份源 PSD 字节不同，不能作为同源基准"
    );
    let reference_dir = reference.parent().context("参考 PSD 没有父目录")?;
    let candidate_dir = candidate.parent().context("待验收 PSD 没有父目录")?;
    if let Some(manifest) = optional_file(&reference_dir.join("export-manifest.json"), FONTS_LIMIT)?
    {
        let manifest: Value =
            serde_json::from_slice(without_bom(&manifest)).context("解析参考包回执")?;
        ensure!(
            manifest["exporter"] != "headless",
            "参考目录标为 headless 产物；请使用独立的 Photoshop 导出基准"
        );
    }

    let structure_name = format!("{filename}-structure.json");
    let original_json = package_file(&reference_dir.join(&structure_name), STRUCTURE_LIMIT)?;
    let actual_json = package_file(&candidate_dir.join(&structure_name), STRUCTURE_LIMIT)?;
    let original: Value =
        serde_json::from_slice(without_bom(&original_json)).context("解析参考结构 JSON")?;
    let actual: Value =
        serde_json::from_slice(without_bom(&actual_json)).context("解析待验收结构 JSON")?;
    compare_json(&original, &actual, "$root")?;

    let mut sprites = Sprites::new();
    let mut fonts = Vec::new();
    collect(&original, true, &mut sprites, &mut fonts)?;
    let font_name = format!("{filename}-fonts.txt");
    let original_fonts = optional_file(&reference_dir.join(&font_name), FONTS_LIMIT)?;
    let actual_fonts = optional_file(&candidate_dir.join(&font_name), FONTS_LIMIT)?;
    check_fonts(&original_fonts, &fonts).context("参考字体清单")?;
    check_fonts(&actual_fonts, &fonts).context("待验收字体清单")?;

    let folder = format!("{filename}-assets");
    let original_assets = reference_dir.join(&folder);
    let actual_assets = candidate_dir.join(&folder);
    inventory(&original_assets, &sprites).context("检查参考切图目录")?;
    inventory(&actual_assets, &sprites).context("检查待验收切图目录")?;
    let mut budget = 512 * 1024 * 1024u64;
    for (name, &size) in &sprites {
        budget = budget
            .checked_sub(u64::from(size.0) * u64::from(size.1))
            .context("验收切图总像素超限")?;
        let original = decode_sprite(&original_assets.join(name), size)?;
        let actual = decode_sprite(&actual_assets.join(name), size)?;
        ensure!(original == actual, "切图解码 RGBA 像素不同: {name}");
    }
    if bytes {
        ensure!(
            original_json == actual_json,
            "结构内容一致，但 JSON 文件字节不同"
        );
        ensure!(
            original_fonts == actual_fonts,
            "字体内容一致，但清单文件字节不同"
        );
        for name in sprites.keys() {
            ensure!(
                files_equal(
                    &original_assets.join(name),
                    &actual_assets.join(name),
                    IMAGE_LIMIT
                )?,
                "切图像素一致，但编码或元数据字节不同: {name}"
            );
        }
    }
    Ok(sprites.len())
}

pub fn check_package_dependencies(directory: &Path, filename: &str) -> Result<()> {
    let document = read_structure(&directory.join(format!("{filename}-structure.json")))?;
    let mut sprites = Sprites::new();
    let mut fonts = Vec::new();
    collect(&document, true, &mut sprites, &mut fonts)?;
    let font_list = optional_file(
        &directory.join(format!("{filename}-fonts.txt")),
        FONTS_LIMIT,
    )?;
    check_fonts(&font_list, &fonts)?;
    inventory(&directory.join(format!("{filename}-assets")), &sprites)
}

pub fn read_structure(path: &Path) -> Result<Value> {
    let structure = package_file(path, STRUCTURE_LIMIT)?;
    serde_json::from_slice(without_bom(&structure)).context("解析 Unity 结构 JSON")
}

fn without_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

fn package_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    ensure_package_file(path)?;
    read_limited(path, limit)
}

fn ensure_package_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("读取 {}", path.display()))?;
    ensure!(
        meta.is_file() && !is_link(&meta),
        "不接受链接或非普通产物 {}",
        path.display()
    );
    Ok(())
}

fn optional_file(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => package_file(path, limit).map(Some),
    }
}

fn files_equal(left: &Path, right: &Path, limit: u64) -> Result<bool> {
    let open = |path: &Path| {
        ensure_package_file(path)?;
        let file = File::open(path).with_context(|| format!("只读打开 {}", path.display()))?;
        let info = file.metadata()?;
        ensure!(
            info.is_file() && info.len() <= limit,
            "不是普通文件或超限: {}",
            path.display()
        );
        Ok::<_, anyhow::Error>((file, info.len()))
    };
    let (mut left, mut remaining) = open(left)?;
    let (mut right, right_len) = open(right)?;
    if remaining != right_len {
        return Ok(false);
    }
    let mut original = [0; 16 * 1024];
    let mut actual = [0; 16 * 1024];
    while remaining != 0 {
        let size = remaining.min(original.len() as u64) as usize;
        left.read_exact(&mut original[..size])?;
        right.read_exact(&mut actual[..size])?;
        if original[..size] != actual[..size] {
            return Ok(false);
        }
        remaining -= size as u64;
    }
    ensure!(
        left.read(&mut original[..1])? == 0 && right.read(&mut actual[..1])? == 0,
        "验收期间文件长度发生变化"
    );
    Ok(true)
}

pub fn same_png_bytes(left: &Path, right: &Path) -> Result<bool> {
    files_equal(left, right, IMAGE_LIMIT)
}

fn compare_json(left: &Value, right: &Value, path: &str) -> Result<()> {
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                let path = format!("{path}.{key}");
                compare_json(
                    value,
                    right
                        .get(key)
                        .with_context(|| format!("结构缺少字段 {path}"))?,
                    &path,
                )?;
            }
            if let Some(key) = right.keys().find(|key| !left.contains_key(*key)) {
                bail!("结构多出字段 {path}.{key}");
            }
        }
        (Value::Array(left), Value::Array(right)) => {
            ensure!(
                left.len() == right.len(),
                "结构数组长度不同 {path}: {} != {}",
                left.len(),
                right.len()
            );
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                compare_json(left, right, &format!("{path}[{index}]"))?;
            }
        }
        (Value::Number(left), Value::Number(right))
            if left != right && left.is_f64() != right.is_f64() =>
        {
            let scaled = left.as_f64().context("参考数字不可表示")?;
            ensure!(
                scaled.abs() < 9_007_199_254_740_992.0 && Some(scaled) == right.as_f64(),
                "结构数值不同 {path}: {left} != {right}"
            );
        }
        _ => ensure!(left == right, "结构字段不同 {path}"),
    }
    Ok(())
}

fn check_fonts(list: &Option<Vec<u8>>, fonts: &[&str]) -> Result<()> {
    let Some(list) = list else {
        ensure!(fonts.is_empty(), "有文字但缺少字体清单");
        return Ok(());
    };
    ensure!(!fonts.is_empty(), "无文字却存在字体清单");
    let text = std::str::from_utf8(without_bom(list)).context("字体清单不是 UTF-8")?;
    let mut lines = text.lines();
    ensure!(
        lines.next() == Some(export::FONT_HEADER)
            && lines.next() == Some("")
            && lines.eq(fonts.iter().copied()),
        "字体清单与结构的字体或出现顺序不同"
    );
    Ok(())
}

fn collect<'json>(
    node: &'json Value,
    root: bool,
    sprites: &mut Sprites,
    fonts: &mut Vec<&'json str>,
) -> Result<()> {
    let kind = node["type"].as_str().context("缺少结构节点类型")?;
    ensure!((kind == "root") == root, "结构根节点无效");
    let children = node["children"]
        .as_array()
        .context("缺少结构节点 children")?;
    let path = node["relativePath"].as_str().unwrap_or_default();
    let files = match kind {
        "root" | "group" => {
            return children
                .iter()
                .try_for_each(|child| collect(child, false, sprites, fonts));
        }
        "text" => {
            let font = node["options"]["textFont"]
                .as_str()
                .filter(|name| !name.is_empty())
                .context("文字节点缺少字体")?;
            if !fonts.contains(&font) {
                fonts.push(font);
            }
            Vec::new()
        }
        "png" | "jpg" => {
            ensure!(!path.is_empty(), "切图缺少相对路径");
            vec![format!("{path}.{kind}")]
        }
        "button" => button_assets(node)?.into_values().collect(),
        _ => bail!("结构节点类型不支持: {kind}"),
    };
    ensure!(children.is_empty(), "非组节点存在子节点: {path}");
    if !files.is_empty() {
        let dimension = |key: &str| {
            node["size"][key]
                .as_u64()
                .filter(|size| (1..=8192).contains(size))
                .map(|size| size as u32)
                .with_context(|| format!("切图尺寸无效: {path}.{key}"))
        };
        let size = (dimension("width")?, dimension("height")?);
        ensure!(size.0 * size.1 <= 16_777_216, "切图尺寸超限: {path}");
        for file in files {
            check_relative_path(&file)?;
            ensure!(
                sprites.insert(file.clone(), size).is_none(),
                "结构重复引用切图: {file}"
            );
        }
    }
    Ok(())
}

fn check_relative_path(path: &str) -> Result<()> {
    path.split('/')
        .try_for_each(|part| export::check_segment(part, 255))
}

pub fn button_assets(node: &Value) -> Result<BTreeMap<&'static str, String>> {
    let path = node["relativePath"]
        .as_str()
        .filter(|path| !path.is_empty())
        .context("按钮缺少相对路径")?;
    check_relative_path(path)?;
    let options = &node["options"];
    let states = options["buttonStates"]
        .as_array()
        .context("按钮缺少状态表")?;
    let explicit = options
        .get("buttonStatePaths")
        .map(|paths| paths.as_object().context("按钮状态路径表无效"))
        .transpose()?;
    let mut files = BTreeMap::new();
    for state in states {
        let state = state
            .as_str()
            .and_then(|name| export::button_state(name).filter(|state| *state == name))
            .context("按钮状态无效")?;
        let legacy = export::legacy_button_filename(path, state);
        let file = if let Some(paths) = explicit {
            let file = paths
                .get(state)
                .and_then(Value::as_str)
                .with_context(|| format!("按钮缺少有效状态路径: {path}/{state}"))?;
            let state_dir = format!("{path}/{state}/");
            ensure!(
                file == legacy
                    || file
                        .strip_prefix(&state_dir)
                        .is_some_and(|leaf| { leaf.ends_with(".png") && !leaf.contains('/') }),
                "按钮状态路径无效: {path}/{state} → {file}"
            );
            file.to_owned()
        } else {
            legacy
        };
        check_relative_path(&file)?;
        ensure!(
            files.insert(state, file).is_none(),
            "按钮状态重复: {path}/{state}"
        );
    }
    ensure!(files.contains_key("normal"), "按钮缺少 normal 状态: {path}");
    ensure!(
        explicit.is_none_or(|paths| paths.len() == files.len()),
        "按钮状态路径表与状态不匹配: {path}"
    );
    Ok(files)
}

/// Index the actual filenames by each button state's legacy path within its bundle.
pub fn button_asset_inventory(document: &Value) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    collect_button_assets(document, &mut files)?;
    let mut paths = BTreeSet::new();
    for file in files.values() {
        ensure!(
            paths.insert(file.to_uppercase()),
            "结构重复引用按钮切图: {file}"
        );
    }
    Ok(files)
}

fn collect_button_assets(node: &Value, files: &mut BTreeMap<String, String>) -> Result<()> {
    if node["type"] == "button" {
        let states = button_assets(node)?;
        let path = node["relativePath"].as_str().context("按钮缺少相对路径")?;
        for (state, file) in states {
            let legacy = export::legacy_button_filename(path, state);
            ensure!(
                files.insert(legacy, file).is_none(),
                "结构重复引用按钮: {path}/{state}"
            );
        }
    }
    if let Some(children) = node["children"].as_array() {
        for child in children {
            collect_button_assets(child, files)?;
        }
    }
    Ok(())
}

fn inventory(root: &Path, expected: &Sprites) -> Result<()> {
    let root_meta = match fs::symlink_metadata(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && expected.is_empty() => {
            return Ok(());
        }
        result => result.with_context(|| format!("读取切图目录 {}", root.display()))?,
    };
    ensure!(!expected.is_empty(), "无切图却存在 -assets 目录");
    ensure!(
        root_meta.is_dir() && !is_link(&root_meta),
        "切图目录不是普通目录: {}",
        root.display()
    );
    let mut present = BTreeSet::new();
    let mut pending = vec![(root.to_owned(), String::new())];
    while let Some((directory, prefix)) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            let leaf = entry
                .file_name()
                .into_string()
                .ok()
                .context("切图文件名不是 Unicode")?;
            let name = format!("{prefix}{leaf}");
            ensure!(!is_link(&meta), "切图包不能包含链接: {name}");
            if meta.is_dir() {
                let prefix = format!("{name}/");
                ensure!(
                    expected
                        .range(prefix.clone()..)
                        .next()
                        .is_some_and(|(file, _)| file.starts_with(&prefix)),
                    "多余切图子目录: {name}"
                );
                pending.push((entry.path(), prefix));
            } else if meta.is_file() && !leaf.ends_with(".meta") {
                ensure!(
                    expected.contains_key(&name),
                    "多余或大小写不符的切图: {name}"
                );
                present.insert(name);
            } else {
                ensure!(meta.is_file(), "切图包包含非普通文件: {name}");
            }
        }
    }
    if let Some(missing) = expected.keys().find(|name| !present.contains(*name)) {
        bail!("缺少切图: {missing}");
    }
    Ok(())
}

pub(crate) fn decode_sprite(path: &Path, size: (u32, u32)) -> Result<RgbaImage> {
    let data = package_file(path, IMAGE_LIMIT)?;
    let format = if path.extension().is_some_and(|ext| ext == "png") {
        ImageFormat::Png
    } else {
        ImageFormat::Jpeg
    };
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(size.0);
    limits.max_image_height = Some(size.1);
    reader.limits(limits);
    let decoder = reader
        .into_decoder()
        .with_context(|| format!("读取切图 {}", path.display()))?;
    ensure!(
        decoder.dimensions() == size,
        "切图宽高与结构不符: {}",
        path.display()
    );
    let color = decoder.color_type();
    ensure!(
        color.bytes_per_pixel() == color.channel_count(),
        "不对高位深切图降精度后宣称像素一致: {}",
        path.display()
    );
    Ok(DynamicImage::from_decoder(decoder)
        .with_context(|| format!("解码切图 {}", path.display()))?
        .into_rgba8())
}
