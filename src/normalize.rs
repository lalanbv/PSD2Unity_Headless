use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use ag_psd::helpers::write_data_rle;
use ag_psd::psd::PixelData;
use anyhow::{Context, Result, ensure};
use image::{
    ExtendedColorType, Rgb, RgbImage, Rgba, RgbaImage, codecs::jpeg::JpegEncoder, imageops,
};

use crate::export::{save_png, save_rgba};
use crate::psd::{MAX_FILE, Psd, Rect, decode_channels};

const PREVIEW_WIDTH: u32 = 480;
const PREVIEW_HEIGHT: u32 = 270;

pub fn write(psd: &Psd<'_>, destination: &Path, preview: &Path) -> Result<()> {
    let (width, height) = psd.canvas.dimensions()?;
    let resources = psd.resources()?;
    let version = resources
        .iter()
        .find(|res| res.id == 1057)
        .context("新 PSD 缺少兼容性标志")?;
    ensure!(version.bytes.get(4) == Some(&1), "新 PSD 没有完整合成图");
    let resolution = resources
        .iter()
        .find(|res| res.id == 1005)
        .context("新 PSD 缺少分辨率资源")?;
    ensure!(
        resolution.bytes == [0, 72, 0, 0, 0, 1, 0, 1, 0, 72, 0, 0, 0, 1, 0, 1],
        "新 PSD 不是横纵 72 PPI（Inches）"
    );
    ensure!(
        matches!(
            (psd.composite_channels, psd.has_merged_alpha),
            (3, false) | (4, true)
        ),
        "生成器输出了未经验证的合成通道格式"
    );
    let area = width as usize * height as usize;
    let thumbnail = write_preview(psd, preview, width, height)?;
    let mut output = BufWriter::new(File::create(destination)?);
    output.write_all(psd.prefix)?;
    let resource_size = thumbnail.len()
        + resources
            .iter()
            .filter(|res| !matches!(res.id, 1033 | 1036))
            .map(|res| res.raw.len())
            .sum::<usize>();
    write_u32(&mut output, resource_size as u64)?;
    for res in resources
        .iter()
        .filter(|res| !matches!(res.id, 1033 | 1036))
    {
        output.write_all(res.raw)?;
    }
    output.write_all(&thumbnail)?;

    let mask_pos = output.stream_position()?;
    output.write_all(&[0; 8])?;
    let info_start = mask_pos + 8;
    let layer_count = psd.records.len() as i16;
    output.write_all(
        &(if psd.has_merged_alpha {
            -layer_count
        } else {
            layer_count
        })
        .to_be_bytes(),
    )?;
    let mut cursor = info_start + 2;
    let mut record_positions = Vec::with_capacity(psd.records.len());
    for record in &psd.records {
        record_positions.push(cursor);
        if record.is_content() {
            ensure!(
                psd.canvas.contains(record.rect),
                "内容层超出画布，不做破坏性裁剪: {:?}",
                record.name
            );
            ensure!(
                record.channels.len() == 4,
                "新 PSD 内容层必须为 RGBA: {:?}",
                record.name
            );
            record
                .check_renderable()
                .with_context(|| format!("新 PSD 层 {:?}", record.name))?;
            write_rect(&mut output, psd.canvas)?;
            output.write_all(&record.raw[16..])?;
        } else {
            output.write_all(record.raw)?;
        }
        cursor += record.raw.len() as u64;
    }

    let mut patches = Vec::new();
    let mut scratch = Vec::new();
    for (record, offset) in psd.records.iter().zip(record_positions) {
        if !record.is_content() || record.rect == psd.canvas {
            for channel in &record.channels {
                output.write_all(channel.bytes)?;
                cursor += channel.bytes.len() as u64;
            }
            continue;
        }
        let pixels = record.rgba()?.pad(psd.canvas)?.pixels;
        let pixel_data = PixelData {
            width,
            height,
            data: pixels.into_raw(),
        };
        scratch.resize(2 * area + 2 * height as usize, 0);
        for (index, channel) in record.channels.iter().enumerate() {
            let plane = match channel.id {
                0..=2 => channel.id as usize,
                -1 => 3,
                _ => anyhow::bail!("新 PSD 通道 ID 不支持: {}", channel.id),
            };
            let encoded = write_data_rle(&mut scratch, &pixel_data, &[plane], false)
                .context("RLE 编码新图层")?;
            let length = encoded.len() as u64 + 2;
            cursor += length;
            ensure!(cursor <= MAX_FILE, "规范化 PSD 容量超过 {MAX_FILE} 字节");
            output.write_all(&1u16.to_be_bytes())?;
            output.write_all(&encoded)?;
            patches.push((offset + 20 + 6 * index as u64, length));
        }
    }
    if cursor % 2 != 0 {
        output.write_all(&[0])?;
        cursor += 1;
    }
    let info_size = cursor - info_start;
    let mask_size = 4 + info_size + psd.mask_tail.len() as u64;
    ensure!(
        cursor + psd.mask_tail.len() as u64 + psd.composite.len() as u64 <= MAX_FILE,
        "规范化 PSD 容量超过 {MAX_FILE} 字节"
    );
    output.write_all(psd.mask_tail)?;
    output.write_all(psd.composite)?;
    output.seek(SeekFrom::Start(mask_pos))?;
    write_u32(&mut output, mask_size)?;
    write_u32(&mut output, info_size)?;
    for (offset, length) in patches {
        output.seek(SeekFrom::Start(offset))?;
        write_u32(&mut output, length)?;
    }
    output.flush()?;
    Ok(())
}

fn write_preview(psd: &Psd<'_>, preview: &Path, width: u32, height: u32) -> Result<Vec<u8>> {
    let planes = decode_channels(psd.composite, width, height, psd.composite_channels)
        .context("读取新 PSD 的内嵌合成图")?;
    let area = width as usize * height as usize;
    let (red, rest) = planes.split_at(area);
    let (green, rest) = rest.split_at(area);
    let (blue, alpha) = rest.split_at(area);
    let composite = RgbImage::from_fn(width, height, |col, row| {
        let index = row as usize * width as usize + col as usize;
        Rgb([red[index], green[index], blue[index]])
    });
    if psd.has_merged_alpha {
        let preview_pixels = RgbaImage::from_fn(width, height, |col, row| {
            let index = row as usize * width as usize + col as usize;
            let [red, green, blue] = [red[index], green[index], blue[index]]
                .map(|channel| unmatte(channel, alpha[index]));
            Rgba([red, green, blue, alpha[index]])
        });
        save_rgba(preview, &preview_pixels)?;
    } else {
        save_png(
            preview,
            composite.as_raw(),
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
    }
    drop(planes);
    thumbnail_resource(&composite)
}

pub fn verify(original: &Psd<'_>, normalized: &Psd<'_>) -> Result<usize> {
    ensure!(
        original.composite == normalized.composite
            && original.canvas == normalized.canvas
            && original.has_merged_alpha == normalized.has_merged_alpha
            && original.composite_channels == normalized.composite_channels
            && original.records.len() == normalized.records.len(),
        "规范化改变了合成图、画布或层数"
    );
    let resources = normalized.resources()?;
    let thumbnails = resources
        .iter()
        .filter(|res| res.id == 1036)
        .collect::<Vec<_>>();
    ensure!(thumbnails.len() == 1, "PSD 文件必须只保留一张新缩略图");
    let bytes = thumbnails[0].bytes;
    ensure!(
        bytes.len() > 28 && bytes[..12] == [0, 0, 0, 1, 0, 0, 1, 224, 0, 0, 1, 14],
        "缩略图头不是 480×270 JPEG"
    );
    let thumb = image::load_from_memory_with_format(&bytes[28..], image::ImageFormat::Jpeg)?;
    ensure!(
        thumb.width() == PREVIEW_WIDTH && thumb.height() == PREVIEW_HEIGHT,
        "缩略图尺寸不符"
    );
    let mut count = 0;
    for (before, after) in original.records.iter().zip(&normalized.records) {
        ensure!(
            before.name == after.name
                && before.tysh == after.tysh
                && before.opacity == after.opacity
                && before.fill_opacity == after.fill_opacity
                && before.hidden == after.hidden,
            "规范化改变了图层属性: {:?}",
            before.name
        );
        if before.is_content() {
            ensure!(
                after.is_content() && after.rect == normalized.canvas,
                "内容层没有全画布补边: {:?}",
                after.name
            );
            let expected = before.rgba()?.pad(normalized.canvas)?;
            ensure!(
                expected.pixels == after.rgba()?.pixels,
                "规范化改变了 RGBA: {:?}",
                after.name
            );
            count += 1;
        } else {
            ensure!(
                before.raw == after.raw,
                "规范化改变了组记录: {:?}",
                before.name
            );
        }
    }
    Ok(count)
}

/// 固定 JPEG 资源框，内部按画布宽高比缩放并居中，不拉伸竖稿或超宽稿。
fn fit_thumbnail(image: &RgbImage) -> RgbImage {
    let scale = (f64::from(PREVIEW_WIDTH) / f64::from(image.width()))
        .min(f64::from(PREVIEW_HEIGHT) / f64::from(image.height()));
    let width = ((f64::from(image.width()) * scale).round() as u32).max(1);
    let height = ((f64::from(image.height()) * scale).round() as u32).max(1);
    let fitted = imageops::resize(image, width, height, imageops::FilterType::Triangle);
    if width == PREVIEW_WIDTH && height == PREVIEW_HEIGHT {
        return fitted;
    }
    let mut result = RgbImage::from_pixel(PREVIEW_WIDTH, PREVIEW_HEIGHT, Rgb([255; 3]));
    imageops::replace(
        &mut result,
        &fitted,
        i64::from((PREVIEW_WIDTH - width) / 2),
        i64::from((PREVIEW_HEIGHT - height) / 2),
    );
    result
}

fn thumbnail_resource(image: &RgbImage) -> Result<Vec<u8>> {
    let thumbnail = fit_thumbnail(image);
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 90).encode_image(&thumbnail)?;
    let width_bytes = (PREVIEW_WIDTH * 24).div_ceil(32) * 4;
    let mut res = Vec::new();
    res.extend_from_slice(b"8BIM");
    res.extend_from_slice(&1036_u16.to_be_bytes());
    res.extend_from_slice(&[0, 0]);
    write_u32(&mut res, 28 + jpeg.len() as u64)?;
    for word in [
        1,
        PREVIEW_WIDTH,
        PREVIEW_HEIGHT,
        width_bytes,
        width_bytes * PREVIEW_HEIGHT,
        jpeg.len() as u32,
    ] {
        res.extend_from_slice(&word.to_be_bytes());
    }
    res.extend_from_slice(&[0, 24, 0, 1]);
    res.extend_from_slice(&jpeg);
    if jpeg.len() % 2 != 0 {
        res.push(0);
    }
    Ok(res)
}

#[cfg(test)]
#[test]
fn thumbnail_centers_portrait_and_ultrawide_content() {
    for (w, h, x, y) in [
        (108, 192, 164, 0),
        (800, 200, 0, 75),
        (160, 90, 0, 0),
        (1, 8192, 239, 0),
    ] {
        let original = RgbImage::from_pixel(w, h, Rgb([0; 3]));
        let fitted = fit_thumbnail(&original);
        assert_eq!(fitted.dimensions(), (480, 270));
        assert_eq!(*fitted.get_pixel(x, y), Rgb([0; 3]));
        if x > 0 {
            assert_eq!(*fitted.get_pixel(x - 1, y), Rgb([255; 3]));
        }
        if y > 0 {
            assert_eq!(*fitted.get_pixel(x, y - 1), Rgb([255; 3]));
        }
    }
}

fn unmatte(channel: u8, alpha: u8) -> u8 {
    if alpha == 0 {
        return 0;
    }
    let alpha = i32::from(alpha);
    ((i32::from(channel) * 255 - 255 * (255 - alpha) + alpha / 2) / alpha).clamp(0, 255) as u8
}

fn write_rect(output: &mut impl Write, rect: Rect) -> Result<()> {
    for coord in [rect.top, rect.left, rect.bottom, rect.right] {
        output.write_all(&coord.to_be_bytes())?;
    }
    Ok(())
}

fn write_u32(output: &mut impl Write, number: u64) -> Result<()> {
    output.write_all(&u32::try_from(number)?.to_be_bytes())?;
    Ok(())
}
