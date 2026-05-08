use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use sha1::digest::Output;

use codex_apply_patch::AppliedPatchChange;
use codex_apply_patch::AppliedPatchDelta;
use codex_apply_patch::AppliedPatchFileChange;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::TurnDiffFileContent;
use codex_protocol::protocol::TurnDiffFileMode;
use codex_protocol::protocol::TurnDiffFileSnapshot;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const DEV_NULL: &str = "/dev/null";
const REGULAR_FILE_MODE: &str = "100644";
const MAX_WORKSPACE_SNAPSHOT_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_WORKSPACE_SNAPSHOT_FILES: usize = 10_000;
const IGNORED_WORKSPACE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".next",
    ".cache",
];

/// Tracks the net text diff for the current turn from committed apply_patch
/// mutations, without rereading the workspace filesystem.
pub struct TurnDiffTracker {
    valid: bool,
    display_root: Option<PathBuf>,
    baseline_by_path: HashMap<PathBuf, String>,
    current_by_path: HashMap<PathBuf, String>,
    origin_by_current_path: HashMap<PathBuf, PathBuf>,
    workspace_root: Option<PathBuf>,
    workspace_baseline_by_path: HashMap<PathBuf, TurnDiffFileContent>,
}

impl Default for TurnDiffTracker {
    fn default() -> Self {
        Self {
            valid: true,
            display_root: None,
            baseline_by_path: HashMap::new(),
            current_by_path: HashMap::new(),
            origin_by_current_path: HashMap::new(),
            workspace_root: None,
            workspace_baseline_by_path: HashMap::new(),
        }
    }
}

impl TurnDiffTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_display_root(display_root: PathBuf) -> Self {
        let mut tracker = Self::new();
        tracker.display_root = Some(display_root);
        tracker
    }

    /// Capture the workspace state before a shell command runs.
    ///
    /// `apply_patch` reports exact per-file deltas, but shell commands can also mutate files.
    /// The baseline is recorded lazily so normal text-only turns do not scan the workspace.
    pub fn track_workspace_baseline(&mut self, root: &Path) {
        if self.workspace_root.is_some() {
            return;
        }

        self.workspace_root = Some(root.to_path_buf());
        self.workspace_baseline_by_path = snapshot_workspace(root);
    }

    pub fn track_delta(&mut self, delta: &AppliedPatchDelta) {
        if !delta.is_exact() {
            self.invalidate();
            return;
        }

        for change in delta.changes() {
            self.apply_change(change);
        }
    }

    pub fn invalidate(&mut self) {
        self.valid = false;
    }

    pub fn get_unified_diff(&self) -> Option<String> {
        if !self.valid {
            return None;
        }

        let rename_pairs = self.rename_pairs();
        let paired_destinations = rename_pairs.values().cloned().collect::<HashSet<_>>();
        let mut handled = HashSet::new();
        let mut paths = self
            .baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .cloned()
            .collect::<Vec<_>>();
        paths.sort_by_key(|path| self.display_path(path));
        paths.dedup();

        let mut aggregated = String::new();
        for path in paths {
            if !handled.insert(path.clone()) {
                continue;
            }

            if paired_destinations.contains(&path) {
                continue;
            }

            let diff = if let Some(dest) = rename_pairs.get(&path) {
                handled.insert(dest.clone());
                self.render_rename_diff(&path, dest)
            } else {
                self.render_path_diff(&path)
            };

            if let Some(diff) = diff {
                aggregated.push_str(&diff);
                if !aggregated.ends_with('\n') {
                    aggregated.push('\n');
                }
            }
        }

        (!aggregated.is_empty()).then_some(aggregated)
    }

    pub fn get_turn_diff_event(&self) -> Option<TurnDiffEvent> {
        if !self.valid {
            return None;
        }

        let unified_diff = self.get_unified_diff().unwrap_or_default();
        let file_snapshots = self.get_file_snapshots();

        (!unified_diff.trim().is_empty() || !file_snapshots.is_empty()).then_some(TurnDiffEvent {
            unified_diff,
            file_snapshots,
        })
    }

    fn apply_change(&mut self, change: &AppliedPatchChange) {
        let source_path = change.path.as_path();
        match &change.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => self.apply_add(source_path, content, overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => self.apply_delete(source_path, content),
            AppliedPatchFileChange::Update {
                move_path,
                old_content,
                overwritten_move_content,
                new_content,
            } => self.apply_update(
                source_path,
                move_path.as_deref(),
                old_content,
                overwritten_move_content.as_deref(),
                new_content,
            ),
        }
    }

    fn apply_add(&mut self, path: &Path, content: &str, overwritten_content: Option<&str>) {
        self.origin_by_current_path.remove(path);
        if !self.current_by_path.contains_key(path)
            && !self.baseline_by_path.contains_key(path)
            && let Some(overwritten_content) = overwritten_content
        {
            self.baseline_by_path
                .insert(path.to_path_buf(), overwritten_content.to_string());
        }
        self.current_by_path
            .insert(path.to_path_buf(), content.to_string());
    }

    fn apply_delete(&mut self, path: &Path, content: &str) {
        if self.current_by_path.remove(path).is_none() && !self.baseline_by_path.contains_key(path)
        {
            self.baseline_by_path
                .insert(path.to_path_buf(), content.to_string());
        }
        self.origin_by_current_path.remove(path);
    }

    fn apply_update(
        &mut self,
        source_path: &Path,
        move_path: Option<&Path>,
        old_content: &str,
        overwritten_move_content: Option<&str>,
        new_content: &str,
    ) {
        if !self.current_by_path.contains_key(source_path)
            && !self.baseline_by_path.contains_key(source_path)
        {
            self.baseline_by_path
                .insert(source_path.to_path_buf(), old_content.to_string());
        }

        match move_path {
            Some(dest_path) => {
                if !self.current_by_path.contains_key(dest_path)
                    && !self.baseline_by_path.contains_key(dest_path)
                    && let Some(overwritten_move_content) = overwritten_move_content
                {
                    self.baseline_by_path.insert(
                        dest_path.to_path_buf(),
                        overwritten_move_content.to_string(),
                    );
                }
                let origin = self
                    .origin_by_current_path
                    .remove(source_path)
                    .unwrap_or_else(|| source_path.to_path_buf());
                self.current_by_path.remove(source_path);
                self.current_by_path
                    .insert(dest_path.to_path_buf(), new_content.to_string());
                self.origin_by_current_path.remove(dest_path);
                if dest_path != origin.as_path() {
                    self.origin_by_current_path
                        .insert(dest_path.to_path_buf(), origin);
                }
            }
            None => {
                self.current_by_path
                    .insert(source_path.to_path_buf(), new_content.to_string());
            }
        }
    }

    fn rename_pairs(&self) -> HashMap<PathBuf, PathBuf> {
        self.origin_by_current_path
            .iter()
            .filter_map(|(dest_path, origin_path)| {
                if dest_path == origin_path
                    || self.current_by_path.contains_key(origin_path)
                    || !self.current_by_path.contains_key(dest_path)
                    || !self.baseline_by_path.contains_key(origin_path)
                    || self.baseline_by_path.contains_key(dest_path)
                {
                    return None;
                }

                Some((origin_path.clone(), dest_path.clone()))
            })
            .collect()
    }

    fn get_file_snapshots(&self) -> Vec<TurnDiffFileSnapshot> {
        let rename_pairs = self.rename_pairs();
        let paired_destinations = rename_pairs.values().cloned().collect::<HashSet<_>>();
        let mut handled = HashSet::new();
        let mut paths = self
            .baseline_by_path
            .keys()
            .chain(self.current_by_path.keys())
            .cloned()
            .collect::<Vec<_>>();
        paths.sort_by_key(|path| self.display_path(path));
        paths.dedup();

        let mut snapshots = Vec::new();
        for path in paths {
            if !handled.insert(path.clone()) || paired_destinations.contains(&path) {
                continue;
            }

            let snapshot = if let Some(dest) = rename_pairs.get(&path) {
                handled.insert(dest.clone());
                self.file_snapshot(
                    &path,
                    self.baseline_by_path.get(&path).map(String::as_str),
                    dest,
                    self.current_by_path.get(dest).map(String::as_str),
                )
            } else {
                self.file_snapshot(
                    &path,
                    self.baseline_by_path.get(&path).map(String::as_str),
                    &path,
                    self.current_by_path.get(&path).map(String::as_str),
                )
            };

            if let Some(snapshot) = snapshot {
                snapshots.push(snapshot);
            }
        }

        let mut covered_paths = snapshots
            .iter()
            .flat_map(|snapshot| [&snapshot.before_path, &snapshot.after_path])
            .cloned()
            .collect::<HashSet<_>>();

        for snapshot in self.get_workspace_file_snapshots() {
            if covered_paths.contains(&snapshot.before_path)
                || covered_paths.contains(&snapshot.after_path)
            {
                continue;
            }
            covered_paths.insert(snapshot.before_path.clone());
            covered_paths.insert(snapshot.after_path.clone());
            snapshots.push(snapshot);
        }

        snapshots
    }

    fn get_workspace_file_snapshots(&self) -> Vec<TurnDiffFileSnapshot> {
        let Some(root) = &self.workspace_root else {
            return Vec::new();
        };
        let current = snapshot_workspace(root);
        let mut paths = self
            .workspace_baseline_by_path
            .keys()
            .chain(current.keys())
            .cloned()
            .collect::<Vec<_>>();
        paths.sort_by_key(|path| self.display_path(path));
        paths.dedup();

        let mut changed = Vec::new();
        let mut changed_paths = HashSet::new();
        for path in paths {
            let before = self.workspace_baseline_by_path.get(&path).cloned();
            let after = current.get(&path).cloned();
            if before == after {
                continue;
            }
            changed_paths.insert(path.clone());
            changed.push(TurnDiffFileSnapshot {
                before_path: path.clone(),
                after_path: path,
                before,
                after,
            });
        }

        if changed.is_empty() {
            return Vec::new();
        }

        let mut checkpoint_paths = self
            .workspace_baseline_by_path
            .keys()
            .filter(|path| !changed_paths.contains(*path))
            .cloned()
            .collect::<Vec<_>>();
        checkpoint_paths.sort_by_key(|path| self.display_path(path));

        for path in checkpoint_paths {
            let Some(content) = self.workspace_baseline_by_path.get(&path).cloned() else {
                continue;
            };
            changed.push(TurnDiffFileSnapshot {
                before_path: path.clone(),
                after_path: path,
                before: Some(content.clone()),
                after: Some(content),
            });
        }

        changed
    }

    fn file_snapshot(
        &self,
        before_path: &Path,
        before_content: Option<&str>,
        after_path: &Path,
        after_content: Option<&str>,
    ) -> Option<TurnDiffFileSnapshot> {
        let before = before_content.map(snapshot_content_from_text);
        let after = current_snapshot_content(after_path, after_content);

        if before_path == after_path && before == after {
            return None;
        }

        Some(TurnDiffFileSnapshot {
            before_path: before_path.to_path_buf(),
            after_path: after_path.to_path_buf(),
            before,
            after,
        })
    }

    fn render_path_diff(&self, path: &Path) -> Option<String> {
        self.render_diff(
            path,
            self.baseline_by_path.get(path).map(String::as_str),
            path,
            self.current_by_path.get(path).map(String::as_str),
        )
    }

    fn render_rename_diff(&self, source_path: &Path, dest_path: &Path) -> Option<String> {
        self.render_diff(
            source_path,
            self.baseline_by_path.get(source_path).map(String::as_str),
            dest_path,
            self.current_by_path.get(dest_path).map(String::as_str),
        )
    }

    fn render_diff(
        &self,
        left_path: &Path,
        left_content: Option<&str>,
        right_path: &Path,
        right_content: Option<&str>,
    ) -> Option<String> {
        if left_content == right_content {
            return None;
        }

        let left_display = self.display_path(left_path);
        let right_display = self.display_path(right_path);
        let left_oid = left_content.map_or_else(
            || ZERO_OID.to_string(),
            |content| git_blob_oid(content.as_bytes()),
        );
        let right_oid = right_content.map_or_else(
            || ZERO_OID.to_string(),
            |content| git_blob_oid(content.as_bytes()),
        );

        let mut diff = format!("diff --git a/{left_display} b/{right_display}\n");
        match (left_content, right_content) {
            (None, Some(_)) => diff.push_str(&format!("new file mode {REGULAR_FILE_MODE}\n")),
            (Some(_), None) => diff.push_str(&format!("deleted file mode {REGULAR_FILE_MODE}\n")),
            (Some(_), Some(_)) => {}
            (None, None) => return None,
        }

        diff.push_str(&format!("index {left_oid}..{right_oid}\n"));

        let old_header = if left_content.is_some() {
            format!("a/{left_display}")
        } else {
            DEV_NULL.to_string()
        };
        let new_header = if right_content.is_some() {
            format!("b/{right_display}")
        } else {
            DEV_NULL.to_string()
        };

        let unified =
            similar::TextDiff::from_lines(left_content.unwrap_or(""), right_content.unwrap_or(""))
                .unified_diff()
                .context_radius(3)
                .header(&old_header, &new_header)
                .to_string();
        diff.push_str(&unified);
        Some(diff)
    }

    fn display_path(&self, path: &Path) -> String {
        let display = self
            .display_root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path);
        display.display().to_string().replace('\\', "/")
    }
}

fn git_blob_oid(data: &[u8]) -> String {
    format!("{:x}", git_blob_sha1_hex_bytes(data))
}

fn snapshot_content_from_text(content: &str) -> TurnDiffFileContent {
    TurnDiffFileContent {
        bytes: content.as_bytes().to_vec(),
        mode: TurnDiffFileMode::Regular,
    }
}

fn current_snapshot_content(path: &Path, fallback: Option<&str>) -> Option<TurnDiffFileContent> {
    match fs::read(path) {
        Ok(bytes) => Some(TurnDiffFileContent {
            bytes,
            mode: TurnDiffFileMode::Regular,
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => fallback.map(snapshot_content_from_text),
    }
}

fn snapshot_workspace(root: &Path) -> HashMap<PathBuf, TurnDiffFileContent> {
    let mut snapshots = HashMap::new();
    let mut files_seen = 0;
    snapshot_workspace_dir(root, &mut snapshots, &mut files_seen);
    snapshots
}

fn snapshot_workspace_dir(
    dir: &Path,
    snapshots: &mut HashMap<PathBuf, TurnDiffFileContent>,
    files_seen: &mut usize,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = metadata.file_type();

        if file_type.is_dir() {
            if should_skip_workspace_dir(&path) {
                continue;
            }
            snapshot_workspace_dir(&path, snapshots, files_seen);
            continue;
        }

        if *files_seen >= MAX_WORKSPACE_SNAPSHOT_FILES {
            return;
        }

        let Some(content) = snapshot_workspace_content(&path, &metadata) else {
            continue;
        };
        *files_seen += 1;
        snapshots.insert(path, content);
    }
}

fn should_skip_workspace_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| IGNORED_WORKSPACE_DIRS.contains(&name))
}

fn snapshot_workspace_content(path: &Path, metadata: &fs::Metadata) -> Option<TurnDiffFileContent> {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        let target = fs::read_link(path).ok()?;
        return Some(TurnDiffFileContent {
            bytes: path_bytes(target.as_path()),
            mode: TurnDiffFileMode::Symlink,
        });
    }

    if !file_type.is_file() || metadata.len() > MAX_WORKSPACE_SNAPSHOT_FILE_BYTES {
        return None;
    }

    Some(TurnDiffFileContent {
        bytes: fs::read(path).ok()?,
        mode: workspace_file_mode(metadata),
    })
}

#[cfg(unix)]
fn workspace_file_mode(metadata: &fs::Metadata) -> TurnDiffFileMode {
    use std::os::unix::fs::PermissionsExt;

    if metadata.permissions().mode() & 0o111 != 0 {
        TurnDiffFileMode::Executable
    } else {
        TurnDiffFileMode::Regular
    }
}

#[cfg(not(unix))]
fn workspace_file_mode(_metadata: &fs::Metadata) -> TurnDiffFileMode {
    TurnDiffFileMode::Regular
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

/// Compute the Git SHA-1 blob object ID for the given content (bytes).
fn git_blob_sha1_hex_bytes(data: &[u8]) -> Output<sha1::Sha1> {
    let header = format!("blob {}\0", data.len());
    use sha1::Digest;
    let mut hasher = sha1::Sha1::new();
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finalize()
}

#[cfg(test)]
#[path = "turn_diff_tracker_tests.rs"]
mod tests;
