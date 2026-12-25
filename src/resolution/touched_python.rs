//! Which Python references through an import a sync could have changed.
//!
//! Such a reference depends on every file between the import and the
//! declaration. Declarations in them are covered by their names, like any
//! other. This adds what the names do not show: a package that exports a
//! declaration under another name, and changes to the imports or the files.

use std::collections::HashSet;

use super::resolver::{imports, module_path, Import};
use crate::extraction::python_imports::{ImportEvidence, ImportStatement, ImportedName};
use crate::types::{Node, NodeKind};

/// The entry of [`import_surface`] that every indexed file has.
const FILE_ENTRY: &str = "";

#[derive(Debug, Default)]
pub(super) struct TouchedPython {
    /// A file came or went, or an import whose names are unknown changed.
    modules_changed: bool,
    /// Path segments of the Python files that are or were in the project. An
    /// import of anything else cannot change with it.
    modules: HashSet<String>,
    /// Names that changed imports bind, or under which imports bind a touched
    /// declaration.
    aliases: HashSet<String>,
}

/// The parts of a Python file that decide where the imports of other files
/// lead: that it exists, and its own import statements.
pub(crate) fn import_surface<'n>(
    is_indexed: bool,
    imports: impl Iterator<Item = &'n str>,
) -> Vec<String> {
    let mut surface: Vec<String> = is_indexed
        .then_some(FILE_ENTRY)
        .into_iter()
        .chain(imports)
        .map(str::to_string)
        .collect();
    surface.sort_unstable();
    surface.dedup();
    surface
}

impl TouchedPython {
    /// Records the import surface of `path` before and after this sync.
    pub(super) fn touch_surface(&mut self, path: &str, old: &[String], new: &[String]) {
        if old == new {
            return;
        }
        self.add_module(path);
        let changed = old
            .iter()
            .filter(|entry| !new.contains(entry))
            .chain(new.iter().filter(|entry| !old.contains(entry)));
        for statement in changed {
            match ImportStatement::parse(statement) {
                Some(import) if import.names.iter().all(|name| name.path != "*") => {
                    let names = import.names.iter().map(ImportedName::bound);
                    self.aliases.extend(names.map(str::to_string));
                }
                _ => self.modules_changed = true,
            }
        }
    }

    fn add_module(&mut self, path: &str) {
        if let Some((module, _)) = module_path(path) {
            for name in module.split('/') {
                if !self.modules.contains(name) {
                    self.modules.insert(name.to_string());
                }
            }
        }
    }

    /// Follows the touched `names` through the imports in `nodes`.
    pub(super) fn follow(&mut self, nodes: &[Node], names: &HashSet<String>) {
        let mut renames: HashSet<(&str, &str)> = HashSet::new();
        if self.modules_changed {
            for node in nodes.iter().filter(|node| node.kind == NodeKind::File) {
                self.add_module(&node.file_path);
            }
        }
        let uses = nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Use && module_path(&node.file_path).is_some());
        for import in imports(uses) {
            if let Import::Statement(statement) = import {
                let names = statement.names.iter();
                renames.extend(names.filter_map(|name| Some((name.path, name.alias?))));
            }
        }
        loop {
            let before = self.aliases.len();
            for (name, alias) in &renames {
                if names.contains(*name) || self.aliases.contains(*name) {
                    self.aliases.insert((*alias).to_string());
                }
            }
            if self.aliases.len() == before {
                break;
            }
        }
    }

    pub(super) fn needs_resolve(&self, reference: &str, names: &HashSet<String>) -> bool {
        let Some(evidence) = ImportEvidence::decode(reference) else {
            return false;
        };
        evidence.targets().any(|(module, path)| {
            path.split('.')
                .any(|name| names.contains(name) || self.aliases.contains(name))
                || (self.modules_changed
                    && (module.starts_with('.')
                        || module
                            .split('.')
                            .next()
                            .is_some_and(|top| self.modules.contains(top))))
        })
    }
}
