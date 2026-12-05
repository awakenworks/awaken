#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

pub(super) fn private_stage_leaf(
    root: &Path,
    incarnation: &str,
) -> Result<String, pc::SandboxError> {
    let name = root
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no portable final component"))?;
    Ok(format!(".{name}.awaken-realization-stage-{incarnation}"))
}

pub(super) fn stage_path(root: &Path, record: &RootRecord) -> Result<PathBuf, pc::SandboxError> {
    let leaf = stage_leaf(record)?;
    let parent = root
        .parent()
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no provider-owned parent"))?;
    Ok(parent.join(leaf))
}

pub(super) fn validate_stage_leaf(record: &RootRecord) -> Result<(), pc::SandboxError> {
    stage_leaf(record).map(|_| ())
}

pub(super) fn stage_leaf(record: &RootRecord) -> Result<&Path, pc::SandboxError> {
    let leaf = Path::new(&record.private_stage_leaf);
    if leaf.components().count() == 1
        && matches!(leaf.components().next(), Some(Component::Normal(_)))
    {
        Ok(leaf)
    } else {
        Err(pc::SandboxError::invalid(
            "sandbox realization marker has an invalid private stage leaf",
        ))
    }
}

pub(super) fn root_leaf(root: &Path) -> Result<&Path, pc::SandboxError> {
    let leaf = root
        .file_name()
        .map(Path::new)
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no final component"))?;
    if leaf.components().count() == 1
        && matches!(leaf.components().next(), Some(Component::Normal(_)))
    {
        Ok(leaf)
    } else {
        Err(pc::SandboxError::invalid(
            "sandbox root has an invalid final component",
        ))
    }
}

pub(super) fn marker_leaf(root: &Path) -> Result<PathBuf, pc::SandboxError> {
    let name = root
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no portable final component"))?;
    Ok(PathBuf::from(format!(".{name}.awaken-realization.json")))
}

pub(crate) fn marker_path(root: &Path) -> Result<PathBuf, pc::SandboxError> {
    let parent = root
        .parent()
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no provider-owned parent"))?;
    Ok(parent.join(marker_leaf(root)?))
}

pub(super) fn lock_path(root: &Path) -> Result<PathBuf, pc::SandboxError> {
    let name = root
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no portable final component"))?;
    let parent = root
        .parent()
        .ok_or_else(|| pc::SandboxError::invalid("sandbox root has no provider-owned parent"))?;
    Ok(parent.join(format!(".{name}.awaken-realization.lock")))
}

pub(super) fn acquire(
    root: &Path,
) -> Result<awaken_fs_durability::ExclusiveFileLock, pc::SandboxError> {
    let lock = lock_path(root)?;
    let parent = lock
        .parent()
        .ok_or_else(|| pc::SandboxError::invalid("sandbox realization lock has no parent"))?;
    // The provider parent holds the marker and the root of every sandbox: a
    // parent created here is flushed into its own parent before either exists.
    awaken_fs_durability::create_directory_all(parent)
        .map_err(|error| pc::SandboxError::backend("acquire", error))?;
    awaken_fs_durability::try_lock_exclusive(&lock).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            pc::SandboxError::not_ready(format!(
                "sandbox realization `{}` is already being mutated",
                root.display()
            ))
        } else {
            pc::SandboxError::backend(
                "acquire sandbox realization lock",
                format!("`{}`: {error}", lock.display()),
            )
        }
    })
}

/// Read-only acquisition that refuses to create missing parent directories.
/// Returns `Ok(None)` when the marker or its parent does not exist on disk.
pub(super) fn try_acquire_existing(
    root: &Path,
) -> Result<Option<awaken_fs_durability::ExclusiveFileLock>, pc::SandboxError> {
    let marker = marker_path(root)?;
    let lock = lock_path(root)?;
    let Some(parent) = lock.parent() else {
        return Err(pc::SandboxError::invalid(
            "sandbox realization lock has no parent",
        ));
    };
    if !parent.is_dir() || !marker.is_file() {
        return Ok(None);
    }
    awaken_fs_durability::try_lock_exclusive(&lock)
        .map(Some)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::WouldBlock {
                pc::SandboxError::not_ready(format!(
                    "sandbox realization `{}` is already being mutated",
                    root.display()
                ))
            } else {
                pc::SandboxError::backend(
                    "acquire sandbox realization lock",
                    format!("`{}`: {error}", lock.display()),
                )
            }
        })
}
