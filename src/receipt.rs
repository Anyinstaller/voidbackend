use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use toml::{Table, Value};

use crate::config::Config;
use crate::winutil;

pub const RECEIPT_FILE: &str = ".aip-install.toml";
pub const RECEIPT_SCHEMA: i64 = 1;
pub const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallOperation {
    Install,
    Upgrade,
    Reinstall,
    Downgrade,
}

impl InstallOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Upgrade => "upgrade",
            Self::Reinstall => "reinstall",
            Self::Downgrade => "downgrade",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallState {
    pub valid: bool,
    pub installed: bool,
    pub operation: InstallOperation,
    pub allowed: bool,
    pub current_version: Option<String>,
    pub current_version_code: Option<i64>,
    pub version: Option<String>,
    pub version_code: Option<i64>,
    pub reason: Option<String>,
}

impl InstallState {
    pub fn invalid(config: &Config, reason: impl Into<String>) -> Self {
        Self {
            valid: false,
            installed: false,
            operation: InstallOperation::Install,
            allowed: false,
            current_version: None,
            current_version_code: None,
            version: config.display_version(),
            version_code: config.version_code,
            reason: Some(reason.into()),
        }
    }

    fn for_config(
        config: &Config,
        installed: bool,
        operation: InstallOperation,
        allowed: bool,
        current: Option<&InstallReceipt>,
        reason: Option<String>,
    ) -> Self {
        Self {
            valid: true,
            installed,
            operation,
            allowed,
            current_version: current.and_then(|receipt| receipt.version.clone()),
            current_version_code: current.and_then(|receipt| receipt.version_code),
            version: config.display_version(),
            version_code: config.version_code,
            reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallReceipt {
    app_id: String,
    version: Option<String>,
    version_code: Option<i64>,
}

pub fn inspect(install_location: &Path, config: &Config) -> Result<InstallState> {
    let Some(attributes) = winutil::attributes_if_exists(install_location)? else {
        return Ok(InstallState::for_config(
            config,
            false,
            InstallOperation::Install,
            true,
            None,
            None,
        ));
    };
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
    if std::fs::read_dir(install_location)
        .with_context(|| format!("failed to inspect {}", install_location.display()))?
        .next()
        .is_none()
    {
        return Ok(InstallState::for_config(
            config,
            false,
            InstallOperation::Install,
            true,
            None,
            None,
        ));
    }

    let current = read_receipt(&install_location.join(RECEIPT_FILE))?;
    let Some(current) = current else {
        // Pre-receipt AIP installations remain upgradeable. The merged install
        // preserves their unmanaged files and writes a receipt for later releases.
        return Ok(InstallState::for_config(
            config,
            true,
            InstallOperation::Upgrade,
            true,
            None,
            None,
        ));
    };

    if current.app_id != config.app_identity() {
        return Ok(InstallState::for_config(
            config,
            true,
            InstallOperation::Upgrade,
            false,
            Some(&current),
            Some(format!(
                "install location belongs to app {}, not {}",
                current.app_id,
                config.app_identity()
            )),
        ));
    }

    let operation = match (current.version_code, config.version_code) {
        (Some(current_code), Some(next_code)) if next_code > current_code => {
            InstallOperation::Upgrade
        }
        (Some(current_code), Some(next_code)) if next_code == current_code => {
            InstallOperation::Reinstall
        }
        (Some(_), Some(_)) => InstallOperation::Downgrade,
        _ if current.version.is_some() && current.version == config.version => {
            InstallOperation::Reinstall
        }
        _ => InstallOperation::Upgrade,
    };
    let allowed = operation != InstallOperation::Downgrade || config.upgrade.allow_downgrade;
    let reason = (!allowed).then(|| {
        format!(
            "downgrade from versionCode {} to {} is disabled",
            current.version_code.unwrap_or_default(),
            config.version_code.unwrap_or_default()
        )
    });
    Ok(InstallState::for_config(
        config,
        true,
        operation,
        allowed,
        Some(&current),
        reason,
    ))
}

pub fn write(stage: &Path, config: &Config) -> Result<()> {
    winutil::require_directory(stage, "staging directory")?;
    winutil::ensure_no_reparse_components(stage)?;

    let path = stage.join(RECEIPT_FILE);
    if let Some(attributes) = winutil::attributes_if_exists(&path)? {
        if winutil::is_directory(attributes) || winutil::is_reparse_point(attributes) {
            bail!(
                "install receipt path is not a safe regular file: {}",
                path.display()
            );
        }
        winutil::clear_readonly(&path)?;
    }

    let mut table = Table::new();
    table.insert("schema".into(), Value::Integer(RECEIPT_SCHEMA));
    table.insert(
        "protocol".into(),
        Value::Integer(crate::config::PROTOCOL_VERSION),
    );
    table.insert("appId".into(), Value::String(config.app_identity().into()));
    table.insert("name".into(), Value::String(config.name.clone()));
    if let Some(version) = &config.version {
        table.insert("version".into(), Value::String(version.clone()));
    }
    if let Some(version_code) = config.version_code {
        table.insert("versionCode".into(), Value::Integer(version_code));
    }

    let bytes = toml::to_string_pretty(&Value::Table(table))
        .context("failed to serialize install receipt")?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("failed to create install receipt {}", path.display()))?;
    file.write_all(bytes.as_bytes())
        .with_context(|| format!("failed to write install receipt {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync install receipt {}", path.display()))?;
    Ok(())
}

fn read_receipt(path: &Path) -> Result<Option<InstallReceipt>> {
    let Some(_) = winutil::attributes_if_exists(path)? else {
        return Ok(None);
    };
    winutil::require_regular_file(path, "install receipt")?;
    winutil::ensure_no_reparse_components(path)?;
    let file = File::open(path)
        .with_context(|| format!("failed to open install receipt {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect install receipt {}", path.display()))?;
    if metadata.len() > MAX_RECEIPT_BYTES {
        bail!("install receipt is larger than 64 KiB");
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read install receipt {}", path.display()))?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        bail!("install receipt is larger than 64 KiB");
    }
    let text = std::str::from_utf8(&bytes).context("install receipt is not valid UTF-8")?;
    let value: Value = toml::from_str(text).context("install receipt is not valid TOML")?;
    let table = value
        .as_table()
        .context("install receipt root must be a TOML table")?;
    if table.get("schema").and_then(Value::as_integer) != Some(RECEIPT_SCHEMA) {
        bail!("unsupported install receipt schema");
    }
    if table.get("protocol").and_then(Value::as_integer) != Some(crate::config::PROTOCOL_VERSION) {
        bail!("install receipt protocol does not match");
    }
    let app_id = table
        .get("appId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("install receipt appId is missing")?;
    let version = match table.get("version") {
        Some(Value::String(value)) if !value.is_empty() => {
            if value.chars().any(char::is_control) {
                bail!("install receipt version must not contain control characters");
            }
            Some(value.clone())
        }
        Some(Value::String(_)) | None => None,
        Some(_) => bail!("install receipt version must be a string"),
    };
    let version_code = match table.get("versionCode") {
        Some(Value::Integer(value)) if *value >= 0 => Some(*value),
        Some(Value::Integer(_)) => bail!("install receipt versionCode must not be negative"),
        Some(_) => bail!("install receipt versionCode must be an integer"),
        None => None,
    };
    Ok(Some(InstallReceipt {
        app_id: app_id.to_owned(),
        version,
        version_code,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Defaults, UpgradePolicy};

    fn config(app_id: &str, version: &str, version_code: i64, allow_downgrade: bool) -> Config {
        Config {
            protocol: 1,
            name: "Example".into(),
            app_id: Some(app_id.into()),
            version: Some(version.into()),
            version_code: Some(version_code),
            icon: None,
            background: None,
            defaults: Defaults {
                install_location: r"%LOCALAPPDATA%\Programs\Example".into(),
                create_start_menu_folder: true,
                create_desktop_shortcut: true,
            },
            upgrade: UpgradePolicy { allow_downgrade },
        }
    }

    #[test]
    fn detects_install_upgrade_reinstall_and_downgrade() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            inspect(root.path(), &config("com.example.app", "1.0.0", 100, false))
                .unwrap()
                .operation,
            InstallOperation::Install
        );

        write(root.path(), &config("com.example.app", "1.0.0", 100, false)).unwrap();
        let upgrade =
            inspect(root.path(), &config("com.example.app", "1.1.0", 110, false)).unwrap();
        assert_eq!(upgrade.operation, InstallOperation::Upgrade);
        assert!(upgrade.allowed);

        let reinstall =
            inspect(root.path(), &config("com.example.app", "1.0.0", 100, false)).unwrap();
        assert_eq!(reinstall.operation, InstallOperation::Reinstall);
        assert!(reinstall.allowed);

        let blocked = inspect(root.path(), &config("com.example.app", "0.9.0", 90, false)).unwrap();
        assert_eq!(blocked.operation, InstallOperation::Downgrade);
        assert!(!blocked.allowed);

        let allowed = inspect(root.path(), &config("com.example.app", "0.9.0", 90, true)).unwrap();
        assert_eq!(allowed.operation, InstallOperation::Downgrade);
        assert!(allowed.allowed);
    }

    #[test]
    fn blocks_an_installation_owned_by_another_app() {
        let root = tempfile::tempdir().unwrap();
        write(root.path(), &config("com.example.one", "1.0.0", 100, false)).unwrap();
        let state = inspect(root.path(), &config("com.example.two", "1.0.0", 100, false)).unwrap();
        assert!(!state.allowed);
        assert!(state.reason.unwrap().contains("belongs to app"));
    }

    #[test]
    fn pre_receipt_install_is_an_allowed_legacy_upgrade() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("user-data.txt"), b"keep").unwrap();
        let state = inspect(root.path(), &config("com.example.app", "1.0.0", 100, false)).unwrap();
        assert!(state.installed);
        assert!(state.allowed);
        assert_eq!(state.operation, InstallOperation::Upgrade);
    }
}
