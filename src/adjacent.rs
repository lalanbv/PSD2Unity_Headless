mod publication;

use std::collections::BTreeSet;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use self::publication::{Journal, Originals, Product};
use sha2::{Digest, Sha256};

use crate::{
    MANIFEST, export, has_suffix, is_link, open_input, open_source, psd, read_limited, verify,
};

pub fn directory(parent: &Path, stem: &str) -> PathBuf {
    let already_named = parent
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            name == stem
                || (cfg!(windows)
                    && name.to_uppercase() == stem.to_uppercase()
                    && parent.parent().is_some_and(|ancestor| {
                        fs::canonicalize(ancestor.join(stem)).is_ok_and(|path| path == parent)
                    }))
        });
    if already_named {
        parent.to_owned()
    } else {
        parent.join(stem)
    }
}

pub fn contains_multiple_psds(directory: &Path) -> Result<bool> {
    let mut found = false;
    for entry in fs::read_dir(directory)? {
        if is_regular_psd(&entry?.path())? {
            if found {
                return Ok(true);
            }
            found = true;
        }
    }
    Ok(false)
}

fn is_regular_psd(path: &Path) -> Result<bool> {
    if !has_suffix(path, ".psd") {
        return Ok(false);
    }
    let metadata = fs::symlink_metadata(path)?;
    Ok(metadata.is_file() && !is_link(&metadata))
}

pub fn is_copy(input: &Path, seen: &BTreeSet<PathBuf>) -> bool {
    let Some(parent) = input.parent() else {
        return false;
    };
    let (Some(stem), Some(filename), Some(grandparent)) = (
        input.file_stem().and_then(|name| name.to_str()),
        input.file_name(),
        parent.parent(),
    ) else {
        return false;
    };
    let original = grandparent.join(filename);
    if !seen.contains(&original) || directory(parent, stem) != parent {
        return false;
    }
    read_manifest(parent)
        .ok()
        .flatten()
        .is_some_and(|manifest| source_of_copy(&manifest) == Some(original.as_path()))
}

fn read_manifest(directory: &Path) -> Result<Option<Value>> {
    let path = directory.join(MANIFEST);
    if !product_exists(&path, false)? {
        return Ok(None);
    }
    let manifest: Value = serde_json::from_slice(&read_limited(&path, 16 * 1024 * 1024)?)
        .with_context(|| format!("读取导出回执 {}", path.display()))?;
    Ok(
        (manifest["exporter"] == "headless" && manifest["operation"] == "export")
            .then_some(manifest),
    )
}

fn source_of_copy(manifest: &Value) -> Option<&Path> {
    manifest["copiedFrom"].as_str().map(Path::new)
}

pub fn publish(
    bundle: &Path,
    output: &Path,
    input: &Path,
    filename: &str,
    manifest: &mut Value,
    moving: Option<&File>,
) -> Result<()> {
    let created = if moving.is_some() {
        match fs::create_dir(output) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
            Err(error) => {
                return Err(error).with_context(|| format!("创建同名目录 {}", output.display()));
            }
        }
    } else {
        false
    };
    let result = publish_package(bundle, output, input, filename, manifest, moving);
    if created && result.is_err() {
        let _ = fs::remove_dir(output);
    }
    result
}

fn publish_package(
    bundle: &Path,
    output: &Path,
    input: &Path,
    filename: &str,
    manifest: &mut Value,
    moving: Option<&File>,
) -> Result<()> {
    let copy_psd = input.parent() != Some(output) && moving.is_none();
    let manifest_path = bundle.join(MANIFEST);
    if !product_exists(output, true)? {
        ensure!(copy_psd, "PSD 所在目录在导出期间消失");
        manifest["copiedFrom"] = serde_json::to_value(input)?;
        export::write_json(&manifest_path, manifest)?;
        match publication::rename_new(bundle, output) {
            Ok(()) => return Ok(()),
            Err(error) if !product_exists(output, true)? => {
                return Err(error).context("发布完整 PSD2UI 包");
            }
            Err(_) => manifest["copiedFrom"] = Value::Null,
        }
    }

    let _lock = publication::lock(output)?;
    publication::require_available(output)?;

    let structure = format!("{filename}-structure.json");
    ensure!(
        product_exists(&bundle.join(&structure), false)?,
        "暂存包缺少 Unity 结构文件：{structure}"
    );
    let mut previous = Vec::new();
    // Unity imports from the structure file directly. Hide it before moving any of its inputs.
    for (product, name) in [
        (Product::Receipt, MANIFEST),
        (Product::Structure, &structure),
    ] {
        if product_exists(&output.join(name), false)? {
            previous.push(product);
        }
    }
    let mut incoming = Vec::new();
    let destination = output.join(filename);
    let has_psd = product_exists(&destination, false)?;
    if moving.is_some() {
        let existing = has_psd
            .then(|| fs::canonicalize(&destination))
            .transpose()?;
        for entry in fs::read_dir(output)? {
            let path = entry?.path();
            if is_regular_psd(&path)? {
                ensure!(
                    Some(fs::canonicalize(&path)?) == existing,
                    "同名目录中已有其他 PSD：{}",
                    path.display()
                );
            }
        }
    }
    let source_hash = manifest["details"]["psdSha256"]
        .as_str()
        .context("导出回执缺少 PSD 校验值")?
        .to_owned();
    if (copy_psd || moving.is_some()) && has_psd {
        let destination_hash = file_hash(&destination)?;
        let is_owned = read_manifest(output)
            .ok()
            .flatten()
            .is_some_and(|previous| {
                source_of_copy(&previous) == Some(input)
                    && previous["details"]["psdSha256"] == destination_hash
            });
        if moving.is_some() || destination_hash != source_hash {
            ensure!(
                is_owned,
                "同名目录已有内容不同的 PSD 或未确认归属的 PSD：{}",
                destination.display()
            );
            previous.push(Product::Psd);
            if copy_psd {
                incoming.push(Product::Psd);
            }
        }
        if copy_psd && is_owned {
            manifest["copiedFrom"] = serde_json::to_value(input)?;
        }
    } else if copy_psd {
        incoming.push(Product::Psd);
        manifest["copiedFrom"] = serde_json::to_value(input)?;
    } else if moving.is_none() {
        ensure!(has_psd, "原 PSD 在导出期间消失：{}", destination.display());
        if let Some(original) = output.parent().map(|parent| parent.join(filename)) {
            let is_copy = read_manifest(output)
                .ok()
                .flatten()
                .is_some_and(|previous| {
                    source_of_copy(&previous) == Some(original.as_path())
                        && previous["details"]["psdSha256"] == source_hash
                });
            if is_copy {
                manifest["copiedFrom"] = serde_json::to_value(original)?;
            }
        }
    }
    export::write_json(&manifest_path, manifest)?;
    let replace = [
        (Product::Assets, format!("{filename}-assets"), true),
        (Product::Fonts, format!("{filename}-fonts.txt"), false),
    ];
    for (product, name, is_dir) in &replace {
        let current = output.join(name);
        let staged = bundle.join(name);
        let has_current = product_exists(&current, *is_dir)?;
        let has_staged = product_exists(&staged, *is_dir)?;
        if has_current {
            previous.push(*product);
        }
        if has_staged {
            incoming.push(*product);
        }
        if *is_dir && has_current && has_staged {
            preserve_asset_metadata(&current, &staged)?;
            if previous.contains(&Product::Structure) {
                preserve_renamed_button_metadata(
                    &output.join(&structure),
                    &bundle.join(&structure),
                    &current,
                    &staged,
                )?;
            }
        }
    }

    let mut meta = None;
    if moving.is_some() {
        ensure!(
            input.parent() == output.parent(),
            "拖放的源 PSD 与同名目录必须相邻"
        );
        let meta_name = format!("{filename}.meta");
        let source_meta = input.with_file_name(&meta_name);
        if product_exists(&source_meta, false)? {
            let target_meta = destination.with_file_name(&meta_name);
            ensure!(
                metadata(&target_meta)?.is_none(),
                "同名目录已有 Unity 元数据：{}",
                target_meta.display()
            );
            meta = Some(open_input(&source_meta, true)?);
        }
    }
    let originals = moving.map(|psd| Originals {
        psd,
        meta: meta.as_ref(),
    });
    let journal = Journal::new(
        filename,
        previous,
        incoming,
        originals.as_ref(),
        source_hash,
        file_hash(&manifest_path)?,
    )?;
    publication::publish(bundle, output, journal, originals.as_ref())
}

pub fn recover(directory: &Path) -> Result<bool> {
    ensure!(
        product_exists(directory, true)?,
        "导出目录不存在：{}",
        directory.display()
    );
    publication::recover(&fs::canonicalize(directory)?)
}

fn rename_open_file(file: &File, from: &Path, to: &Path) -> Result<()> {
    rename_file(file, from, to)
        .with_context(|| format!("移动 {} 至 {}", from.display(), to.display()))
}

#[cfg(windows)]
fn rename_file(file: &File, _from: &Path, to: &Path) -> Result<()> {
    use std::mem::{offset_of, size_of};
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_RENAME_INFO, FileRenameInfo, SetFileInformationByHandle,
    };

    let offset = offset_of!(FILE_RENAME_INFO, FileName);
    let name_bytes = to.as_os_str().encode_wide().count() * size_of::<u16>();
    let size = (offset + name_bytes + size_of::<u16>()).max(size_of::<FILE_RENAME_INFO>());
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let name = storage
        .as_mut_ptr()
        .cast::<u8>()
        .wrapping_add(offset)
        .cast::<u16>();
    let name_length = u32::try_from(name_bytes)?;
    let buffer_length = u32::try_from(size)?;
    let renamed = unsafe {
        (*info).FileNameLength = name_length;
        for (index, unit) in to.as_os_str().encode_wide().enumerate() {
            name.add(index).write(unit);
        }
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileRenameInfo,
            info.cast(),
            buffer_length,
        )
    };
    if renamed == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn rename_file(_file: &File, from: &Path, to: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let opened = _file.metadata()?;
        let current = fs::symlink_metadata(from)?;
        ensure!(
            opened.dev() == current.dev() && opened.ino() == current.ino(),
            "源文件在导出期间发生替换"
        );
    }
    publication::rename_new(from, to)?;
    Ok(())
}

fn file_hash(path: &Path) -> Result<String> {
    hash_open_file(&open_source(path)?, path.display())
}

fn hash_open_file(source: &File, name: impl std::fmt::Display) -> Result<String> {
    let metadata = source.metadata()?;
    let length = metadata.len();
    ensure!(
        metadata.is_file() && length <= psd::MAX_FILE,
        "原文件不是普通文件或超过大小限制：{name}"
    );
    let mut digest = Sha256::new();
    let read = io::copy(&mut source.take(length + 1), &mut digest)?;
    ensure!(read == length, "读取期间文件长度发生变化：{name}");
    Ok(format!("{:x}", digest.finalize()))
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("读取 {} 的属性", path.display())),
    }
}

fn product_exists(path: &Path, is_dir: bool) -> Result<bool> {
    let Some(metadata) = metadata(path)? else {
        return Ok(false);
    };
    ensure!(
        !is_link(&metadata)
            && if is_dir {
                metadata.is_dir()
            } else {
                metadata.is_file()
            },
        "目标已存在但类型不符或为链接：{}",
        path.display()
    );
    Ok(true)
}

fn preserve_asset_metadata(current: &Path, staged: &Path) -> Result<()> {
    for entry in fs::read_dir(staged)? {
        let entry = entry?;
        let new_path = entry.path();
        let old_path = current.join(entry.file_name());
        let Some(old) = metadata(&old_path)? else {
            continue;
        };
        ensure!(!is_link(&old), "切图路径是链接：{}", old_path.display());
        let new = entry.file_type()?;
        if new.is_dir() != old.is_dir() || new.is_file() != old.is_file() {
            continue;
        }
        let mut meta_name = entry.file_name();
        meta_name.push(".meta");
        let old_meta = current.join(&meta_name);
        if product_exists(&old_meta, false)? {
            let new_meta = staged.join(meta_name);
            ensure!(
                metadata(&new_meta)?.is_none(),
                "切图与 Unity 元数据路径冲突：{}",
                new_meta.display()
            );
            fs::copy(&old_meta, &new_meta)
                .with_context(|| format!("保留 {}", old_meta.display()))?;
        }
        if new.is_dir() {
            preserve_asset_metadata(&old_path, &new_path)?;
        }
    }
    Ok(())
}

fn preserve_renamed_button_metadata(
    previous_structure: &Path,
    next_structure: &Path,
    current: &Path,
    staged: &Path,
) -> Result<()> {
    let Ok(previous) = verify::read_structure(previous_structure)
        .and_then(|structure| verify::button_asset_inventory(&structure))
    else {
        // Old outputs remain replaceable even when their structure is incomplete.
        return Ok(());
    };
    if previous.is_empty() {
        return Ok(());
    }
    let next = verify::button_asset_inventory(&verify::read_structure(next_structure)?)?;
    for (state, new_file) in next {
        let Some(old_file) = previous.get(&state) else {
            continue;
        };
        if old_file == &new_file
            || asset_file_exists(staged, old_file)?
            || asset_file_exists(current, &new_file)?
        {
            continue;
        }
        let old_meta = format!("{old_file}.meta");
        let new_meta = staged.join(format!("{new_file}.meta"));
        if !asset_file_exists(current, &old_meta)?
            || !asset_file_exists(current, old_file)?
            || metadata(&new_meta)?.is_some()
        {
            continue;
        }
        // Move the GUID only if the same state still has the same image.
        if verify::same_png_bytes(&current.join(old_file), &staged.join(new_file))? {
            fs::copy(current.join(&old_meta), &new_meta)
                .with_context(|| format!("迁移 Unity 按钮状态元数据 {old_meta}"))?;
        }
    }
    Ok(())
}

fn asset_file_exists(root: &Path, relative: &str) -> Result<bool> {
    let mut path = root.to_owned();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let Some(meta) = metadata(&path)? else {
            return Ok(false);
        };
        ensure!(!is_link(&meta), "切图路径是链接：{}", path.display());
        if (parts.peek().is_some() && !meta.is_dir()) || (parts.peek().is_none() && !meta.is_file())
        {
            return Ok(false);
        }
    }
    Ok(true)
}
