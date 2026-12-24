//! Which Rust files can name each other, read from `Cargo.toml` files.
//!
//! A project can hold several crates. A name match alone would link a call in
//! one crate to a method in another that it does not depend on (#136).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use toml::{Table, Value};

use super::resolver::lang_from_path;
use crate::sync::content_hash;

const MANIFEST: &str = "Cargo.toml";

/// Changes when the rules below or the resolver's use of them change, so that
/// existing indexes resolve their references again.
const REVISION: &str = "1";

const NORMAL_DEPENDENCIES: &str = "dependencies";

/// Dependencies that only the package itself sees, not its dependents.
const PRIVATE_DEPENDENCIES: [&str; 2] = ["dev-dependencies", "build-dependencies"];

/// Top-level parts of a package that its library and other packages cannot use.
const PRIVATE_TARGETS: [&str; 4] = ["tests", "benches", "examples", "build.rs"];

/// The packages of a project and which of them can use which.
///
/// Dependencies are followed only through packages of the project. A package
/// reached through a crate outside the project counts as unreachable. A file
/// without a readable package manifest is never restricted. A `#[path]`
/// attribute that reaches across these borders is not taken into account.
#[derive(Debug, Default)]
pub(crate) struct RustCrates {
    files: HashMap<String, FilePackage>,
    /// For each package, itself and the packages that it can use.
    reachable: Vec<HashSet<usize>>,
    fingerprint: String,
}

#[derive(Debug, Clone, Copy)]
struct FilePackage {
    package: usize,
    is_private_target: bool,
}

#[derive(Debug)]
struct Package {
    dir: String,
    name: String,
    normal: BTreeSet<String>,
    private: BTreeSet<String>,
}

impl RustCrates {
    /// Reads the manifests above the Rust files among `paths`, which are
    /// relative to `project_root` and use forward slashes.
    pub(crate) fn load<'p>(project_root: &Path, paths: impl IntoIterator<Item = &'p str>) -> Self {
        let mut manifests = Manifests::new(project_root);
        let mut package_dirs: HashMap<String, Option<usize>> = HashMap::new();
        let mut packages: Vec<Package> = Vec::new();
        let mut files = HashMap::new();
        for path in paths {
            // Files outside the project have absolute paths.
            if lang_from_path(path) != "rust" || Path::new(path).is_absolute() {
                continue;
            }
            let Some(dir) = manifests.nearest(parent_dir(path)) else {
                continue;
            };
            let package = *package_dirs.entry(dir.clone()).or_insert_with(|| {
                let package = manifests.package(&dir)?;
                packages.push(package);
                Some(packages.len() - 1)
            });
            let Some(package) = package else {
                continue;
            };
            let in_package = path[dir.len()..].trim_start_matches('/');
            let target = in_package.split('/').next().unwrap_or_default();
            files.insert(
                path.to_string(),
                FilePackage {
                    package,
                    is_private_target: PRIVATE_TARGETS.contains(&target),
                },
            );
        }
        Self {
            files,
            reachable: reachable_packages(&packages),
            fingerprint: fingerprint(&packages),
        }
    }

    /// Whether code in the file `from` can use an item declared in `to`.
    pub(crate) fn can_reach(&self, from: &str, to: &str) -> bool {
        if from == to || self.reachable.is_empty() {
            return true;
        }
        let (Some(from), Some(to)) = (self.files.get(from), self.files.get(to)) else {
            return true;
        };
        if from.package == to.package {
            return !to.is_private_target || from.is_private_target;
        }
        !to.is_private_target && self.reachable[from.package].contains(&to.package)
    }

    /// Identifies the packages and their dependencies. Empty without packages.
    /// References have to be resolved again when it changes.
    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// The manifests of a project, each read at most once.
struct Manifests<'p> {
    project_root: &'p Path,
    /// `None` without a manifest, an empty table for an unreadable one.
    tables: HashMap<String, Option<Table>>,
}

impl<'p> Manifests<'p> {
    fn new(project_root: &'p Path) -> Self {
        Self {
            project_root,
            tables: HashMap::new(),
        }
    }

    fn table(&mut self, dir: &str) -> Option<&Table> {
        if !self.tables.contains_key(dir) {
            let path = self.project_root.join(dir).join(MANIFEST);
            let table = path.is_file().then(|| {
                std::fs::read_to_string(path)
                    .ok()
                    .and_then(|text| text.parse::<Table>().ok())
                    .unwrap_or_default()
            });
            self.tables.insert(dir.to_string(), table);
        }
        self.tables.get(dir)?.as_ref()
    }

    /// The closest directory with a manifest, from `dir` upwards.
    fn nearest(&mut self, dir: &str) -> Option<String> {
        ancestors(dir)
            .find(|dir| self.table(dir).is_some())
            .map(str::to_string)
    }

    fn package(&mut self, dir: &str) -> Option<Package> {
        let table = self.table(dir)?.clone();
        let name = table.get("package")?.get("name")?.as_str()?;
        let shared = self.workspace_dependencies(dir);
        let mut normal = BTreeSet::new();
        let mut private = BTreeSet::new();
        let targets = table.get("target").and_then(Value::as_table);
        let platforms = targets
            .into_iter()
            .flat_map(|targets| targets.values().filter_map(Value::as_table));
        for section in std::iter::once(&table).chain(platforms) {
            add_dependencies(section, NORMAL_DEPENDENCIES, &shared, &mut normal);
            for kind in PRIVATE_DEPENDENCIES {
                add_dependencies(section, kind, &shared, &mut private);
            }
        }
        Some(Package {
            dir: dir.to_string(),
            name: normalized(name),
            normal,
            private,
        })
    }

    /// `[workspace.dependencies]` of the workspace around `dir`.
    fn workspace_dependencies(&mut self, dir: &str) -> Table {
        ancestors(dir)
            .find_map(|dir| self.table(dir)?.get("workspace").cloned())
            .and_then(|workspace| workspace.get(NORMAL_DEPENDENCIES)?.as_table().cloned())
            .unwrap_or_default()
    }
}

/// Adds the package names, not the local aliases, of one dependency section.
fn add_dependencies(table: &Table, section: &str, shared: &Table, names: &mut BTreeSet<String>) {
    let Some(dependencies) = table.get(section).and_then(Value::as_table) else {
        return;
    };
    for (alias, dependency) in dependencies {
        let is_shared = dependency.get("workspace").and_then(Value::as_bool) == Some(true);
        let source = if is_shared {
            shared.get(alias)
        } else {
            Some(dependency)
        };
        let name = source
            .and_then(|source| source.get("package")?.as_str())
            .unwrap_or(alias);
        names.insert(normalized(name));
    }
}

fn reachable_packages(packages: &[Package]) -> Vec<HashSet<usize>> {
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, package) in packages.iter().enumerate() {
        by_name.entry(&package.name).or_default().push(index);
    }
    packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let mut reachable = HashSet::from([index]);
            let mut pending: Vec<&String> = package.normal.iter().chain(&package.private).collect();
            while let Some(name) = pending.pop() {
                for &found in by_name.get(name.as_str()).into_iter().flatten() {
                    if reachable.insert(found) {
                        pending.extend(&packages[found].normal);
                    }
                }
            }
            reachable
        })
        .collect()
}

fn fingerprint(packages: &[Package]) -> String {
    if packages.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = packages
        .iter()
        .map(|package| {
            format!(
                "{}|{}|{:?}|{:?}",
                package.dir, package.name, package.normal, package.private
            )
        })
        .collect();
    lines.sort_unstable();
    format!("{REVISION}:{}", content_hash(&lines.join("\n")))
}

/// Cargo treats `-` and `_` in package names as the same character.
fn normalized(name: &str) -> String {
    name.replace('-', "_")
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `dir` and the directories above it, up to the project root (`""`).
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |dir| (!dir.is_empty()).then(|| parent_dir(dir)))
}
