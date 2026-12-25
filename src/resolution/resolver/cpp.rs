//! Resolves C++ calls by the caller's scope and the argument count.
//!
//! A C++ function usually has two nodes, its declaration in a header and its
//! definition in a source file, and it may share its name with overloads.
//! Both nodes carry the same qualified name, so a call is matched against the
//! qualified names visible from the caller's scope and then led to the
//! definition.
//!
//! The graph has neither base classes nor `using` directives for a call, so a
//! function found by scope in an unrelated file proves little. Functions in
//! the caller's file and in the headers it includes come first, and a call
//! that may mean functions in several unrelated places is a tie.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ptr;

use super::{
    is_c_family, is_header_path, lang_from_path, path_scope, qualified_name_without_file_prefix,
    simple_ref_name, Reachability, CROSS_FILE_BLOCKLIST, PATH_TAIL_MATCH, SCORED_MATCH_CONFIDENCE,
};
use super::{
    AmbiguousCall, Node, NodeKind, ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef,
    Visibility,
};
pub(super) use crate::extraction::cpp_overloads::decode as decode_call;
use crate::extraction::cpp_overloads::{self, Parameters};

/// Confidence of a call matched by scope and qualified name.
const QUALIFIED_CONFIDENCE: f64 = 0.95;

/// Confidence of a call whose only evidence is a name that one function in
/// the project has.
const LONE_NAME_CONFIDENCE: f64 = 0.85;

const STD_NAMESPACE: &str = "std";

/// The segment that names an unnamed namespace. Code outside it uses its
/// members without that segment.
const UNNAMED_NAMESPACE: &str = "<anonymous>";

/// The `#include` directives of each C++ file.
#[derive(Default)]
pub(super) struct IncludeIndex<'a> {
    by_file: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> IncludeIndex<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if node.kind != NodeKind::Include {
            return;
        }
        let mut path = node.name.as_str();
        while let Some(rest) = path.strip_prefix("../").or_else(|| path.strip_prefix("./")) {
            path = rest;
        }
        self.by_file
            .entry(node.file_path.as_str())
            .or_default()
            .push(path);
    }

    /// Whether `file` is `other` or includes it. An indirect include does not
    /// count: a change in the file between them would not resolve the calls
    /// in `file` again.
    fn reaches(&self, file: &str, other: &str) -> bool {
        file == other
            || self.by_file.get(file).is_some_and(|includes| {
                includes.iter().any(|include| {
                    other
                        .strip_suffix(include)
                        .is_some_and(|folder| folder.is_empty() || folder.ends_with('/'))
                })
            })
    }
}

/// The functions with the called name in the innermost scope that has one.
struct InScope<'a> {
    functions: Vec<&'a Node>,
    /// Whether that is the global scope.
    is_global: bool,
}

/// What a call can bind to.
enum Overloads<'a> {
    /// Nothing that the graph knows.
    None,
    /// The qualifier of the call names no scope in the graph.
    OutOfScope,
    One(&'a Node, ResolvedBy),
    /// Functions that the evidence does not tell apart.
    Tied(Vec<&'a Node>),
}

/// Whether a call can select a function by its number of arguments.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    No,
    /// Only with default values that no known declaration shows. This keeps
    /// another function from being certain and is no evidence for a link.
    Unknown,
    Yes,
}

/// A function in scope with the parameters its signature shows, if any.
struct Candidate<'a> {
    node: &'a Node,
    parameters: Option<Parameters>,
}

impl<'a> Candidate<'a> {
    fn new(node: &'a Node) -> Self {
        // A sync loads the signatures of these kinds only
        // (`get_all_nodes_for_resolution`), and must select the same function
        // as a full index.
        let has_parameters =
            cpp_overloads::is_overloadable(&node.kind) || node.kind == NodeKind::Constructor;
        let parameters = node
            .signature
            .as_deref()
            .filter(|_| has_parameters)
            .and_then(|signature| Parameters::from_signature(signature, &node.name));
        Self { node, parameters }
    }

    /// Whether both nodes may stand for the same overload.
    fn has_same_parameters(&self, other: &Self) -> bool {
        match (&self.parameters, &other.parameters) {
            (Some(a), Some(b)) => a.types == b.types && a.is_const == b.is_const,
            (None, None) => true,
            _ => false,
        }
    }

    /// Whether a call with `arguments` arguments can select this function.
    ///
    /// Default values stand in the declaration only, so a definition accepts
    /// what a declaration in `all` with the same parameters accepts. Without
    /// that declaration, the default values of a scoped definition
    /// (`void Foo::run(int a)`) are unknown. An unknown number of arguments
    /// fits every function.
    fn fit(&self, arguments: Option<usize>, all: &[Self]) -> Fit {
        let (Some(arguments), Some(parameters)) = (arguments, &self.parameters) else {
            return Fit::Yes;
        };
        if !parameters.rejects(arguments) {
            return Fit::Yes;
        }
        let mut is_declared = false;
        for other in all.iter().filter(|other| !is_definition(other.node)) {
            if !self.has_same_parameters(other) {
                continue;
            }
            is_declared = true;
            if other
                .parameters
                .as_ref()
                .is_some_and(|p| !p.rejects(arguments))
            {
                return Fit::Yes;
            }
        }
        if !is_declared && self.is_scoped_definition() && arguments < parameters.required {
            Fit::Unknown
        } else {
            Fit::No
        }
    }

    /// Whether both nodes stand for one function: a declaration and its
    /// definition, or two variants of a function behind `#if`.
    fn is_same_function(&self, other: &Self) -> bool {
        let (name, other_name) = (scoped_name(self.node), scoped_name(other.node));
        self.has_same_parameters(other)
            && (names_function(&name, &other_name) || names_function(&other_name, &name))
    }

    fn is_scoped_definition(&self) -> bool {
        is_definition(self.node)
            && self
                .node
                .signature
                .as_deref()
                .is_some_and(|signature| signature.contains(&format!("::{}", self.node.name)))
    }
}

impl<'a> ReferenceResolver<'a> {
    /// Resolves a call that carries its argument count.
    pub(super) fn resolve_cpp_overload(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        spelling: &str,
    ) -> Option<ResolvedRef> {
        match self.find_cpp_overloads(uref, arguments, spelling) {
            Overloads::One(node, resolved_by) => {
                let confidence = match resolved_by {
                    ResolvedBy::QualifiedMatch => QUALIFIED_CONFIDENCE,
                    ResolvedBy::ExactMatch => LONE_NAME_CONFIDENCE,
                    _ => SCORED_MATCH_CONFIDENCE,
                };
                Some(resolved(uref, node, resolved_by, confidence))
            }
            Overloads::Tied(_) | Overloads::None => None,
            Overloads::OutOfScope => self.resolve_cpp_path_tail(uref, arguments, spelling),
        }
    }

    /// Resolves a qualified call whose qualifier is no scope in the graph,
    /// such as an alias or a derived class, by its last segment. A name in
    /// `std` is not declared here, and neither the caller nor a function that
    /// takes another number of arguments can be meant.
    fn resolve_cpp_path_tail(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        spelling: &str,
    ) -> Option<ResolvedRef> {
        if is_outside_graph(spelling) {
            return None;
        }
        let (qualifier, name) = spelling.rsplit_once("::")?;
        let plain = UnresolvedRef {
            reference_name: spelling.to_string(),
            ..uref.clone()
        };
        let found = self.try_qualified_match(&plain).or_else(|| {
            // Most classes have operators, so the last segment says nothing.
            if is_operator_name(name) {
                return None;
            }
            self.try_exact_name_match_scoped(
                &plain,
                name,
                Reachability::Unrestricted,
                PATH_TAIL_MATCH,
                path_scope(qualifier),
            )
        })?;
        let target = self.node_id_cache.get(found.target_node_id.as_str())?;
        let is_possible = target.id != uref.from_node_id
            && !is_private_to_other_file(target, &uref.file_path)
            && Candidate::new(target).fit(arguments, &[]) == Fit::Yes;
        is_possible.then(|| ResolvedRef {
            original: uref.clone(),
            ..found
        })
    }

    /// Reports the functions between which a call that carries its argument
    /// count is tied.
    pub(super) fn explain_cpp_tie(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        spelling: &str,
    ) -> Option<AmbiguousCall> {
        let nodes = match self.find_cpp_overloads(uref, arguments, spelling) {
            Overloads::Tied(nodes) => nodes,
            Overloads::OutOfScope if !is_outside_graph(spelling) => {
                let named = self.cpp_candidates_by_name(uref, simple_ref_name(spelling));
                let accepted: Vec<&Node> = named
                    .iter()
                    .filter(|candidate| candidate.fit(arguments, &named) != Fit::No)
                    .map(|candidate| candidate.node)
                    .collect();
                match self.select_cpp_overload_by_name(uref, arguments, &accepted, &named) {
                    Overloads::Tied(nodes) => nodes,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let (mut candidates, templates): (Vec<&Node>, Vec<&Node>) = nodes
            .into_iter()
            .partition(|node| node.kind != NodeKind::Template);
        // Templates matter to the reader only when they cause the tie.
        if candidates.len() < 2 {
            candidates.extend(templates);
        }
        let mut candidate_node_ids: Vec<String> =
            candidates.iter().map(|node| node.id.clone()).collect();
        candidate_node_ids.sort_unstable();
        (candidate_node_ids.len() > 1).then(|| AmbiguousCall {
            from_node_id: uref.from_node_id.clone(),
            reference_name: uref.reference_name.clone(),
            file_path: uref.file_path.clone(),
            line: uref.line,
            column: uref.column,
            candidate_node_ids,
        })
    }

    /// Resolves a qualified C++ reference without an argument count to the
    /// definition of the one function it can name. `None` leaves an overloaded
    /// name to the strategies for every language.
    pub(super) fn resolve_cpp_qualified_call(&self, uref: &UnresolvedRef) -> Option<ResolvedRef> {
        let mut in_scope = self
            .cpp_functions_in_scope(uref, &uref.reference_name)
            .functions;
        in_scope.retain(|node| node.kind != NodeKind::Template);
        let is_overloaded = in_scope.iter().enumerate().any(|(index, node)| {
            in_scope[index + 1..].iter().any(|other| {
                is_definition(node) == is_definition(other)
                    && (node.file_path == other.file_path || is_definition(node))
            })
        });
        if is_overloaded {
            return None;
        }
        self.cpp_definition(uref, &in_scope)
            .map(|node| resolved(uref, node, ResolvedBy::QualifiedMatch, QUALIFIED_CONFIDENCE))
    }

    fn find_cpp_overloads(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        spelling: &str,
    ) -> Overloads<'a> {
        let InScope {
            functions,
            is_global,
        } = self.cpp_functions_in_scope(uref, spelling);
        let is_qualified = spelling.trim_start_matches("::").contains("::");
        if spelling.contains("::") {
            return if functions.is_empty() {
                Overloads::OutOfScope
            } else {
                self.select_cpp_overload(uref, arguments, &functions, is_qualified)
            };
        }
        let is_reachable =
            |node: &&Node| self.cpp_includes.reaches(&uref.file_path, &node.file_path);
        if functions.iter().any(is_reachable) {
            return self.select_cpp_overload(uref, arguments, &functions, is_qualified);
        }

        let named = self.cpp_candidates_by_name(uref, spelling);
        let has_fit = |candidate: &&Candidate<'_>| candidate.fit(arguments, &named) != Fit::No;
        let is_in_scope = |node: &Node| functions.iter().any(|other| ptr::eq(*other, node));
        let (mut accepted, mut others): (Vec<&Node>, Vec<&Node>) = named
            .iter()
            .filter(has_fit)
            .map(|candidate| candidate.node)
            .partition(|node| is_in_scope(node));
        // Only a member of the class or of a derived one calls a member by its
        // bare name. A friend function is stored as a member too, so members
        // stay when there is nothing else.
        if self.is_free_function(uref)
            && (!functions.is_empty() || others.iter().any(|node| !self.is_member(node)))
        {
            others.retain(|node| !self.is_member(node));
        }
        let (reachable, unrelated): (Vec<&Node>, Vec<&Node>) =
            others.into_iter().partition(is_reachable);
        if functions.is_empty() || (is_global && !reachable.is_empty()) || accepted.is_empty() {
            // Functions near the caller that take another number of arguments
            // point to an overload that is not indexed, not to a function
            // somewhere else.
            let has_near_overload = named.iter().any(|candidate| is_reachable(&candidate.node));
            if reachable.is_empty() && has_near_overload {
                return Overloads::None;
            }
            let pool = if reachable.is_empty() {
                &unrelated
            } else {
                &reachable
            };
            return self.select_cpp_overload_by_name(uref, arguments, pool, &named);
        }
        // The function may be inherited, or come from a `using` directive.
        let rivals = if is_global { unrelated } else { reachable };
        if rivals.is_empty() {
            return self.select_cpp_overload(uref, arguments, &functions, is_qualified);
        }
        accepted.extend(rivals);
        Overloads::Tied(accepted)
    }

    /// The functions named by `spelling` in the innermost scope of the caller
    /// that declares one, templates included.
    ///
    /// Inside `cv::OpA::run`, a call of `merge` looks for `cv::OpA::merge`,
    /// then `cv::merge`, then `merge`, as C++ does.
    fn cpp_functions_in_scope(&self, uref: &UnresolvedRef, spelling: &str) -> InScope<'a> {
        let (is_global, path) = match spelling.strip_prefix("::") {
            Some(path) => (true, path),
            None => (false, spelling),
        };
        let named: Vec<(&'a Node, Cow<'a, str>)> = self
            .name_cache
            .get(simple_ref_name(path))
            .into_iter()
            .flatten()
            .filter(|node| {
                cpp_overloads::is_overloadable(&node.kind)
                    && is_cpp_family(&node.file_path)
                    && !is_private_to_other_file(node, &uref.file_path)
            })
            .map(|node| (*node, scoped_name(node)))
            .collect();
        if named.is_empty() {
            return InScope {
                functions: Vec::new(),
                is_global: true,
            };
        }
        let caller = self
            .node_id_cache
            .get(uref.from_node_id.as_str())
            .filter(|_| !is_global)
            .map(|caller| scoped_name(caller))
            .unwrap_or_default();
        let mut scope = caller.as_ref();
        loop {
            scope = scope.rsplit_once("::").map_or("", |(outer, _)| outer);
            let wanted = if scope.is_empty() {
                Cow::Borrowed(path)
            } else {
                Cow::Owned(format!("{scope}::{path}"))
            };
            let mut found = Vec::new();
            for (node, name) in &named {
                if *name == wanted || (!is_global && names_function(name, &wanted)) {
                    found.push(*node);
                }
            }
            if !found.is_empty() || scope.is_empty() {
                return InScope {
                    functions: found,
                    is_global: scope.is_empty(),
                };
            }
        }
    }

    /// Selects the function that a call means from the ones in scope.
    fn select_cpp_overload(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        in_scope: &[&'a Node],
        is_qualified: bool,
    ) -> Overloads<'a> {
        let candidates: Vec<Candidate<'a>> =
            in_scope.iter().map(|node| Candidate::new(node)).collect();
        let is_local = |candidate: &Candidate<'_>| candidate.node.file_path == uref.file_path;
        let is_in_own_header = |candidate: &Candidate<'_>| {
            is_header_path(&candidate.node.file_path)
                && self
                    .cpp_includes
                    .reaches(&uref.file_path, &candidate.node.file_path)
        };
        let accepted: Vec<&Candidate<'a>> = candidates
            .iter()
            .filter(|candidate| candidate.fit(arguments, &candidates) != Fit::No)
            .collect();
        let has_local = candidates.iter().any(is_local);
        let is_local_call = accepted.iter().any(|candidate| is_local(candidate));
        let mut visible: Vec<&Candidate<'a>> = Vec::new();
        for candidate in &accepted {
            let is_visible = !has_local
                || is_local(candidate)
                || is_in_own_header(candidate)
                // Defined in a third file, and declared in the header.
                || (!is_local_call
                    && accepted.iter().any(|declared| {
                        is_in_own_header(declared) && declared.has_same_parameters(candidate)
                    }));
            if is_visible {
                visible.push(candidate);
            }
        }
        // The file may include the declaration indirectly. Only a qualified
        // name is certain then: the function that a plain call would reach may
        // belong to another class or program.
        if visible.is_empty() && is_qualified {
            visible = accepted;
        }
        let nodes: Vec<&Node> = visible.iter().map(|candidate| candidate.node).collect();
        // A template is no target for a call edge, but the call may mean it.
        let has_template = nodes.iter().any(|node| node.kind == NodeKind::Template);
        if has_template || is_overloaded(&visible) {
            return Overloads::Tied(nodes);
        }
        if visible
            .iter()
            .all(|candidate| candidate.fit(arguments, &candidates) == Fit::Unknown)
        {
            return Overloads::None;
        }
        self.cpp_definition(uref, &nodes)
            .map_or(Overloads::None, |node| {
                Overloads::One(node, ResolvedBy::QualifiedMatch)
            })
    }

    /// Every function with the called name that the caller's file could reach.
    fn cpp_candidates_by_name(&self, uref: &UnresolvedRef, name: &str) -> Vec<Candidate<'a>> {
        self.name_cache
            .get(name)
            .into_iter()
            .flatten()
            .filter(|node| {
                is_cpp_family(&node.file_path)
                    && !is_private_to_other_file(node, &uref.file_path)
                    && (node.kind == NodeKind::Template || self.is_candidate(uref, node))
            })
            .map(|node| Candidate::new(node))
            .collect()
    }

    /// Selects the function that a call by name alone means. This covers an
    /// inherited member and a name from a `using` directive.
    ///
    /// `pool` holds the functions to choose from, and `named` all with that
    /// name. Two overloads declared on one line share a node ID, so the nodes
    /// themselves are compared.
    fn select_cpp_overload_by_name(
        &self,
        uref: &UnresolvedRef,
        arguments: Option<usize>,
        pool: &[&'a Node],
        named: &[Candidate<'a>],
    ) -> Overloads<'a> {
        let is_common = CROSS_FILE_BLOCKLIST.contains(&simple_ref_name(&uref.reference_name));
        let pool: Vec<&Candidate<'a>> = named
            .iter()
            .filter(|candidate| pool.iter().any(|node| ptr::eq(*node, candidate.node)))
            .filter(|candidate| !is_common || candidate.node.file_path == uref.file_path)
            .collect();
        let Some(first) = pool.first() else {
            return Overloads::None;
        };
        let has_template = pool
            .iter()
            .any(|candidate| candidate.node.kind == NodeKind::Template);
        let mut definitions = pool
            .iter()
            .filter(|candidate| is_definition(candidate.node))
            .map(|candidate| candidate.node.file_path.as_str());
        // Unrelated programs in one project may define the same function.
        let is_defined_twice = definitions
            .next()
            .is_some_and(|file| definitions.any(|other| other != file));
        if has_template
            || is_defined_twice
            || pool
                .iter()
                .any(|candidate| !first.is_same_function(candidate))
        {
            return Overloads::Tied(pool.iter().map(|candidate| candidate.node).collect());
        }
        if pool
            .iter()
            .all(|candidate| candidate.fit(arguments, named) == Fit::Unknown)
        {
            return Overloads::None;
        }
        let nodes: Vec<&Node> = named
            .iter()
            .filter(|candidate| {
                candidate.node.kind != NodeKind::Template && first.is_same_function(candidate)
            })
            .map(|candidate| candidate.node)
            .collect();
        self.cpp_definition(uref, &nodes)
            .map_or(Overloads::None, |node| {
                Overloads::One(node, ResolvedBy::ExactMatch)
            })
    }

    /// Whether the caller is known to be no member of a class.
    fn is_free_function(&self, uref: &UnresolvedRef) -> bool {
        let Some(caller) = self
            .node_id_cache
            .get(uref.from_node_id.as_str())
            .filter(|caller| caller.kind == NodeKind::Function)
        else {
            return false;
        };
        let name = scoped_name(caller);
        let Some((scope, _)) = name.rsplit_once("::") else {
            return true;
        };
        // `void ns::f()` outside of `namespace ns` may define a member of a
        // class `ns`.
        caller
            .parent_id
            .as_deref()
            .and_then(|parent| self.node_id_cache.get(parent))
            .is_some_and(|parent| {
                let namespace = scoped_name(parent);
                let namespace = namespace.trim_end_matches(UNNAMED_NAMESPACE);
                parent.kind == NodeKind::Namespace && namespace.trim_end_matches("::") == scope
            })
    }

    /// Whether `node` is declared in the body of a class.
    fn is_member(&self, node: &Node) -> bool {
        let is_in_class = |node: &Node| {
            matches!(
                node.kind,
                NodeKind::Method | NodeKind::AbstractMethod | NodeKind::Constructor
            )
        };
        is_in_class(node)
            || self
                .name_cache
                .get(node.name.as_str())
                .into_iter()
                .flatten()
                .any(|other| is_in_class(other) && scoped_name(other) == scoped_name(node))
    }

    /// The node to link among the declarations and definitions of one
    /// function: its definition, if the graph has one, nearest to the call.
    fn cpp_definition(&self, uref: &UnresolvedRef, nodes: &[&'a Node]) -> Option<&'a Node> {
        // A class in a source file is private to it, so a definition of the
        // same name in another file belongs to another class.
        let is_private_class = !is_header_path(&uref.file_path)
            && nodes
                .iter()
                .any(|node| node.file_path == uref.file_path && node.kind != NodeKind::Function);
        let mut reachable: Vec<&'a Node> = nodes
            .iter()
            .copied()
            .filter(|node| !is_private_class || node.file_path == uref.file_path)
            .collect();
        let mut definitions = reachable.iter().filter(|node| is_definition(node));
        if let Some(first) = definitions.next() {
            // With one definition for each platform, only the declaration is
            // certain.
            let is_certain = definitions.all(|other| other.file_path == first.file_path)
                || reachable
                    .iter()
                    .any(|node| is_definition(node) && node.file_path == uref.file_path);
            let has_declaration = reachable.iter().any(|node| !is_definition(node));
            if is_certain || !has_declaration {
                reachable.retain(|node| is_definition(node));
            } else {
                reachable.retain(|node| !is_definition(node));
            }
        }
        let mut best: Option<(i64, &'a Node)> = None;
        for node in reachable {
            let score = Self::score_candidate(uref, node, &self.import_index);
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, node));
            }
        }
        best.map(|(_, node)| node)
    }
}

fn resolved(
    uref: &UnresolvedRef,
    node: &Node,
    resolved_by: ResolvedBy,
    confidence: f64,
) -> ResolvedRef {
    ResolvedRef {
        original: uref.clone(),
        target_node_id: node.id.clone(),
        confidence,
        resolved_by: resolved_by.as_str().to_string(),
    }
}

/// Whether `path` is C++, a dialect of it, or a header that may be C++.
pub(super) fn is_cpp_family(path: &str) -> bool {
    is_c_family(lang_from_path(path))
        || matches!(path.rsplit('.').next(), Some("cu" | "cuh" | "metal"))
}

/// The qualified name of `node` as code outside its file spells it.
fn scoped_name(node: &Node) -> Cow<'_, str> {
    let name = qualified_name_without_file_prefix(node);
    if name.contains(UNNAMED_NAMESPACE) {
        Cow::Owned(name.replace(&format!("{UNNAMED_NAMESPACE}::"), ""))
    } else {
        Cow::Borrowed(name)
    }
}

/// `operator+` or `operator()`, but no name that only starts alike.
fn is_operator_name(name: &str) -> bool {
    name.strip_prefix("operator")
        .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
}

/// Whether `node` is a function that only its own source file can call: a
/// `static` one, or one in an unnamed namespace.
fn is_private_to_other_file(node: &Node, file: &str) -> bool {
    let is_source_file = matches!(
        node.file_path.rsplit('.').next(),
        Some("c" | "cc" | "cpp" | "cxx" | "c++" | "cu" | "m" | "mm" | "metal")
    );
    is_source_file
        && node.file_path != file
        && ((node.kind == NodeKind::Function && node.visibility == Visibility::Private)
            || node
                .qualified_name
                .contains(&format!("::{UNNAMED_NAMESPACE}::")))
}

/// Whether a qualified name that matches no scope in the graph names nothing
/// in it: a global function (`::close`) or a member of `std`. Only a standard
/// library has names like `std::__throw`, and it often opens `std` with a
/// macro.
fn is_outside_graph(spelling: &str) -> bool {
    spelling.rsplit_once("::").is_some_and(|(qualifier, name)| {
        qualifier.is_empty()
            || (!name.starts_with('_')
                && qualifier
                    .split("::")
                    .any(|segment| segment == STD_NAMESPACE))
    })
}

/// Whether the function `name` can be reached as `path`: by its whole name,
/// or by the end of it that still names its class or namespace. A definition
/// after `using namespace cv` lacks the `cv` that its declaration has.
fn names_function(name: &str, path: &str) -> bool {
    name == path
        || (path.contains("::")
            && name
                .strip_suffix(path)
                .is_some_and(|outer| outer.ends_with("::")))
}

/// Whether `node` is a function with a body outside a class.
///
/// The extractor stores a prototype without metrics, while the name of a
/// definition alone counts as an operand.
fn is_definition(node: &Node) -> bool {
    node.kind == NodeKind::Function && node.total_operands > 0
}

/// Whether `candidates` are more than one function. One declaration and one
/// definition count as one function even when they spell a type differently.
fn is_overloaded(candidates: &[&Candidate<'_>]) -> bool {
    [true, false].into_iter().any(|definitions| {
        let mut same_role = candidates
            .iter()
            .filter(|candidate| is_definition(candidate.node) == definitions);
        same_role
            .next()
            .is_some_and(|first| same_role.any(|other| !first.has_same_parameters(other)))
    })
}
