use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use image::{Pixel, Rgba};
use serde::Serialize;
use tempfile::TempDir;

use crate::psd::{Raster, Rect, blank_rgba};

#[derive(Default)]
pub struct Requests(RefCell<BTreeMap<usize, Job>>);

#[derive(Serialize)]
struct Job {
    key: usize,
    target: i32,
    backdrop: Vec<i32>,
    excluded: BTreeSet<i32>,
}

impl Requests {
    pub fn add(&self, key: usize, target: i32, backdrop: Vec<i32>, excluded: BTreeSet<i32>) {
        self.0.borrow_mut().insert(
            key,
            Job {
                key,
                target,
                backdrop,
                excluded,
            },
        );
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

pub struct Rendering {
    directory: TempDir,
    bounds: BTreeMap<String, Option<Rect>>,
}

impl Rendering {
    pub fn raster(&self, key: usize) -> Result<Option<Raster>> {
        let source = self.read(&key.to_string())?;
        let before = format!("{key}-before");
        if !self.bounds.contains_key(&before) {
            return Ok(source);
        }
        let before = self.read(&before)?.context("混合图层的底图为空")?;
        changed_pixels(before, source.context("混合后的图层为空")?)
    }

    fn read(&self, key: &str) -> Result<Option<Raster>> {
        let bounds = self
            .bounds
            .get(key)
            .with_context(|| format!("Photoshop 未生成图层 {key}"))?;
        let Some(rect) = *bounds else { return Ok(None) };
        let path = self.directory.path().join(format!("{key}.png"));
        let pixels = image::open(&path)
            .with_context(|| format!("读取 {}", path.display()))?
            .into_rgba8();
        ensure!(
            pixels.dimensions() == rect.dimensions()?,
            "Photoshop 切图像素尺寸与坐标不一致：{key}"
        );
        Raster { rect, pixels }.trim()
    }
}

// Solve source-over from Photoshop's renders with and without the blend layer.
// For an opaque backdrop, changed pixels can be copied directly to the overlay.
fn changed_pixels(before: Raster, after: Raster) -> Result<Option<Raster>> {
    let rect = before.rect.union(after.rect);
    let before = before.pad(rect)?.pixels;
    let after = after.pad(rect)?.pixels;
    let mut pixels = blank_rgba(after.width(), after.height())?;
    for ((base, result), patch) in before.pixels().zip(after.pixels()).zip(pixels.pixels_mut()) {
        if base[3] == 0 {
            *patch = *result;
            continue;
        }
        if base == result {
            continue;
        }
        if result[3] == 255 {
            *patch = *result;
            continue;
        }
        ensure!(
            result[3] > base[3],
            "无法用独立 Sprite 保留半透明底图的混合结果"
        );
        let base_alpha = f64::from(base[3]) / 255.0;
        let result_alpha = f64::from(result[3]) / 255.0;
        let alpha = (result_alpha - base_alpha) / (1.0 - base_alpha);
        let mut channels = [0; 4];
        for channel in 0..3 {
            let value = (f64::from(result[channel]) * result_alpha
                - f64::from(base[channel]) * base_alpha * (1.0 - alpha))
                / alpha;
            channels[channel] = value.round().clamp(0.0, 255.0) as u8;
        }
        channels[3] = (alpha * 255.0).round() as u8;
        *patch = Rgba(channels);
        let mut recomposed = *base;
        recomposed.blend(patch);
        ensure!(
            (0..4).all(|i| recomposed[i].abs_diff(result[i]) <= 2),
            "独立 Sprite 重叠后的颜色与 Photoshop 混合结果不一致"
        );
    }
    Raster { rect, pixels }.trim()
}

#[cfg(windows)]
pub fn render(bytes: &[u8], _stage: &Path, requests: &Requests) -> Result<Rendering> {
    use std::fs::{self, File};
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    let directory = tempfile::Builder::new()
        .prefix("psd2ui-photoshop-")
        .tempdir()?;
    let path = directory.path();
    fs::write(path.join("input.psd"), bytes).context("保存 Photoshop 暂存副本")?;
    let jobs = requests.0.borrow();
    let data = serde_json::to_string(&jobs.values().collect::<Vec<_>>())?;
    let script = path.join("render.jsx");
    fs::write(
        &script,
        format!(
            "var psd2uiJobs = {data};\n{}",
            include_str!("photoshop.jsx")
        ),
    )?;
    let log_path = path.join("driver.log");
    let log = File::create(&log_path)?;
    let mut process = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$retryUntil = [DateTime]::UtcNow.AddSeconds(30)
while ($true) {
    try {
        $app = New-Object -ComObject Photoshop.Application
        $null = $app.DoJavaScriptFile($env:PSD2UI_RENDER_SCRIPT)
        break
    } catch {
        # RPC_E_SERVERCALL_RETRYLATER and RPC_E_CALL_REJECTED may be wrapped by PowerShell.
        $exception = $_.Exception
        while ($exception -and $exception.HResult -notin @(-2147417846, -2147418111)) {
            $exception = $exception.InnerException
        }
        if (-not $exception -or [DateTime]::UtcNow -ge $retryUntil) {
            [Console]::Error.WriteLine($_.ToString())
            exit 1
        }
        Start-Sleep -Milliseconds 750
    }
}
"#,
        ])
        .env("PSD2UI_RENDER_SCRIPT", &script)
        .creation_flags(0x08000000)
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("启动本机 Photoshop COM 渲染")?;
    let timeout = Instant::now() + Duration::from_secs(60 + (jobs.len() as u64 * 5).min(270));
    let status = loop {
        if let Some(status) = process.try_wait()? {
            break status;
        }
        if Instant::now() >= timeout {
            let _ = process.kill();
            let _ = process.wait();
            anyhow::bail!("等待 Photoshop 渲染超时（{} 个渲染任务）", jobs.len());
        }
        thread::sleep(Duration::from_millis(100));
    };
    let result = fs::read_to_string(path.join("results.tsv")).with_context(|| {
        let log = fs::read(&log_path).unwrap_or_default();
        format!(
            "Photoshop 未写出渲染回执（{status}）：{}",
            String::from_utf8_lossy(&log)
        )
    })?;
    let result = result.trim_start_matches('\u{feff}');
    if let Some(error) = result.lines().find(|line| line.starts_with("ERROR\t")) {
        anyhow::bail!(
            "Photoshop 渲染失败：{}",
            error.trim_start_matches("ERROR\t")
        );
    }
    ensure!(status.success(), "Photoshop COM 渲染退出：{status}");
    let mut bounds = BTreeMap::new();
    for line in result.lines() {
        let (key, raw) = line.split_once('\t').context("无效的 Photoshop 坐标记录")?;
        let rect = if raw == "empty" {
            None
        } else {
            let coordinates = raw
                .split(',')
                .map(str::parse)
                .collect::<std::result::Result<Vec<i32>, _>>()?;
            let [left, top, right, bottom] = coordinates.as_slice() else {
                anyhow::bail!("Photoshop 坐标不完整：{line}");
            };
            let rect = Rect {
                left: *left,
                top: *top,
                right: *right,
                bottom: *bottom,
            };
            rect.dimensions()?;
            Some(rect)
        };
        ensure!(
            bounds.insert(key.to_owned(), rect).is_none(),
            "Photoshop 重复返回图层 {key}"
        );
    }
    for job in jobs.values() {
        ensure!(
            bounds.contains_key(&job.key.to_string()),
            "Photoshop 缺少图层 {}",
            job.target
        );
        if !job.backdrop.is_empty() {
            ensure!(
                bounds.contains_key(&format!("{}-before", job.key)),
                "Photoshop 缺少混合底图 {}",
                job.target
            );
        }
    }
    Ok(Rendering { directory, bounds })
}

#[cfg(not(windows))]
pub fn render(_bytes: &[u8], _stage: &Path, _requests: &Requests) -> Result<Rendering> {
    anyhow::bail!("本机 Photoshop COM 渲染需要 Windows")
}
