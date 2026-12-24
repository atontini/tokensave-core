//! Which files Git tracks for a project, its checked-out submodules included.
//!
//! The parent scan enters a submodule with a `.git` pointer file, so the
//! tracked-file rules apply to its files as well. The Git index of the parent
//! holds one entry for the whole submodule (a gitlink); the files are in the
//! index of the submodule. `git ls-files --recurse-submodules` would read both,
//! but one damaged submodule makes it fail for the whole project, it also
//! lists nested checkouts that the scan does not enter, and Git before 2.11
//! does not have it. So each submodule is asked on its own.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

/// Mode of a submodule entry in the output of `git ls-files --stage`.
const GITLINK_MODE: &str = "160000";

/// Variables that select a repository. A Git hook sets them for its own
/// repository, so they must not reach a command for a submodule.
const REPOSITORY_VARIABLES: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
];

struct IndexEntry {
    path: String,
    is_gitlink: bool,
}

/// Every file Git tracks for the project, as forward-slashed paths relative to
/// `project_root`. Files of submodules take the place of the submodule's
/// entry, at any depth.
///
/// `None` when the project is not a git repository, git is unavailable, or the
/// command fails — every caller treats that as "cannot tell" and stays silent
/// rather than reporting an empty answer as a complete one. A submodule that
/// is not checked out, is a nested checkout that the scan does not enter, or
/// cannot be read keeps its own entry and does not affect the other files.
///
/// Note that these are *index* entries: a path here may not exist on disk
/// (sparse checkout, a staged deletion), so callers that care check.
pub(crate) fn list_git_tracked_files(project_root: &Path) -> Option<Vec<String>> {
    let entries = index_entries(project_root, None, false)?;
    let mut files = Vec::with_capacity(entries.len());
    let mut visited = HashSet::new();
    collect_files(project_root, "", entries, &mut visited, &mut files);
    Some(files)
}

/// Whether Git tracks the file `rel`, by the rules of
/// [`list_git_tracked_files`]. Asks only the indexes on the way to the file.
pub(super) fn is_git_tracked_file(project_root: &Path, rel: &str) -> bool {
    let mut checkout = project_root.to_path_buf();
    let mut in_submodule = false;
    // Start of the part of `rel` that is relative to `checkout`.
    let mut start = 0;
    for (end, _) in rel.match_indices('/') {
        let dir = project_root.join(&rel[..end]);
        if !is_submodule_checkout(&dir) {
            continue;
        }
        if !index_holds(&checkout, &rel[start..end], in_submodule, true) {
            return false;
        }
        checkout = dir;
        in_submodule = true;
        start = end + 1;
    }
    index_holds(&checkout, &rel[start..], in_submodule, false)
}

fn index_holds(checkout: &Path, path: &str, in_submodule: bool, gitlink: bool) -> bool {
    index_entries(checkout, Some(path), in_submodule).is_some_and(|entries| {
        entries
            .iter()
            .any(|entry| entry.path == path && entry.is_gitlink == gitlink)
    })
}

fn collect_files(
    checkout: &Path,
    prefix: &str,
    entries: Vec<IndexEntry>,
    visited: &mut HashSet<PathBuf>,
    files: &mut Vec<String>,
) {
    for entry in entries {
        let path = format!("{prefix}{}", entry.path);
        if entry.is_gitlink {
            let dir = checkout.join(&entry.path);
            if let Some(entries) = submodule_entries(&dir, visited) {
                collect_files(&dir, &format!("{path}/"), entries, visited, files);
                continue;
            }
        }
        files.push(path);
    }
}

/// The index of the submodule at `dir`, once per checkout: symbolic links
/// could otherwise lead back to one that contains `dir`.
fn submodule_entries(dir: &Path, visited: &mut HashSet<PathBuf>) -> Option<Vec<IndexEntry>> {
    if !is_submodule_checkout(dir) || !visited.insert(dir.canonicalize().ok()?) {
        return None;
    }
    index_entries(dir, None, true)
}

/// Whether `dir` is a checkout that the parent scan enters. Without this
/// check, Git would answer for the parent in a folder that is not checked out.
fn is_submodule_checkout(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir())
        && dir.join(".git").is_file()
        && !crate::config::is_nested_checkout_root(dir)
}

/// The entries of the Git index at `checkout`, or only those for `path`.
fn index_entries(
    checkout: &Path,
    path: Option<&str>,
    in_submodule: bool,
) -> Option<Vec<IndexEntry>> {
    let mut command = Command::new("git");
    command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .arg("-C")
        .arg(checkout)
        // -z: NUL-separated output, no C-quoting of non-ASCII paths.
        .args(["--literal-pathspecs", "ls-files", "--stage", "-z"]);
    if let Some(path) = path {
        command.args(["--", path]);
    }
    if in_submodule {
        for name in REPOSITORY_VARIABLES {
            command.env_remove(name);
        }
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter_map(parse_stage_entry)
            .collect(),
    )
}

/// Parses `<mode> <object> <stage>\t<path>`.
fn parse_stage_entry(entry: &str) -> Option<IndexEntry> {
    let (details, path) = entry.split_once('\t')?;
    Some(IndexEntry {
        path: path.to_string(),
        is_gitlink: details.split(' ').next() == Some(GITLINK_MODE),
    })
}
