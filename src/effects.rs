use ag_psd::descriptor::{Descriptor, DescriptorValue};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

#[derive(Serialize)]
pub struct TextStroke {
    width: f64,
    opacity: f64,
    red: u8,
    green: u8,
    blue: u8,
}

pub fn read_text_stroke(bytes: &[u8]) -> Result<Option<TextStroke>> {
    ensure!(bytes.len() <= 1024 * 1024, "图层样式描述过大");
    let descriptor = bytes.strip_prefix(&[0; 4]).context("图层样式版本无效")?;
    let effects = crate::tysh::read_descriptor(descriptor).context("校验图层样式描述符")?;
    if !boolean(&effects, "masterFXSwitch", true)? {
        return Ok(None);
    }
    let mut stroke = None;
    let mut scale = None;
    for (key, value) in &effects.items {
        match (key.as_str(), value) {
            ("masterFXSwitch", DescriptorValue::Boolean(_))
            | ("numModifyingFX", DescriptorValue::Integer(_)) => {}
            ("Scl ", _) => {
                ensure!(scale.is_none(), "重复图层样式缩放");
                scale = Some(unit(value, "Percent").context("图层样式缩放单位无效")?);
            }
            (key, DescriptorValue::Descriptor(effect)) => {
                if boolean(effect, "enab", false)? {
                    ensure!(
                        key == "FrFX" && stroke.is_none(),
                        "不支持的文字图层样式 {key:?}"
                    );
                    stroke = Some(effect);
                }
            }
            (key, DescriptorValue::List(list)) => {
                for value in list {
                    let DescriptorValue::Descriptor(effect) = value else {
                        bail!("不支持的文字图层样式 {key:?}");
                    };
                    ensure!(
                        !boolean(effect, "enab", false)?,
                        "不支持的文字图层样式 {key:?}"
                    );
                }
            }
            (key, _) => bail!("不支持的图层样式字段 {key:?}"),
        }
    }
    stroke
        .map(|stroke| read_stroke(stroke, scale.unwrap_or(100.0)))
        .transpose()
}

fn read_stroke(stroke: &Descriptor, scale: f64) -> Result<TextStroke> {
    let is = |key, expected: &str| matches!(stroke.get(key), Some(DescriptorValue::Enum(value)) if value == expected);
    ensure!(
        is("Styl", "FStl.OutF")
            && is("PntT", "FrFl.SClr")
            && (is("Md  ", "BlnM.normal") || is("Md  ", "BlnM.Nrml"))
            && !boolean(stroke, "overprint", false)?,
        "仅支持普通混合的纯色外描边"
    );
    let width = stroke
        .get("Sz  ")
        .and_then(|value| unit(value, "Pixels"))
        .context("描边宽度单位无效")?
        * (scale / 100.0);
    let opacity = stroke
        .get("Opct")
        .and_then(|value| unit(value, "Percent"))
        .context("描边不透明度单位无效")?;
    ensure!(
        width > 0.0 && width <= 250.0 && (0.0..=100.0).contains(&opacity),
        "描边宽度或不透明度无效"
    );
    let Some(DescriptorValue::Descriptor(color)) = stroke.get("Clr ") else {
        bail!("缺少描边颜色");
    };
    let [red, green, blue] = rgb_color(color).context("读取描边颜色")?;
    Ok(TextStroke {
        width,
        opacity,
        red,
        green,
        blue,
    })
}

pub fn rgb_color(color: &Descriptor) -> Result<[u8; 3]> {
    ensure!(color.class_id == "RGBC", "仅支持 RGB 颜色");
    let component = |channel| {
        let value = match color.get(channel) {
            Some(DescriptorValue::Double(value)) => *value,
            Some(DescriptorValue::Integer(value)) => f64::from(*value),
            _ => bail!("缺少 RGB 通道 {channel:?}"),
        };
        ensure!((0.0..=255.0).contains(&value), "颜色通道超出 RGB 范围");
        Ok(value.round() as u8)
    };
    Ok([component("Rd  ")?, component("Grn ")?, component("Bl  ")?])
}

fn boolean(descriptor: &Descriptor, key: &str, default: bool) -> Result<bool> {
    match descriptor.get(key) {
        Some(DescriptorValue::Boolean(value)) => Ok(*value),
        None => Ok(default),
        _ => bail!("图层样式开关 {key:?} 无效"),
    }
}

fn unit(value: &DescriptorValue, name: &str) -> Option<f64> {
    match value {
        DescriptorValue::UnitDouble(value) if value.units == name => Some(value.value),
        _ => None,
    }
}
