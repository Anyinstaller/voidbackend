use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use toml::{Table, Value};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

use crate::acl;
use crate::config::Config;
use crate::log;
use crate::message::InstallSettings;
use crate::path;
use crate::payload;
use crate::receipt::{self, InstallOperation};
use crate::shortcut::{self, ShortcutRoots, ShortcutSpec};
use crate::winutil;

const MAX_STAGE_ATTEMPTS: usize = 32;
const MAX_ICON_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TRANSACTION_BYTES: u64 = 64 * 1024;
const TRANSACTION_PREFIX: &str = ".aip-transaction-";
const TRANSACTION_SUFFIX: &str = ".toml";
const BACKUP_PREFIX: &str = ".aip-backup-";
const STAGE_PREFIX: &str = ".aip-stage-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub install_location: PathBuf,
    pub launch_target: Option<PathBuf>,
    pub operation: InstallOperation,
    pub files: usize,
    pub total_size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStage {
    Validating,
    Preparing,
    Extracting,
    Verifying,
    Committing,
    CreatingShortcuts,
    Finishing,
}

impl InstallStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Validating => "validating",
            Self::Preparing => "preparing",
            Self::Extracting => "extracting",
            Self::Verifying => "verifying",
            Self::Committing => "committing",
            Self::CreatingShortcuts => "creatingShortcuts",
            Self::Finishing => "finishing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallProgress {
    pub stage: InstallStage,
    pub percent: u8,
    pub current: Option<u64>,
    pub total: Option<u64>,
}

struct ProgressReporter<F> {
    callback: F,
    last_percent: u8,
    last_stage: Option<InstallStage>,
}

impl<F> ProgressReporter<F>
where
    F: FnMut(InstallProgress),
{
    fn new(callback: F) -> Self {
        Self {
            callback,
            last_percent: 0,
            last_stage: None,
        }
    }

    fn emit(&mut self, stage: InstallStage, percent: u8, current: Option<u64>, total: Option<u64>) {
        let percent = percent.min(100);
        if self.last_stage == Some(stage) && percent <= self.last_percent {
            return;
        }
        let percent = percent.max(self.last_percent);
        self.last_percent = percent;
        self.last_stage = Some(stage);
        (self.callback)(InstallProgress {
            stage,
            percent,
            current,
            total,
        });
    }
}

struct InstallLock {
    handle: HANDLE,
}

impl InstallLock {
    fn acquire(target: &Path) -> Result<Self> {
        let name = format!(
            r"Local\AnyinstallerInstall-{:016x}",
            stable_path_hash(target)
        );
        let wide = winutil::wide_str(&name);
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }
            .with_context(|| format!("failed to create install mutex for {}", target.display()))?;
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            bail!(
                "another installation is already in progress for {}",
                target.display()
            );
        }
        Ok(Self { handle })
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

fn stable_path_hash(path: &Path) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in path.to_string_lossy().to_lowercase().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

struct InstallTransaction {
    target: PathBuf,
    backup_path: Option<PathBuf>,
    stages: Vec<PathBuf>,
    journal_path: PathBuf,
}

impl InstallTransaction {
    fn begin(target: &Path, parent: &Path, stages: &[&Path]) -> Result<Self> {
        let backup_path = if winutil::attributes_if_exists(target)?.is_some() {
            let backup = unique_path(parent, BACKUP_PREFIX)?;
            if winutil::attributes_if_exists(&backup)?.is_some() {
                bail!(
                    "backup destination unexpectedly exists: {}",
                    backup.display()
                );
            }
            Some(backup)
        } else {
            None
        };
        let transaction = Self {
            target: target.to_path_buf(),
            backup_path,
            stages: stages.iter().map(|path| path.to_path_buf()).collect(),
            journal_path: unique_transaction_path(parent)?,
        };
        transaction.write_journal()?;

        if let Some(backup) = &transaction.backup_path {
            if let Err(error) = std::fs::rename(target, backup) {
                let _ = std::fs::remove_file(&transaction.journal_path);
                return Err(error).with_context(|| {
                    format!(
                        "failed to move existing installation {} to backup {}",
                        target.display(),
                        backup.display()
                    )
                });
            }
        }
        Ok(transaction)
    }

    fn write_journal(&self) -> Result<()> {
        let mut table = Table::new();
        table.insert(
            "target".to_string(),
            Value::String(self.target.to_string_lossy().into_owned()),
        );
        if let Some(backup) = &self.backup_path {
            table.insert(
                "backup".to_string(),
                Value::String(backup.to_string_lossy().into_owned()),
            );
        }
        table.insert(
            "stages".to_string(),
            Value::Array(
                self.stages
                    .iter()
                    .map(|stage| Value::String(stage.to_string_lossy().into_owned()))
                    .collect(),
            ),
        );
        let bytes = toml::to_string(&Value::Table(table))
            .context("failed to serialize installation transaction journal")?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.journal_path)
            .with_context(|| {
                format!(
                    "failed to create installation transaction journal {}",
                    self.journal_path.display()
                )
            })?;
        file.write_all(bytes.as_bytes())
            .context("failed to write installation transaction journal")?;
        file.sync_all()
            .context("failed to sync installation transaction journal")?;
        Ok(())
    }

    fn rollback(&self) -> Result<()> {
        let result = rollback_install(&self.target, self.backup_path.clone());
        if result.is_ok() {
            self.remove_journal();
        }
        result
    }

    fn finish_success(&self) {
        if let Some(backup) = &self.backup_path {
            if let Err(error) = remove_tree(backup) {
                log::line(format!(
                    "backend: installation succeeded but the previous installation backup could not be removed ({}): {error:#}",
                    backup.display()
                ));
                return;
            }
        }
        self.remove_journal();
    }

    fn remove_journal(&self) {
        if let Err(error) = std::fs::remove_file(&self.journal_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::line(format!(
                    "backend: could not remove installation transaction journal {}: {error}",
                    self.journal_path.display()
                ));
            }
        }
    }
}

fn unique_transaction_path(parent: &Path) -> Result<PathBuf> {
    let random = winutil::random_hex::<16>()?;
    let path = parent.join(format!("{TRANSACTION_PREFIX}{random}{TRANSACTION_SUFFIX}"));
    if path.to_string_lossy().encode_utf16().count() > path::MAX_INSTALL_PATH_UTF16 {
        bail!("transaction journal path is too long");
    }
    Ok(path)
}

/// Recover an installation that was interrupted after the old install had
/// already been moved aside. The journal is intentionally fail-closed: every
/// path is checked to be a direct child of the install parent before any
/// rename or deletion is attempted.
fn recover_interrupted_transaction(parent: &Path) -> Result<()> {
    let entries = std::fs::read_dir(parent)
        .with_context(|| format!("failed to inspect install parent {}", parent.display()))?;
    let mut journals = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with(TRANSACTION_PREFIX) && name.ends_with(TRANSACTION_SUFFIX) {
            journals.push(entry.path());
        }
    }
    journals.sort();
    for journal in journals {
        recover_one_transaction(&journal, parent)?;
    }
    Ok(())
}

fn recover_one_transaction(journal_path: &Path, parent: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(journal_path).with_context(|| {
        format!(
            "failed to inspect transaction journal {}",
            journal_path.display()
        )
    })?;
    if metadata.file_attributes() & winutil::FILE_ATTRIBUTE_REPARSE_POINT_BITS != 0 {
        bail!("transaction journal must not be a reparse point");
    }
    if !metadata.is_file() {
        bail!("transaction journal is not a regular file");
    }
    if metadata.len() > MAX_TRANSACTION_BYTES {
        bail!("transaction journal is larger than 64 KiB");
    }

    let mut text = String::new();
    File::open(journal_path)
        .with_context(|| {
            format!(
                "failed to open transaction journal {}",
                journal_path.display()
            )
        })?
        .take(MAX_TRANSACTION_BYTES + 1)
        .read_to_string(&mut text)
        .context("failed to read transaction journal")?;
    if text.len() as u64 > MAX_TRANSACTION_BYTES {
        bail!("transaction journal is larger than 64 KiB");
    }
    let value: Value = toml::from_str(&text).context("transaction journal is not valid TOML")?;
    let table = value
        .as_table()
        .context("transaction journal root must be a TOML table")?;
    let target = PathBuf::from(required_journal_string(table, "target")?);
    let backup = table
        .get("backup")
        .map(|value| {
            value
                .as_str()
                .map(PathBuf::from)
                .context("transaction journal backup must be a string")
        })
        .transpose()?;
    let stages = match table.get("stages") {
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(PathBuf::from)
                    .context("transaction journal stage must be a string")
            })
            .collect::<Result<Vec<_>>>()?,
        Some(_) => bail!("transaction journal stages must be an array"),
        None => Vec::new(),
    };

    validate_journal_path(parent, &target, "target", None)?;
    if let Some(backup) = &backup {
        validate_journal_path(parent, backup, "backup", Some(BACKUP_PREFIX))?;
    }
    for stage in &stages {
        validate_journal_path(parent, stage, "stage", Some(STAGE_PREFIX))?;
    }

    let target_exists = winutil::attributes_if_exists(&target)?.is_some();
    let backup_exists = match &backup {
        Some(backup) => winutil::attributes_if_exists(backup)?.is_some(),
        None => false,
    };
    if target_exists {
        validate_recovery_directory(&target, "install target")?;
        if let Some(backup) = &backup {
            if backup_exists {
                validate_recovery_directory(backup, "installation backup")?;
                remove_tree(backup)?;
            }
        }
    } else if let Some(backup) = &backup {
        if backup_exists {
            validate_recovery_directory(backup, "installation backup")?;
            std::fs::rename(backup, &target).with_context(|| {
                format!(
                    "failed to restore interrupted installation {} to {}",
                    backup.display(),
                    target.display()
                )
            })?;
        }
    }

    for stage in &stages {
        if winutil::attributes_if_exists(stage)?.is_some() {
            validate_recovery_directory(stage, "installation stage")?;
            remove_tree(stage)?;
        }
    }
    std::fs::remove_file(journal_path).with_context(|| {
        format!(
            "failed to remove transaction journal {}",
            journal_path.display()
        )
    })?;
    Ok(())
}

fn required_journal_string(table: &Table, key: &str) -> Result<String> {
    table
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .with_context(|| format!("transaction journal is missing string field {key}"))
}

fn validate_journal_path(
    parent: &Path,
    candidate: &Path,
    label: &str,
    required_prefix: Option<&str>,
) -> Result<()> {
    let parent_text = parent.to_string_lossy();
    let candidate_text = candidate.to_string_lossy();
    let direct_child = candidate.parent().is_some_and(|candidate_parent| {
        path::same_or_under(&candidate_parent.to_string_lossy(), &parent_text, false)
    });
    if !direct_child
        || candidate_text.trim_end_matches(['\\', '/']) == parent_text.trim_end_matches(['\\', '/'])
    {
        bail!("transaction journal {label} escapes the install parent");
    }
    if let Some(prefix) = required_prefix {
        let Some(name) = candidate.file_name().and_then(|name| name.to_str()) else {
            bail!("transaction journal {label} has an invalid file name");
        };
        if !name.starts_with(prefix) {
            bail!("transaction journal {label} has an unexpected name");
        }
    }
    winutil::ensure_no_reparse_components(candidate)?;
    Ok(())
}

fn validate_recovery_directory(path: &Path, label: &str) -> Result<()> {
    let attributes = winutil::attributes_if_exists(path)?
        .with_context(|| format!("{label} is missing: {}", path.display()))?;
    if !winutil::is_directory(attributes) || winutil::is_reparse_point(attributes) {
        bail!("{label} is not a safe directory: {}", path.display());
    }
    winutil::ensure_no_reparse_components(path)?;
    Ok(())
}

/// Execute the complete backend installation transaction.
///
/// The destination directory is replaced as a unit, not merged. A previous
/// installation is kept in a sibling backup until the new shortcuts are in
/// place, then removed.
pub fn install(
    package_root: &Path,
    payload_path: &Path,
    config: &Config,
    settings: &InstallSettings,
) -> Result<InstallOutcome> {
    install_with_progress(package_root, payload_path, config, settings, |_| {})
}

pub fn install_with_progress<F>(
    package_root: &Path,
    payload_path: &Path,
    config: &Config,
    settings: &InstallSettings,
    progress: F,
) -> Result<InstallOutcome>
where
    F: FnMut(InstallProgress),
{
    install_with_progress_and_roots(package_root, payload_path, config, settings, None, progress)
}

fn install_with_progress_and_roots<F>(
    package_root: &Path,
    payload_path: &Path,
    config: &Config,
    settings: &InstallSettings,
    shortcut_roots: Option<&ShortcutRoots>,
    progress: F,
) -> Result<InstallOutcome>
where
    F: FnMut(InstallProgress),
{
    let mut reporter = ProgressReporter::new(progress);
    reporter.emit(InstallStage::Validating, 0, None, None);

    winutil::require_directory(package_root, "package root")?;
    winutil::ensure_no_reparse_components(package_root)?;
    winutil::require_regular_file(payload_path, "payload.zip")?;

    let install_location =
        path::validate_install_location(&settings.install_location, Some(package_root))?;
    let install_location = PathBuf::from(install_location);
    let parent = install_location
        .parent()
        .context("install location has no parent directory")?;
    ensure_directory_chain(parent)?;
    let _install_lock = InstallLock::acquire(&install_location)?;
    recover_interrupted_transaction(parent)?;
    winutil::ensure_no_reparse_components(&install_location)?;

    if let Some(attributes) = winutil::attributes_if_exists(&install_location)? {
        if !winutil::is_directory(attributes) {
            bail!(
                "install location exists but is not a directory: {}",
                install_location.display()
            );
        }
        if winutil::is_reparse_point(attributes) {
            bail!(
                "install location must not be a reparse point: {}",
                install_location.display()
            );
        }
    }

    reporter.emit(InstallStage::Preparing, 5, None, None);
    let stage = create_stage_directory(parent)?;
    let mut stage_guard = PathGuard::new(stage.clone());
    let contents = payload::extract_with_progress(payload_path, &stage, |current, total| {
        let percent = if total == 0 {
            10
        } else {
            ((current as u128 * 68 / total as u128) as u8).saturating_add(10)
        };
        reporter.emit(
            InstallStage::Extracting,
            percent.min(78),
            Some(current),
            Some(total),
        );
    })?;
    reporter.emit(InstallStage::Verifying, 80, None, None);

    let launch_relative = select_launch_target(&contents.executables, &config.name)?;
    let shortcut_icon_relative =
        prepare_shortcut_icon(package_root, config.icon.as_deref(), &stage);
    let resolved_shortcut_roots;
    let shortcut_roots = if let Some(roots) = shortcut_roots {
        roots
    } else {
        resolved_shortcut_roots =
            shortcut::resolve_shortcut_roots(settings.create_desktop_shortcut)?;
        &resolved_shortcut_roots
    };

    let install_state = receipt::inspect(&install_location, config)?;
    if !install_state.allowed {
        bail!(
            "{}",
            install_state
                .reason
                .unwrap_or_else(|| "this installation is not allowed".to_string())
        );
    }
    let operation = install_state.operation;

    reporter.emit(InstallStage::Committing, 85, None, None);
    let mut upgrade_guard = if install_state.installed {
        let merged = create_stage_directory(parent)?;
        let guard = PathGuard::new(merged.clone());
        merge_tree(&install_location, &merged)?;
        merge_tree(&stage, &merged)?;
        receipt::write(&merged, config)?;
        Some(guard)
    } else {
        receipt::write(&stage, config)?;
        None
    };
    let commit_source = upgrade_guard
        .as_ref()
        .map(|guard| guard.path.clone())
        .unwrap_or_else(|| stage.clone());

    let mut journal_stages = vec![stage.as_path()];
    if let Some(guard) = upgrade_guard.as_ref() {
        journal_stages.push(guard.path.as_path());
    }
    let transaction = InstallTransaction::begin(&install_location, parent, &journal_stages)?;
    if let Err(error) = commit_stage(&commit_source, &install_location) {
        return Err(with_rollback(error, transaction.rollback()));
    }
    if let Some(guard) = upgrade_guard.as_mut() {
        guard.mark_moved();
    } else {
        stage_guard.mark_moved();
    }

    if let Err(error) = reset_dacl_tree(&install_location) {
        return Err(with_rollback(error, transaction.rollback()));
    }

    let target = install_location.join(&launch_relative);
    if let Err(error) = verify_installed_target(&target, &install_location) {
        return Err(with_rollback(error, transaction.rollback()));
    }
    reporter.emit(InstallStage::CreatingShortcuts, 92, None, None);
    let icon = shortcut_icon_relative
        .as_ref()
        .map(|relative| install_location.join(relative))
        .unwrap_or_else(|| target.clone());
    let shortcut_result = shortcut::create_shortcuts_with_roots(
        &ShortcutSpec {
            name: config.name.clone(),
            target: target.clone(),
            icon,
            working_directory: install_location.clone(),
            create_desktop_shortcut: settings.create_desktop_shortcut,
            create_start_menu_folder: settings.create_start_menu_folder,
        },
        shortcut_roots,
    );
    if let Err(error) = shortcut_result {
        return Err(with_rollback(error, transaction.rollback()));
    }
    reporter.emit(InstallStage::CreatingShortcuts, 96, None, None);

    reporter.emit(InstallStage::Finishing, 99, None, None);
    transaction.finish_success();
    reporter.emit(InstallStage::Finishing, 100, None, None);

    Ok(InstallOutcome {
        install_location,
        launch_target: Some(launch_relative),
        operation,
        files: contents.files,
        total_size: contents.total_size,
    })
}
/// Copy a regular file/directory tree into an already-created destination,
/// replacing files with the same relative path. Reparse points and special
/// objects are rejected so an upgrade cannot copy outside the install tree.
fn merge_tree(source: &Path, destination: &Path) -> Result<()> {
    winutil::require_directory(source, "merge source")?;
    winutil::require_directory(destination, "merge destination")?;
    winutil::ensure_no_reparse_components(source)?;
    winutil::ensure_no_reparse_components(destination)?;

    let mut stack = vec![source.to_path_buf()];
    while let Some(source_dir) = stack.pop() {
        for entry in std::fs::read_dir(&source_dir).with_context(|| {
            format!(
                "failed to read merge source directory {}",
                source_dir.display()
            )
        })? {
            let entry = entry?;
            let source_path = entry.path();
            let relative = source_path.strip_prefix(source).with_context(|| {
                format!("merge source escaped its root: {}", source_path.display())
            })?;
            let destination_path = destination.join(relative);
            let metadata = std::fs::symlink_metadata(&source_path)
                .with_context(|| format!("failed to inspect {}", source_path.display()))?;
            if metadata.file_attributes() & winutil::FILE_ATTRIBUTE_REPARSE_POINT_BITS != 0 {
                bail!(
                    "merge source contains a reparse point: {}",
                    source_path.display()
                );
            }
            if metadata.is_dir() {
                if let Some(attributes) = winutil::attributes_if_exists(&destination_path)? {
                    if !winutil::is_directory(attributes) || winutil::is_reparse_point(attributes) {
                        bail!(
                            "upgrade destination conflicts with directory: {}",
                            destination_path.display()
                        );
                    }
                } else {
                    std::fs::create_dir(&destination_path).with_context(|| {
                        format!(
                            "failed to create upgrade directory {}",
                            destination_path.display()
                        )
                    })?;
                }
                stack.push(source_path);
                continue;
            }
            if !metadata.is_file() {
                bail!(
                    "merge source contains an unsupported object: {}",
                    source_path.display()
                );
            }
            if let Some(attributes) = winutil::attributes_if_exists(&destination_path)? {
                if winutil::is_directory(attributes) || winutil::is_reparse_point(attributes) {
                    bail!(
                        "upgrade destination conflicts with file: {}",
                        destination_path.display()
                    );
                }
                winutil::clear_readonly(&destination_path)?;
                std::fs::remove_file(&destination_path).with_context(|| {
                    format!(
                        "failed to replace upgrade file {}",
                        destination_path.display()
                    )
                })?;
            }
            if let Some(parent) = destination_path.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create upgrade parent {}", parent.display())
                })?;
            }
            std::fs::copy(&source_path, &destination_path).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    source_path.display(),
                    destination_path.display()
                )
            })?;
        }
    }
    reset_dacl_tree(destination)?;
    Ok(())
}

/// Commit the staged tree before replacing the previous destination. This
/// split lets the caller preserve the old tree until shortcuts are complete.
fn commit_stage(stage: &Path, target: &Path) -> Result<()> {
    if winutil::attributes_if_exists(target)?.is_some() {
        bail!("install destination unexpectedly already exists");
    }
    std::fs::rename(stage, target).with_context(|| {
        format!(
            "failed to commit staged installation to {}",
            target.display()
        )
    })
}

fn restore_backup(target: &Path, backup: PathBuf) -> Result<()> {
    if winutil::attributes_if_exists(&backup)?.is_none() {
        bail!(
            "previous installation backup is missing: {}",
            backup.display()
        );
    }
    std::fs::rename(&backup, target).with_context(|| {
        format!(
            "failed to restore previous installation from {} to {}",
            backup.display(),
            target.display()
        )
    })
}

fn rollback_install(target: &Path, backup: Option<PathBuf>) -> Result<()> {
    let remove_result = remove_tree(target);
    let Some(backup) = backup else {
        return remove_result;
    };
    if let Err(error) = remove_result {
        return Err(error.context(format!(
            "cannot restore the previous installation while {} still exists; backup kept at {}",
            target.display(),
            backup.display()
        )));
    }
    restore_backup(target, backup)
}

fn with_rollback(error: anyhow::Error, rollback: Result<()>) -> anyhow::Error {
    match rollback {
        Ok(()) => error,
        Err(rollback_error) => error.context(format!("rollback failed: {rollback_error:#}")),
    }
}

fn ensure_directory_chain(path: &Path) -> Result<()> {
    let ancestors: Vec<&Path> = path
        .ancestors()
        .filter(|ancestor| ancestor.has_root())
        .collect();
    for ancestor in ancestors.into_iter().rev() {
        match winutil::attributes_if_exists(ancestor)? {
            Some(attributes) => {
                if !winutil::is_directory(attributes) {
                    bail!("install parent is not a directory: {}", ancestor.display());
                }
                if winutil::is_reparse_point(attributes) {
                    bail!("install parent is a reparse point: {}", ancestor.display());
                }
            }
            None => match std::fs::create_dir(ancestor) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    winutil::require_directory(ancestor, "install parent")?;
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to create install parent {}", ancestor.display())
                    });
                }
            },
        }
    }
    Ok(())
}

fn create_stage_directory(parent: &Path) -> Result<PathBuf> {
    for _ in 0..MAX_STAGE_ATTEMPTS {
        let stage = unique_path(parent, STAGE_PREFIX)?;
        if stage.to_string_lossy().encode_utf16().count() > path::MAX_INSTALL_PATH_UTF16 {
            bail!("staging path is too long");
        }
        match acl::create_private_directory(&stage) {
            Ok(true) => return Ok(stage),
            Ok(false) => continue,
            Err(error) => return Err(error),
        }
    }
    bail!("could not allocate a unique staging directory");
}

fn unique_path(parent: &Path, prefix: &str) -> Result<PathBuf> {
    let random = winutil::random_hex::<16>()?;
    let path = parent.join(format!("{prefix}{random}"));
    if path.to_string_lossy().encode_utf16().count() > path::MAX_INSTALL_PATH_UTF16 {
        bail!("temporary path is too long");
    }
    Ok(path)
}

fn reset_dacl_tree(root: &Path) -> Result<()> {
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        acl::enable_dacl_inheritance(&directory)?;
        for entry in std::fs::read_dir(&directory).with_context(|| {
            format!("failed to read installed directory {}", directory.display())
        })? {
            let entry = entry?;
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_attributes() & winutil::FILE_ATTRIBUTE_REPARSE_POINT_BITS != 0 {
                bail!(
                    "installed tree contains a reparse point: {}",
                    path.display()
                );
            }
            if metadata.is_dir() {
                directories.push(path);
            } else {
                acl::enable_dacl_inheritance(&path)?;
            }
        }
    }
    Ok(())
}
fn prepare_shortcut_icon(
    package_root: &Path,
    configured_icon: Option<&str>,
    stage: &Path,
) -> Option<PathBuf> {
    let configured_icon = configured_icon?;
    let relative = match path::validate_package_relative(configured_icon) {
        Ok(relative) => relative,
        Err(error) => {
            log::line(format!(
                "backend: cannot use configured shortcut icon {configured_icon:?}: {error:#}"
            ));
            return None;
        }
    };
    let source = package_root.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let result = (|| -> Result<PathBuf> {
        winutil::require_regular_file(&source, "shortcut icon")?;
        winutil::ensure_no_reparse_components(&source)?;
        let canonical_root = std::fs::canonicalize(package_root)?;
        let canonical_source = std::fs::canonicalize(&source)?;
        if !canonical_source.starts_with(&canonical_root) {
            bail!("shortcut icon escapes the package root");
        }
        let metadata = std::fs::metadata(&source)?;
        if metadata.len() == 0 {
            bail!("shortcut icon is empty");
        }
        if metadata.len() > MAX_ICON_BYTES {
            bail!("shortcut icon is larger than {MAX_ICON_BYTES} bytes");
        }
        let extension = source
            .extension()
            .and_then(|extension| extension.to_str())
            .filter(|extension| !extension.is_empty() && extension.len() <= 8)
            .unwrap_or("ico");
        let destination = stage.join(format!(
            ".aip-icon-{}.{}",
            winutil::random_hex::<8>()?,
            extension
        ));
        let copy_result = (|| -> Result<()> {
            let mut input = std::fs::File::open(&source)?;
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
            Ok(())
        })();
        if let Err(error) = copy_result {
            let _ = std::fs::remove_file(&destination);
            return Err(error);
        }
        Ok(PathBuf::from(
            destination
                .strip_prefix(stage)?
                .to_string_lossy()
                .replace('\\', "/"),
        ))
    })();
    match result {
        Ok(path) => Some(path),
        Err(error) => {
            log::line(format!(
                "backend: cannot stage configured shortcut icon {}: {error:#}",
                source.display()
            ));
            None
        }
    }
}
fn verify_installed_target(target: &Path, install_location: &Path) -> Result<()> {
    winutil::require_regular_file(target, "shortcut target")?;
    winutil::ensure_no_reparse_components(target)?;
    let canonical_target = std::fs::canonicalize(target)?;
    let canonical_root = std::fs::canonicalize(install_location)?;
    if !canonical_target.starts_with(&canonical_root) {
        bail!("selected shortcut target escaped the install directory");
    }
    Ok(())
}

pub fn select_launch_target(executables: &[PathBuf], name: &str) -> Result<PathBuf> {
    if executables.is_empty() {
        bail!("payload does not contain an executable to use as the shortcut target");
    }
    let wanted = path::sanitize_file_name(name).to_lowercase();
    let exact = executables
        .iter()
        .filter(|candidate| {
            candidate
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.to_lowercase() == wanted)
        })
        .cloned()
        .collect::<Vec<_>>();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    let root_executables = executables
        .iter()
        .filter(|candidate| candidate.components().count() == 1)
        .cloned()
        .collect::<Vec<_>>();
    if root_executables.len() == 1 {
        return Ok(root_executables[0].clone());
    }
    if executables.len() == 1 {
        return Ok(executables[0].clone());
    }
    let names = executables
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "payload contains multiple executables and none uniquely matches the application name; candidates: {names}"
    )
}

fn remove_tree(path: &Path) -> Result<()> {
    let mut stack = vec![(path.to_path_buf(), false)];
    while let Some((current, visited)) = stack.pop() {
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to inspect {}", current.display()));
            }
        };
        let is_reparse =
            metadata.file_attributes() & winutil::FILE_ATTRIBUTE_REPARSE_POINT_BITS != 0;
        if metadata.is_dir() && !is_reparse {
            if visited {
                let _ = winutil::clear_readonly(&current);
                std::fs::remove_dir(&current)
                    .with_context(|| format!("failed to remove directory {}", current.display()))?;
            } else {
                stack.push((current.clone(), true));
                for entry in std::fs::read_dir(&current)
                    .with_context(|| format!("failed to read directory {}", current.display()))?
                {
                    stack.push((entry?.path(), false));
                }
            }
        } else {
            let _ = winutil::clear_readonly(&current);
            if metadata.is_dir() {
                std::fs::remove_dir(&current)
                    .or_else(|_| std::fs::remove_file(&current))
                    .with_context(|| {
                        format!("failed to remove reparse point {}", current.display())
                    })?;
            } else {
                std::fs::remove_file(&current)
                    .with_context(|| format!("failed to remove file {}", current.display()))?;
            }
        }
    }
    Ok(())
}
struct PathGuard {
    path: PathBuf,
    active: bool,
}

impl PathGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn mark_moved(&mut self) {
        self.active = false;
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = remove_tree(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Defaults;
    use std::io::Write;
    use zip::CompressionMethod;

    fn write_payload(root: &Path, entries: &[(&str, &[u8])]) -> PathBuf {
        let path = root.join("payload.zip");
        let file = std::fs::File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, bytes) in entries {
            writer
                .start_file(
                    *name,
                    zip::write::SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Deflated),
                )
                .unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    fn config(name: &str) -> Config {
        Config {
            protocol: 1,
            name: name.to_string(),
            app_id: Some(format!("test.{}", name.to_ascii_lowercase())),
            version: Some("1.0.0".into()),
            version_code: Some(100),
            icon: None,
            background: None,
            defaults: Defaults {
                install_location: r"%LOCALAPPDATA%\Programs\Test".into(),
                create_start_menu_folder: false,
                create_desktop_shortcut: false,
            },
            upgrade: crate::config::UpgradePolicy::default(),
        }
    }
    fn install_for_test(
        package_root: &Path,
        payload_path: &Path,
        config: &Config,
        settings: &InstallSettings,
    ) -> Result<InstallOutcome> {
        let shortcuts = tempfile::tempdir().unwrap();
        let programs = shortcuts.path().join("Programs");
        std::fs::create_dir(&programs).unwrap();
        let roots = ShortcutRoots {
            programs,
            desktop: None,
        };
        install_with_progress_and_roots(
            package_root,
            payload_path,
            config,
            settings,
            Some(&roots),
            |_| {},
        )
    }

    #[test]
    fn installs_payload_transactionally() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let payload = write_payload(
            package.path(),
            &[("Example.exe", b"exe"), ("data/config.json", b"{}")],
        );
        let target = destination.path().join("apps").join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };
        let outcome =
            install_for_test(package.path(), &payload, &config("Example"), &settings).unwrap();
        assert_eq!(outcome.files, 2);
        assert_eq!(std::fs::read(target.join("Example.exe")).unwrap(), b"exe");
        assert_eq!(
            std::fs::read(target.join("data/config.json")).unwrap(),
            b"{}"
        );
    }

    #[test]
    fn creates_start_menu_shortcut_without_folder_when_folder_disabled() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let shortcuts = tempfile::tempdir().unwrap();
        let programs = shortcuts.path().join("Programs");
        std::fs::create_dir(&programs).unwrap();
        let payload = write_payload(package.path(), &[("Example.exe", b"exe")]);
        let target = destination.path().join("apps").join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };
        let roots = ShortcutRoots {
            programs: programs.clone(),
            desktop: None,
        };

        install_with_progress_and_roots(
            package.path(),
            &payload,
            &config("Example"),
            &settings,
            Some(&roots),
            |_| {},
        )
        .unwrap();

        assert!(programs.join("Example.lnk").is_file());
        assert!(!programs.join("Example").exists());
    }

    #[test]
    fn creates_start_menu_folder_when_enabled() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let shortcuts = tempfile::tempdir().unwrap();
        let programs = shortcuts.path().join("Programs");
        std::fs::create_dir(&programs).unwrap();
        let payload = write_payload(package.path(), &[("Example.exe", b"exe")]);
        let target = destination.path().join("apps").join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: true,
            create_desktop_shortcut: false,
        };
        let roots = ShortcutRoots {
            programs: programs.clone(),
            desktop: None,
        };

        install_with_progress_and_roots(
            package.path(),
            &payload,
            &config("Example"),
            &settings,
            Some(&roots),
            |_| {},
        )
        .unwrap();

        assert!(programs.join("Example").join("Example.lnk").is_file());
    }

    #[test]
    fn replaces_an_existing_installation() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let target = destination.path().join("apps").join("Example");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.txt"), b"old").unwrap();
        let payload = write_payload(package.path(), &[("Example.exe", b"new")]);
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };
        let outcome =
            install_for_test(package.path(), &payload, &config("Example"), &settings).unwrap();
        assert_eq!(outcome.operation, InstallOperation::Upgrade);
        assert_eq!(std::fs::read(target.join("old.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(target.join("Example.exe")).unwrap(), b"new");
        assert!(target.join(receipt::RECEIPT_FILE).is_file());
    }

    #[test]
    fn upgrades_in_place_and_preserves_user_data() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let target = destination.path().join("apps").join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };

        let payload = write_payload(package.path(), &[("Example.exe", b"v1")]);
        let mut first = config("Example");
        first.version = Some("1.0.0".into());
        first.version_code = Some(100);
        let outcome = install_for_test(package.path(), &payload, &first, &settings).unwrap();
        assert_eq!(outcome.operation, InstallOperation::Install);
        std::fs::write(target.join("user-data.txt"), b"keep").unwrap();

        let payload = write_payload(
            package.path(),
            &[("Example.exe", b"v2"), ("new-file.txt", b"new")],
        );
        let mut second = config("Example");
        second.version = Some("1.1.0".into());
        second.version_code = Some(110);
        let outcome = install_for_test(package.path(), &payload, &second, &settings).unwrap();
        assert_eq!(outcome.operation, InstallOperation::Upgrade);
        assert_eq!(std::fs::read(target.join("Example.exe")).unwrap(), b"v2");
        assert_eq!(std::fs::read(target.join("new-file.txt")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(target.join("user-data.txt")).unwrap(),
            b"keep"
        );
        let state = receipt::inspect(&target, &second).unwrap();
        assert_eq!(state.current_version_code, Some(110));
    }

    #[test]
    fn rejects_downgrade_by_default() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let target = destination.path().join("apps").join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };

        let payload = write_payload(package.path(), &[("Example.exe", b"v2")]);
        let mut newer = config("Example");
        newer.version = Some("2.0.0".into());
        newer.version_code = Some(200);
        install_for_test(package.path(), &payload, &newer, &settings).unwrap();

        let payload = write_payload(package.path(), &[("Example.exe", b"v1")]);
        let mut older = config("Example");
        older.version = Some("1.0.0".into());
        older.version_code = Some(100);
        let error = install_for_test(package.path(), &payload, &older, &settings).unwrap_err();
        assert!(format!("{error:#}").contains("downgrade"));
        assert_eq!(std::fs::read(target.join("Example.exe")).unwrap(), b"v2");
    }

    #[test]
    fn cleans_stage_when_extraction_fails() {
        let package = tempfile::tempdir().unwrap();
        let destination = tempfile::tempdir().unwrap();
        let payload = write_payload(package.path(), &[("../escape.txt", b"bad")]);
        let parent = destination.path().join("apps");
        std::fs::create_dir(&parent).unwrap();
        let target = parent.join("Example");
        let settings = InstallSettings {
            install_location: target.to_string_lossy().into_owned(),
            create_start_menu_folder: false,
            create_desktop_shortcut: false,
        };
        assert!(install_for_test(package.path(), &payload, &config("Example"), &settings).is_err());
        assert!(!target.exists());
        assert_eq!(std::fs::read_dir(&parent).unwrap().count(), 0);
    }

    #[test]
    fn stages_a_configured_shortcut_icon() {
        let package = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        let assets = package.path().join("assets");
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(assets.join("icon.ico"), b"icon-bytes").unwrap();

        let relative = prepare_shortcut_icon(package.path(), Some("assets/icon.ico"), stage.path())
            .expect("icon should be staged");
        assert!(relative.to_string_lossy().starts_with(".aip-icon-"));
        assert_eq!(
            std::fs::read(stage.path().join(&relative)).unwrap(),
            b"icon-bytes"
        );
    }

    #[test]
    fn invalid_shortcut_icon_falls_back_to_executable() {
        let package = tempfile::tempdir().unwrap();
        let stage = tempfile::tempdir().unwrap();
        assert!(
            prepare_shortcut_icon(package.path(), Some("C:\\outside.ico"), stage.path()).is_none()
        );
        assert!(std::fs::read_dir(stage.path()).unwrap().next().is_none());
    }

    #[test]
    fn chooses_deterministic_launch_targets() {
        let one = vec![PathBuf::from("bin/Example.exe")];
        assert_eq!(
            select_launch_target(&one, "Example").unwrap(),
            PathBuf::from("bin/Example.exe")
        );
        let root_one = vec![PathBuf::from("Tool.exe"), PathBuf::from("bin/Helper.exe")];
        assert_eq!(
            select_launch_target(&root_one, "App").unwrap(),
            PathBuf::from("Tool.exe")
        );
        let named = vec![PathBuf::from("bin/App.exe"), PathBuf::from("Tool.exe")];
        assert_eq!(
            select_launch_target(&named, "App").unwrap(),
            PathBuf::from("bin/App.exe")
        );
        assert!(select_launch_target(&[], "App").is_err());
        assert!(
            select_launch_target(&[PathBuf::from("A.exe"), PathBuf::from("B.exe")], "App").is_err()
        );
    }

    #[test]
    fn removes_a_deep_tree_without_recursion() {
        let root = tempfile::tempdir().unwrap();
        let mut current = root.path().to_path_buf();
        for _ in 0..512 {
            current.push("d");
            std::fs::create_dir(&current).unwrap();
        }
        std::fs::write(current.join("file"), b"x").unwrap();
        remove_tree(root.path()).unwrap();
        assert!(!root.path().exists());
    }

    #[test]
    fn active_install_lock_blocks_a_second_install() {
        let root = tempfile::tempdir().unwrap();
        let _first = InstallLock::acquire(&root.path().join("Example")).unwrap();
        assert!(InstallLock::acquire(&root.path().join("Example")).is_err());
    }

    fn write_test_journal(parent: &Path, target: &Path, backup: &Path, stage: &Path) -> PathBuf {
        let journal = parent.join(".aip-transaction-test.toml");
        let transaction = InstallTransaction {
            target: target.to_path_buf(),
            backup_path: Some(backup.to_path_buf()),
            stages: vec![stage.to_path_buf()],
            journal_path: journal.clone(),
        };
        transaction.write_journal().unwrap();
        journal
    }

    #[test]
    fn recovers_backup_when_target_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let target = parent.join("Example");
        let backup = parent.join(".aip-backup-test");
        let stage = parent.join(".aip-stage-test");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("old.txt"), b"old").unwrap();
        std::fs::rename(&target, &backup).unwrap();
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("new.txt"), b"new").unwrap();
        let journal = write_test_journal(parent, &target, &backup, &stage);

        recover_interrupted_transaction(parent).unwrap();

        assert_eq!(std::fs::read(target.join("old.txt")).unwrap(), b"old");
        assert!(!backup.exists());
        assert!(!stage.exists());
        assert!(!journal.exists());
    }

    #[test]
    fn keeps_committed_target_and_removes_old_backup() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path();
        let target = parent.join("Example");
        let backup = parent.join(".aip-backup-test");
        let stage = parent.join(".aip-stage-test");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("new.txt"), b"new").unwrap();
        std::fs::create_dir(&backup).unwrap();
        std::fs::write(backup.join("old.txt"), b"old").unwrap();
        std::fs::create_dir(&stage).unwrap();
        let journal = write_test_journal(parent, &target, &backup, &stage);

        recover_interrupted_transaction(parent).unwrap();

        assert_eq!(std::fs::read(target.join("new.txt")).unwrap(), b"new");
        assert!(!backup.exists());
        assert!(!stage.exists());
        assert!(!journal.exists());
    }

    #[test]
    fn rejects_journal_paths_outside_the_install_parent() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("apps");
        std::fs::create_dir(&parent).unwrap();
        let target = root.path().join("outside");
        let backup = parent.join(".aip-backup-test");
        let stage = parent.join(".aip-stage-test");
        let journal = write_test_journal(&parent, &target, &backup, &stage);

        assert!(recover_interrupted_transaction(&parent).is_err());
        assert!(journal.exists());
    }

    #[test]
    fn uncommitted_guard_removes_stage() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join("file"), b"x").unwrap();
        {
            let _guard = PathGuard::new(stage.clone());
        }
        assert!(!stage.exists());
    }
}
