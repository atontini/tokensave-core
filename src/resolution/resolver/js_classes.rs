//! Resolve JavaScript base classes through the import that names them (#135).

use super::{
    first_indexed_candidate, qualified_name_without_file_prefix, EdgeKind, HashMap, Node, NodeKind,
    ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef, SCORED_MATCH_CONFIDENCE,
};
use crate::resolution::js_specifier::{
    is_js_family_importer, is_relative_specifier, ModuleClass, ModuleExport,
};

/// Modules of the Node.js runtime. Their names are common directory names, but
/// an import of one never means a project file.
const NODE_MODULES: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

/// The top-level classes of each JavaScript or TypeScript file.
#[derive(Default)]
pub(super) struct JsClasses<'a> {
    by_file: HashMap<&'a str, Vec<&'a Node>>,
}

impl<'a> JsClasses<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if is_importable_class(node) {
            self.by_file.entry(&node.file_path).or_default().push(node);
        }
    }

    /// The class that `file` exports as `export`.
    fn exported(&self, file: &str, export: ModuleExport<'_>) -> Option<&'a Node> {
        let classes = self.by_file.get(file)?;
        let only = |wanted: &dyn Fn(&Node) -> bool| {
            let mut matching = classes.iter().copied().filter(|class| wanted(class));
            matching.next().filter(|_| matching.next().is_none())
        };
        match export {
            ModuleExport::Named(name) => {
                let property = format!(".{name}");
                only(&|class| class.name == name).or_else(|| {
                    only(&|class| assignment_targets(class).any(|t| t.ends_with(&property)))
                })
            }
            ModuleExport::Default { local } => {
                only(&|class| assignment_targets(class).any(|target| target == "module.exports"))
                    .or_else(|| only(&|class| class.name == local))
                    .or_else(|| only(&|_| true))
            }
        }
    }
}

/// The module class that `reference` names as a base class.
pub(super) fn module_class(reference: &UnresolvedRef) -> Option<ModuleClass<'_>> {
    (reference.reference_kind == EdgeKind::Extends)
        .then(|| ModuleClass::from_reference(&reference.reference_name))
        .flatten()
}

fn is_importable_class(node: &Node) -> bool {
    node.kind == NodeKind::Class
        && is_js_family_importer(&node.file_path)
        && !qualified_name_without_file_prefix(node).contains("::")
}

/// The targets of `exports.A = Owner.B = class C {}`, whose signature starts
/// with the assignment.
fn assignment_targets(class: &Node) -> impl Iterator<Item = &str> {
    let signature = class.signature.as_deref().unwrap_or_default();
    let (assigned, _) = signature.split_once("class").unwrap_or_default();
    assigned.split('=').map(str::trim).filter(|t| !t.is_empty())
}

/// Whether a non-relative specifier can mean `path`: its segments appear in the
/// path in the same order, and the last one is a directory or the file itself.
/// That holds for a workspace package (`@scope/core`) and for a path alias
/// (`@/models/base`), but not for an installed package.
fn specifier_names_path(specifier: &str, path: &str) -> bool {
    let mut segments: Vec<&str> = specifier.split('/').collect();
    let first = segments[0];
    if NODE_MODULES.contains(&first) || first.starts_with("node:") {
        return false;
    }
    let is_alias = matches!(first, "@" | "~") || first.starts_with('#');
    if is_alias || first.starts_with('@') {
        segments.remove(0);
    }
    let Some((last, parents)) = segments.split_last() else {
        return false;
    };
    let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
    let mut directories = directory.split('/');
    if !parents
        .iter()
        .all(|parent| directories.any(|directory| directory == *parent))
    {
        return false;
    }
    // A package is a directory, never a single file.
    let can_be_file = is_alias || !parents.is_empty();
    let stem = |name: &str| name.split('.').next().unwrap_or_default().to_string();
    directories.any(|directory| directory == *last) || (can_be_file && stem(last) == stem(file))
}

impl<'a> ReferenceResolver<'a> {
    /// Resolves the base class that a JavaScript file imports.
    ///
    /// A relative import is looked up in the file it names. If that file
    /// declares no class (`index.js`), it passes on the only class of that name
    /// in the project. A package import never links to a class by its name
    /// alone.
    pub(super) fn resolve_js_module_class(
        &self,
        uref: &UnresolvedRef,
        base: ModuleClass<'_>,
    ) -> Option<ResolvedRef> {
        let resolved = |target: &Node, confidence, by: ResolvedBy| {
            (target.id != uref.from_node_id).then(|| ResolvedRef {
                original: uref.clone(),
                target_node_id: target.id.clone(),
                confidence,
                resolved_by: by.as_str().to_string(),
            })
        };
        if !is_relative_specifier(base.specifier) {
            let target = self.only_js_class(base.name(), |c| {
                specifier_names_path(base.specifier, &c.file_path)
            })?;
            return resolved(
                target,
                SCORED_MATCH_CONFIDENCE,
                ResolvedBy::ExactMatchScored,
            );
        }
        let module = first_indexed_candidate(&self.file_nodes, &uref.file_path, base.specifier)?;
        if self.declares_other_value(&module.file_path, base.name()) {
            return None;
        }
        if self
            .js_classes
            .by_file
            .contains_key(module.file_path.as_str())
        {
            let target = self.js_classes.exported(&module.file_path, base.export)?;
            return resolved(target, 0.95, ResolvedBy::RelativeImport);
        }
        let target = self.only_js_class(base.name(), |_| true)?;
        resolved(
            target,
            SCORED_MATCH_CONFIDENCE,
            ResolvedBy::ExactMatchScored,
        )
    }

    /// The only top-level JavaScript or TypeScript class called `name` that
    /// `is_visible` accepts.
    fn only_js_class(&self, name: &str, is_visible: impl Fn(&Node) -> bool) -> Option<&'a Node> {
        let mut classes = self
            .name_cache
            .get(name)?
            .iter()
            .copied()
            .filter(|node| is_importable_class(node) && is_visible(node));
        classes.next().filter(|_| classes.next().is_none())
    }

    /// Whether `file` declares `name` as something other than a class. A
    /// constant that holds an import still passes a class on.
    fn declares_other_value(&self, file: &str, name: &str) -> bool {
        let declarations = self.name_cache.get(name).into_iter().flatten();
        declarations
            .filter(|node| node.file_path == file)
            .any(|node| match node.kind {
                NodeKind::Function | NodeKind::ArrowFunction => true,
                NodeKind::Const => {
                    let import = format!("{name} = require(");
                    !node
                        .signature
                        .as_deref()
                        .is_some_and(|signature| signature.starts_with(&import))
                }
                _ => false,
            })
    }
}
