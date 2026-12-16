use std::borrow::Cow;

use ag_psd::additional_info::{ReadCtx, text_keys};
use ag_psd::descriptor::DescriptorValue;
use ag_psd::psd::{LayerAdditionalInfo, LayerTextData, ReadOptions};
use ag_psd::reader::PsdReader;
use anyhow::{Context, Result, ensure};
use flate2::{Decompress, FlushDecompress, Status};
use image::{GenericImage, RgbaImage, imageops};

pub const MAX_FILE: u64 = 768 * 1024 * 1024;
const MAX_LAYERS: usize = 2048;
const MAX_BLOCKS: usize = 4096;
const MAX_DECODED: usize = 256 * 1024 * 1024;
const SPECIAL_LAYER: &str = "无直接像素的特殊层";
pub const MAX_DEPTH: usize = 48;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn dimensions(self) -> Result<(u32, u32)> {
        ensure!(
            [self.left, self.top, self.right, self.bottom]
                .iter()
                .all(|coord| (-30000..=30000).contains(coord)),
            "图层坐标超限: {self:?}"
        );
        let width = self.right - self.left;
        let height = self.bottom - self.top;
        ensure!(
            (0..=8192).contains(&width)
                && (0..=8192).contains(&height)
                && i64::from(width) * i64::from(height) <= 16_777_216,
            "图层尺寸超限: {self:?}"
        );
        Ok((width as u32, height as u32))
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    pub fn contains(self, other: Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let rect = Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        };
        (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
    }
}

pub fn blank_rgba(width: u32, height: u32) -> Result<RgbaImage> {
    let len = usize::try_from(u64::from(width) * u64::from(height))?
        .checked_mul(4)
        .context("RGBA 图像缓冲区尺寸超限")?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .context("为图层 RGBA 像素分配内存")?;
    bytes.resize(len, 0);
    RgbaImage::from_raw(width, height, bytes).context("无效的 RGBA 图像缓冲区")
}

pub struct Raster {
    pub rect: Rect,
    pub pixels: RgbaImage,
}

impl Raster {
    pub fn trim(self) -> Result<Option<Self>> {
        let Some(rect) = alpha_bounds::<4>(self.rect, self.pixels.width(), self.pixels.as_raw())
        else {
            return Ok(None);
        };
        self.crop(rect).map(Some)
    }

    fn crop(self, rect: Rect) -> Result<Self> {
        debug_assert!(self.rect.contains(rect));
        if rect == self.rect {
            return Ok(self);
        }
        let (width, height) = rect.dimensions()?;
        let crop = imageops::crop_imm(
            &self.pixels,
            (rect.left - self.rect.left) as u32,
            (rect.top - self.rect.top) as u32,
            width,
            height,
        );
        let mut pixels = blank_rgba(width, height)?;
        pixels.copy_from(&*crop, 0, 0)?;
        Ok(Self { rect, pixels })
    }

    pub fn pad(self, rect: Rect) -> Result<Self> {
        ensure!(rect.contains(self.rect), "目标矩形没有包含原图");
        if rect == self.rect {
            return Ok(self);
        }
        let (width, height) = rect.dimensions()?;
        let mut pixels = blank_rgba(width, height)?;
        imageops::replace(
            &mut pixels,
            &self.pixels,
            i64::from(self.rect.left - rect.left),
            i64::from(self.rect.top - rect.top),
        );
        Ok(Self { rect, pixels })
    }

    pub fn overlay(self, other: Self) -> Result<Self> {
        let rect = self.rect.union(other.rect);
        let mut base = self.pad(rect)?;
        imageops::overlay(
            &mut base.pixels,
            &other.pixels,
            i64::from(other.rect.left - base.rect.left),
            i64::from(other.rect.top - base.rect.top),
        );
        Ok(base)
    }
}

fn alpha_bounds<const CHANNELS: usize>(rect: Rect, width: u32, pixels: &[u8]) -> Option<Rect> {
    if width == 0 || pixels.is_empty() {
        return None;
    }
    let width = width as usize;
    let (mut left, mut right) = (width, 0);
    let (mut top, mut bottom) = (None, 0);
    for (row, bytes) in pixels.chunks_exact(width * CHANNELS).enumerate() {
        let mut visible = bytes
            .as_chunks::<CHANNELS>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, pixel)| pixel[CHANNELS - 1] != 0);
        if let Some((first, _)) = visible.next() {
            let last = visible.next_back().map_or(first, |(index, _)| index);
            left = left.min(first);
            right = right.max(last + 1);
            top.get_or_insert(row);
            bottom = row + 1;
        }
    }
    Some(Rect {
        left: rect.left + left as i32,
        top: rect.top + top? as i32,
        right: rect.left + right as i32,
        bottom: rect.top + bottom as i32,
    })
}

pub struct Psd<'data> {
    pub canvas: Rect,
    pub records: Vec<Record<'data>>,
    pub layers: Vec<Layer>,
    pub prefix: &'data [u8],
    pub resources: &'data [u8],
    pub mask_tail: &'data [u8],
    pub composite: &'data [u8],
    pub composite_channels: u16,
    pub has_merged_alpha: bool,
}

pub struct Layer {
    pub record: usize,
    pub children: Vec<Layer>,
}

pub struct Record<'data> {
    pub name: String,
    pub layer_id: Option<i32>,
    pub rect: Rect,
    pub opacity: u8,
    pub fill_opacity: u8,
    pub hidden: bool,
    pub tysh: Option<&'data [u8]>,
    pub raw: &'data [u8],
    pub channels: Vec<Channel<'data>>,
    pub smart_object: bool,
    pub clipping: bool,
    pub backdrop_blend: bool,
    object_effects: Option<&'data [u8]>,
    shape_cache: Option<SolidShape<'data>>,
    pixel_mask: Option<PixelMask>,
    section: u32,
    unsupported: Vec<String>,
}

struct SolidShape<'data> {
    fill: &'data [u8],
    mask: &'data [u8],
    stroke: Option<&'data [u8]>,
}

#[derive(Clone, Copy)]
struct PixelMask {
    rect: Rect,
    background: u8,
    disabled: bool,
    density: u8,
}

impl PixelMask {
    fn read(data: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(data);
        let rect = reader.rect()?;
        rect.dimensions()?;
        let background = reader.u8()?;
        let flags = reader.u8()?;
        // Bit 0 links movement to the layer. The channel rectangle is stored in canvas coordinates.
        ensure!(flags & !0x13 == 0, "不支持的像素蒙版标志: {flags:#04x}");
        let mut density = 255;
        if flags & 0x10 != 0 {
            let parameters = reader.u8()?;
            ensure!(parameters & !3 == 0, "不支持矢量或未知蒙版参数");
            if parameters & 1 != 0 {
                density = reader.u8()?;
            }
            if parameters & 2 != 0 {
                let feather = f64::from_be_bytes(reader.array()?);
                ensure!(feather == 0.0, "不支持带羽化的像素蒙版");
            }
        }
        let padding = reader.remaining();
        ensure!(
            padding.len() <= 3 && padding.iter().all(|&byte| byte == 0),
            "不支持扩展像素蒙版数据"
        );
        Ok(Self {
            rect,
            background,
            disabled: flags & 2 != 0,
            density,
        })
    }

    fn apply(self, raster: &mut Raster, channel: &[u8], opacity: u32) -> Result<()> {
        let (width, height) = self.rect.dimensions()?;
        let mask = decode_channels(channel, width, height, 1).context("解码像素蒙版通道 -2")?;
        let left = raster.rect.left - self.rect.left;
        let top = raster.rect.top - self.rect.top;
        let density = u64::from(self.density);
        let opacity = u64::from(opacity);
        const FULL_COVERAGE: u64 = 255 * 255;
        const FULL_OPACITY: u64 = FULL_COVERAGE * FULL_COVERAGE;
        for (x, y, pixel) in raster.pixels.enumerate_pixels_mut() {
            let x = (left + x as i32) as u32;
            let y = (top + y as i32) as u32;
            let value = if x < width && y < height {
                mask[(y * width + x) as usize]
            } else {
                self.background
            };
            let coverage = FULL_COVERAGE - (255 - u64::from(value)) * density;
            let alpha = u64::from(pixel[3]) * opacity * coverage;
            pixel[3] = ((alpha + FULL_OPACITY / 2) / FULL_OPACITY) as u8;
        }
        Ok(())
    }
}

pub struct Channel<'data> {
    pub id: i16,
    pub bytes: &'data [u8],
    length: usize,
}

pub struct Resource<'data> {
    pub id: u16,
    pub raw: &'data [u8],
    pub bytes: &'data [u8],
}

impl Record<'_> {
    pub fn is_group(&self) -> bool {
        matches!(self.section, 1 | 2)
    }

    pub fn is_content(&self) -> bool {
        self.section == 0
    }

    pub fn check_renderable(&self) -> Result<()> {
        ensure!(self.pixel_mask.is_none(), "此图层类型暂不支持像素蒙版");
        self.check_raster_renderable(false)
    }

    pub fn check_raster_renderable(&self, use_smart_object_cache: bool) -> Result<()> {
        self.check_features(use_smart_object_cache, |_| false)
    }

    fn check_features(
        &self,
        use_smart_object_cache: bool,
        supported: impl Fn(&str) -> bool,
    ) -> Result<()> {
        if !self.unsupported.is_empty() {
            let unsupported: Vec<_> = self
                .unsupported
                .iter()
                .map(String::as_str)
                .filter(|key| !supported(key))
                .collect();
            ensure!(
                unsupported.is_empty(),
                "不支持的 PSD 特性: {}",
                unsupported.join(", ")
            );
        }
        ensure!(
            !self.is_group() || self.opacity == 255,
            "暂不支持非 100% 图组不透明度"
        );
        if self.smart_object {
            ensure!(
                use_smart_object_cache && self.is_content() && self.tysh.is_none(),
                "智能对象需要在 project-safe 使用 --use-smart-object-cache，或在导出副本中栅格化"
            );
            let (width, height) = self.rect.dimensions()?;
            ensure!(width > 0 && height > 0, "智能对象没有可用的像素缓存");
        }
        Ok(())
    }

    pub fn shape_cache_color(&self) -> Result<Option<[u8; 3]>> {
        let Some(shape) = &self.shape_cache else {
            return Ok(None);
        };
        self.check_features(false, |key| {
            matches!(
                key,
                "SoCo"
                    | "vscg"
                    | "vmsk"
                    | "vsms"
                    | "vowv"
                    | "vogk"
                    | "vstk"
                    | "sn2P"
                    | SPECIAL_LAYER
            )
        })?;
        validate_shape_mask(shape.mask)?;
        if let Some(stroke) = shape.stroke {
            let stroke = crate::tysh::read_descriptor(stroke).context("读取形状描边配置")?;
            ensure!(
                stroke.class_id == "strokeStyle"
                    && matches!(
                        stroke.get("strokeEnabled"),
                        Some(DescriptorValue::Boolean(false))
                    )
                    && matches!(
                        stroke.get("fillEnabled"),
                        Some(DescriptorValue::Boolean(true))
                    ),
                "离线形状缓存需要启用纯色填充且关闭矢量描边"
            );
        }
        let fill = crate::tysh::read_descriptor(shape.fill).context("读取形状填充配置")?;
        let [(key, DescriptorValue::Descriptor(color))] = fill.items.as_slice() else {
            anyhow::bail!("离线形状缓存只支持单一纯色填充");
        };
        ensure!(key == "Clr ", "离线形状缓存缺少填充颜色");
        Ok(Some(crate::effects::rgb_color(color)?))
    }

    pub fn active_mask_rect(&self) -> Option<Rect> {
        self.pixel_mask
            .filter(|mask| !mask.disabled)
            .map(|mask| mask.rect)
    }

    pub fn text_stroke(&self, allow: bool) -> Result<Option<crate::effects::TextStroke>> {
        if let Some(data) = self.object_effects.filter(|_| allow && self.tysh.is_some()) {
            ensure!(self.pixel_mask.is_none(), "文字层暂不支持像素蒙版");
            self.check_features(false, |key| matches!(key, "lfx2" | "lrFX"))?;
            // lfx2 is the modern style descriptor. An lrFX block may accompany it for legacy readers.
            return crate::effects::read_text_stroke(data).context("读取 Photoshop 文字图层样式");
        }
        self.check_renderable()?;
        Ok(None)
    }

    pub fn text(&self, inherit_normal_style: bool) -> Result<LayerTextData> {
        let data = self.tysh.context("=Text 必须是真正的可编辑文字层")?;
        ensure!(data.len() <= 1024 * 1024, "TySh 描述过大");
        let engine = crate::tysh::validate(data).context("校验 TySh/EngineData 结构")?;
        let mut reader = PsdReader::new(data, None, None);
        let mut info = LayerAdditionalInfo::default();
        let options = ReadOptions::default();
        let mut ctx = ReadCtx {
            options: &options,
            large: false,
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            text_keys::read(
                "TySh",
                &mut reader,
                &mut info,
                &|reader| data.len().saturating_sub(reader.offset),
                &mut ctx,
            )
        }))
        .map_err(|_| anyhow::anyhow!("TySh/EngineData 解码器遇到无效数据"))?
        .context("解析 TySh/EngineData")?;
        let mut text = info.text.context("文字属性缺失")?;
        if let Some(engine) = engine.filter(|_| inherit_normal_style) {
            crate::tysh::apply_normal_style(engine, &mut text)
                .context("读取 Photoshop 默认文字样式")?;
        }
        Ok(text)
    }

    pub fn rgba(&self) -> Result<Raster> {
        let (width, height) = self.rect.dimensions()?;
        let mut pixels = blank_rgba(width, height)?;
        if width > 0 && height > 0 {
            let raw: &mut [u8] = pixels.as_mut();
            let (rgba, _) = raw.as_chunks_mut::<4>();
            for (index, id) in [0, 1, 2, -1].into_iter().enumerate() {
                if let Some(channel) = self.channels.iter().find(|channel| channel.id == id) {
                    let plane = decode_channels(channel.bytes, width, height, 1)?;
                    for (pixel, &value) in rgba.iter_mut().zip(plane.iter()) {
                        pixel[index] = value;
                    }
                } else {
                    ensure!(id == -1, "缺少 RGB 通道 {id}");
                    for pixel in rgba.iter_mut() {
                        pixel[3] = 255;
                    }
                }
            }
        }
        Ok(Raster {
            rect: self.rect,
            pixels,
        })
    }

    pub fn text_bounds(&self) -> Result<Option<Rect>> {
        let (width, height) = self.rect.dimensions()?;
        if width == 0 || height == 0 {
            return Ok(None);
        }
        // Validate the cached color channels without building an RGBA image just to read its bounds.
        for id in 0..=2 {
            let channel = self
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .with_context(|| format!("缺少 RGB 通道 {id}"))?;
            validate_channels(channel.bytes, width, height, 1)?;
        }
        let Some(alpha) = self.channels.iter().find(|channel| channel.id == -1) else {
            return Ok(Some(self.rect));
        };
        let pixels = decode_channels(alpha.bytes, width, height, 1)?;
        Ok(alpha_bounds::<1>(self.rect, width, &pixels))
    }

    pub fn rendered(&self) -> Result<Option<Raster>> {
        self.apply_visibility(self.rgba()?)
    }

    pub fn rendered_shape_cache(&self, canvas: Rect, color: [u8; 3]) -> Result<Option<Raster>> {
        ensure!(
            self.channels.iter().any(|channel| channel.id == -1),
            "形状缓存缺少透明度通道"
        );
        let raster = self.rgba().context("解码形状图层像素缓存")?;
        let mut visible = false;
        for pixel in raster.pixels.pixels().filter(|pixel| pixel[3] != 0) {
            visible = true;
            ensure!(pixel.0[..3] == color, "形状缓存的像素与填充颜色不一致");
        }
        ensure!(visible, "形状图层的像素缓存没有可见像素");
        // Photoshop merges an isolated shape within a document the size of the source canvas.
        let Some(rect) = raster.rect.intersection(canvas) else {
            return Ok(None);
        };
        self.apply_visibility(raster.crop(rect)?)
    }

    fn apply_visibility(&self, mut raster: Raster) -> Result<Option<Raster>> {
        let opacity = u32::from(self.opacity) * u32::from(self.fill_opacity);
        let full_opacity = 255 * 255;
        if let Some(mask) = self.pixel_mask.filter(|mask| !mask.disabled) {
            let channel = self
                .channels
                .iter()
                .find(|channel| channel.id == -2)
                .context("缺少像素蒙版通道 -2")?;
            mask.apply(&mut raster, channel.bytes, opacity)?;
        } else if opacity != full_opacity {
            for pixel in raster.pixels.pixels_mut() {
                let alpha = u32::from(pixel[3]) * opacity;
                pixel[3] = ((alpha + full_opacity / 2) / full_opacity) as u8;
            }
        }
        raster.trim()
    }
}

fn validate_shape_mask(bytes: &[u8]) -> Result<()> {
    let mut mask = Reader::new(bytes);
    ensure!(
        mask.u32()? == 3 && mask.u32()? & !2 == 0,
        "形状图层的矢量蒙版格式或状态不支持离线缓存"
    );
    // Photoshop pads some vector mask blocks to a four-byte boundary.
    let (paths, padding) = mask.remaining().as_chunks::<26>();
    ensure!(matches!(padding, [] | [0, 0]), "形状图层的矢量蒙版长度无效");
    let mut closed_path = false;
    let mut remaining_knots = 0;
    let mut first_knot_selector = 0;
    for path in paths {
        let selector = u16::from_be_bytes([path[0], path[1]]);
        match selector {
            0 | 3 if remaining_knots == 0 => {
                remaining_knots = u16::from_be_bytes([path[2], path[3]]);
                ensure!(remaining_knots > 0, "形状图层的矢量子路径没有锚点");
                first_knot_selector = selector + 1;
                closed_path |= selector == 0;
            }
            1 | 2 | 4 | 5
                if remaining_knots > 0
                    && (first_knot_selector..=first_knot_selector + 1).contains(&selector) =>
            {
                remaining_knots -= 1;
            }
            6..=8 if remaining_knots == 0 => {}
            _ => anyhow::bail!("形状图层的矢量路径记录无效"),
        }
    }
    ensure!(remaining_knots == 0, "形状图层的矢量路径锚点数量不足");
    ensure!(closed_path, "形状图层的矢量蒙版缺少闭合路径");
    Ok(())
}

pub(crate) struct Reader<'data> {
    bytes: &'data [u8],
    pos: usize,
}

impl<'data> Reader<'data> {
    pub(crate) fn new(bytes: &'data [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn take(&mut self, len: usize) -> Result<&'data [u8]> {
        let end = self.pos.checked_add(len).context("PSD 段长度溢出")?;
        let result = self
            .bytes
            .get(self.pos..end)
            .context("PSD 段截断或长度无效")?;
        self.pos = end;
        Ok(result)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.take(N)?.try_into()?)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    fn i16(&mut self) -> Result<i16> {
        Ok(i16::from_be_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    fn rect(&mut self) -> Result<Rect> {
        Ok(Rect {
            top: self.i32()?,
            left: self.i32()?,
            bottom: self.i32()?,
            right: self.i32()?,
        })
    }

    pub(crate) fn section(&mut self) -> Result<&'data [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    pub(crate) fn remaining(&self) -> &'data [u8] {
        &self.bytes[self.pos..]
    }

    fn pascal(&mut self, align: usize) -> Result<&'data [u8]> {
        let len = usize::from(self.u8()?);
        let data = self.take(len)?;
        self.take((len + 1).next_multiple_of(align) - len - 1)?;
        Ok(data)
    }
}

fn parse_record<'data>(reader: &mut Reader<'data>) -> Result<Record<'data>> {
    let start = reader.pos;
    let rect = reader.rect()?;
    let count = reader.u16()?;
    ensure!(count <= 56, "无效的通道数量");
    let mut channels = Vec::with_capacity(count as usize);
    let mut unsupported = Vec::new();
    for _ in 0..count {
        let id = reader.i16()?;
        ensure!(
            !channels
                .iter()
                .any(|channel: &Channel<'_>| channel.id == id),
            "重复通道 {id}"
        );
        if !matches!(id, -2..=2) {
            unsupported.push(format!("通道 {id}"));
        }
        channels.push(Channel {
            id,
            length: reader.u32()? as usize,
            bytes: &[],
        });
    }
    ensure!(reader.take(4)? == b"8BIM", "图层签名无效");
    let blend = reader.array::<4>()?;
    let opacity = reader.u8()?;
    let clipping = reader.u8()?;
    let flags = reader.u8()?;
    reader.take(1)?;
    let mut extra = Reader::new(reader.section()?);
    let raw = &reader.bytes[start..reader.pos];
    let mask_data = extra.section()?;
    let ranges = extra.section()?;
    if !ranges.len().is_multiple_of(4)
        || ranges
            .as_chunks::<4>()
            .0
            .iter()
            .any(|chunk| *chunk != [0, 0, 255, 255])
    {
        unsupported.push("自定义混合颜色带".into());
    }
    if clipping != 0 {
        unsupported.push("剪贴蒙版".into());
    }
    let pascal = extra.pascal(4)?;
    let mut unicode = None;
    let mut layer_id = None;
    let mut tysh = None;
    let mut smart_object = false;
    let mut object_effects = None;
    let mut shape_fill = None;
    let mut shape_mask = None;
    let mut shape_stroke = None;
    let mut fill_opacity = None;
    let mut section = 0;
    let mut group_blend = None;
    let mut blocks = 0;
    while extra.remaining().len() >= 12 {
        blocks += 1;
        ensure!(blocks <= MAX_BLOCKS, "图层附加信息块数量超限");
        ensure!(extra.take(4)? == b"8BIM", "附加层信息签名无效或不是 PSD v1");
        let key = extra.array::<4>()?;
        let bytes = extra.section()?;
        extra.take(bytes.len() % 2)?;
        match &key {
            b"luni" => {
                ensure!(unicode.is_none(), "重复图层 Unicode 名");
                let mut name = Reader::new(bytes);
                let units = name.u32()? as usize;
                ensure!(units <= 2048, "图层名称过长");
                let chars = name
                    .take(units * 2)?
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_be_bytes)
                    .collect::<Vec<_>>();
                unicode = Some(
                    String::from_utf16(&chars)?
                        .trim_end_matches('\0')
                        .to_owned(),
                );
            }
            b"lsct" | b"lsdk" => {
                let mut divider = Reader::new(bytes);
                section = divider.u32()?;
                ensure!(section <= 3, "未知图组标记 {section}");
                if divider.remaining().len() >= 8 {
                    ensure!(divider.take(4)? == b"8BIM", "图组签名无效");
                    group_blend = Some(divider.array::<4>()?);
                }
            }
            b"TySh" => {
                ensure!(tysh.replace(bytes).is_none(), "重复 TySh 文字块");
            }
            b"PlLd" | b"plLd" | b"SoLd" | b"SoLE" => smart_object = true,
            b"lfx2" => {
                ensure!(
                    object_effects.replace(bytes).is_none(),
                    "重复 lfx2 图层样式块"
                );
                unsupported.push("lfx2".into());
            }
            b"iOpa" => match bytes {
                [value] | [value, _, _, _] if fill_opacity.is_none() => fill_opacity = Some(*value),
                _ => unsupported.push("无效或重复的填充不透明度 (iOpa)".into()),
            },
            b"knko" | b"infx" if bytes.first() == Some(&0) => {}
            b"lyid" => layer_id = Some(Reader::new(bytes).i32()?),
            b"lspf" | b"lclr" | b"shmd" | b"fxrp" | b"clbl" | b"lyvr" | b"lnsr" | b"lmgm"
            | b"tsly" | b"lspc" => {}
            key => {
                let repeated = match key {
                    b"SoCo" | b"vscg" => shape_fill.replace((*key, bytes)).is_some(),
                    b"vmsk" | b"vsms" => shape_mask.replace(bytes).is_some(),
                    b"vstk" => shape_stroke.replace(bytes).is_some(),
                    _ => false,
                };
                let name = String::from_utf8_lossy(key);
                if repeated {
                    unsupported.push(format!("重复 PSD 特性 {name}"));
                }
                unsupported.push(name.into_owned());
            }
        }
    }
    ensure!(
        extra.remaining().iter().all(|value| *value == 0),
        "附加层信息尾部无效"
    );
    let is_group = matches!(section, 1 | 2);
    let backdrop_blend = ![b"norm", if is_group { b"pass" } else { b"norm" }].contains(&&blend)
        || group_blend
            .as_ref()
            .is_some_and(|key| ![b"norm", b"pass"].contains(&key));
    if backdrop_blend {
        unsupported.push(format!(
            "混合模式 {}",
            String::from_utf8_lossy(group_blend.as_ref().unwrap_or(&blend))
        ));
    }
    if section == 0 && flags & 0x18 == 0x18 {
        unsupported.push(SPECIAL_LAYER.into());
    }
    let fill_opacity = fill_opacity.unwrap_or(255);
    if fill_opacity != 255 && (section != 0 || tysh.is_some()) {
        unsupported.push("仅支持普通像素层的填充不透明度 (iOpa)".into());
    }
    let mask_channel = channels.iter().any(|channel| channel.id == -2);
    let shape_cache = if section == 0
        && flags & 0x18 == 0x18
        && tysh.is_none()
        && !smart_object
        && mask_data.is_empty()
        && !mask_channel
        && fill_opacity == 255
        && let (Some((key, fill)), Some(mask)) = (shape_fill, shape_mask)
    {
        let descriptor = match &key {
            b"SoCo" => Some(fill),
            b"vscg" if shape_stroke.is_some() => fill.strip_prefix(b"SoCo"),
            _ => None,
        };
        descriptor.map(|fill| SolidShape {
            fill,
            mask,
            stroke: shape_stroke,
        })
    } else {
        None
    };
    let pixel_mask = if mask_data.is_empty() && !mask_channel {
        None
    } else if section != 0 || tysh.is_some() || channels.iter().any(|channel| channel.id == -3) {
        unsupported.push("图组、文字或复合图层蒙版".into());
        None
    } else if mask_data.is_empty() || !mask_channel {
        unsupported.push("像素蒙版缺少矩形数据或通道 -2".into());
        None
    } else {
        match PixelMask::read(mask_data) {
            Ok(mask) => Some(mask),
            Err(error) => {
                unsupported.push(format!("像素蒙版: {error:#}"));
                None
            }
        }
    };
    let name = match unicode {
        Some(name) => name,
        None => std::str::from_utf8(pascal)
            .context("缺少 Unicode 名，无法读取旧式图层名")?
            .to_owned(),
    };
    Ok(Record {
        name,
        layer_id,
        rect,
        opacity,
        fill_opacity,
        hidden: flags & 2 != 0,
        tysh,
        raw,
        channels,
        smart_object,
        clipping: clipping != 0,
        backdrop_blend,
        object_effects,
        shape_cache,
        pixel_mask,
        section,
        unsupported,
    })
}

impl<'data> Psd<'data> {
    pub fn read(bytes: &'data [u8]) -> Result<Self> {
        let mut file = Reader::new(bytes);
        ensure!(
            file.take(4)? == b"8BPS" && file.u16()? == 1,
            "只支持 PSD v1，不支持 PSB"
        );
        ensure!(file.take(6)? == [0; 6], "PSD 保留头字段无效");
        let composite_channels = file.u16()?;
        ensure!(
            (3..=56).contains(&composite_channels),
            "无效的 RGB PSD 通道数"
        );
        let bottom = file.i32()?;
        let right = file.i32()?;
        let canvas = Rect {
            left: 0,
            top: 0,
            right,
            bottom,
        };
        canvas.dimensions()?;
        ensure!(right > 0 && bottom > 0, "画布为空");
        ensure!(file.u16()? == 8 && file.u16()? == 3, "只支持 RGB/8 bit PSD");
        ensure!(file.section()?.is_empty(), "RGB PSD 色彩模式段异常");
        let prefix = &bytes[..file.pos];
        let resources = file.section()?;
        let mut layer_mask = Reader::new(file.section()?);
        let composite = file.remaining();
        let mut info = Reader::new(layer_mask.section().context("PSD 没有图层数据")?);
        let mask_tail = layer_mask.remaining();
        if !mask_tail.is_empty() {
            let global_mask = layer_mask.section()?;
            // A per-layer overlay setting is stored in this section by older Photoshop versions.
            ensure!(
                global_mask.is_empty()
                    || (global_mask.len() >= 13
                        && global_mask[12] == 128
                        && global_mask[13..].iter().all(|byte| *byte == 0)),
                "不支持 PSD 全局蒙版"
            );
            let mut tags = Reader::new(layer_mask.remaining());
            let mut blocks = 0;
            while tags.remaining().len() >= 12 {
                blocks += 1;
                ensure!(blocks <= MAX_BLOCKS, "文档级附加信息块数量超限");
                let sig = tags.take(4)?;
                ensure!(sig == b"8BIM", "无效的文档级附加信息");
                let key = tags.take(4)?;
                ensure!(
                    !matches!(
                        key,
                        b"artb" | b"artd" | b"abdd" | b"Layr" | b"Lr16" | b"Lr32"
                    ),
                    "不支持画板或替代图层段"
                );
                let data = tags.section()?;
                tags.take(data.len().next_multiple_of(4) - data.len())?;
            }
            ensure!(
                tags.remaining().len() <= 3 && tags.remaining().iter().all(|byte| *byte == 0),
                "文档级附加信息尾部无效"
            );
        }
        let signed_count = info.i16().context("PSD 没有图层记录")?;
        let count = usize::from(signed_count.unsigned_abs());
        ensure!((1..=MAX_LAYERS).contains(&count), "图层记录数量超限或为空");
        let mut records = Vec::with_capacity(count);
        for index in 0..count {
            records.push(
                parse_record(&mut info).with_context(|| format!("PSD 图层记录 #{}", index + 1))?,
            );
        }
        for record in &mut records {
            for channel in &mut record.channels {
                channel.bytes = info
                    .take(channel.length)
                    .with_context(|| format!("图层 {:?} 通道 {}", record.name, channel.id))?;
            }
        }
        ensure!(
            info.remaining().len() <= 3 && info.remaining().iter().all(|byte| *byte == 0),
            "图层通道区长度不一致"
        );
        let layers = layer_tree(&records)?;
        Ok(Self {
            canvas,
            records,
            layers,
            prefix,
            resources,
            mask_tail,
            composite,
            composite_channels,
            has_merged_alpha: signed_count < 0,
        })
    }

    pub fn resources(&self) -> Result<Vec<Resource<'data>>> {
        let mut reader = Reader::new(self.resources);
        let mut resources = Vec::new();
        while !reader.remaining().is_empty() {
            ensure!(resources.len() < MAX_BLOCKS, "PSD 图像资源块数量超限");
            let start = reader.pos;
            ensure!(reader.take(4)? == b"8BIM", "PSD 图像资源签名无效");
            let id = reader.u16()?;
            reader.pascal(2)?;
            let bytes = reader.section()?;
            reader.take(bytes.len() % 2)?;
            resources.push(Resource {
                id,
                raw: &reader.bytes[start..reader.pos],
                bytes,
            });
        }
        Ok(resources)
    }

    pub fn validate_composite(&self) -> Result<()> {
        let (width, height) = self.canvas.dimensions()?;
        validate_channels(self.composite, width, height, self.composite_channels)
    }
}

fn layer_tree(records: &[Record<'_>]) -> Result<Vec<Layer>> {
    let mut stack: Vec<(usize, Vec<Layer>)> = vec![(0, Vec::new())];
    for (index, record) in records.iter().enumerate().rev() {
        match record.section {
            1 | 2 => {
                ensure!(stack.len() <= MAX_DEPTH, "图层组嵌套过深");
                stack.push((index, Vec::new()));
            }
            3 => {
                ensure!(stack.len() > 1, "图层组标记不配对");
                let (record, children) = stack.pop().context("图组不配对")?;
                stack
                    .last_mut()
                    .context("图组不配对")?
                    .1
                    .push(Layer { record, children });
            }
            _ => stack.last_mut().context("图组不配对")?.1.push(Layer {
                record: index,
                children: Vec::new(),
            }),
        }
    }
    ensure!(stack.len() == 1, "图层组未闭合");
    Ok(stack.pop().context("图层树缺失")?.1)
}

fn encoded_channels(bytes: &[u8], width: u32, height: u32, channels: u16) -> Result<(u16, &[u8])> {
    let mut reader = Reader::new(bytes);
    let expected = u64::from(width) * u64::from(height) * u64::from(channels);
    ensure!(expected <= MAX_DECODED as u64, "通道解压尺寸超限");
    let compression = reader.u16()?;
    ensure!(compression <= 3, "未知的 PSD 通道压缩方式 {compression}");
    let data = reader.remaining();
    ensure!(
        compression != 0 || data.len() as u64 == expected,
        "RAW 通道长度不匹配"
    );
    Ok((compression, data))
}

fn validate_channels(bytes: &[u8], width: u32, height: u32, channels: u16) -> Result<()> {
    let (compression, data) = encoded_channels(bytes, width, height, channels)?;
    let rows = height as usize * usize::from(channels);
    match compression {
        0 => Ok(()),
        1 => read_rle(data, width as usize, rows, None),
        2 | 3 => inflate_exact(data, width as usize * rows, None),
        _ => unreachable!(),
    }
}

pub fn decode_channels(
    bytes: &[u8],
    width: u32,
    height: u32,
    channels: u16,
) -> Result<Cow<'_, [u8]>> {
    let (compression, data) = encoded_channels(bytes, width, height, channels)?;
    let rows = height as usize * usize::from(channels);
    let width = width as usize;
    let expected = rows * width;
    ensure!(expected <= 4 * 16_777_216, "通道解压尺寸超限");
    if compression == 0 {
        return Ok(Cow::Borrowed(data));
    }
    let mut result = Vec::new();
    result
        .try_reserve_exact(expected)
        .context("为 PSD 解压通道分配内存")?;
    if compression == 1 {
        read_rle(data, width, rows, Some(&mut result))?;
    } else {
        inflate_exact(data, expected, Some(&mut result))?;
        if compression == 3 && width > 0 {
            for row in result.chunks_exact_mut(width) {
                for index in 1..width {
                    row[index] = row[index].wrapping_add(row[index - 1]);
                }
            }
        }
    }
    Ok(Cow::Owned(result))
}

fn read_rle(data: &[u8], width: usize, rows: usize, mut out: Option<&mut Vec<u8>>) -> Result<()> {
    let mut reader = Reader::new(data);
    let table = reader.take(rows * 2)?;
    for &pair in table.as_chunks::<2>().0 {
        let len = usize::from(u16::from_be_bytes(pair));
        unpack_row(reader.take(len)?, width, out.as_deref_mut())?;
    }
    ensure!(reader.remaining().is_empty(), "RLE 通道长度不匹配");
    Ok(())
}

fn unpack_row(data: &[u8], width: usize, mut out: Option<&mut Vec<u8>>) -> Result<()> {
    let mut reader = Reader::new(data);
    let mut written = 0;
    while !reader.remaining().is_empty() {
        match reader.u8()? as i8 {
            -128 => {}
            count @ 0..=127 => {
                let len = count as usize + 1;
                written += len;
                ensure!(written <= width, "RLE 行超出宽度");
                let literals = reader.take(len)?;
                if let Some(out) = out.as_deref_mut() {
                    out.extend_from_slice(literals);
                }
            }
            count => {
                let len = (1 - i16::from(count)) as usize;
                written += len;
                ensure!(written <= width, "RLE 行超出宽度");
                let value = reader.u8()?;
                if let Some(out) = out.as_deref_mut() {
                    out.resize(out.len() + len, value);
                }
            }
        }
    }
    ensure!(written == width, "RLE 行不足宽度");
    Ok(())
}

fn inflate_exact(data: &[u8], expected: usize, mut out: Option<&mut Vec<u8>>) -> Result<()> {
    let mut decoder = Decompress::new(true);
    let mut scratch = [0; 32 * 1024];
    loop {
        let offset = decoder.total_in() as usize;
        let before = decoder.total_out() as usize;
        let capacity = scratch.len().min(expected - before + 1);
        let status = decoder.decompress(
            &data[offset..],
            &mut scratch[..capacity],
            FlushDecompress::None,
        )?;
        let after = decoder.total_out() as usize;
        ensure!(after <= expected, "ZIP 通道解压长度超限");
        if let Some(out) = out.as_deref_mut() {
            out.extend_from_slice(&scratch[..after - before]);
        }
        if status == Status::StreamEnd {
            ensure!(
                after == expected && decoder.total_in() as usize == data.len(),
                "ZIP 通道长度不匹配"
            );
            return Ok(());
        }
        ensure!(
            decoder.total_in() as usize > offset || after > before,
            "ZIP 通道流截断"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packbits_decodes_repeats_and_literals_and_rejects_overflow() {
        let mut result = Vec::new();
        unpack_row(&[255, 8, 1, 4, 5, 128], 4, Some(&mut result)).unwrap();
        assert_eq!(result, [8, 8, 4, 5]);
        assert!(unpack_row(&[255, 9], 1, None).is_err());
        assert!(unpack_row(&[1, 9], 2, None).is_err());
    }

    #[test]
    fn channels_check_exact_lengths_and_reverse_zip_prediction() {
        use flate2::{Compression, write::ZlibEncoder};
        use std::io::Write;

        let raw = [0, 0, 100, 20, 0, 25];
        assert!(matches!(
            decode_channels(&raw, 2, 2, 1).unwrap(),
            Cow::Borrowed(_)
        ));
        assert!(decode_channels(&raw, 2, 1, 1).is_err());
        let mut encoder = ZlibEncoder::new(vec![0, 3], Compression::fast());
        encoder.write_all(&[100, 176, 0, 25]).unwrap();
        let mut zip = encoder.finish().unwrap();
        assert_eq!(*decode_channels(&zip, 2, 2, 1).unwrap(), raw[2..]);
        assert!(decode_channels(&zip, 2, 1, 1).is_err());
        assert!(decode_channels(&zip[..zip.len() - 1], 2, 2, 1).is_err());
        zip.push(0);
        assert!(decode_channels(&zip, 2, 2, 1).is_err());
    }
}
