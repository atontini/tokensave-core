//! Resolves C++ calls by the caller's scope and the argument count.
//!
//! A C++ function usually has two nodes, its declaration in a header and its
//! definition in a source file, and it may share its name with overloads.
//! Both nodes carry the same qualified name, so a call is matched against the
//! qualified names visible from the caller's scope and then led to the
//! definition.

use std::borrow::Cow;

use super::{
    is_c_family, is_header_path, is_unsupported_declaration, lang_from_path, path_scope,
    qualified_name_without_file_prefix, simple_ref_name, Reachability, CROSS_FILE_BLOCKLIST,
    PATH_TAIL_MATCH, SCORED_MATCH_CONFIDENCE,
};
use super::{
    AmbiguousCall, Node, NodeKind, ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef,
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
        let parameters = node
            .signature
            .as_deref()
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
    /// (`void Foo::run(int a)`) are unknown.
    fn fit(&self, arguments: usize, all: &[Self]) -> Fit {
        let Some(parameters) = &self.parameters else {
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
        arguments: usize,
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
        arguments: usize,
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
        arguments: usize,
        spelling: &str,
    ) -> Option<AmbiguousCall> {
        let nodes = match self.find_cpp_overloads(uref, arguments, spelling) {
            Overloads::Tied(nodes) => nodes,
            Overloads::OutOfScope if !is_outside_graph(spelling) => {
                let name = simple_ref_name(spelling);
                match self.cpp_overload_by_name(uref, arguments, name) {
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
        let mut in_scope = self.cpp_functions_in_scope(uref, &uref.reference_name);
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
        arguments: usize,
        spelling: &str,
    ) -> Overloads<'a> {
        let in_scope = self.cpp_functions_in_scope(uref, spelling);
        if !in_scope.is_empty() {
            return self.select_cpp_overload(uref, arguments, &in_scope);
        }
        if spelling.contains("::") {
            return Overloads::OutOfScope;
        }
        self.cpp_overload_by_name(uref, arguments, spelling)
    }

    /// The functions named by `spelling` in the innermost scope of the caller
    /// that declares one, templates included.
    ///
    /// Inside `cv::OpA::run`, a call of `merge` looks for `cv::OpA::merge`,
    /// then `cv::merge`, then `merge`, as C++ does.
    fn cpp_functions_in_scope(&self, uref: &UnresolvedRef, spelling: &str) -> Vec<&'a Node> {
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
                cpp_overloads::is_overloadable(&node.kind) && is_cpp_family(&node.file_path)
            })
            .map(|node| (*node, scoped_name(node)))
            .collect();
        if named.is_empty() {
            return Vec::new();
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
                return found;
            }
        }
    }

    /// Selects the function that a call means from the ones in scope.
    fn select_cpp_overload(
        &self,
        uref: &UnresolvedRef,
        arguments: usize,
        in_scope: &[&'a Node],
    ) -> Overloads<'a> {
        let candidates: Vec<Candidate<'a>> =
            in_scope.iter().map(|node| Candidate::new(node)).collect();
        let is_local = |candidate: &Candidate<'_>| candidate.node.file_path == uref.file_path;
        // A header belongs to the caller's file when it declares one of the
        // functions defined there. Only its other declarations are certain to
        // be visible to the caller.
        let is_in_related_header = |candidate: &Candidate<'_>| {
            let path = candidate.node.file_path.as_str();
            is_header_path(path)
                && candidates.iter().any(|declared| {
                    declared.node.file_path == path
                        && candidates
                            .iter()
                            .any(|local| is_local(local) && local.has_same_parameters(declared))
                })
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
                || is_in_related_header(candidate)
                // Defined in a third file, and declared in the header.
                || (!is_local_call
                    && accepted.iter().any(|declared| {
                        is_in_related_header(declared) && declared.has_same_parameters(candidate)
                    }));
            if is_visible {
                visible.push(candidate);
            }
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

    /// Selects among all functions with the called name. This covers an
    /// inherited member and a name from a `using` directive.
    fn cpp_overload_by_name(
        &self,
        uref: &UnresolvedRef,
        arguments: usize,
        name: &str,
    ) -> Overloads<'a> {
        let named: Vec<Candidate<'a>> = self
            .name_cache
            .get(name)
            .into_iter()
            .flatten()
            .filter(|node| self.is_candidate(uref, node))
            .map(|node| Candidate::new(node))
            .collect();
        let is_certain = |node: &Node| {
            named.iter().any(|candidate| {
                candidate.node.id == node.id && candidate.fit(arguments, &named) == Fit::Yes
            })
        };
        let accepted: Vec<&Node> = named
            .iter()
            .filter(|candidate| candidate.fit(arguments, &named) != Fit::No)
            .map(|candidate| candidate.node)
            .collect();
        if let [only] = accepted.as_slice() {
            let is_reliable =
                only.file_path == uref.file_path || !CROSS_FILE_BLOCKLIST.contains(&name);
            return if is_reliable && is_certain(only) {
                Overloads::One(only, ResolvedBy::ExactMatch)
            } else {
                Overloads::None
            };
        }
        if CROSS_FILE_BLOCKLIST.contains(&name) {
            return Overloads::None;
        }
        let winners = Self::find_best_matches(uref, &accepted, &self.import_index);
        let mut nodes = accepted
            .iter()
            .copied()
            .filter(|node| winners.iter().any(|winner| winner.id == node.id));
        match (nodes.next(), nodes.next()) {
            (Some(best), None) => {
                if !is_certain(best)
                    || is_unsupported_declaration(uref, best, &accepted, &self.node_id_cache)
                {
                    Overloads::None
                } else {
                    Overloads::One(best, ResolvedBy::ExactMatchScored)
                }
            }
            (Some(first), Some(second)) => {
                Overloads::Tied([first, second].into_iter().chain(nodes).collect())
            }
            (None, _) => Overloads::None,
        }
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
        if reachable.iter().any(|node| is_definition(node)) {
            reachable.retain(|node| is_definition(node));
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

/// Whether a qualified name that matches no scope in the graph names nothing
/// in it: a global function (`::close`) or a member of `std`.
fn is_outside_graph(spelling: &str) -> bool {
    spelling.rsplit_once("::").is_some_and(|(qualifier, _)| {
        qualifier.is_empty()
            || qualifier
                .split("::")
                .any(|segment| segment == STD_NAMESPACE)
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
