// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Resolves local All-in-One data directory layout coordinates (v1 flat vs v2
// @formal reason: structured) fail-closed from layout.toml and config before store or secret access.
//! Single local directory layout authority for All-in-One installations
//! (ADR-0109).
//!
//! Layout v1 preserves the original flat `<data_dir>` file coordinates for full
//! backward compatibility with existing installations and test fixtures.
//! Layout v2 organizes local state into four orthogonal layers with six
//! write-contention-isolated SQLite domain databases (`state/control.db`,
//! `state/iam.sqlite`, `state/sessions.db`, `state/dispatch.db`,
//! `state/resources.db`, `state/captured_content.db`), `identity/`,
//! `sandboxes/`, `archives/checkpoints/`, and `runtime/`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub(crate) const LAYOUT_MANIFEST_FILE: &str = "layout.toml";

/// On-disk layout version for a local All-in-One `<data_dir>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LayoutVersion {
    /// Original flat `<data_dir>` layout (fourteen SQLite files at root).
    V1Flat,
    /// Four-layer, six-database consolidated layout (ADR-0109).
    V2Structured,
}

impl LayoutVersion {
    #[must_use]
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "v1" | "flat" => Some(Self::V1Flat),
            "2" | "v2" | "structured" => Some(Self::V2Structured),
            _ => None,
        }
    }

    #[must_use]
    pub(crate) const fn number(self) -> u32 {
        match self {
            Self::V1Flat => 1,
            Self::V2Structured => 2,
        }
    }

    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::V1Flat => "v1",
            Self::V2Structured => "v2",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutManifest {
    version: u32,
}

/// Complete resolved local file and directory coordinates for one `<data_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalDataLayout {
    root: PathBuf,
    version: LayoutVersion,
}

const V1_ANCHORS: &[&str] = &[
    "sessions.db",
    "dispatch.db",
    "catalog.db",
    "credential.db",
    "config.db",
    "admin.db",
    "data_subject.db",
    "environments.db",
    "iam.sqlite",
    "resources.db",
    "memory_fs.db",
    "files.db",
    "captured_content.db",
    "platform-workspace-id",
    "control-seal.key",
];

impl LocalDataLayout {
    /// Construct a layout directly for a known version.
    #[must_use]
    pub(crate) fn new(root: impl Into<PathBuf>, version: LayoutVersion) -> Self {
        Self {
            root: root.into(),
            version,
        }
    }

    /// Resolve the authoritative layout for `root` against an optional config
    /// preference (`data_layout = "v1" | "v2"`). Refuses mismatched layout
    /// versions fail-closed rather than silently stranding or overwriting state.
    pub(crate) fn resolve(root: &Path, configured: Option<LayoutVersion>) -> Result<Self, String> {
        let manifest_path = root.join(LAYOUT_MANIFEST_FILE);
        if manifest_path.is_file() {
            let raw = fs::read_to_string(&manifest_path)
                .map_err(|error| format!("read {}: {error}", manifest_path.display()))?;
            let manifest: LayoutManifest = toml::from_str(&raw)
                .map_err(|error| format!("parse {}: {error}", manifest_path.display()))?;
            let existing = match manifest.version {
                1 => LayoutVersion::V1Flat,
                2 => LayoutVersion::V2Structured,
                other => {
                    return Err(format!(
                        "unsupported {} version {other}; expected 1 or 2",
                        manifest_path.display()
                    ));
                }
            };
            if let Some(requested) = configured
                && requested != existing
            {
                return Err(format!(
                    "data_layout={} conflicts with existing {} layout ({}); run `awaken data migrate-layout --data-dir {}` or update config",
                    requested.as_str(),
                    manifest_path.display(),
                    existing.as_str(),
                    root.display()
                ));
            }
            return Ok(Self::new(root, existing));
        }

        let has_v1_state = V1_ANCHORS.iter().any(|name| root.join(name).exists());
        let has_v2_state = root.join("state").is_dir() || root.join("identity").is_dir();
        if has_v1_state && has_v2_state {
            return Err(format!(
                "ambiguous local data directory {}: both v1 flat files and v2 state/identity directories exist without {}",
                root.display(),
                LAYOUT_MANIFEST_FILE
            ));
        }
        if has_v1_state {
            if configured == Some(LayoutVersion::V2Structured) {
                return Err(format!(
                    "data_layout=v2 requested for existing v1 data directory {}; run `awaken data migrate-layout --data-dir {}` first",
                    root.display(),
                    root.display()
                ));
            }
            return Ok(Self::new(root, LayoutVersion::V1Flat));
        }
        if has_v2_state {
            if configured == Some(LayoutVersion::V1Flat) {
                return Err(format!(
                    "data_layout=v1 conflicts with existing v2 directories in {}",
                    root.display()
                ));
            }
            return Ok(Self::new(root, LayoutVersion::V2Structured));
        }

        Ok(Self::new(
            root,
            configured.unwrap_or(LayoutVersion::V2Structured),
        ))
    }

    #[must_use]
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub(crate) const fn version(&self) -> LayoutVersion {
        self.version
    }

    /// Create required directories and persist `layout.toml` for Layout v2.
    pub(crate) fn ensure_directories(&self) -> Result<(), String> {
        let dirs: Vec<PathBuf> = match self.version {
            LayoutVersion::V1Flat => vec![
                self.root.clone(),
                self.runtime_dir(),
                self.sandboxes_dir(),
                self.logs_dir(),
            ],
            LayoutVersion::V2Structured => vec![
                self.root.clone(),
                self.identity_dir(),
                self.state_dir(),
                self.skills_dir(),
                self.sandboxes_dir(),
                self.checkpoints_dir(),
                self.backups_dir(),
                self.runtime_dir(),
                self.auxiliary_dir(),
                self.logs_dir(),
            ],
        };
        for path in dirs {
            fs::create_dir_all(&path)
                .map_err(|error| format!("create data directory {}: {error}", path.display()))?;
        }
        if self.version == LayoutVersion::V2Structured {
            self.write_manifest()?;
        }
        Ok(())
    }

    pub(crate) fn write_manifest(&self) -> Result<(), String> {
        use std::io::Write as _;
        let manifest_path = self.root.join(LAYOUT_MANIFEST_FILE);
        let temp_path = self.root.join(format!(
            ".{LAYOUT_MANIFEST_FILE}.tmp.{}",
            std::process::id()
        ));
        let body = toml::to_string(&LayoutManifest {
            version: self.version.number(),
        })
        .map_err(|error| format!("encode {}: {error}", manifest_path.display()))?;
        let write_result = (|| -> std::io::Result<()> {
            let mut file = fs::File::create(&temp_path)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(format!("write {}: {error}", manifest_path.display()));
        }
        fs::rename(&temp_path, &manifest_path).map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            format!("commit {}: {error}", manifest_path.display())
        })
    }

    #[must_use]
    pub(crate) fn identity_dir(&self) -> PathBuf {
        match self.version {
            LayoutVersion::V1Flat => self.root.clone(),
            LayoutVersion::V2Structured => self.root.join("identity"),
        }
    }

    #[must_use]
    pub(crate) fn state_dir(&self) -> PathBuf {
        match self.version {
            LayoutVersion::V1Flat => self.root.clone(),
            LayoutVersion::V2Structured => self.root.join("state"),
        }
    }

    #[must_use]
    pub(crate) fn control_store_config(
        &self,
        catalog: Option<String>,
        credential: Option<String>,
        config: Option<String>,
        admin: Option<String>,
        data_subject: Option<String>,
        environment: Option<String>,
    ) -> awaken_control::ControlStoreConfig {
        match self.version {
            LayoutVersion::V1Flat => awaken_control::ControlStoreConfig::from_values(
                &self.root,
                catalog,
                credential,
                config,
                admin,
                data_subject,
                environment,
            ),
            LayoutVersion::V2Structured => {
                let shared = self.state_dir().join("control.db");
                awaken_control::ControlStoreConfig {
                    catalog: awaken_control::StoreBackend::resolve(catalog, shared.clone()),
                    credential: awaken_control::StoreBackend::resolve(credential, shared.clone()),
                    config: awaken_control::StoreBackend::resolve(config, shared.clone()),
                    admin: awaken_control::StoreBackend::resolve(admin, shared.clone()),
                    data_subject: awaken_control::StoreBackend::resolve(
                        data_subject,
                        shared.clone(),
                    ),
                    environment: awaken_control::StoreBackend::resolve(environment, shared),
                }
            }
        }
    }

    #[must_use]
    pub(crate) fn iam_dir(&self) -> PathBuf {
        self.state_dir()
    }

    #[must_use]
    pub(crate) fn iam_db(&self) -> PathBuf {
        self.iam_dir().join("iam.sqlite")
    }

    #[must_use]
    pub(crate) fn sessions_db(&self) -> PathBuf {
        self.state_dir().join("sessions.db")
    }

    #[must_use]
    pub(crate) fn dispatch_db(&self) -> PathBuf {
        self.state_dir().join("dispatch.db")
    }

    #[must_use]
    pub(crate) fn captured_content_db(&self) -> PathBuf {
        self.state_dir().join("captured_content.db")
    }

    #[must_use]
    pub(crate) fn environment_images_db(&self) -> PathBuf {
        match self.version {
            LayoutVersion::V1Flat => self.root.join("environment_images.db"),
            LayoutVersion::V2Structured => self.sessions_db(),
        }
    }

    #[must_use]
    pub(crate) fn resources_db(&self) -> PathBuf {
        self.state_dir().join("resources.db")
    }

    #[must_use]
    pub(crate) fn skills_dir(&self) -> PathBuf {
        self.state_dir().join("skills")
    }

    #[must_use]
    pub(crate) fn seal_key_file(&self) -> PathBuf {
        self.identity_dir().join("control-seal.key")
    }

    #[must_use]
    pub(crate) fn admin_token_file(&self) -> PathBuf {
        self.identity_dir().join(crate::ADMIN_TOKEN_FILE)
    }

    #[must_use]
    pub(crate) fn workspace_id_file(&self) -> PathBuf {
        self.identity_dir().join("platform-workspace-id")
    }

    #[must_use]
    pub(crate) fn sandboxes_dir(&self) -> PathBuf {
        self.root.join("sandboxes")
    }

    #[must_use]
    pub(crate) fn checkpoints_dir(&self) -> PathBuf {
        self.root.join("archives").join("checkpoints")
    }

    #[must_use]
    pub(crate) fn backups_dir(&self) -> PathBuf {
        self.root.join("archives").join("backups")
    }

    #[must_use]
    pub(crate) fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime")
    }

    #[must_use]
    pub(crate) fn auxiliary_dir(&self) -> PathBuf {
        self.runtime_dir().join("auxiliary")
    }

    #[must_use]
    pub(crate) fn logs_dir(&self) -> PathBuf {
        match self.version {
            LayoutVersion::V1Flat => self.root.join("logs"),
            LayoutVersion::V2Structured => self.runtime_dir().join("logs"),
        }
    }

    /// All distinct local SQLite database files owned by this layout.
    #[must_use]
    pub(crate) fn sqlite_database_files(&self) -> Vec<(&'static str, PathBuf)> {
        match self.version {
            LayoutVersion::V1Flat => vec![
                ("control/catalog.db", self.root.join("catalog.db")),
                ("control/credential.db", self.root.join("credential.db")),
                ("control/config.db", self.root.join("config.db")),
                ("control/admin.db", self.root.join("admin.db")),
                ("control/data_subject.db", self.root.join("data_subject.db")),
                ("control/environments.db", self.root.join("environments.db")),
                ("control/iam.sqlite", self.root.join("iam.sqlite")),
                ("coordinator/sessions.db", self.root.join("sessions.db")),
                ("coordinator/dispatch.db", self.root.join("dispatch.db")),
                (
                    "coordinator/captured_content.db",
                    self.root.join("captured_content.db"),
                ),
                (
                    "coordinator/environment_images.db",
                    self.root.join("environment_images.db"),
                ),
                ("resources/resources.db", self.root.join("resources.db")),
                ("resources/memory_fs.db", self.root.join("memory_fs.db")),
                ("resources/files.db", self.root.join("files.db")),
            ],
            LayoutVersion::V2Structured => vec![
                ("state/control.db", self.state_dir().join("control.db")),
                ("state/iam.sqlite", self.iam_db()),
                ("state/sessions.db", self.sessions_db()),
                ("state/dispatch.db", self.dispatch_db()),
                ("state/resources.db", self.resources_db()),
                ("state/captured_content.db", self.captured_content_db()),
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_resolution_defaults_empty_to_v2_and_preserves_existing_v1_fail_closed() {
        // C1 empty dir + omitted -> V2Structured; C2 empty dir + explicit V1 -> V1Flat;
        // C3 existing V1 + omitted -> V1Flat; C4 existing V1 + V2 requested -> fail closed;
        // C5 existing V2 manifest + V1 requested -> fail closed.
        let empty = tempfile::tempdir().unwrap();
        let v2 = LocalDataLayout::resolve(empty.path(), None).unwrap();
        assert_eq!(v2.version(), LayoutVersion::V2Structured);
        assert_eq!(
            LocalDataLayout::resolve(empty.path(), Some(LayoutVersion::V1Flat))
                .unwrap()
                .version(),
            LayoutVersion::V1Flat
        );
        v2.ensure_directories().unwrap();
        assert!(empty.path().join(LAYOUT_MANIFEST_FILE).is_file());
        assert_eq!(v2.sqlite_database_files().len(), 6);
        assert!(
            LocalDataLayout::resolve(empty.path(), Some(LayoutVersion::V1Flat))
                .unwrap_err()
                .contains("conflicts")
        );

        let v1_dir = tempfile::tempdir().unwrap();
        fs::write(v1_dir.path().join("sessions.db"), b"stub").unwrap();
        assert_eq!(
            LocalDataLayout::resolve(v1_dir.path(), None)
                .unwrap()
                .version(),
            LayoutVersion::V1Flat
        );
        assert!(
            LocalDataLayout::resolve(v1_dir.path(), Some(LayoutVersion::V2Structured))
                .unwrap_err()
                .contains("migrate-layout")
        );
    }
}
