//! Names that Python import statements bind, shared by extraction and
//! project-wide resolution.
//!
//! `from pkg.base import Serializer as Base` gives `Serializer` a name that no
//! node has, and `import pkg.base as b` hides the module that `b.run()` calls
//! into. Which import a name refers to depends on the scopes around it, so the
//! extractor decides that and records the imported path in the reference. The
//! resolver finds the module and the declaration.

use std::collections::{HashMap, HashSet};

use tree_sitter::Node as TsNode;

use super::ts_state::ExtractionState;
use crate::types::UnresolvedRef;

const PREFIX: &str = "<py-import:";
const SUFFIX: &str = ">::";
const TARGET_SEPARATOR: char = '|';
const PATH_SEPARATOR: char = ':';

/// Upper bound on an encoded reference name, for the hosts that limit the
/// length of `reference_name`. A longer one keeps its source spelling.
const MAX_ENCODED_REFERENCE: usize = 512;

/// A reference through an import: what the source spells, and every
/// declaration that the import can mean.
///
/// `dumps()` after `from json_impl import encode as dumps` is stored as
/// `<py-import:dumps|json_impl:encode>::encode`. The last part is the name of
/// the declaration, by which the index finds the references to it. Imports in
/// `try` and `except` can bind one name to several targets.
#[derive(Clone, Copy)]
pub(crate) struct ImportEvidence<'a> {
    /// The reference without evidence, as the source or the receiver's type
    /// spells it.
    pub(crate) spelling: &'a str,
    targets: &'a str,
}

impl<'a> ImportEvidence<'a> {
    pub(crate) fn decode(reference: &'a str) -> Option<Self> {
        let (evidence, _) = reference.strip_prefix(PREFIX)?.rsplit_once(SUFFIX)?;
        let (spelling, targets) = evidence.split_once(TARGET_SEPARATOR)?;
        Some(Self { spelling, targets })
    }

    /// The module of each target, as the import spells it, and the dotted path
    /// of the declaration in that module.
    pub(crate) fn targets(self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.targets
            .split(TARGET_SEPARATOR)
            .filter_map(|target| target.split_once(PATH_SEPARATOR))
    }
}

/// The reference as written in the source, without import evidence.
pub(crate) fn spelling(reference: &str) -> &str {
    ImportEvidence::decode(reference).map_or(reference, |evidence| evidence.spelling)
}

fn encode(spelling: &str, targets: &[(&str, String)]) -> Option<String> {
    let leaf = targets.first()?.1.rsplit('.').next()?;
    let mut encoded = format!("{PREFIX}{spelling}");
    for (module, path) in targets {
        encoded.push(TARGET_SEPARATOR);
        encoded.push_str(module);
        encoded.push(PATH_SEPARATOR);
        encoded.push_str(path);
    }
    encoded.push_str(SUFFIX);
    encoded.push_str(leaf);
    (encoded.len() <= MAX_ENCODED_REFERENCE).then_some(encoded)
}

/// One name in an import statement: `a.b as c`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ImportedName<'a> {
    pub(crate) path: &'a str,
    pub(crate) alias: Option<&'a str>,
}

impl<'a> ImportedName<'a> {
    /// The name that the import binds: `a` for `import a.b`.
    pub(crate) fn bound(&self) -> &'a str {
        self.alias
            .unwrap_or_else(|| self.path.split('.').next().unwrap_or(self.path))
    }
}

/// An import statement as stored in the signature of its `Use` nodes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ImportStatement<'a> {
    /// The module of a `from` import.
    pub(crate) module: Option<&'a str>,
    pub(crate) names: Vec<ImportedName<'a>>,
}

#[cfg(test)]
thread_local! {
    /// How many statements this thread has parsed.
    pub(crate) static PARSED_STATEMENTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> ImportStatement<'a> {
    pub(crate) fn parse(statement: &'a str) -> Option<Self> {
        #[cfg(test)]
        PARSED_STATEMENTS.with(|count| count.set(count.get() + 1));
        let mut words = statement
            .lines()
            .filter_map(|line| line.split('#').next())
            .flat_map(|line| {
                line.split_inclusive(',').flat_map(|part| {
                    let (words, comma) = match part.strip_suffix(',') {
                        Some(words) => (words, Some(",")),
                        None => (part, None),
                    };
                    words
                        .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '\\'))
                        .filter(|word| !word.is_empty())
                        .chain(comma)
                })
            });
        let module = match words.next()? {
            "import" => None,
            "from" => {
                let module = words.next()?;
                (words.next()? == "import").then_some(())?;
                Some(module)
            }
            _ => return None,
        };
        let mut names = Vec::new();
        while let Some(path) = words.next() {
            if path == "," {
                continue;
            }
            let alias = match words.next() {
                Some("as") => {
                    let alias = words.next();
                    words.next();
                    alias
                }
                _ => None,
            };
            names.push(ImportedName { path, alias });
        }
        Some(Self { module, names })
    }
}

/// The full path of `name` imported from `module`: `.x` for `from . import x`.
pub(super) fn join_module(module: &str, name: &str) -> String {
    if module.is_empty() || module.ends_with('.') {
        format!("{module}{name}")
    } else {
        format!("{module}.{name}")
    }
}

/// What an import statement binds a name to.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ImportTarget {
    Module(String),
    Member { module: String, name: String },
}

impl ImportTarget {
    /// The module and the path of `rest`, a path below the bound name. `None`
    /// for the module itself, which is no declaration.
    fn path(&self, rest: &[&str]) -> Option<(&str, String)> {
        match self {
            Self::Module(_) if rest.is_empty() => None,
            Self::Module(module) => Some((module, rest.join("."))),
            Self::Member { module, name } => {
                let path: Vec<&str> = std::iter::once(name.as_str())
                    .chain(rest.iter().copied())
                    .collect();
                Some((module, path.join(".")))
            }
        }
    }
}

/// The method call of a receiver with a known type. The type is spelled at
/// another position than the call.
struct TypedCall {
    reference: usize,
    type_path: String,
    position: (u32, u32),
}

/// What the Python extractor collects while it visits a file, for
/// [`record_import_evidence`].
#[derive(Default)]
pub(crate) struct PythonImportSites {
    /// Names to look up through their import: those bound by `import`, by an
    /// alias or below `try` and `if`, and generic base classes. Other imports
    /// bind the name of the declaration, which the resolver matches.
    aliases: HashSet<String>,
    typed_calls: Vec<TypedCall>,
    /// Dotted decorators. Only an import says what their first name is, so
    /// without evidence they are no references.
    decorators: Vec<UnresolvedRef>,
}

impl PythonImportSites {
    /// Records the names of `statement` that need its evidence.
    pub(super) fn add_import(&mut self, source: &[u8], statement: TsNode<'_>) {
        let is_plain = statement.kind() == "import_from_statement" && !is_conditional(statement);
        let mut cursor = statement.walk();
        for name in statement.children_by_field_name("name", &mut cursor) {
            if is_plain && name.kind() != "aliased_import" {
                continue;
            }
            self.aliases.extend(bound_name(source, name));
        }
    }

    /// Records the base class `path` of `class A(path[T])`.
    pub(super) fn add_generic_base(&mut self, path: &str) {
        self.aliases
            .extend(path.split('.').next().map(str::to_string));
    }

    pub(super) fn add_typed_call(
        &mut self,
        reference: usize,
        type_path: &str,
        position: (u32, u32),
    ) {
        self.typed_calls.push(TypedCall {
            reference,
            type_path: type_path.to_string(),
            position,
        });
    }

    pub(super) fn add_decorator(&mut self, reference: UnresolvedRef) {
        self.decorators.push(reference);
    }
}

fn text<'a>(source: &'a [u8], node: TsNode<'_>) -> &'a str {
    source
        .get(node.byte_range())
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .unwrap_or_default()
}

fn position(node: TsNode<'_>) -> (u32, u32) {
    let start = node.start_position();
    (start.row as u32, start.column as u32)
}

/// Whether an import outside functions is below `try`, `if` or `with`. Such an
/// import often has a variant outside the project.
fn is_conditional(statement: TsNode<'_>) -> bool {
    let mut is_below = false;
    let mut ancestor = statement.parent();
    while let Some(node) = ancestor {
        match node.kind() {
            "module" | "class_definition" => return is_below,
            "function_definition" => return false,
            "block" => {}
            _ => is_below = true,
        }
        ancestor = node.parent();
    }
    is_below
}

/// The reference from an import statement to the declaration `name` that it
/// imports. An alias, a relative module or a condition needs evidence: the
/// name alone says too little. `None` for an imported module, which is no
/// declaration.
pub(super) fn import_reference(statement: TsNode<'_>, module: &str, name: &str) -> Option<String> {
    let path = join_module(module, name);
    let mut cursor = statement.walk();
    let has_evidence = module.starts_with('.')
        || is_conditional(statement)
        || statement
            .children_by_field_name("name", &mut cursor)
            .any(|name| name.kind() == "aliased_import");
    if !has_evidence {
        return Some(path);
    }
    if module.is_empty() {
        return None;
    }
    encode(&path, &[(module, name.to_string())]).or(Some(path))
}

/// The name that one element of an import statement binds.
fn bound_name(source: &[u8], name: TsNode<'_>) -> Option<String> {
    let bound = match name.child_by_field_name("alias") {
        Some(alias) => text(source, alias),
        None => text(source, name).split('.').next()?,
    };
    Some(bound.trim().to_string())
}

/// The names that an import statement binds and what they stand for.
fn import_bindings(source: &[u8], statement: TsNode<'_>) -> Vec<(String, ImportTarget)> {
    let module = statement
        .child_by_field_name("module_name")
        .map(|module| text(source, module));
    let mut out = Vec::new();
    let mut cursor = statement.walk();
    for name in statement.children_by_field_name("name", &mut cursor) {
        let Some(bound) = bound_name(source, name) else {
            continue;
        };
        let path = text(source, name.child_by_field_name("name").unwrap_or(name));
        let target = match module {
            Some(module) => ImportTarget::Member {
                module: module.to_string(),
                name: path.to_string(),
            },
            None if name.kind() == "aliased_import" => ImportTarget::Module(path.to_string()),
            // `import a.b` binds `a`.
            None => ImportTarget::Module(bound.clone()),
        };
        out.push((bound, target));
    }
    out
}

/// How one scope binds a name.
#[derive(Default)]
struct Binding {
    imports: Vec<ImportTarget>,
    is_none: bool,
    is_other: bool,
}

impl Binding {
    /// The targets, if the name can only be an import. `X = None` beside an
    /// import is the usual placeholder for a missing module.
    fn imports(&self) -> Option<&[ImportTarget]> {
        (!self.is_other && !self.imports.is_empty()).then_some(self.imports.as_slice())
    }
}

#[derive(Default)]
struct Scope {
    is_class: bool,
    bindings: HashMap<String, Binding>,
}

/// A reference whose first name is at a known position.
struct Site {
    reference: usize,
    path: String,
    /// The method, for a call through a receiver's type.
    member: Option<String>,
}

struct ImportWalker<'a> {
    source: &'a [u8],
    aliases: HashSet<String>,
    sites: HashMap<(u32, u32), Vec<Site>>,
    scopes: Vec<Scope>,
    refs: &'a mut Vec<UnresolvedRef>,
    /// References that turned out to be the value of a module.
    modules: HashSet<usize>,
    encoded: HashSet<usize>,
}

/// Adds the imported path to every reference whose first name an import
/// statement binds in the scope of the reference.
pub(super) fn record_import_evidence(state: &mut ExtractionState, root: TsNode<'_>) {
    let PythonImportSites {
        aliases,
        typed_calls,
        decorators,
    } = std::mem::take(&mut state.python_import_sites);
    if aliases.is_empty() {
        return;
    }
    let first_decorator = state.unresolved_refs.len();
    state.unresolved_refs.extend(decorators);

    let mut walker = ImportWalker {
        source: &state.source,
        aliases,
        sites: HashMap::new(),
        scopes: Vec::new(),
        refs: &mut state.unresolved_refs,
        modules: HashSet::new(),
        encoded: HashSet::new(),
    };
    walker.collect_sites(typed_calls);
    if !walker.sites.is_empty() {
        walker.drop_shared_names(root);
        walker.visit_scope(root, Scope::default(), &[root]);
    }
    let (modules, encoded) = (walker.modules, walker.encoded);
    let mut index = 0;
    state.unresolved_refs.retain(|_| {
        let is_kept = if index < first_decorator {
            !modules.contains(&index)
        } else {
            encoded.contains(&index)
        };
        index += 1;
        is_kept
    });
}

fn is_name_path(path: &str) -> bool {
    path.split('.').all(|name| {
        name.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
    })
}

fn is_comprehension(kind: &str) -> bool {
    matches!(
        kind,
        "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression"
    )
}

/// The leftmost name of `a.b(c).d`.
fn first_name(mut node: TsNode<'_>) -> Option<TsNode<'_>> {
    loop {
        node = match node.kind() {
            "identifier" => return Some(node),
            "attribute" => node.child_by_field_name("object")?,
            "call" => node.child_by_field_name("function")?,
            _ => return None,
        };
    }
}

impl ImportWalker<'_> {
    fn is_alias(&self, name: &str) -> bool {
        self.aliases.contains(name)
    }

    fn collect_sites(&mut self, typed_calls: Vec<TypedCall>) {
        for call in typed_calls {
            let Some(reference) = self.refs.get(call.reference) else {
                continue;
            };
            let Some((_, member)) = reference.reference_name.rsplit_once("::") else {
                continue;
            };
            let site = Site {
                reference: call.reference,
                member: Some(member.to_string()),
                path: call.type_path,
            };
            self.add_site(call.position, site);
        }
        for index in 0..self.refs.len() {
            let reference = &self.refs[index];
            if !self.is_path_from_alias(&reference.reference_name) {
                continue;
            }
            let path = reference.reference_name.clone();
            let at = (reference.line, reference.column);
            let site = Site {
                reference: index,
                path,
                member: None,
            };
            self.add_site(at, site);
        }
    }

    fn add_site(&mut self, at: (u32, u32), site: Site) {
        if self.is_path_from_alias(&site.path) {
            self.sites.entry(at).or_default().push(site);
        }
    }

    fn is_path_from_alias(&self, path: &str) -> bool {
        let first = path.split('.').next().unwrap_or_default();
        self.is_alias(first) && is_name_path(path)
    }

    /// A `global` or `nonlocal` name is bound from several scopes, so an
    /// import of it is no certain evidence.
    fn drop_shared_names(&mut self, node: TsNode<'_>) {
        const KEYWORDS: [&str; 2] = ["global ", "nonlocal "];
        let source = std::str::from_utf8(self.source).unwrap_or_default();
        if !KEYWORDS.iter().any(|keyword| source.contains(keyword)) {
            return;
        }
        let mut pending = vec![node];
        while let Some(node) = pending.pop() {
            let mut cursor = node.walk();
            if matches!(node.kind(), "global_statement" | "nonlocal_statement") {
                for name in node.named_children(&mut cursor) {
                    self.aliases.remove(text(self.source, name));
                }
            } else {
                pending.extend(node.named_children(&mut cursor));
            }
        }
    }

    /// Visits `nodes` in a new scope. `body` holds the statements that bind
    /// its names, in addition to those already in `scope`.
    fn visit_scope(&mut self, body: TsNode<'_>, mut scope: Scope, nodes: &[TsNode<'_>]) {
        self.collect_bindings(body, &mut scope);
        self.scopes.push(scope);
        for node in nodes {
            self.visit(*node);
        }
        self.scopes.pop();
    }

    fn visit_children(&mut self, node: TsNode<'_>) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.visit(child);
        }
    }

    fn visit(&mut self, node: TsNode<'_>) {
        match node.kind() {
            "identifier" => self.use_name(node, position(node)),
            "attribute" => {
                if let Some(object) = node.child_by_field_name("object") {
                    self.visit(object);
                }
            }
            "keyword_argument" => {
                if let Some(value) = node.child_by_field_name("value") {
                    self.visit(value);
                }
            }
            "import_statement" | "import_from_statement" => {}
            "decorator" => {
                // The reference of a decorator starts at its `@`.
                if let Some(name) = node.named_child(0).and_then(first_name) {
                    self.use_name(name, position(node));
                }
                self.visit_children(node);
            }
            "function_definition" | "lambda" => self.visit_function(node),
            "class_definition" => {
                if let Some(bases) = node.child_by_field_name("superclasses") {
                    self.visit(bases);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    let scope = Scope {
                        is_class: true,
                        ..Scope::default()
                    };
                    self.visit_scope(body, scope, &[body]);
                }
            }
            kind if is_comprehension(kind) => self.visit_comprehension(node),
            _ => self.visit_children(node),
        }
    }

    /// Default values and annotations belong to the scope around a function.
    fn visit_function(&mut self, node: TsNode<'_>) {
        let mut scope = Scope::default();
        if let Some(parameters) = node.child_by_field_name("parameters") {
            self.visit(parameters);
            let mut cursor = parameters.walk();
            for parameter in parameters.named_children(&mut cursor) {
                let name = parameter.child_by_field_name("name").or_else(|| {
                    if parameter.kind() == "typed_parameter" {
                        parameter.named_child(0)
                    } else {
                        Some(parameter)
                    }
                });
                if let Some(name) = name {
                    self.bind_pattern(name, &mut scope);
                }
            }
        }
        if let Some(return_type) = node.child_by_field_name("return_type") {
            self.visit(return_type);
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.visit_scope(body, scope, &[body]);
        }
    }

    fn visit_comprehension(&mut self, node: TsNode<'_>) {
        let mut scope = Scope::default();
        let mut inner = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() != "for_in_clause" {
                inner.push(child);
                continue;
            }
            if let Some(left) = child.child_by_field_name("left") {
                self.bind_pattern(left, &mut scope);
            }
            if let Some(right) = child.child_by_field_name("right") {
                // Only the first iterable is evaluated outside.
                if inner.iter().any(|node| node.kind() == "for_in_clause") {
                    inner.push(right);
                } else {
                    self.visit(right);
                    inner.push(child);
                }
            }
        }
        inner.retain(|node| node.kind() != "for_in_clause");
        self.scopes.push(scope);
        for node in inner {
            self.visit(node);
        }
        self.scopes.pop();
    }

    /// Records how the statements below `node` bind the aliases, without those
    /// in nested scopes.
    fn collect_bindings(&self, node: TsNode<'_>, scope: &mut Scope) {
        match node.kind() {
            "function_definition" | "class_definition" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.bind_pattern(name, scope);
                }
                return;
            }
            "lambda" => return,
            "import_statement" | "import_from_statement" => {
                for (name, target) in import_bindings(self.source, node) {
                    if self.is_alias(&name) {
                        let imports = &mut scope.bindings.entry(name).or_default().imports;
                        if !imports.contains(&target) {
                            imports.push(target);
                        }
                    }
                }
                return;
            }
            "assignment" => {
                let is_none = node
                    .child_by_field_name("right")
                    .is_some_and(|right| right.kind() == "none");
                match node.child_by_field_name("left") {
                    Some(left) if is_none && left.kind() == "identifier" => {
                        let name = text(self.source, left);
                        if self.is_alias(name) {
                            scope.bindings.entry(name.to_string()).or_default().is_none = true;
                        }
                    }
                    Some(left) => self.bind_pattern(left, scope),
                    None => {}
                }
            }
            "augmented_assignment" | "for_statement" => {
                if let Some(left) = node.child_by_field_name("left") {
                    self.bind_pattern(left, scope);
                }
            }
            "named_expression" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.bind_pattern(name, scope);
                }
            }
            "as_pattern_target" | "case_pattern" => self.bind_pattern(node, scope),
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.collect_bindings(child, scope);
        }
    }

    /// Records every name in an assignment target as bound to a value.
    fn bind_pattern(&self, node: TsNode<'_>, scope: &mut Scope) {
        match node.kind() {
            "identifier" => {
                let name = text(self.source, node);
                if self.is_alias(name) {
                    scope.bindings.entry(name.to_string()).or_default().is_other = true;
                }
            }
            "attribute" | "subscript" => {}
            // `case module.NAME` compares with a value.
            "dotted_name" if node.named_child_count() > 1 => {}
            _ => {
                let mut cursor = node.walk();
                // `case Name(...)` names a class.
                let skipped = usize::from(node.kind() == "class_pattern");
                for child in node.named_children(&mut cursor).skip(skipped) {
                    self.bind_pattern(child, scope);
                }
            }
        }
    }

    /// The imports that `name` stands for in the innermost scope that binds it.
    fn imports_of(&self, name: &str) -> Option<&[ImportTarget]> {
        let innermost = self.scopes.len().checked_sub(1)?;
        for (depth, scope) in self.scopes.iter().enumerate().rev() {
            // The names of a class body are not visible in its methods.
            if scope.is_class && depth != innermost {
                continue;
            }
            if let Some(binding) = scope.bindings.get(name) {
                return binding.imports();
            }
        }
        None
    }

    /// Encodes the references at `at` when `identifier` is an imported name.
    fn use_name(&mut self, identifier: TsNode<'_>, at: (u32, u32)) {
        let name = text(self.source, identifier);
        if !self.is_alias(name) || !self.sites.contains_key(&at) {
            return;
        }
        let Some(imports) = self.imports_of(name).map(<[ImportTarget]>::to_vec) else {
            return;
        };
        for site in self.sites.remove(&at).unwrap_or_default() {
            let mut path = site.path.split('.');
            if path.next() != Some(name) {
                continue;
            }
            let rest: Vec<&str> = path.chain(site.member.as_deref()).collect();
            let targets: Vec<(&str, String)> = imports
                .iter()
                .filter_map(|target| target.path(&rest))
                .collect();
            if targets.is_empty() {
                self.modules.insert(site.reference);
                continue;
            }
            let reference = &mut self.refs[site.reference];
            if let Some(encoded) = encode(&reference.reference_name, &targets) {
                reference.reference_name = encoded;
                self.encoded.insert(site.reference);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(statement: &str) -> Vec<(String, Option<String>)> {
        ImportStatement::parse(statement)
            .into_iter()
            .flat_map(|parsed| parsed.names)
            .map(|name| (name.path.to_string(), name.alias.map(str::to_string)))
            .collect()
    }

    #[test]
    fn parses_every_layout_of_an_import_statement() {
        let name = |path: &str, alias: Option<&str>| (path.to_string(), alias.map(str::to_string));
        assert_eq!(
            names("from .x import (\n    a as b,  # not c as d\n    e,\n)"),
            [name("a", Some("b")), name("e", None)]
        );
        assert_eq!(
            names("import a.b as c, d,e as f"),
            [
                name("a.b", Some("c")),
                name("d", None),
                name("e", Some("f"))
            ]
        );
        assert_eq!(names("from m import a \\\n  as b"), [name("a", Some("b"))]);
        assert_eq!(names("from m import *"), [name("*", None)]);
        let module = |statement| ImportStatement::parse(statement).and_then(|s| s.module);
        assert_eq!(module("from ..x import y"), Some("..x"));
        assert_eq!(module("import y"), None);
    }

    #[test]
    fn evidence_keeps_the_spelling_and_every_target() {
        let targets = [("a.b", "C.run".to_string()), (".x", "f".to_string())];
        let encoded = encode("T::run", &targets).unwrap_or_default();
        assert_eq!(crate::resolution::simple_ref_name(&encoded), "run");
        assert_eq!(spelling(&encoded), "T::run");
        let decoded: Vec<_> = ImportEvidence::decode(&encoded)
            .into_iter()
            .flat_map(ImportEvidence::targets)
            .collect();
        assert_eq!(decoded, [("a.b", "C.run"), (".x", "f")]);
        assert_eq!(spelling("obj.run"), "obj.run");
        assert!(encode("f", &[("m", "x".repeat(MAX_ENCODED_REFERENCE))]).is_none());
    }
}
