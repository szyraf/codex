use std::fs;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::protocol::TurnDiffFileContent;
use codex_protocol::protocol::TurnDiffFileMode;
use codex_protocol::protocol::TurnDiffFileSnapshot;

pub(crate) fn restore_code_to_snapshots(
    cwd: &Path,
    snapshots: &[TurnDiffFileSnapshot],
) -> std::result::Result<(), String> {
    for snapshot in snapshots {
        apply_file_snapshot(cwd, snapshot)?;
    }
    Ok(())
}

pub(crate) fn apply_file_snapshot(
    cwd: &Path,
    snapshot: &TurnDiffFileSnapshot,
) -> std::result::Result<(), String> {
    let before_path = resolve_snapshot_path(cwd, &snapshot.before_path);
    let after_path = resolve_snapshot_path(cwd, &snapshot.after_path);

    restore_path_to_snapshot_content(&before_path, snapshot.before.as_ref())?;
    if before_path != after_path {
        remove_file_if_exists(&after_path)?;
    }
    Ok(())
}

fn resolve_snapshot_path(cwd: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn restore_path_to_snapshot_content(
    path: &Path,
    content: Option<&TurnDiffFileContent>,
) -> std::result::Result<(), String> {
    match content {
        Some(content) => write_snapshot_content(path, content),
        None => remove_file_if_exists(path),
    }
}

fn write_snapshot_content(
    path: &Path,
    content: &TurnDiffFileContent,
) -> std::result::Result<(), String> {
    match content.mode {
        TurnDiffFileMode::Regular | TurnDiffFileMode::Executable => {
            write_file(path, &content.bytes)?;
            set_snapshot_file_mode(path, &content.mode)
        }
        TurnDiffFileMode::Symlink => write_symlink(path, &content.bytes),
    }
}

fn write_file(path: &Path, content: &[u8]) -> std::result::Result<(), String> {
    create_parent_dir(path)?;
    fs::write(path, content).map_err(|err| {
        format!(
            "Could not write {} while restoring code: {err}",
            path.display()
        )
    })
}

fn create_parent_dir(path: &Path) -> std::result::Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            format!(
                "Could not create parent directory {} while restoring code: {err}",
                parent.display()
            )
        })?;
    }

    Ok(())
}

#[cfg(unix)]
fn set_snapshot_file_mode(path: &Path, mode: &TurnDiffFileMode) -> std::result::Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let permissions = match mode {
        TurnDiffFileMode::Regular => Some(0o644),
        TurnDiffFileMode::Executable => Some(0o755),
        TurnDiffFileMode::Symlink => None,
    };
    if let Some(mode) = permissions {
        let mut perms = fs::metadata(path)
            .map_err(|err| {
                format!(
                    "Could not inspect {} while restoring code: {err}",
                    path.display()
                )
            })?
            .permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).map_err(|err| {
            format!(
                "Could not set permissions on {} while restoring code: {err}",
                path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_snapshot_file_mode(
    _path: &Path,
    _mode: &TurnDiffFileMode,
) -> std::result::Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn write_symlink(path: &Path, target: &[u8]) -> std::result::Result<(), String> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    create_parent_dir(path)?;
    remove_file_if_exists(path)?;
    symlink(OsStr::from_bytes(target), path).map_err(|err| {
        format!(
            "Could not restore symlink {} while restoring code: {err}",
            path.display()
        )
    })
}

#[cfg(not(unix))]
fn write_symlink(path: &Path, target: &[u8]) -> std::result::Result<(), String> {
    write_file(path, target)
}

fn remove_file_if_exists(path: &Path) -> std::result::Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "Could not remove {} while restoring code: {err}",
            path.display()
        )),
    }
}
