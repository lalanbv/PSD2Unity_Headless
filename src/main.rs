mod adjacent;
mod build;
mod digest_json;
mod effects;
mod export;
mod normalize;
mod photocraft;
mod photoshop;
mod psd;
mod tysh;
mod verify;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const REPORT: &str = "batch-report.json";
const RUN_MARKER: &str = ".psd2ui-run";
const MANIFEST: &str = "export-manifest.json";

#[derive(Parser)]
#[command(
    version,
    about = "无 Photoshop 的 PSD2UI 工具（Rust）",
    after_help = "在 Windows 资源管理器中，可把一个或多个 PSD，或包含 PSD 的目录拖到 EXE 上。"
)]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    #[command(about = "按拖放规则导出 PSD 或目录中的直接子级 PSD")]
    Drop {
        #[arg(required = true, value_name = "PSD_OR_DIR")]
        inputs: Vec<PathBuf>,
    },
    #[command(about = "从已有 PSD 离线导出 Unity 兼容包")]
    Export {
        #[command(flatten)]
        common: Common,
        #[arg(
            short,
            long,
            value_name = "NEW_DIR",
            help = "新批次目录；省略时在每份 PSD 旁使用同名目录"
        )]
        out: Option<PathBuf>,
        #[arg(long, value_enum, help = "按图层结构自动选择规则，或显式指定导出档位")]
        profile: Option<export::Profile>,
        #[arg(long, help = "在 project-safe 读取智能对象已保存的像素缓存")]
        use_smart_object_cache: bool,
        #[arg(long, help = "使用兼容档，并允许本机 Photoshop 渲染复杂图层")]
        photoshop: bool,
        #[arg(
            long,
            conflicts_with = "photoshop",
            help = "仅离线导出，不启动 Photoshop"
        )]
        offline: bool,
    },
    #[command(about = "从确认的布局 JSON 和授权素材生成可编辑 PSD 及 Unity 兼容包")]
    Build {
        #[command(flatten)]
        common: Common,
        #[arg(
            short,
            long,
            value_name = "NEW_DIR",
            help = "新输出目录（不覆盖已有目录）"
        )]
        out: PathBuf,
        #[arg(
            long,
            value_name = "EXE",
            help = "PhotoCraft CLI 路径，也可设置 PHOTOCRAFT_CLI"
        )]
        photocraft: Option<PathBuf>,
        #[arg(
            long,
            value_name = "DIR",
            help = "授权素材根；省略时使用每份布局所在目录"
        )]
        asset_root: Option<PathBuf>,
        #[arg(long, value_parser = ["project-safe", "project-complete"], default_value = "project-safe", help = "新建稿使用的 Unity 导出档位")]
        profile: String,
    },
    #[command(about = "恢复指定目录中中断的就地导出或拖放发布")]
    Recover {
        #[arg(value_name = "OUTPUT_DIR")]
        directory: PathBuf,
    },
    #[command(about = "用同一 PSD 的真实 Digest 导出包验收离线包")]
    Verify {
        #[arg(
            long,
            value_name = "PSD",
            help = "参考目录中与 Photoshop 产物同级的 PSD"
        )]
        reference: PathBuf,
        #[arg(long, value_name = "PSD", help = "待验收目录中与离线产物同级的 PSD")]
        candidate: PathBuf,
        #[arg(long, help = "在内容一致之外，要求三件套所有文件逐字节一致")]
        bytes: bool,
    },
}

#[derive(Args, Default)]
struct Common {
    #[arg(required = true, value_name = "INPUT")]
    inputs: Vec<PathBuf>,
    #[arg(short, long, help = "递归查找输入目录")]
    recursive: bool,
    // Accepted for callers that enabled references before they became the default.
    #[arg(long = "include-references", hide = true)]
    _include_references: bool,
    #[arg(long, help = "忠实保留根层级，不增加 Unity 画布包装组")]
    keep_root: bool,
    #[arg(
        long,
        value_name = "LAYER_PATH",
        help = "跳过完整 PSD 层路径（每个输入都必须唯一匹配，可重复）"
    )]
    exclude: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    input: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct Package {
    profile: export::Profile,
    details: Value,
    source: Option<File>,
}

#[derive(Clone, Copy)]
enum Destination<'path> {
    Adjacent,
    Batch(&'path Path),
    Drop,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PsdPlacement {
    Keep,
    Copy,
    Move,
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os();
    let executable = arguments.next().unwrap_or_else(|| "psd2ui-headless".into());
    let arguments: Vec<_> = arguments.collect();
    let bare_paths = arguments.first().is_some_and(|first| {
        let path = Path::new(first);
        !matches!(
            first.to_str(),
            Some("export" | "build" | "verify" | "drop" | "recover" | "help")
        ) && !first.to_string_lossy().starts_with('-')
            && (has_suffix(path, ".psd") || path.is_dir())
    });
    let cli = if bare_paths {
        Cli {
            command: Operation::Drop {
                inputs: arguments.into_iter().map(PathBuf::from).collect(),
            },
        }
    } else {
        Cli::parse_from(std::iter::once(executable).chain(arguments))
    };
    let status = match run(cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("错误: {error:#}");
            ExitCode::from(2)
        }
    };
    #[cfg(windows)]
    if bare_paths {
        pause_in_new_console();
    }
    status
}

#[cfg(windows)]
fn pause_in_new_console() {
    use std::io::{self, IsTerminal};
    use windows_sys::Win32::System::Console::GetConsoleProcessList;

    let mut processes = [0; 2];
    if io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && unsafe { GetConsoleProcessList(processes.as_mut_ptr(), processes.len() as u32) } == 1
    {
        println!("按 Enter 关闭窗口。");
        let _ = io::stdin().read_line(&mut String::new());
    }
}

fn run(cli: Cli) -> Result<bool> {
    match cli.command {
        Operation::Drop { inputs } => run_export(
            &Common {
                inputs,
                ..Common::default()
            },
            Destination::Drop,
            None,
            false,
            false,
            false,
        ),
        Operation::Export {
            common,
            out,
            profile,
            use_smart_object_cache,
            photoshop,
            offline,
        } => run_export(
            &common,
            out.as_deref()
                .map_or(Destination::Adjacent, Destination::Batch),
            profile,
            use_smart_object_cache,
            photoshop,
            offline,
        ),
        Operation::Build {
            common,
            out,
            photocraft,
            asset_root,
            profile,
        } => {
            let executable = build::executable(photocraft.as_deref())?;
            let profile = if profile == "project-complete" {
                export::Profile::ProjectComplete
            } else {
                export::Profile::ProjectSafe
            };
            let options = common.options(profile);
            run_batch(
                &common,
                Destination::Batch(&out),
                "build",
                ".layout.json",
                profile,
                |path, stage, bundle, filename, _placement| {
                    build::package(
                        path,
                        stage,
                        bundle,
                        filename,
                        &executable,
                        asset_root.as_deref(),
                        &options,
                    )
                    .map(|details| Package {
                        profile,
                        details,
                        source: None,
                    })
                },
            )
        }
        Operation::Recover { directory } => match adjacent::recover(&directory) {
            Ok(true) => {
                println!("已恢复发布目录：{}", directory.display());
                Ok(true)
            }
            Ok(false) => {
                println!("没有待恢复的发布：{}", directory.display());
                Ok(true)
            }
            Err(error) => {
                eprintln!("恢复失败：{error:#}");
                Ok(false)
            }
        },
        Operation::Verify {
            reference,
            candidate,
            bytes,
        } => match verify::compare(&reference, &candidate, bytes) {
            Ok(count) => {
                println!(
                    "验收通过：源 PSD、结构、字体清单和 {count} 张切图{}一致。",
                    if bytes { "逐字节" } else { "内容" }
                );
                Ok(true)
            }
            Err(error) => {
                eprintln!("验收失败: {error:#}");
                Ok(false)
            }
        },
    }
}

fn run_export(
    common: &Common,
    destination: Destination<'_>,
    requested: Option<export::Profile>,
    use_smart_object_cache: bool,
    force_photoshop: bool,
    offline: bool,
) -> Result<bool> {
    use export::Profile::{DigestResourceNames, ProjectComplete, ProjectSafe};

    let dropped = matches!(destination, Destination::Drop);
    let profile = requested.unwrap_or(if dropped {
        DigestResourceNames
    } else {
        ProjectSafe
    });
    ensure!(
        !force_photoshop
            || (cfg!(windows) && requested.is_none_or(|profile| profile.is_complete())),
        "--photoshop 适用于 Windows 的自动模式和 project-complete"
    );
    ensure!(
        !profile.is_complete() || matches!(destination, Destination::Batch(_)),
        "project-complete 需要 --out，将每份物理 PSD 发布到单独的批次目录"
    );
    ensure!(
        !profile.is_digest() || common.exclude.is_empty(),
        "Digest 兼容档保留原脚本的层筛选，不能与 --exclude 混用"
    );
    ensure!(
        !profile.is_digest() || !use_smart_object_cache,
        "--use-smart-object-cache 仅用于 project-safe"
    );
    let use_photoshop = cfg!(windows) && !offline && (force_photoshop || requested.is_none());
    let scan_profile = if force_photoshop && matches!(destination, Destination::Batch(_)) {
        ProjectComplete
    } else {
        profile
    };
    run_batch(
        common,
        destination,
        "export",
        ".psd",
        scan_profile,
        |path, _stage, bundle, filename, placement| {
            let source = open_input(path, placement == PsdPlacement::Move)?;
            let bytes = read_open_file(&source, path, psd::MAX_FILE)?;
            let psd = psd::Psd::read(&bytes).context("解析 PSD")?;
            psd.resources().context("校验 PSD 图像资源")?;
            psd.validate_composite().context("校验 PSD 内嵌合成图")?;
            let mut profile = if requested.is_none()
                && (export::has_project_components(&psd) || force_photoshop)
            {
                ProjectComplete
            } else {
                profile
            };
            let mut options = export::Options {
                use_smart_object_cache: use_smart_object_cache || profile.is_complete(),
                ..common.options(profile)
            };
            let requests = photoshop::Requests::default();
            let render_requests = use_photoshop.then_some(&requests);
            let mut result = export::digest_with_rendering(
                &psd,
                bundle,
                filename,
                &options,
                render_requests,
                None,
            );
            let mut fallback_reason = None;
            if requested.is_none() && !profile.is_complete() {
                fallback_reason = match &result {
                    Ok(stats) if stats.nodes == 0 => Some("未找到带导出标记的图层".to_owned()),
                    Ok(_)
                        if profile == ProjectSafe
                            && !options.has_marked_content(&psd, &psd.layers, "") =>
                    {
                        Some("仅找到带导出标记的参考层".to_owned())
                    }
                    Err(error)
                        if error.is::<export::LayerErrors>()
                            || error.is::<export::NoExportableLayers>() =>
                    {
                        Some(error.to_string())
                    }
                    _ => None,
                };
                if fallback_reason.is_some() {
                    reset_bundle(bundle)?;
                    profile = ProjectComplete;
                    options = export::Options {
                        use_smart_object_cache: true,
                        ..common.options(profile)
                    };
                    result = export::digest_with_rendering(
                        &psd,
                        bundle,
                        filename,
                        &options,
                        render_requests,
                        None,
                    );
                }
            }
            let (stats, native_rendered) = match result {
                Err(offline_error)
                    if offline_error
                        .downcast_ref::<export::LayerErrors>()
                        .is_some_and(export::LayerErrors::can_render_with_photoshop) =>
                {
                    let stats = (|| {
                        let renderer = photoshop::render(&bytes, &requests)?;
                        reset_bundle(bundle)?;
                        export::digest_with_rendering(
                            &psd,
                            bundle,
                            filename,
                            &options,
                            None,
                            Some(&renderer),
                        )
                    })()
                    .with_context(|| {
                        format!("离线导出失败：{offline_error:#}\n  Photoshop 回退失败")
                    })?;
                    (stats, true)
                }
                result => (result?, false),
            };
            if placement == PsdPlacement::Copy {
                fs::write(bundle.join(filename), &bytes).context("写入 PSD")?;
            }
            let sha = sha256(&bytes);
            let mut details = json!({"inputSha256": sha, "psdSha256": sha, "digest": stats});
            if native_rendered {
                details["photoshopLayerRendering"] = json!("used");
            }
            if let Some(reason) = fallback_reason {
                details["compatibilityFallback"] = json!(reason);
            }
            Ok(Package {
                profile,
                details,
                source: Some(source),
            })
        },
    )
}

// The bundle is an unpublished directory inside this invocation's temporary stage.
fn reset_bundle(bundle: &Path) -> Result<()> {
    fs::remove_dir_all(bundle).context("清理未发布的暂存产物")?;
    fs::create_dir(bundle).context("创建兼容重试暂存目录")
}

impl Common {
    fn options(&self, profile: export::Profile) -> export::Options {
        export::Options {
            profile,
            keep_root: self.keep_root,
            exclude: self.exclude.clone(),
            use_smart_object_cache: false,
        }
    }
}

fn run_batch(
    common: &Common,
    destination: Destination<'_>,
    operation: &str,
    suffix: &str,
    profile: export::Profile,
    process: impl Fn(&Path, &Path, &Path, &str, PsdPlacement) -> Result<Package>,
) -> Result<bool> {
    let dropped = matches!(destination, Destination::Drop);
    let scan_asset_directories = profile.is_complete()
        || (suffix == ".psd"
            && !profile.is_digest()
            && matches!(destination, Destination::Batch(_)));
    let mut inputs = Vec::new();
    let mut seen = BTreeSet::new();
    for input in &common.inputs {
        if dropped && fs::symlink_metadata(input).is_ok_and(|meta| is_link(&meta)) {
            inputs.push((input.clone(), Err(anyhow!("拖放入口只接受普通 PSD 或目录"))));
            continue;
        }
        discover(
            input,
            common.recursive,
            suffix,
            scan_asset_directories,
            &mut seen,
            &mut inputs,
        );
    }
    if suffix == ".psd" && !profile.is_complete() {
        inputs.retain(|(input, result)| result.is_err() || !adjacent::is_copy(input, &seen));
    }
    let mut multiple_psds = BTreeMap::new();
    if dropped {
        for (input, discovered) in &inputs {
            if discovered.is_ok()
                && let Some(parent) = input.parent()
            {
                multiple_psds.entry(parent.to_owned()).or_insert_with(|| {
                    adjacent::contains_multiple_psds(parent)
                        .with_context(|| format!("清点源目录中的 PSD：{}", parent.display()))
                });
            }
        }
    }
    let out = match destination {
        Destination::Batch(path) => Some(path),
        _ => None,
    };
    let batch = out.map(create_batch_directory).transpose()?;
    let mut names = BTreeSet::from([REPORT.to_uppercase(), RUN_MARKER.to_uppercase()]);
    let mut entries = Vec::new();
    let total = inputs.len();
    for (index, (input, discovered)) in inputs.into_iter().enumerate() {
        println!("[{}/{total}] {}", index + 1, input.display());
        let result: Result<PathBuf> = (|| {
            discovered?;
            let leaf = input
                .file_name()
                .and_then(OsStr::to_str)
                .context("输入文件名必须为有效 Unicode")?;
            let stem = &leaf[..leaf.len() - suffix.len()];
            export::safe_segment(stem)?;
            let filename = if batch.is_none() || profile.is_digest() {
                leaf.to_owned()
            } else {
                format!("{stem}.psd")
            };
            for extension in ["-structure.json", "-fonts.txt", "-assets"] {
                export::safe_segment(&format!("{filename}{extension}"))?;
            }
            let source_parent = input.parent().context("输入文件缺少父目录")?;
            let (output, relative, placement) = if let Some(batch) = &batch {
                let mut directory = stem.to_owned();
                let mut number = 1;
                while names.contains(&directory.to_uppercase()) || batch.join(&directory).exists() {
                    number += 1;
                    directory = format!("{stem} ({number})");
                }
                export::safe_segment(&directory)?;
                (batch.join(&directory), Some(directory), PsdPlacement::Copy)
            } else if dropped {
                let multiple = multiple_psds
                    .get(source_parent)
                    .context("源目录缺少 PSD 清点结果")?
                    .as_ref()
                    .map_err(|error| anyhow!("{error:#}"))?;
                if *multiple {
                    (source_parent.join(stem), None, PsdPlacement::Move)
                } else {
                    (source_parent.to_owned(), None, PsdPlacement::Keep)
                }
            } else {
                let output = adjacent::directory(source_parent, stem);
                let placement = if output == source_parent {
                    PsdPlacement::Keep
                } else {
                    PsdPlacement::Copy
                };
                (output, None, placement)
            };
            let stage = tempfile::Builder::new()
                .prefix(".psd2ui-")
                .tempdir_in(batch.as_deref().unwrap_or(source_parent))?;
            let staged = (|| -> Result<()> {
                let bundle = stage.path().join("bundle");
                fs::create_dir(&bundle)?;
                let Package {
                    profile: actual_profile,
                    details,
                    source,
                } = process(&input, stage.path(), &bundle, &filename, placement)?;
                verify::check_package_dependencies(&bundle, &filename)
                    .context("校验待发布的 Unity 产物")?;
                let photoshop = if details["photoshopLayerRendering"] == "used" {
                    "rendered-layers"
                } else {
                    "not-run"
                };
                let mut manifest = json!({
                    "schema": 1, "exporter": "headless", "toolVersion": env!("CARGO_PKG_VERSION"),
                    "profile": actual_profile.id(), "operation": operation, "input": input,
                    "validation": {"unityImport": "not-run", "photoshop": photoshop},
                    "details": details,
                });
                if let Some(batch) = &batch {
                    export::write_json(&bundle.join(MANIFEST), &manifest)?;
                    ensure!(
                        !output.exists() && output.parent() == Some(batch.as_path()),
                        "发布目录已存在或无效"
                    );
                    ensure!(
                        fs::canonicalize(&bundle)?.starts_with(batch),
                        "暂存目录不在输出目录内"
                    );
                    fs::rename(&bundle, &output).context("发布完整 PSD2UI 包")?;
                } else {
                    let moving = if placement == PsdPlacement::Move {
                        Some(source.as_ref().context("缺少已校验的 PSD 文件句柄")?)
                    } else {
                        None
                    };
                    adjacent::publish(&bundle, &output, &input, &filename, &mut manifest, moving)?;
                }
                if actual_profile != profile {
                    println!("  导出模式 {}", actual_profile.id());
                }
                Ok(())
            })();
            if let Err(error) = stage.close() {
                eprintln!("  警告: 清理稿件暂存目录失败: {error}");
            }
            staged?;
            if let Some(directory) = relative {
                names.insert(directory.to_uppercase());
                Ok(PathBuf::from(directory))
            } else {
                Ok(output)
            }
        })();
        let entry = match result {
            Ok(output) => {
                if let Some(out) = out {
                    println!("  成功 -> {}", out.join(&output).display());
                } else {
                    println!("  成功 -> {}", output.display());
                }
                Entry {
                    input,
                    output: Some(output),
                    error: None,
                }
            }
            Err(error) => {
                let error = format!("{error:#}");
                eprintln!("  失败: {error}");
                Entry {
                    input,
                    output: None,
                    error: Some(error),
                }
            }
        };
        entries.push(entry);
    }
    let failed = entries.iter().filter(|entry| entry.error.is_some()).count();
    if let (Some(batch), Some(out)) = (batch, out) {
        write_batch_report(&batch, operation, &entries, failed)?;
        println!(
            "{}/{} 成功；汇总: {}",
            total - failed,
            total,
            out.join(REPORT).display()
        );
    } else {
        println!("{}/{} 成功", total - failed, total);
    }
    Ok(failed == 0)
}

fn create_batch_directory(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("创建输出父目录 {}", parent.display()))?;
    fs::create_dir(path).with_context(|| format!("创建新输出目录 {}（不覆盖）", path.display()))?;
    let batch = fs::canonicalize(path)?;
    fs::write(
        batch.join(RUN_MARKER),
        concat!(env!("CARGO_PKG_VERSION"), "\n"),
    )?;
    Ok(batch)
}

fn write_batch_report(out: &Path, operation: &str, entries: &[Entry], failed: usize) -> Result<()> {
    let mut report = tempfile::Builder::new()
        .prefix(".psd2ui-report-")
        .tempfile_in(out)?;
    export::write_json_to(
        report.as_file_mut(),
        &json!({
            "schema": 1, "operation": operation, "succeeded": entries.len() - failed,
            "failed": failed, "entries": entries,
        }),
    )?;
    report
        .persist_noclobber(out.join(REPORT))
        .context("发布批次汇总")?;
    Ok(())
}

fn discover(
    input: &Path,
    recursive: bool,
    suffix: &str,
    scan_asset_directories: bool,
    seen: &mut BTreeSet<PathBuf>,
    inputs: &mut Vec<(PathBuf, Result<()>)>,
) {
    let result: Result<()> = (|| {
        let canonical =
            fs::canonicalize(input).with_context(|| format!("读取输入 {}", input.display()))?;
        if canonical.is_dir() {
            let mut files = Vec::new();
            let mut pending = vec![canonical];
            while let Some(directory) = pending.pop() {
                let entries = match fs::read_dir(&directory) {
                    Ok(entries) => entries,
                    Err(error) => {
                        inputs.push((directory.clone(), Err(error).context("扫描输入目录")));
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) => {
                            inputs.push((directory.clone(), Err(error).context("读取输入目录项")));
                            continue;
                        }
                    };
                    let metadata = match fs::symlink_metadata(entry.path()) {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            inputs.push((entry.path(), Err(error).context("读取输入属性")));
                            continue;
                        }
                    };
                    if is_link(&metadata) {
                        continue;
                    }
                    let path = entry.path();
                    if metadata.is_file() && has_suffix(&path, suffix) {
                        files.push(path);
                    } else if recursive
                        && metadata.is_dir()
                        && !entry.file_name().to_string_lossy().starts_with(".psd2ui-")
                        && (scan_asset_directories || !has_suffix(&path, ".psd-assets"))
                        && !path.join(RUN_MARKER).is_file()
                        && !path.join(REPORT).is_file()
                        && (suffix == ".psd" || !path.join(MANIFEST).is_file())
                    {
                        pending.push(path);
                    }
                }
            }
            ensure!(!files.is_empty(), "目录未找到 {suffix} 文件");
            files.sort();
            inputs.extend(
                files
                    .into_iter()
                    .filter(|path| seen.insert(path.clone()))
                    .map(|path| (path, Ok(()))),
            );
        } else {
            ensure!(
                canonical.is_file() && has_suffix(&canonical, suffix),
                "输入必须为 {suffix} 文件或目录"
            );
            if seen.insert(canonical.clone()) {
                inputs.push((canonical, Ok(())));
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        inputs.push((input.to_owned(), Err(error)));
    }
}

fn has_suffix(path: &Path, suffix: &str) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(suffix))
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn open_source(path: &Path) -> Result<File> {
    open_input(path, false)
}

fn open_input(path: &Path, moving: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::GENERIC_READ;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        options.share_mode(FILE_SHARE_READ);
        if moving {
            options
                .access_mode(GENERIC_READ | DELETE)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
    }
    let file = options
        .open(path)
        .with_context(|| format!("打开 {}", path.display()))?;
    if moving {
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && !is_link(&metadata),
            "只移动普通文件：{}",
            path.display()
        );
    }
    Ok(file)
}

fn read_limited(path: &Path, limit: u64) -> Result<Vec<u8>> {
    read_open_file(&open_source(path)?, path, limit)
}

fn read_open_file(file: &File, path: &Path, limit: u64) -> Result<Vec<u8>> {
    let info = file.metadata()?;
    ensure!(
        info.is_file() && info.len() <= limit,
        "输入不是普通文件或超过 {limit} 字节: {}",
        path.display()
    );
    let length = info.len();
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(length + 1)?)
        .context("为输入分配内存")?;
    file.take(length + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == length,
        "读取期间输入长度发生变化: {}",
        path.display()
    );
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
