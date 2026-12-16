use anyhow::{Context, Result, ensure};
use image::{Pixel, Rgba};
use serde::Serialize;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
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
        let pixels = crate::verify::decode_sprite(&path, rect.dimensions()?)?;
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
        // Photoshop may vary RGB in transparent pixels between renders. The derived
        // overlay keeps its zero-filled pixel wherever neither render has coverage.
        if base == result || (base[3] == 0 && result[3] == 0) {
            continue;
        }
        if base[3] == 0 || result[3] == 255 {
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
const DRIVER: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$retryUntil = [DateTime]::UtcNow.AddSeconds(30)
$app = $null
[Console]::Error.WriteLine('Photoshop.Application COM')
while ($true) {
    try {
        if ($null -eq $app) {
            $app = New-Object -ComObject Photoshop.Application
            [Console]::Error.WriteLine('Photoshop.DoJavaScriptFile')
        }
        $null = $app.DoJavaScriptFile($env:PSD2UI_RENDER_SCRIPT)
        break
    } catch {
        $busy = $false
        for ($e = $_.Exception; $e; $e = $e.InnerException) {
            if ($null -eq $app -and $e.HResult -in @(0x80040154, 0x800401F3)) {
                [Console]::Error.WriteLine(('HRESULT 0x{0:X8}' -f $e.HResult))
                exit 20
            }
            # RPC_E_SERVERCALL_RETRYLATER and RPC_E_CALL_REJECTED.
            if ($e.HResult -in @(0x8001010A, 0x80010001)) {
                $busy = $true
            }
        }
        if (-not $busy -or [DateTime]::UtcNow -ge $retryUntil) {
            [Console]::Error.WriteLine($_.Exception.Message)
            exit 1
        }
        Start-Sleep -Milliseconds 750
    }
}
"#;

#[cfg(windows)]
fn driver_shell(script: &str) -> Result<std::process::Command> {
    let windows =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").context("系统目录不可用")?);
    ensure!(windows.is_absolute(), "系统目录路径无效");
    let mut command =
        std::process::Command::new(windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
    command.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ]);
    Ok(command)
}

#[cfg(windows)]
fn check_driver_status(status: std::process::ExitStatus, log: &str) -> Result<()> {
    if status.code() == Some(20) {
        anyhow::bail!(
            "当前会话无法通过 COM 连接 Photoshop.Application（{}）。请先启动已注册 COM 的 Photoshop。使用便携版时，请通过它的启动器打开。",
            log.lines().last().unwrap_or_default()
        );
    }
    ensure!(
        status.success(),
        "Photoshop 渲染驱动退出（{status}）\n{}",
        log.trim()
    );
    Ok(())
}

#[cfg(windows)]
fn wait_for_driver(
    process: &mut std::process::Child,
    timeout_ms: u32,
) -> Result<std::process::ExitStatus> {
    use anyhow::anyhow;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    // The handle stays valid for the duration of the wait.
    let outcome = unsafe { WaitForSingleObject(process.as_raw_handle(), timeout_ms) };
    let error = match outcome {
        WAIT_OBJECT_0 => return process.wait().context("读取 Photoshop 驱动退出状态"),
        WAIT_TIMEOUT => anyhow!("等待 Photoshop 驱动超时"),
        WAIT_FAILED => {
            anyhow::Error::new(std::io::Error::last_os_error()).context("等待 Photoshop 驱动时出错")
        }
        _ => anyhow!("Photoshop 驱动等待状态无效：{outcome}"),
    };
    // Only stop the helper owned by this export. Photoshop may be shared by other documents.
    if let Err(stop_error) = process.kill() {
        if !matches!(process.try_wait(), Ok(Some(_))) {
            return Err(error.context(format!("无法终止 Photoshop 驱动：{stop_error}")));
        }
    } else if let Err(reap_error) = process.wait() {
        return Err(error.context(format!("无法回收 Photoshop 驱动：{reap_error}")));
    }
    Err(error)
}

#[cfg(windows)]
pub fn render(bytes: &[u8], requests: &Requests) -> Result<Rendering> {
    use std::fs::{self, File};
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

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
    let mut process = driver_shell(DRIVER)?
        .env("PSD2UI_RENDER_SCRIPT", &script)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
        .context("启动本机 Photoshop COM 渲染")?;
    let timeout_ms = 60_000 + (jobs.len() as u32 * 5_000).min(270_000);
    let driver_log = || -> String {
        crate::read_limited(&log_path, 64 * 1024).map_or_else(
            |error| format!("读取 Photoshop 驱动日志失败：{error:#}"),
            |bytes| String::from_utf8_lossy(&bytes).trim().to_owned(),
        )
    };
    let status = wait_for_driver(&mut process, timeout_ms)
        .with_context(|| format!("Photoshop 渲染（{} 个任务）\n{}", jobs.len(), driver_log()))?;
    if !status.success() {
        check_driver_status(status, &driver_log())?;
    }
    let result = crate::read_limited(&path.join("results.tsv"), 1024 * 1024)
        .context("读取 Photoshop 渲染回执")?;
    let result = std::str::from_utf8(&result).context("Photoshop 渲染回执不是 UTF-8")?;
    let result = result.trim_start_matches('\u{feff}');
    if let Some(error) = result.lines().find(|line| line.starts_with("ERROR\t")) {
        anyhow::bail!(
            "Photoshop 渲染失败：{}",
            error.trim_start_matches("ERROR\t")
        );
    }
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
pub fn render(_bytes: &[u8], _requests: &Requests) -> Result<Rendering> {
    anyhow::bail!("本机 Photoshop COM 渲染需要 Windows")
}

#[cfg(test)]
mod overlay_tests {
    use super::{Raster, Rect, changed_pixels};
    use image::RgbaImage;

    #[test]
    fn transparent_backdrop_pixels_do_not_inherit_photoshop_scratch_rgb() {
        let row = |pixels: Vec<u8>| Raster {
            rect: Rect {
                left: 1,
                top: 2,
                right: 4,
                bottom: 3,
            },
            pixels: RgbaImage::from_raw(3, 1, pixels).unwrap(),
        };
        for invisible in [0, 12, 255] {
            let before = row(vec![1, 2, 3, 255, 90, 90, 90, 0, 0, 0, 0, 0]);
            let after = row(vec![8, 9, 10, 255, invisible, 0, 0, 0, 40, 50, 60, 1]);
            let patch = changed_pixels(before, after).unwrap().unwrap();
            assert_eq!(
                patch.pixels.as_raw(),
                &[8, 9, 10, 255, 0, 0, 0, 0, 40, 50, 60, 1]
            );
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::{DRIVER, check_driver_status, driver_shell, wait_for_driver};

    #[test]
    fn unregistered_com_class_is_reported_before_reading_receipt() {
        let script = format!(
            "function New-Object {{ throw [Runtime.InteropServices.COMException]::new('Class not registered', 0x80040154) }}\n{DRIVER}"
        );
        let output = driver_shell(&script).unwrap().output().unwrap();
        let log = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(20), "{log}");
        let message = check_driver_status(output.status, &log)
            .unwrap_err()
            .to_string();
        assert!(message.contains("0x80040154"));
        assert!(message.contains("便携版"));
        assert!(!message.contains("渲染回执"));
    }

    #[test]
    fn timed_out_driver_is_reaped() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

        let mut process = driver_shell("Start-Sleep -Seconds 15")
            .unwrap()
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .unwrap();
        let error = wait_for_driver(&mut process, 50).unwrap_err();
        assert!(error.to_string().contains("超时"));
        assert!(process.try_wait().unwrap().is_some());
    }
}
