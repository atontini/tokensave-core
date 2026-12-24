//! On-demand diagnostics for tracked files missing from the index.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use super::indexing::ScanDirPrune;
use super::tracked_files::list_git_tracked_files;
use super::TokenSave;
use crate::config::{is_force_included, path_exclusion, PathExclusion};
use crate::errors::Result;

/// Why an existing Git-tracked file has no row in the index.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TrackedFileSkipReason {
    UserExclude,
    DefaultExclude,
    SizeLimit,
    UnsupportedFormat,
    OutsideScanScope,
    IgnoredOrUnreachable,
    MissingIndexEntry,
}

impl TrackedFileSkipReason {
    /// A remediation hint a host can attach to the count for this reason.
    pub fn suggestion(self) -> &'static str {
        match self {
            Self::UserExclude => "Review the matching exclude pattern in the project configuration.",
            Self::DefaultExclude => "Review the default indexing exclusions for this path.",
            Self::SizeLimit => "Increase max_file_size if you want to index this file.",
            Self::UnsupportedFormat => {
                "Configure a language or enable an extractor. For literal search, add the extension to artifact_extensions."
            }
            Self::OutsideScanScope => {
                "Review include patterns for hidden paths and check nested checkout boundaries."
            }
            Self::IgnoredOrUnreachable => {
                "Review ignore rules, file access, and directory symlinks."
            }
            Self::MissingIndexEntry => {
                "Sync the index and check extraction diagnostics if the file is still missing."
            }
        }
    }
}

/// A tracked file omitted from the index, with the most relevant reason.
#[derive(Debug, Clone, Eq, PartialEq, serde::Serialize)]
pub struct TrackedFileSkip {
    /// Project-relative path with forward slashes.
    pub path: String,
    pub reason: TrackedFileSkipReason,
    /// Matching glob, file size and limit, or format, where available.
    pub detail: Option<String>,
}

/// Counts for all diagnosed files and optional details sorted by path.
#[derive(Debug, Default, Clone, Eq, PartialEq, serde::Serialize)]
pub struct TrackedFileSkipReport {
    pub counts: BTreeMap<TrackedFileSkipReason, usize>,
    /// Empty when the caller requests counts only.
    pub files: Vec<TrackedFileSkip>,
}

impl TokenSave {
    /// Explain why existing tracked files have no indexed file row.
    ///
    /// Hosts can use the same report after a full index or incremental sync
    /// and in status output for the current checkout. Reasons describe the
    /// current files and scan policy. A file that the scanner would now admit
    /// has a missing index entry, which can indicate pending work or a
    /// previous indexing failure.
    ///
    /// Pass `include_paths` only for detailed output. This read-only
    /// diagnostic is opt-in because it reads the Git index and may scan the
    /// working tree. Returns `None` if Git cannot enumerate tracked files
    /// or the selected index belongs to a different branch.
    pub async fn tracked_file_skip_report(
        &self,
        include_paths: bool,
    ) -> Result<Option<TrackedFileSkipReport>> {
        let index_branch = self.serving_branch.as_ref().or(self.active_branch.as_ref());
        if index_branch.is_some_and(|branch| {
            crate::branch::current_branch(&self.project_root).as_ref() != Some(branch)
        }) {
            return Ok(None);
        }
        let Some(mut tracked) = list_git_tracked_files(&self.project_root, &self.config) else {
            return Ok(None);
        };
        tracked.sort_unstable();
        tracked.dedup();
        let indexed = self.get_all_files().await?;
        let indexed: HashSet<_> = indexed.iter().map(|file| file.path.as_str()).collect();
        let mut report = TrackedFileSkipReport::default();
        let artifact_extensions = self.artifact_extensions();
        let manifest = self.manifest();
        let mut supported_formats = self.registry.supported_extensions();
        supported_formats.extend(artifact_extensions.iter().map(String::as_str));
        if let Some(manifest) = &manifest {
            supported_formats.extend(manifest.alias_extensions());
        }
        let prune = ScanDirPrune::new(self);
        let scanned = std::cell::OnceCell::<HashSet<String>>::new();

        for path in tracked {
            if indexed.contains(path.as_str()) {
                continue;
            }
            let absolute = self.project_root.join(&path);
            let Ok(metadata) = absolute.metadata() else {
                // A sparse checkout or local deletion can leave Git index
                // entries for paths absent from the working tree.
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let (reason, detail) = self.explain_tracked_file_skip(
                &path,
                &absolute,
                metadata.len(),
                &supported_formats,
                &prune,
                &scanned,
            );
            *report.counts.entry(reason).or_default() += 1;
            if include_paths {
                report.files.push(TrackedFileSkip {
                    path,
                    reason,
                    detail,
                });
            }
        }
        Ok(Some(report))
    }

    fn explain_tracked_file_skip(
        &self,
        path: &str,
        absolute: &Path,
        size: u64,
        supported_formats: &[&str],
        prune: &ScanDirPrune,
        scanned: &std::cell::OnceCell<HashSet<String>>,
    ) -> (TrackedFileSkipReason, Option<String>) {
        use TrackedFileSkipReason as Reason;

        if let Some(exclusion) = path_exclusion(path, &self.config, true) {
            return match exclusion {
                PathExclusion::Explicit(glob) => (Reason::UserExclude, Some(glob.to_owned())),
                PathExclusion::Default(glob) => (Reason::DefaultExclude, Some(glob.to_owned())),
            };
        }
        let limit = self.config.max_file_size;
        if size > limit {
            return (
                Reason::SizeLimit,
                Some(format!("{size} bytes exceeds {limit} bytes")),
            );
        }
        if !self.has_indexable_format(absolute, path, supported_formats) {
            let detail = absolute
                .extension()
                .map(|ext| format!("Extension .{}", ext.to_string_lossy()));
            return (Reason::UnsupportedFormat, detail);
        }
        let scanned = scanned.get_or_init(|| self.scan_files().into_iter().collect());
        if scanned.contains(path) {
            (Reason::MissingIndexEntry, None)
        } else if !prune.reaches_tracked_file(path) && !is_force_included(path, &self.config) {
            (Reason::OutsideScanScope, None)
        } else {
            (Reason::IgnoredOrUnreachable, None)
        }
    }
}
