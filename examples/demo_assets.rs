use std::fs;
use std::path::PathBuf;

use anyhow::{Result, ensure};
use image::{Rgba, RgbaImage};

fn main() -> Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("examples/assets"));
    fs::create_dir_all(&dir)?;
    for (name, width, height, fill, edge) in [
        ("Panel", 621, 315, [28, 45, 67, 255], [69, 109, 149, 255]),
        ("Normal", 143, 49, [38, 102, 147, 255], [113, 183, 216, 255]),
        ("Pressed", 139, 47, [31, 73, 103, 255], [87, 144, 169, 255]),
        (
            "Reference",
            109,
            75,
            [183, 132, 119, 70],
            [183, 132, 119, 180],
        ),
    ] {
        let path = dir.join(format!("{name}.png"));
        ensure!(!path.exists(), "示例素材已存在: {}", path.display());
        RgbaImage::from_fn(width, height, |col, row| {
            Rgba(
                if col < 2 || row < 2 || col + 2 >= width || row + 2 >= height {
                    edge
                } else {
                    fill
                },
            )
        })
        .save(&path)?;
    }
    Ok(())
}
