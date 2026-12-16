use ag_psd::descriptor::{Descriptor, read_version_and_descriptor};
use ag_psd::psd::LayerTextData;
use ag_psd::reader::PsdReader;
use ag_psd::{EngineValue, parse_engine_data, text::decode_engine_data};
use anyhow::{Result, anyhow, bail, ensure};

use crate::psd::Reader;

const MAX_DEPTH: usize = 32;
const MAX_FIELDS: usize = 4096;
const MAX_TOKENS: usize = 16_384;

pub fn validate(bytes: &[u8]) -> Result<Option<&[u8]>> {
    let mut reader = Reader::new(bytes);
    ensure!(reader.u16()? == 1, "TySh 版本无效");
    reader.take(48)?;
    ensure!(
        reader.u16()? == 50 && reader.u32()? == 16,
        "TySh 文字描述符版本无效"
    );
    let mut budget = MAX_FIELDS;
    let engine = descriptor(&mut reader, 0, &mut budget)?;
    ensure!(
        reader.u16()? == 1 && reader.u32()? == 16,
        "TySh 变形描述符版本无效"
    );
    descriptor(&mut reader, 0, &mut budget)?;
    reader.take(16)?;
    ensure!(
        reader.remaining().iter().all(|byte| *byte == 0),
        "TySh 尾部无效"
    );
    Ok(engine)
}

pub fn read_descriptor(bytes: &[u8]) -> Result<Descriptor> {
    ensure!(bytes.len() <= 1024 * 1024, "PSD 描述符过大");
    let mut reader = Reader::new(bytes);
    ensure!(reader.u32()? == 16, "PSD 描述符版本无效");
    let mut budget = MAX_FIELDS;
    descriptor(&mut reader, 0, &mut budget)?;
    ensure!(
        reader.remaining().iter().all(|byte| *byte == 0),
        "PSD 描述符尾部无效"
    );
    Ok(read_version_and_descriptor(&mut PsdReader::new(
        bytes, None, None,
    ))?)
}

// Photoshop can omit a run's fill or size when it inherits from the normal sheet.
// The upstream decoder resolves shared explicit run fields but does not read this sheet.
pub fn apply_normal_style(bytes: &[u8], text: &mut LayerTextData) -> Result<()> {
    let Some(style) = text.style.as_mut() else {
        return Ok(());
    };
    if style.fill_color.is_some()
        && style.font_size.is_some()
        && style.fill_flag.is_some()
        && style.stroke_flag.is_some()
    {
        return Ok(());
    }
    fn property<'a>(value: &'a EngineValue, key: &str) -> Option<&'a EngineValue> {
        let EngineValue::Dict(entries) = value else {
            return None;
        };
        entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    let engine = parse_engine_data(bytes).map_err(|error| anyhow!("EngineData: {error:?}"))?;
    let Some(resources) = property(&engine, "ResourceDict") else {
        return Ok(());
    };
    let Some(EngineValue::Number(index)) = property(resources, "TheNormalStyleSheet") else {
        return Ok(());
    };
    let Some(EngineValue::Array(sheets)) = property(resources, "StyleSheetSet") else {
        return Ok(());
    };
    ensure!(
        index.fract() == 0.0 && *index >= 0.0 && *index < sheets.len() as f64,
        "EngineData 默认文字样式索引无效"
    );
    let sheet = &sheets[*index as usize];
    // Decode the sheet via the same style decoder as a normal Photoshop run.
    let dict = |entries: &[(&str, EngineValue)]| {
        EngineValue::Dict(
            entries
                .iter()
                .map(|(name, value)| ((*name).into(), value.clone()))
                .collect(),
        )
    };
    let font_set = property(resources, "FontSet")
        .cloned()
        .unwrap_or(EngineValue::Null);
    let sample = dict(&[
        ("ResourceDict", dict(&[("FontSet", font_set)])),
        (
            "EngineDict",
            dict(&[
                ("Editor", dict(&[("Text", EngineValue::Str("x".into()))])),
                (
                    "StyleRun",
                    dict(&[
                        (
                            "RunArray",
                            EngineValue::Array(vec![dict(&[("StyleSheet", sheet.clone())])]),
                        ),
                        (
                            "RunLengthArray",
                            EngineValue::Array(vec![EngineValue::Number(1.0)]),
                        ),
                    ]),
                ),
            ]),
        ),
    ]);
    if let Some(defaults) = decode_engine_data(&sample).style {
        style.fill_color = style.fill_color.or(defaults.fill_color);
        style.font_size = style.font_size.or(defaults.font_size);
        style.fill_flag = style.fill_flag.or(defaults.fill_flag);
        style.stroke_flag = style.stroke_flag.or(defaults.stroke_flag);
        style.font = style.font.take().or(defaults.font);
    }
    Ok(())
}

fn unicode(reader: &mut Reader<'_>) -> Result<()> {
    let count = reader.u32()? as usize;
    ensure!(count <= reader.remaining().len() / 2, "TySh 字符串长度无效");
    reader.take(count * 2)?;
    Ok(())
}

fn identifier<'data>(reader: &mut Reader<'data>) -> Result<&'data [u8]> {
    let length = reader.u32()? as usize;
    reader.take(if length == 0 { 4 } else { length })
}

fn class(reader: &mut Reader<'_>) -> Result<()> {
    unicode(reader)?;
    identifier(reader)?;
    Ok(())
}

fn count(reader: &mut Reader<'_>, budget: &mut usize) -> Result<usize> {
    let count = reader.u32()? as usize;
    ensure!(count <= *budget, "TySh 描述符字段数量超限");
    *budget -= count;
    Ok(count)
}

fn descriptor<'data>(
    reader: &mut Reader<'data>,
    depth: usize,
    budget: &mut usize,
) -> Result<Option<&'data [u8]>> {
    ensure!(depth <= MAX_DEPTH, "PSD 描述符嵌套超限");
    class(reader)?;
    let mut engine = None;
    for _ in 0..count(reader, budget)? {
        let key = identifier(reader)?;
        if let Some(bytes) = value(reader, depth, budget, key == b"EngineData")? {
            ensure!(engine.replace(bytes).is_none(), "重复 EngineData");
        }
    }
    Ok(engine)
}

fn value<'data>(
    reader: &mut Reader<'data>,
    depth: usize,
    budget: &mut usize,
    engine: bool,
) -> Result<Option<&'data [u8]>> {
    ensure!(depth <= MAX_DEPTH, "PSD 描述符嵌套超限");
    let kind = reader.take(4)?;
    match kind {
        b"Objc" | b"GlbO" => {
            descriptor(reader, depth + 1, budget)?;
        }
        b"VlLs" => {
            for _ in 0..count(reader, budget)? {
                value(reader, depth + 1, budget, false)?;
            }
        }
        b"TEXT" => unicode(reader)?,
        b"enum" => {
            identifier(reader)?;
            identifier(reader)?;
        }
        b"type" | b"GlbC" => class(reader)?,
        b"tdta" | b"alis" => {
            let data = reader.section()?;
            if engine && kind == b"tdta" {
                engine_data(data)?;
                return Ok(Some(data));
            }
        }
        b"long" => {
            reader.take(4)?;
        }
        b"doub" | b"comp" | b"UnFl" => {
            reader.take(8)?;
        }
        b"UntF" => {
            reader.take(12)?;
        }
        b"bool" => {
            reader.take(1)?;
        }
        _ => bail!(
            "不支持的 PSD 描述符字段类型 {:?}",
            String::from_utf8_lossy(kind)
        ),
    }
    Ok(None)
}

fn whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn engine_data(mut data: &[u8]) -> Result<()> {
    if let Some(last) = data.iter().rposition(|byte| *byte != 0) {
        data = &data[..=last];
    }
    let mut reader = Reader::new(data);
    let mut ends = [0; MAX_DEPTH];
    let mut depth = 0;
    let mut tokens = 0;
    while let Some(&byte) = reader.remaining().first() {
        if whitespace(byte) {
            reader.take(1)?;
            continue;
        }
        tokens += 1;
        ensure!(tokens <= MAX_TOKENS, "EngineData 标记数量超限");
        match byte {
            b'<' | b'[' => {
                ensure!(depth < MAX_DEPTH, "EngineData 嵌套超限");
                ends[depth] = if byte == b'<' {
                    ensure!(reader.take(2)? == b"<<", "EngineData 字典标记无效");
                    b'>'
                } else {
                    reader.take(1)?;
                    b']'
                };
                depth += 1;
            }
            b'>' | b']' => {
                ensure!(
                    depth > 0 && ends[depth - 1] == byte,
                    "EngineData 容器标记不配对"
                );
                depth -= 1;
                if byte == b'>' {
                    ensure!(reader.take(2)? == b">>", "EngineData 字典结束无效");
                } else {
                    reader.take(1)?;
                }
            }
            b'(' => {
                reader.take(1)?;
                if !reader.remaining().starts_with(b")") {
                    ensure!(
                        reader.take(2)? == [0xfe, 0xff],
                        "EngineData 字符串缺少 UTF-16 标志"
                    );
                    while !reader.remaining().starts_with(b")") {
                        for _ in 0..2 {
                            if reader.take(1)? == b"\\" {
                                reader.take(1)?;
                            }
                        }
                    }
                }
                reader.take(1)?;
            }
            b'/' => {
                let remaining = reader.remaining();
                let length = remaining
                    .iter()
                    .position(|&byte| whitespace(byte))
                    .unwrap_or(remaining.len());
                ensure!(length > 1, "EngineData 名称为空");
                reader.take(length)?;
            }
            b'0'..=b'9' | b'-' | b'.' => {
                let remaining = reader.remaining();
                let length = remaining
                    .iter()
                    .position(|&byte| !matches!(byte, b'0'..=b'9' | b'-' | b'.'))
                    .unwrap_or(remaining.len());
                reader.take(length)?;
            }
            b't' => ensure!(reader.take(4)? == b"true", "EngineData 布尔标记无效"),
            b'f' => ensure!(reader.take(5)? == b"false", "EngineData 布尔标记无效"),
            b'n' => ensure!(reader.take(4)? == b"null", "EngineData 空值标记无效"),
            _ => bail!("EngineData 标记无效: {byte:#04x}"),
        }
    }
    ensure!(depth == 0, "EngineData 容器未闭合");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_checks_lengths_before_decoding() {
        let mut bytes = vec![0; 56];
        bytes[1] = 1;
        bytes[51] = 50;
        bytes[55] = 16;
        bytes.extend_from_slice(&128u32.to_be_bytes());
        assert!(validate(&bytes).unwrap_err().to_string().contains("长度"));
    }

    #[test]
    fn engine_accepts_escaped_utf16_and_rejects_unbalanced_or_excessive_depth() {
        engine_data(b"<< /Text (\xFE\xFF\x00\\)) /Values [ 2 true ] >>\0").unwrap();
        assert!(engine_data(b"<< /Text (\xFE\xFF\x00").is_err());
        assert!(engine_data(b"<< /Values [ 2 >>").is_err());
        assert!(engine_data(&[b'['; MAX_DEPTH + 1]).is_err());
    }
}
