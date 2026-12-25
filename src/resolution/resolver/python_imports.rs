//! Resolves Python references through the import that binds their first name.
//!
//! The extractor records the imported module and the path of the declaration
//! in it (see [`ImportEvidence`]). This finds the module's file as Python
//! would and follows the imports of that file to the declaration. A module
//! outside the project has none, whatever the project declares by that name.

use std::collections::{HashMap, HashSet};

use super::{lang_from_path, AmbiguousCall, Node, NodeKind, ReferenceResolver};
use super::{EdgeKind, ResolvedBy, ResolvedRef, UnresolvedRef};
use crate::extraction::python_imports::{ImportEvidence, ImportStatement};
use crate::resolution::constants::{PYTHON_SOURCE_DIRS, PYTHON_STANDARD_MODULES};

/// Confidence of a declaration found through its import.
const IMPORT_CONFIDENCE: f64 = 0.95;

const PACKAGE_FILE: &str = "__init__.py";

/// Python files by the module path they provide: `src/pkg/base` for
/// `src/pkg/base.py`, `src/pkg` for `src/pkg/__init__.py`.
#[derive(Default)]
pub(super) struct PythonModules<'a> {
    files: HashMap<&'a str, &'a str>,
    /// Module paths by their last segment.
    by_name: HashMap<&'a str, Vec<&'a str>>,
    packages: HashSet<&'a str>,
    /// `Use` nodes by file.
    imports: HashMap<&'a str, Vec<&'a Node>>,
}

/// The module path that `file` provides and whether it is a package.
pub(in crate::resolution) fn module_path(file: &str) -> Option<(&str, bool)> {
    if let Some(directory) = file.strip_suffix(PACKAGE_FILE) {
        if directory.is_empty() || directory.ends_with('/') {
            return Some((directory.trim_end_matches('/'), true));
        }
    }
    file.strip_suffix(".py").map(|path| (path, false))
}

/// The import statement of a `Use` node, if it was loaded. Resolution loads
/// the ones that bind another name than the last segment of the node's name.
/// The same test applies to nodes that come straight from extraction, so that
/// a sync resolves like a full index.
pub(in crate::resolution) fn renaming_statement(node: &Node) -> Option<ImportStatement<'_>> {
    let statement = node.signature.as_deref()?;
    (statement.starts_with("import ") || statement.contains(" as "))
        .then(|| ImportStatement::parse(statement))
        .flatten()
}

impl<'a> PythonModules<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if !matches!(node.kind, NodeKind::File | NodeKind::Use)
            || lang_from_path(&node.file_path) != "python"
        {
            return;
        }
        let file = node.file_path.as_str();
        if node.kind == NodeKind::Use {
            self.imports.entry(file).or_default().push(node);
            return;
        }
        let Some((path, is_package)) = module_path(file) else {
            return;
        };
        if is_package {
            self.packages.insert(path);
        }
        let is_known = self.files.contains_key(path);
        // Python prefers the package `a/` to the module `a.py`.
        if is_package || !is_known {
            self.files.insert(path, file);
        }
        if !is_known {
            let name = path.rsplit('/').next().unwrap_or(path);
            self.by_name.entry(name).or_default().push(path);
        }
    }

    /// The directory below which `importer` finds the module `path`.
    fn find_root(&self, path: &str, importer: &str) -> Root<'a> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let top = path.split('/').next().unwrap_or(path);
        let is_standard = PYTHON_STANDARD_MODULES.contains(&top);
        let directory = parent(importer);
        let mut nearest: Option<&'a str> = None;
        let mut sources: Vec<&'a str> = Vec::new();
        let mut is_unclear = false;
        for module in self.by_name.get(name).into_iter().flatten() {
            let root = match module.strip_suffix(path) {
                Some("") => "",
                Some(prefix) if prefix.ends_with('/') => prefix.trim_end_matches('/'),
                _ => continue,
            };
            // Inside a package, only its full name reaches the module.
            if !root.is_empty() && self.packages.contains(root) {
                continue;
            }
            let is_around = root.is_empty()
                || directory
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            if is_standard && root != directory {
                // Only a script's own directory comes before the standard library.
                is_unclear |= is_around;
            } else if is_around {
                if nearest.is_none_or(|nearest| root.len() > nearest.len()) {
                    nearest = Some(root);
                }
            } else if PYTHON_SOURCE_DIRS.contains(&root.rsplit('/').next().unwrap_or(root)) {
                sources.push(root);
            } else {
                is_unclear = true;
            }
        }
        match (nearest, sources.as_slice()) {
            (Some(root), _) => Root::At(root),
            (None, [root]) => Root::At(root),
            (None, []) if !is_unclear => Root::Missing,
            _ => Root::Unclear,
        }
    }
}

/// Where the project has an absolute module.
enum Root<'a> {
    At(&'a str),
    Missing,
    /// A file has the right name, but nothing shows that the importer sees it.
    Unclear,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

fn join(directory: &str, path: &str) -> String {
    match (directory, path) {
        ("", path) => path.to_string(),
        (directory, "") => directory.to_string(),
        (directory, path) => format!("{directory}/{path}"),
    }
}

/// The module path that the relative import `module` names in `importer`.
fn relative_module(importer: &str, module: &str) -> Option<String> {
    let name = module.trim_start_matches('.');
    let mut directory = Some(parent(importer));
    for _ in 1..module.len() - name.len() {
        directory = directory
            .filter(|directory| !directory.is_empty())
            .map(parent);
    }
    Some(join(directory?, &name.replace('.', "/")))
}

/// The declarations that a reference through an import can mean.
struct Search<'r, 'a> {
    resolver: &'r ReferenceResolver<'a>,
    found: Vec<&'a Node>,
    /// The import leads to the project, but not to a declaration.
    is_uncertain: bool,
    /// Names already looked up, against packages that import each other.
    visited: HashSet<(&'a str, String)>,
}

impl<'a> Search<'_, 'a> {
    /// Looks up the dotted `path` in `module`, imported by `importer`.
    fn follow(&mut self, importer: &str, module: &str, path: &[&str]) {
        if let Some(module) = self.locate(importer, module, path) {
            self.enter(&module, path);
        }
    }

    fn locate(&mut self, importer: &str, module: &str, path: &[&str]) -> Option<String> {
        if module.starts_with('.') {
            return relative_module(importer, module);
        }
        let module = module.replace('.', "/");
        // A directory without `__init__.py` is known by the modules in it.
        let mut known = module.clone();
        for name in std::iter::once(None).chain(path.iter().map(Some)) {
            if let Some(name) = name {
                known = join(&known, name);
            }
            match self.resolver.python.find_root(&known, importer) {
                Root::At(root) => return Some(join(root, &module)),
                Root::Unclear => {
                    self.is_uncertain = true;
                    return None;
                }
                Root::Missing => {}
            }
        }
        None
    }

    fn enter(&mut self, module: &str, path: &[&str]) {
        let Some((name, rest)) = path.split_first() else {
            return;
        };
        let file = self.resolver.python.files.get(module).copied();
        if file.is_some_and(|file| self.is_bound(file, name, rest)) {
            return;
        }
        if file.is_none() || self.resolver.python.packages.contains(module) {
            self.enter(&join(module, name), rest);
        }
    }

    /// Follows `name` in `file` and returns whether the file binds it.
    fn is_bound(&mut self, file: &'a str, name: &str, rest: &[&str]) -> bool {
        if !self.visited.insert((file, name.to_string())) {
            return false;
        }
        let declaration = self.last_declared(name, |node| {
            node.file_path == file && self.is_top_level(node)
        });
        if let Some(node) = declaration {
            self.descend(node, rest);
        }
        let mut is_bound = declaration.is_some();
        let mut stars = Vec::new();
        for node in self.resolver.python.imports.get(file).into_iter().flatten() {
            if !self.is_top_level(node) {
                continue;
            }
            for binding in bindings(node, name) {
                match binding {
                    ImportBinding::Star(module) => stars.push(module),
                    ImportBinding::Name { module, path } => {
                        is_bound = true;
                        let path: Vec<&str> =
                            path.into_iter().chain(rest.iter().copied()).collect();
                        self.follow(file, module, &path);
                    }
                }
            }
        }
        if is_bound || name.starts_with('_') {
            return is_bound;
        }
        for module in stars {
            let Some(module) = self.locate(file, module, &[]) else {
                continue;
            };
            if let Some(file) = self.resolver.python.files.get(module.as_str()).copied() {
                is_bound |= self.is_bound(file, name, rest);
            }
        }
        is_bound
    }

    /// Follows `rest` below a declaration: the members of a class.
    fn descend(&mut self, node: &'a Node, rest: &[&str]) {
        let Some((name, rest)) = rest.split_first() else {
            self.found.push(node);
            return;
        };
        let member = self.last_declared(name, |member| {
            node.kind == NodeKind::Class && member.parent_id.as_deref() == Some(node.id.as_str())
        });
        match member {
            Some(member) => self.descend(member, rest),
            // A member of a base class, or of a value.
            None => self.is_uncertain = true,
        }
    }

    /// The last of several declarations replaces the ones before it.
    fn last_declared(&self, name: &str, is_wanted: impl Fn(&Node) -> bool) -> Option<&'a Node> {
        self.resolver
            .name_cache
            .get(name)?
            .iter()
            .copied()
            .filter(|node| node.kind != NodeKind::Decorator && is_wanted(node))
            .max_by_key(|node| (node.start_line, node.start_column))
    }

    fn is_top_level(&self, node: &Node) -> bool {
        node.parent_id
            .as_deref()
            .and_then(|id| self.resolver.node_id_cache.get(id))
            .is_none_or(|parent| parent.kind == NodeKind::File)
    }
}

enum ImportBinding<'n> {
    Star(&'n str),
    Name {
        module: &'n str,
        /// The imported name, unless the module itself is bound.
        path: Option<&'n str>,
    },
}

/// What the import behind a `Use` node binds to `name`.
fn bindings<'n>(node: &'n Node, name: &str) -> Vec<ImportBinding<'n>> {
    let Some(statement) = renaming_statement(node) else {
        // `from module import name`
        let split = node.name.rfind('.');
        let (module, imported) = match split {
            Some(dot) => (&node.name[..dot], &node.name[dot + 1..]),
            None => return Vec::new(),
        };
        // The dots of `.name` are the module.
        let module = if module.is_empty() || module.ends_with('.') {
            &node.name[..=module.len()]
        } else {
            module
        };
        return match imported {
            "*" => vec![ImportBinding::Star(module)],
            _ if imported == name => vec![ImportBinding::Name {
                module,
                path: Some(imported),
            }],
            _ => Vec::new(),
        };
    };
    let mut out = Vec::new();
    for imported in statement.names {
        // Each name of the statement has its own node.
        let is_own = node
            .name
            .strip_suffix(imported.path)
            .is_some_and(|module| module.is_empty() || module.ends_with('.'));
        if !is_own {
            continue;
        }
        let top = imported.path.split('.').next().unwrap_or_default();
        let binding = match (statement.module, imported.alias) {
            (Some(module), alias) if alias.unwrap_or(imported.path) == name => {
                ImportBinding::Name {
                    module,
                    path: Some(imported.path),
                }
            }
            (None, Some(alias)) if alias == name => ImportBinding::Name {
                module: imported.path,
                path: None,
            },
            (None, None) if top == name => ImportBinding::Name {
                module: top,
                path: None,
            },
            _ => continue,
        };
        out.push(binding);
    }
    out
}

impl<'a> ReferenceResolver<'a> {
    fn search_python_import(
        &self,
        uref: &UnresolvedRef,
        evidence: ImportEvidence<'_>,
    ) -> Search<'_, 'a> {
        let mut search = Search {
            resolver: self,
            found: Vec::new(),
            is_uncertain: false,
            visited: HashSet::new(),
        };
        for (module, path) in evidence.targets() {
            let path: Vec<&str> = path.split('.').collect();
            search.visited.clear();
            search.follow(&uref.file_path, module, &path);
        }
        search.found.retain(|node| self.is_candidate(uref, node));
        search.found.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        search.found.dedup_by(|a, b| a.id == b.id);
        search
    }

    /// The reference without its evidence, for the strategies that match
    /// names. They bound a dotted decorator to any member with its last name.
    fn without_python_evidence(
        &self,
        uref: &UnresolvedRef,
        evidence: ImportEvidence<'_>,
    ) -> Option<UnresolvedRef> {
        let is_decorator = self
            .node_id_cache
            .get(uref.from_node_id.as_str())
            .is_some_and(|node| node.kind == NodeKind::Decorator);
        (!is_decorator || !evidence.spelling.contains('.')).then(|| UnresolvedRef {
            reference_name: evidence.spelling.to_string(),
            ..uref.clone()
        })
    }

    pub(super) fn resolve_python_import(
        &self,
        uref: &UnresolvedRef,
        evidence: ImportEvidence<'_>,
    ) -> Option<ResolvedRef> {
        let search = self.search_python_import(uref, evidence);
        match search.found.as_slice() {
            [node] if !search.is_uncertain => Some(ResolvedRef {
                original: uref.clone(),
                target_node_id: node.id.clone(),
                confidence: IMPORT_CONFIDENCE,
                resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
            }),
            [] if search.is_uncertain => {
                let plain = self.without_python_evidence(uref, evidence)?;
                let resolved = self.resolve_one(&plain)?;
                Some(ResolvedRef {
                    original: uref.clone(),
                    ..resolved
                })
            }
            _ => None,
        }
    }

    /// Reports the declarations between which a call through an import is
    /// tied, such as the platform variants that `if` and `else` import.
    pub(super) fn explain_python_import(
        &self,
        uref: &UnresolvedRef,
        evidence: ImportEvidence<'_>,
    ) -> Option<AmbiguousCall> {
        if uref.reference_kind != EdgeKind::Calls {
            return None;
        }
        let search = self.search_python_import(uref, evidence);
        let candidate_node_ids: Vec<String> =
            search.found.iter().map(|node| node.id.clone()).collect();
        if candidate_node_ids.is_empty() && search.is_uncertain {
            let plain = self.without_python_evidence(uref, evidence)?;
            return self.explain_ambiguity(&plain).map(|call| AmbiguousCall {
                reference_name: uref.reference_name.clone(),
                ..call
            });
        }
        (candidate_node_ids.len() > 1).then(|| AmbiguousCall {
            from_node_id: uref.from_node_id.clone(),
            reference_name: uref.reference_name.clone(),
            file_path: uref.file_path.clone(),
            line: uref.line,
            column: uref.column,
            candidate_node_ids,
        })
    }
}
