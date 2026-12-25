//! Resolves Python references through the import that binds their first name.
//!
//! The extractor records the imported module and the path of the declaration
//! in it (see [`ImportEvidence`]). This finds the module's file as Python
//! would and follows the imports of that file to the declaration. A module
//! outside the project has none, whatever the project declares by that name.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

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
    imports: HashMap<&'a str, FileImports<'a>>,
}

/// The imports of a file.
#[derive(Default)]
struct FileImports<'a> {
    nodes: Vec<&'a Node>,
    /// Made from `nodes` when the first reference leads to the file.
    bindings: OnceLock<ImportBindings<'a>>,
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

/// An import as the resolver reads it.
pub(in crate::resolution) enum Import<'n> {
    /// A whole statement that can bind another name than the last segment of
    /// a node's name.
    Statement(ImportStatement<'n>),
    /// The `Use` node of one name in any other statement.
    Name(&'n Node),
}

/// The imports that the `Use` nodes of Python files describe. Every imported
/// name has its own node with the whole statement, which this parses once.
pub(in crate::resolution) fn imports<'n>(
    nodes: impl Iterator<Item = &'n Node>,
) -> impl Iterator<Item = Import<'n>> {
    // Statements by position, and whether they were parsed.
    let mut seen: HashMap<(&str, u32, u32), bool> = HashMap::new();
    nodes.filter_map(move |node| {
        let Some(statement) = node.signature.as_deref() else {
            return Some(Import::Name(node));
        };
        let key = (node.file_path.as_str(), node.start_line, node.start_column);
        match seen.entry(key) {
            Entry::Occupied(is_parsed) => (!is_parsed.get()).then_some(Import::Name(node)),
            Entry::Vacant(entry) => {
                let parsed = is_renaming_statement(statement)
                    .then(|| ImportStatement::parse(statement))
                    .flatten();
                entry.insert(parsed.is_some());
                Some(parsed.map_or(Import::Name(node), Import::Statement))
            }
        }
    })
}

/// Whether the text of an import statement can bind another name than the
/// last segment of a node's name. The same test applies in SQL when loading
/// nodes for resolution, so that a sync resolves like a full index.
fn is_renaming_statement(statement: &str) -> bool {
    statement.starts_with("import ") || statement.contains(" as ")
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
            self.imports.entry(file).or_default().nodes.push(node);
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
            node.file_path == file && self.resolver.is_top_level(node)
        });
        if let Some(node) = declaration {
            self.descend(node, rest);
        }
        let mut is_bound = declaration.is_some();
        let imports = self.resolver.python_import_bindings(file);
        let named = imports.and_then(|imports| imports.names.get(name));
        for binding in named.into_iter().flatten() {
            is_bound = true;
            let path: Vec<&str> = binding
                .path
                .into_iter()
                .chain(rest.iter().copied())
                .collect();
            self.follow(file, binding.module, &path);
        }
        if is_bound || name.starts_with('_') {
            return is_bound;
        }
        for module in imports.into_iter().flat_map(|imports| &imports.stars) {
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
}

/// What `module` provides under a name that a file binds.
struct ImportBinding<'a> {
    module: &'a str,
    /// The imported name, unless the module itself is bound.
    path: Option<&'a str>,
}

/// What the top-level imports of a file bind, in source order.
#[derive(Default)]
struct ImportBindings<'a> {
    names: HashMap<&'a str, Vec<ImportBinding<'a>>>,
    /// The modules of `from module import *`.
    stars: Vec<&'a str>,
}

impl<'a> ImportBindings<'a> {
    fn new(nodes: impl Iterator<Item = &'a Node>) -> Self {
        let mut bindings = Self::default();
        for import in imports(nodes) {
            match import {
                Import::Statement(statement) => bindings.add_statement(statement),
                Import::Name(node) => bindings.add_name(&node.name),
            }
        }
        bindings
    }

    fn add_statement(&mut self, statement: ImportStatement<'a>) {
        for imported in statement.names {
            if imported.path == "*" {
                if let Some(module) = statement.module {
                    self.stars.push(module);
                }
                continue;
            }
            let binding = match (statement.module, imported.alias) {
                (Some(module), _) => ImportBinding {
                    module,
                    path: Some(imported.path),
                },
                (None, Some(_)) => ImportBinding {
                    module: imported.path,
                    path: None,
                },
                (None, None) => ImportBinding {
                    module: imported.bound(),
                    path: None,
                },
            };
            self.names
                .entry(imported.bound())
                .or_default()
                .push(binding);
        }
    }

    /// Adds `from module import name`, given as `module.name`.
    fn add_name(&mut self, name: &'a str) {
        let Some(dot) = name.rfind('.') else {
            return;
        };
        let (module, imported) = (&name[..dot], &name[dot + 1..]);
        // The dots of `.name` are the module.
        let module = if module.is_empty() || module.ends_with('.') {
            &name[..=dot]
        } else {
            module
        };
        if imported == "*" {
            self.stars.push(module);
            return;
        }
        self.names.entry(imported).or_default().push(ImportBinding {
            module,
            path: Some(imported),
        });
    }
}

impl<'a> ReferenceResolver<'a> {
    fn is_top_level(&self, node: &Node) -> bool {
        node.parent_id
            .as_deref()
            .and_then(|id| self.node_id_cache.get(id))
            .is_none_or(|parent| parent.kind == NodeKind::File)
    }

    fn python_import_bindings(&self, file: &str) -> Option<&ImportBindings<'a>> {
        let imports = self.python.imports.get(file)?;
        let nodes = imports.nodes.iter().copied();
        let make = || ImportBindings::new(nodes.filter(|node| self.is_top_level(node)));
        Some(imports.bindings.get_or_init(make))
    }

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

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;
    use crate::extraction::python_imports::PARSED_STATEMENTS;
    use crate::extraction::{LanguageExtractor, PythonExtractor};
    use crate::resolution::{TouchedNode, TouchedSet};

    const NAMES: usize = 1_000;

    fn parsed_during(run: impl FnOnce()) -> usize {
        let before = PARSED_STATEMENTS.with(std::cell::Cell::get);
        run();
        PARSED_STATEMENTS.with(std::cell::Cell::get) - before
    }

    /// Every imported name has a node with the whole statement. Parsing it for
    /// each node on each lookup made an index take minutes (#151).
    #[test]
    fn a_large_import_statement_is_parsed_once() {
        let mut declarations = String::new();
        let mut names = String::new();
        let mut calls = "import pkg as p\n\ndef run():\n".to_string();
        for i in 0..NAMES {
            let _ = writeln!(declarations, "def n{i}(): ...");
            let _ = write!(names, "n{i} as m{i}, ");
            let _ = writeln!(calls, "    p.m{i}()");
        }
        let package = format!("from .impl import ({names})\n");
        let mut nodes = Vec::new();
        let mut refs = Vec::new();
        for (path, source) in [
            ("pkg/impl.py", &declarations),
            ("pkg/__init__.py", &package),
            ("use.py", &calls),
        ] {
            let result = PythonExtractor.extract(path, source);
            nodes.extend(result.nodes);
            refs.extend(result.unresolved_refs);
        }
        refs.retain(|uref| uref.reference_kind == EdgeKind::Calls);
        assert_eq!(refs.len(), NAMES);

        let resolver = ReferenceResolver::from_nodes(&nodes);
        let ids: HashMap<&str, &str> = nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Function)
            .map(|node| (node.name.as_str(), node.id.as_str()))
            .collect();
        let parsed = parsed_during(|| {
            for (i, uref) in refs.iter().enumerate() {
                let target = resolver.resolve_one(uref).map(|r| r.target_node_id);
                assert_eq!(target.as_deref(), Some(ids[format!("n{i}").as_str()]));
            }
        });
        assert_eq!(parsed, 1);

        let mut touched = TouchedSet::new();
        let Some(target) = nodes.iter().find(|node| node.name == "n7") else {
            panic!("missing n7 node");
        };
        touched.touch_nodes(&[TouchedNode::from(target)]);
        // The statements of `pkg/__init__.py` and `use.py`.
        assert_eq!(parsed_during(|| touched.follow_python_imports(&nodes)), 2);
        let is_affected =
            |uref: &UnresolvedRef| touched.needs_resolve(&uref.file_path, &uref.reference_name);
        assert!(is_affected(&refs[7]));
        assert!(!is_affected(&refs[8]));
    }

    fn extract_all(files: &[(&str, &str)]) -> (Vec<Node>, Vec<UnresolvedRef>) {
        let mut nodes = Vec::new();
        let mut refs = Vec::new();
        for (path, source) in files {
            let result = PythonExtractor.extract(path, source);
            nodes.extend(result.nodes);
            refs.extend(result.unresolved_refs);
        }
        (nodes, refs)
    }

    fn fn_ids(nodes: &[Node]) -> HashMap<(&str, &str), &str> {
        nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Function)
            .map(|node| {
                (
                    (node.file_path.as_str(), node.name.as_str()),
                    node.id.as_str(),
                )
            })
            .collect()
    }

    #[test]
    fn semicolon_separated_imports_on_one_line_stay_distinct() {
        let (nodes, mut refs) = extract_all(&[
            ("pkg/__init__.py", ""),
            ("pkg/a.py", "def x(): ...\n"),
            ("pkg/b.py", "def y(): ...\n"),
            (
                "pkg/reexport.py",
                "from pkg.a import x as ax; from pkg.a import x as bx; from pkg.b import y as ay\n",
            ),
            (
                "use.py",
                "import pkg.reexport as r\n\ndef run():\n    r.ax()\n    r.bx()\n    r.ay()\n",
            ),
        ]);
        refs.retain(|uref| uref.reference_kind == EdgeKind::Calls);
        assert_eq!(refs.len(), 3);
        let resolver = ReferenceResolver::from_nodes(&nodes);
        let ids = fn_ids(&nodes);
        let parsed = parsed_during(|| {
            assert_eq!(
                resolver
                    .resolve_one(&refs[0])
                    .map(|r| r.target_node_id)
                    .as_deref(),
                Some(ids[&("pkg/a.py", "x")])
            );
            assert_eq!(
                resolver
                    .resolve_one(&refs[1])
                    .map(|r| r.target_node_id)
                    .as_deref(),
                Some(ids[&("pkg/a.py", "x")])
            );
            assert_eq!(
                resolver
                    .resolve_one(&refs[2])
                    .map(|r| r.target_node_id)
                    .as_deref(),
                Some(ids[&("pkg/b.py", "y")])
            );
        });
        assert_eq!(parsed, 3);
    }

    #[test]
    fn cyclic_aliases_and_star_imports_terminate_cleanly() {
        let (nodes, mut refs) = extract_all(&[
            ("pkg/__init__.py", ""),
            (
                "pkg/a.py",
                "from .b import y as x\nfrom .b import *\nfrom .real import ok as ok\n",
            ),
            ("pkg/b.py", "from .a import x as y\nfrom .a import *\n"),
            ("pkg/real.py", "def ok(): ...\n"),
            (
                "use.py",
                "import pkg.a as a\n\ndef run():\n    a.x()\n    a.missing()\n    a.ok()\n",
            ),
        ]);
        refs.retain(|uref| uref.reference_kind == EdgeKind::Calls);
        let resolver = ReferenceResolver::from_nodes(&nodes);
        let ids = fn_ids(&nodes);
        assert!(resolver.resolve_one(&refs[0]).is_none(), "cycle a.x -> b.y");
        assert!(resolver.resolve_one(&refs[1]).is_none(), "star cycle");
        assert_eq!(
            resolver
                .resolve_one(&refs[2])
                .map(|r| r.target_node_id)
                .as_deref(),
            Some(ids[&("pkg/real.py", "ok")])
        );

        let mut touched = TouchedSet::new();
        let Some(target) = nodes.iter().find(|node| node.name == "ok") else {
            panic!("missing ok node");
        };
        touched.touch_nodes(&[TouchedNode::from(target)]);
        touched.follow_python_imports(&nodes);
        assert!(touched.needs_resolve(&refs[2].file_path, &refs[2].reference_name));
    }

    #[test]
    fn star_import_with_large_reexport_and_conditional_aliases() {
        let mut declarations = String::new();
        let mut plain_names = String::new();
        for i in 0..NAMES {
            let _ = writeln!(declarations, "def n{i}(): ...");
            let _ = write!(plain_names, "n{i}, ");
        }
        // Put the only ` as ` at the very end to verify single scan & single parse.
        let package =
            format!("from .impl import ({plain_names}n0 as last_alias)\nfrom .extra import *\n");
        let (nodes, mut refs) = extract_all(&[
            ("pkg/impl.py", &declarations),
            ("pkg/extra.py", "def extra_fn(): ...\n"),
            ("pkg/__init__.py", &package),
            ("pkg/alt1.py", "def dup(): ...\n"),
            ("pkg/alt2.py", "def dup(): ...\n"),
            (
                "pkg/cond.py",
                "if True:\n    from .alt1 import dup as d\nelse:\n    from .alt2 import dup as d\n",
            ),
            (
                "use.py",
                "import pkg as p\nfrom pkg import cond as cond\n\ndef run():\n    p.last_alias()\n    p.extra_fn()\n    cond.d()\n",
            ),
        ]);
        refs.retain(|uref| uref.reference_kind == EdgeKind::Calls);
        let resolver = ReferenceResolver::from_nodes(&nodes);
        let ids = fn_ids(&nodes);
        let parsed = parsed_during(|| {
            assert_eq!(
                resolver
                    .resolve_one(&refs[0])
                    .map(|r| r.target_node_id)
                    .as_deref(),
                Some(ids[&("pkg/impl.py", "n0")])
            );
            assert_eq!(
                resolver
                    .resolve_one(&refs[1])
                    .map(|r| r.target_node_id)
                    .as_deref(),
                Some(ids[&("pkg/extra.py", "extra_fn")])
            );
        });
        assert_eq!(parsed, 1);

        assert!(resolver.resolve_one(&refs[2]).is_none());
        let Some(ambiguous) = resolver.explain_ambiguity(&refs[2]) else {
            panic!("expected ambiguous cond.d");
        };
        let mut candidates = ambiguous.candidate_node_ids;
        candidates.sort();
        let mut expected = vec![
            ids[&("pkg/alt1.py", "dup")].to_string(),
            ids[&("pkg/alt2.py", "dup")].to_string(),
        ];
        expected.sort();
        assert_eq!(candidates, expected);
    }

    #[test]
    fn statement_star_import_binds_stars_not_names() {
        let Some(statement) = ImportStatement::parse("from pkg.extra import *  # same as before")
        else {
            panic!("expected star import statement to parse");
        };
        let mut bindings = ImportBindings::default();
        bindings.add_statement(statement);
        assert_eq!(bindings.stars, ["pkg.extra"]);
        assert!(bindings.names.is_empty());
    }
}
