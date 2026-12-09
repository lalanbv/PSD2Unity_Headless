use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::{MANIFEST, file_hash, hash_open_file, product_exists, rename_open_file};
use crate::{export, has_suffix, open_input, read_limited, verify};

const TRANSACTION: &str = ".psd2ui-publish";
const JOURNAL: &str = "journal.json";
const PREVIOUS: &str = "previous";
const STAGED: &str = "staged";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Product {
    Receipt,
    Structure,
    Psd,
    Assets,
    Fonts,
    PsdMeta,
}

impl Product {
    fn name(self, psd: &str) -> String {
        match self {
            Self::Receipt => MANIFEST.to_owned(),
            Self::Structure => format!("{psd}-structure.json"),
            Self::Psd => psd.to_owned(),
            Self::Assets => format!("{psd}-assets"),
            Self::Fonts => format!("{psd}-fonts.txt"),
            Self::PsdMeta => format!("{psd}.meta"),
        }
    }
}

pub(super) struct Originals<'a> {
    pub psd: &'a File,
    pub meta: Option<&'a File>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Journal {
    schema: u8,
    filename: String,
    previous: Vec<Product>,
    incoming: Vec<Product>,
    move_psd: bool,
    meta_sha256: Option<String>,
    psd_sha256: String,
    receipt_sha256: String,
}

impl Journal {
    pub(super) fn new(
        filename: &str,
        previous: Vec<Product>,
        incoming: Vec<Product>,
        originals: Option<&Originals<'_>>,
        psd_sha256: String,
        receipt_sha256: String,
    ) -> Result<Self> {
        let meta_sha256 = originals
            .and_then(|files| files.meta)
            .map(|file| hash_open_file(file, format_args!("{filename}.meta")))
            .transpose()?;
        Ok(Self {
            schema: 1,
            filename: filename.to_owned(),
            previous,
            incoming,
            move_psd: originals.is_some(),
            meta_sha256,
            psd_sha256,
            receipt_sha256,
        })
    }

    fn moves(&self, output: &Path, transaction: &Path) -> Result<Vec<Move>> {
        ensure!(
            self.schema == 1 && has_suffix(Path::new(&self.filename), ".psd"),
            "发布日志版本或 PSD 文件名无效"
        );
        let stem = &self.filename[..self.filename.len() - 4];
        export::safe_segment(stem)?;
        let components = [Product::Psd, Product::Assets, Product::Fonts];
        let old_order = [
            Product::Receipt,
            Product::Structure,
            Product::Psd,
            Product::Assets,
            Product::Fonts,
        ];
        let valid_hash =
            |hash: &str| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit());
        ensure!(
            old_order
                .into_iter()
                .filter(|product| self.previous.contains(product))
                .eq(self.previous.iter().copied())
                && components
                    .into_iter()
                    .filter(|product| self.incoming.contains(product))
                    .eq(self.incoming.iter().copied())
                && valid_hash(&self.psd_sha256)
                && valid_hash(&self.receipt_sha256)
                && self.meta_sha256.as_deref().is_none_or(valid_hash)
                && (self.meta_sha256.is_none() || self.move_psd)
                && (!self.previous.contains(&Product::Psd)
                    || self.move_psd
                    || self.incoming.contains(&Product::Psd))
                && (!self.move_psd || !self.incoming.contains(&Product::Psd)),
            "发布日志包含无效的移动计划"
        );
        for product in [
            Product::Structure,
            Product::Assets,
            Product::Fonts,
            Product::PsdMeta,
        ] {
            export::check_segment(&product.name(&self.filename), 255)?;
        }
        let previous = transaction.join(PREVIOUS);
        let staged = transaction.join(STAGED);
        let make_move = |product: Product, from: &Path, to: &Path, original| {
            let name = product.name(&self.filename);
            Move {
                from: from.join(&name),
                to: to.join(&name),
                product,
                original,
            }
        };
        let mut steps = Vec::with_capacity(self.previous.len() + self.incoming.len() + 4);
        steps.extend(
            self.previous
                .iter()
                .map(|&product| make_move(product, output, &previous, false)),
        );
        steps.extend(
            self.incoming
                .iter()
                .map(|&product| make_move(product, &staged, output, false)),
        );
        if self.move_psd {
            ensure!(
                super::directory(output, stem) == output,
                "拖放恢复必须指向 PSD 同名目录"
            );
            let parent = output.parent().context("拖放发布目录没有父目录")?;
            if self.meta_sha256.is_some() {
                steps.push(make_move(Product::PsdMeta, parent, output, true));
            }
            steps.push(make_move(Product::Psd, parent, output, true));
        }
        steps.push(make_move(Product::Structure, &staged, output, false));
        steps.push(make_move(Product::Receipt, &staged, output, false));
        Ok(steps)
    }
}

struct Move {
    from: PathBuf,
    to: PathBuf,
    product: Product,
    original: bool,
}

impl Move {
    fn endpoints(&self, rollback: bool) -> (&Path, &Path) {
        if rollback {
            (&self.to, &self.from)
        } else {
            (&self.from, &self.to)
        }
    }

    fn execute(
        &self,
        rollback: bool,
        originals: Option<&Originals<'_>>,
        journal: &Journal,
    ) -> Result<()> {
        let (from, to) = self.endpoints(rollback);
        if self.original {
            if let Some(originals) = originals {
                let file = if self.product == Product::Psd {
                    originals.psd
                } else {
                    originals.meta.context("缺少原 Unity 元数据句柄")?
                };
                return rename_open_file(file, from, to);
            }
            let file = open_input(from, true)?;
            let expected = if self.product == Product::Psd {
                &journal.psd_sha256
            } else {
                journal
                    .meta_sha256
                    .as_ref()
                    .context("发布日志缺少 Unity 元数据校验值")?
            };
            ensure!(
                &hash_open_file(&file, from.display())? == expected,
                "中断后原 PSD 或 Unity 元数据已改变：{}",
                from.display()
            );
            return rename_open_file(&file, from, to);
        }
        ensure!(
            product_exists(from, self.product == Product::Assets)?,
            "发布产物缺失：{}",
            from.display()
        );
        rename_new(from, to).with_context(|| format!("移动 {} 至 {}", from.display(), to.display()))
    }

    fn applied(&self, rollback: bool) -> Result<bool> {
        let (from, to) = self.endpoints(rollback);
        let is_dir = self.product == Product::Assets;
        let has_from = product_exists(from, is_dir)?;
        let has_to = product_exists(to, is_dir)?;
        ensure!(
            has_from != has_to,
            "无法判定中断状态，请保留这两个路径：{}、{}",
            from.display(),
            to.display()
        );
        Ok(has_to)
    }
}

#[derive(Clone, Copy)]
struct Progress {
    rollback: bool,
    completed: usize,
}

impl Progress {
    const INITIAL: Self = Self {
        rollback: false,
        completed: 0,
    };

    fn path(self, transaction: &Path) -> PathBuf {
        let prefix = if self.rollback { "rollback" } else { "publish" };
        transaction.join(format!("{prefix}-{}", self.completed))
    }

    fn read(transaction: &Path, limit: usize) -> Result<Self> {
        let mut state = None;
        for entry in fs::read_dir(transaction)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some((phase, count)) = name.to_str().and_then(|name| name.split_once('-')) else {
                continue;
            };
            if !matches!(phase, "publish" | "rollback") {
                continue;
            }
            let completed: usize = count.parse().context("发布进度无效")?;
            let progress = Self {
                rollback: phase == "rollback",
                completed,
            };
            ensure!(
                state.is_none()
                    && completed <= limit
                    && entry.path() == progress.path(transaction)
                    && product_exists(&entry.path(), false)?,
                "发布进度无效或有多个进度标记"
            );
            state = Some(progress);
        }
        state.context("缺少发布进度")
    }

    fn change(&mut self, transaction: &Path, next: Self) -> Result<()> {
        rename_new(&self.path(transaction), &next.path(transaction)).context("记录发布进度")?;
        *self = next;
        Ok(())
    }
}

pub(super) fn require_available(output: &Path) -> Result<()> {
    ensure!(
        !product_exists(&output.join(TRANSACTION), true)?,
        "有待恢复的发布。请运行 psd2ui-headless recover \"{}\"",
        output.display()
    );
    Ok(())
}

pub(super) fn publish(
    bundle: &Path,
    output: &Path,
    journal: Journal,
    originals: Option<&Originals<'_>>,
) -> Result<()> {
    let transaction = output.join(TRANSACTION);
    let moves = journal.moves(output, &transaction)?;
    prepare(bundle, output, &transaction, &journal)?;
    let mut progress = Progress::INITIAL;

    for (index, step) in moves.iter().enumerate() {
        let action = if index < journal.previous.len() {
            "备份旧导出产物"
        } else {
            match step.product {
                Product::Structure => "发布 Unity 结构文件",
                Product::Receipt => "发布导出回执",
                _ if step.original => "移动原 PSD 或 Unity 元数据",
                _ => "安装新导出产物",
            }
        };
        if let Err(error) = step.execute(false, originals, &journal).context(action) {
            let rollback = Progress {
                rollback: true,
                ..progress
            };
            let outcome = progress
                .change(&transaction, rollback)
                .and_then(|()| undo(output, &transaction, &moves, progress, originals, &journal));
            return match outcome {
                Ok(()) => Err(error),
                Err(rollback_error) => {
                    Err(error.context(format!("{rollback_error:#}。{}", recovery_hint(output))))
                }
            };
        }
        let next = Progress {
            completed: index + 1,
            ..progress
        };
        if let Err(error) = progress.change(&transaction, next) {
            if next.completed == moves.len() {
                // The receipt is already visible. Recovery will finish the recorded commit.
                eprintln!("  警告: {error:#}。{}", recovery_hint(output));
                return Ok(());
            }
            return Err(error.context(recovery_hint(output)));
        }
    }
    if let Err(error) = retire(output, &transaction) {
        eprintln!("  警告: {error:#}。{}", recovery_hint(output));
    }
    Ok(())
}

fn prepare(bundle: &Path, output: &Path, transaction: &Path, journal: &Journal) -> Result<()> {
    let prepared = tempfile::Builder::new()
        .prefix(".psd2ui-prepare-")
        .tempdir_in(output)?;
    fs::create_dir(prepared.path().join(PREVIOUS))?;
    let file = File::create_new(prepared.path().join(JOURNAL))?;
    export::write_json_to(&file, journal)?;
    file.sync_all().context("写入发布日志")?;
    drop(file);
    File::create_new(Progress::INITIAL.path(prepared.path()))?;
    rename_new(bundle, &prepared.path().join(STAGED)).context("保存待发布产物")?;
    rename_new(prepared.path(), transaction).context("启用发布日志")?;
    let _ = prepared.keep();
    Ok(())
}

pub(super) fn recover(output: &Path) -> Result<bool> {
    let _lock = lock(output)?;
    let transaction = output.join(TRANSACTION);
    if !product_exists(&transaction, true)? {
        return Ok(false);
    }
    let path = transaction.join(JOURNAL);
    ensure!(
        product_exists(&path, false)?,
        "旧版发布备份缺少恢复日志，请保留 {}",
        transaction.display()
    );
    let journal: Journal =
        serde_json::from_slice(&read_limited(&path, 16 * 1024)?).context("解析发布日志")?;
    for directory in [PREVIOUS, STAGED] {
        ensure!(
            product_exists(&transaction.join(directory), true)?,
            "发布日志所需目录缺失：{directory}"
        );
    }
    let moves = journal.moves(output, &transaction)?;
    let mut progress = Progress::read(&transaction, moves.len())?;

    // A process can die between moving a product and advancing the marker. Only the next move is ambiguous.
    let next_step = if progress.rollback {
        progress
            .completed
            .checked_sub(1)
            .and_then(|index| moves.get(index))
    } else {
        moves.get(progress.completed)
    };
    if let Some(step) = next_step
        && step.applied(progress.rollback)?
    {
        let completed = if progress.rollback {
            progress.completed - 1
        } else {
            progress.completed + 1
        };
        let next = Progress {
            completed,
            ..progress
        };
        progress.change(&transaction, next)?;
    }
    if !progress.rollback && progress.completed == moves.len() {
        validate_commit(output, &journal)?;
        retire(output, &transaction)?;
        return Ok(true);
    }
    if !progress.rollback {
        let rollback = Progress {
            rollback: true,
            ..progress
        };
        progress.change(&transaction, rollback)?;
    }
    undo(output, &transaction, &moves, progress, None, &journal)?;
    Ok(true)
}

fn validate_commit(output: &Path, journal: &Journal) -> Result<()> {
    let receipt = output.join(MANIFEST);
    let psd = output.join(&journal.filename);
    for (path, expected) in [
        (&receipt, &journal.receipt_sha256),
        (&psd, &journal.psd_sha256),
    ] {
        ensure!(
            product_exists(path, false)? && &file_hash(path)? == expected,
            "已发布文件缺失或与发布日志不符：{}",
            path.display()
        );
    }
    if let Some(expected) = &journal.meta_sha256 {
        let path = output.join(Product::PsdMeta.name(&journal.filename));
        ensure!(
            product_exists(&path, false)? && &file_hash(&path)? == expected,
            "已发布的 Unity 元数据缺失或已改变：{}",
            path.display()
        );
    }
    verify::check_package_dependencies(output, &journal.filename).context("复核已提交的 Unity 产物")
}

fn undo(
    output: &Path,
    transaction: &Path,
    moves: &[Move],
    mut progress: Progress,
    originals: Option<&Originals<'_>>,
    journal: &Journal,
) -> Result<()> {
    for (index, step) in moves[..progress.completed].iter().enumerate().rev() {
        step.execute(true, originals, journal)
            .context("撤销未完成的发布")?;
        let next = Progress {
            completed: index,
            ..progress
        };
        progress.change(transaction, next)?;
    }
    retire(output, transaction)
}

fn retire(output: &Path, transaction: &Path) -> Result<()> {
    // Remove the live journal atomically before deleting its contents so cleanup is interruption-safe.
    let obsolete = tempfile::Builder::new()
        .prefix(".psd2ui-cleanup-")
        .tempdir_in(output)?;
    rename_new(transaction, &obsolete.path().join("completed")).context("移出已结束的发布日志")?;
    if let Err(error) = obsolete.close() {
        eprintln!("  警告: 清理已结束的发布备份失败: {error}");
    }
    Ok(())
}

fn recovery_hint(output: &Path) -> String {
    format!(
        "解除文件占用后运行 psd2ui-headless recover \"{}\"",
        output.display()
    )
}

#[cfg(windows)]
pub(super) fn lock(output: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_FLAG_DELETE_ON_CLOSE};

    let path = output.join(".psd2ui-lock");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(&path)
        .with_context(|| format!("不能取得发布锁 {}", path.display()))
}

#[cfg(unix)]
pub(super) fn lock(output: &Path) -> Result<File> {
    use rustix::fs::{FlockOperation, flock};

    let directory = File::open(output)?;
    flock(&directory, FlockOperation::NonBlockingLockExclusive)
        .with_context(|| format!("不能取得发布锁 {}", output.display()))?;
    Ok(directory)
}

#[cfg(windows)]
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let from = wide(from);
    let to = wide(to);
    // No overwrite or cross-volume copy. Both paths are held for the duration of the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(not(any(windows, target_os = "linux", target_vendor = "apple")))]
pub(super) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    match fs::symlink_metadata(to) {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::rename(from, to),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use sha2::{Digest, Sha256};

    const PSD: &str = "Screen.psd";
    const STRUCTURE: &str = "Screen.psd-structure.json";
    const META: &str = "Screen.psd.meta";
    const ASSETS: &str = "Screen.psd-assets";
    const FONTS: &str = "Screen.psd-fonts.txt";
    const OLD_PSD: &[u8] = b"previous PSD copy";
    const NEW_PSD: &[u8] = b"edited original PSD";
    const ORIGINAL_GUID: &[u8] = b"guid: 12345678901234567890123456789012";
    const OLD_STRUCTURE: &[u8] = b"previous structure";
    const NEW_STRUCTURE: &[u8] = br#"{"type":"root","children":[{"type":"png","relativePath":"New","size":{"width":1,"height":1},"children":[]}]}"#;
    const OLD_RECEIPT: &[u8] = b"previous receipt";
    const NEW_RECEIPT: &[u8] = b"current receipt";

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    struct Fixture {
        _temporary: tempfile::TempDir,
        root: PathBuf,
        output: PathBuf,
        transaction: PathBuf,
        journal: Journal,
        moves: Vec<Move>,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            use Product::{Assets, Fonts, Psd, Receipt, Structure};

            let temporary = tempfile::tempdir()?;
            let root = fs::canonicalize(temporary.path())?;
            let output = root.join("Screen");
            let bundle = root.join("bundle");
            let transaction = output.join(TRANSACTION);
            fs::create_dir_all(output.join(ASSETS))?;
            fs::create_dir_all(bundle.join(ASSETS))?;
            for (path, bytes) in [
                (root.join(PSD), NEW_PSD),
                (root.join(META), ORIGINAL_GUID),
                (output.join(PSD), OLD_PSD),
                (output.join(MANIFEST), OLD_RECEIPT),
                (output.join(STRUCTURE), OLD_STRUCTURE),
                (output.join(FONTS), b"previous fonts"),
                (output.join(ASSETS).join("Old.png"), b"previous sprite"),
                (bundle.join(MANIFEST), NEW_RECEIPT),
                (bundle.join(STRUCTURE), NEW_STRUCTURE),
                (bundle.join(ASSETS).join("New.png"), b"current sprite"),
            ] {
                fs::write(path, bytes)?;
            }
            let journal = Journal {
                schema: 1,
                filename: PSD.to_owned(),
                previous: vec![Receipt, Structure, Psd, Assets, Fonts],
                incoming: vec![Assets],
                move_psd: true,
                meta_sha256: Some(sha(ORIGINAL_GUID)),
                psd_sha256: sha(NEW_PSD),
                receipt_sha256: sha(NEW_RECEIPT),
            };
            let moves = journal.moves(&output, &transaction)?;
            prepare(&bundle, &output, &transaction, &journal)?;
            Ok(Self {
                _temporary: temporary,
                root,
                output,
                transaction,
                journal,
                moves,
            })
        }

        fn advance(&self, progress: &mut Progress, record: bool) -> Result<()> {
            let index = if progress.rollback {
                progress.completed - 1
            } else {
                progress.completed
            };
            self.moves[index].execute(progress.rollback, None, &self.journal)?;
            self.assert_published_dependencies()?;
            if record {
                let completed = if progress.rollback { index } else { index + 1 };
                progress.change(
                    &self.transaction,
                    Progress {
                        completed,
                        ..*progress
                    },
                )?;
            }
            Ok(())
        }

        fn assert_published_dependencies(&self) -> Result<()> {
            let structure = self.output.join(STRUCTURE);
            if !structure.exists() {
                assert!(!self.output.join(MANIFEST).exists());
                return Ok(());
            }
            let content = fs::read(structure)?;
            if content == OLD_STRUCTURE {
                assert_eq!(fs::read(self.output.join(PSD))?, OLD_PSD);
                assert!(self.output.join(FONTS).is_file());
                assert!(self.output.join(ASSETS).join("Old.png").is_file());
            } else if content == NEW_STRUCTURE {
                assert_eq!(fs::read(self.output.join(PSD))?, NEW_PSD);
                assert_eq!(fs::read(self.output.join(META))?, ORIGINAL_GUID);
                assert!(self.output.join(ASSETS).join("New.png").is_file());
                assert!(!self.output.join(FONTS).exists());
            } else {
                bail!("unexpected structure bytes");
            }
            Ok(())
        }

        fn assert_recovered(&self, committed: bool) -> Result<()> {
            self.assert_published_dependencies()?;
            assert!(!self.transaction.exists());
            if committed {
                assert_eq!(fs::read(self.output.join(MANIFEST))?, NEW_RECEIPT);
                assert!(!self.root.join(PSD).exists() && !self.root.join(META).exists());
            } else {
                assert_eq!(fs::read(self.output.join(MANIFEST))?, OLD_RECEIPT);
                assert_eq!(fs::read(self.root.join(PSD))?, NEW_PSD);
                assert_eq!(fs::read(self.root.join(META))?, ORIGINAL_GUID);
                assert!(!self.output.join(META).exists());
            }
            assert!(!recover(&self.output)?);
            Ok(())
        }
    }

    #[test]
    fn interrupted_publishes_recover_before_and_after_each_progress_marker() -> Result<()> {
        let steps = Fixture::new()?.moves.len();
        for completed in 0..=steps {
            for pending in [false, true] {
                if pending && completed == steps {
                    continue;
                }
                let fixture = Fixture::new()?;
                let mut progress = Progress::INITIAL;
                for _ in 0..completed {
                    fixture.advance(&mut progress, true)?;
                }
                if pending {
                    fixture.advance(&mut progress, false)?;
                }
                assert!(recover(&fixture.output)?);
                fixture.assert_recovered(completed + usize::from(pending) == steps)?;
            }
        }
        Ok(())
    }

    #[test]
    fn interrupted_rollbacks_recover_before_and_after_each_progress_marker() -> Result<()> {
        let steps = Fixture::new()?.moves.len();
        for completed in 0..steps {
            for pending in [false, true] {
                if pending && completed == 0 {
                    continue;
                }
                let fixture = Fixture::new()?;
                let mut progress = Progress::INITIAL;
                for _ in 0..steps - 1 {
                    fixture.advance(&mut progress, true)?;
                }
                let rollback = Progress {
                    rollback: true,
                    ..progress
                };
                progress.change(&fixture.transaction, rollback)?;
                while progress.completed > completed {
                    fixture.advance(&mut progress, true)?;
                }
                if pending {
                    fixture.advance(&mut progress, false)?;
                }
                assert!(recover(&fixture.output)?);
                fixture.assert_recovered(false)?;
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn locked_new_structure_keeps_new_dependencies_and_old_backup_until_retry() -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = Fixture::new()?;
        let mut progress = Progress::INITIAL;
        for _ in 0..fixture.moves.len() - 1 {
            fixture.advance(&mut progress, true)?;
        }
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(fixture.output.join(STRUCTURE))?;
        assert!(recover(&fixture.output).is_err());
        fixture.assert_published_dependencies()?;
        assert_eq!(
            fs::read(fixture.transaction.join(PREVIOUS).join(PSD))?,
            OLD_PSD
        );
        assert!(
            fixture
                .transaction
                .join(PREVIOUS)
                .join(ASSETS)
                .join("Old.png")
                .is_file()
        );
        drop(lock);
        assert!(recover(&fixture.output)?);
        fixture.assert_recovered(false)
    }

    #[test]
    fn conflicting_recovery_keeps_the_backup() -> Result<()> {
        let fixture = Fixture::new()?;
        {
            let _writer = lock(&fixture.output)?;
            assert!(recover(&fixture.output).is_err());
        }
        let mut progress = Progress::INITIAL;
        while progress.completed < fixture.moves.len() {
            fixture.advance(&mut progress, true)?;
        }
        fs::rename(
            fixture.output.join(ASSETS).join("New.png"),
            fixture.root.join("held.png"),
        )?;
        assert!(recover(&fixture.output).is_err());
        assert_eq!(
            fs::read(fixture.transaction.join(PREVIOUS).join(PSD))?,
            OLD_PSD
        );
        fs::rename(
            fixture.root.join("held.png"),
            fixture.output.join(ASSETS).join("New.png"),
        )?;
        assert!(recover(&fixture.output)?);
        fixture.assert_recovered(true)
    }
}
