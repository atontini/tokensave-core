/// Tree-sitter based C++ source code extractor.
///
/// Parses C++ source files and emits nodes and edges for the code graph.
/// Handles `.cpp`, `.cc`, `.cxx`, `.hpp`, `.hxx`, `.hh`, `.inl`, `.ipp`, `.tcc` files.
use std::collections::HashMap;
use std::mem;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::extraction::complexity::{count_complexity, CPP_COMPLEXITY};
use crate::extraction::cpp_overloads;
use crate::extraction::ts_state::{extension_ref, find_child_by_kind, has_child_kind};
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Extracts code graph nodes and edges from C++ source files using tree-sitter.
pub struct CppExtractor;

/// The function that a declarator names (`cv::OpA::run` in
/// `void cv::OpA::run(int a)`).
struct DeclaredFunction<'tree> {
    /// The scope written before the name (`cv::OpA`), without template
    /// arguments. `None` for an unqualified name.
    scope: Option<String>,
    /// Whether the name starts at the global namespace (`::cv::run`).
    is_global: bool,
    name: String,
    /// The declarator that spells the name.
    declarator: TsNode<'tree>,
}

/// An argument that is a name or a call by name.
struct PossibleMacro {
    name: String,
    is_call: bool,
}

/// A call by plain or qualified name.
struct CountedCall {
    /// Index of the call's reference in `ExtractionState::unresolved_refs`.
    reference: usize,
    /// `None` when a parameter pack takes part.
    arguments: Option<usize>,
    /// Names among the arguments that may be macros.
    possible_macros: Vec<PossibleMacro>,
    /// The callee, with an operator in the form of its node's name.
    spelling: String,
    is_operator: bool,
}

/// Whether `name` looks like a macro: `MAX_SIZE`, but no template parameter
/// like `T`.
fn is_macro_name(name: &str) -> bool {
    name.len() > 1
        && name.contains(|c: char| c.is_ascii_uppercase())
        && !name.contains(|c: char| c.is_ascii_lowercase())
}

/// Internal state used during AST traversal.
struct ExtractionState {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    unresolved_refs: Vec<UnresolvedRef>,
    counted_calls: Vec<CountedCall>,
    /// Whether each macro of this file may stand for several arguments.
    macros: HashMap<String, bool>,
    errors: Vec<String>,
    /// Stack of (name, `node_id`) for building qualified names and parent edges.
    node_stack: Vec<(String, String)>,
    file_path: String,
    source: Vec<u8>,
    timestamp: u64,
    /// Current access specifier visibility inside a class/struct body.
    access_specifier: Visibility,
    /// Tracks class nesting depth (for inner classes).
    class_depth: usize,
    /// True if currently inside a `class` (default private), false if inside a `struct` (default public).
    in_class_default_private: bool,
}

impl ExtractionState {
    fn new(file_path: &str, source: &str) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
            unresolved_refs: Vec::new(),
            counted_calls: Vec::new(),
            macros: HashMap::new(),
            errors: Vec::new(),
            node_stack: Vec::new(),
            file_path: file_path.to_string(),
            source: source.as_bytes().to_vec(),
            timestamp,
            access_specifier: Visibility::Private,
            class_depth: 0,
            in_class_default_private: true,
        }
    }

    /// Returns the current qualified name prefix from the node stack.
    fn qualified_prefix(&self) -> String {
        crate::extraction::ts_state::scoped_qualified_name(&self.file_path, &self.node_stack)
    }

    /// Returns the current parent node ID, or None if at file root level.
    fn parent_node_id(&self) -> Option<&str> {
        self.node_stack.last().map(|(_, id)| id.as_str())
    }

    /// Gets the text of a tree-sitter node from the source.
    fn node_text(&self, node: TsNode<'_>) -> String {
        node.utf8_text(&self.source)
            .unwrap_or("<invalid utf8>")
            .to_string()
    }
}

impl CppExtractor {
    /// Extract code graph nodes and edges from a C++ source file.
    pub fn extract_source(file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        // Space-for-byte, so every offset below still addresses the real file.
        let blanked = crate::extraction::c_api_macro::blank_declaration_macros(source);
        let source = blanked.as_deref().unwrap_or(source);
        let mut state = ExtractionState::new(file_path, source);

        let tree = match Self::parse_source(source) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return Self::build_result(state, start);
            }
        };

        // Create the File root node.
        let file_node = Node {
            id: generate_node_id(file_path, &NodeKind::File, file_path, 0),
            kind: NodeKind::File,
            name: file_path.to_string(),
            qualified_name: file_path.to_string(),
            file_path: file_path.to_string(),
            start_line: 0,
            attrs_start_line: 0,
            end_line: source.lines().count().saturating_sub(1) as u32,
            start_column: 0,
            end_column: 0,
            signature: None,
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        let file_node_id = file_node.id.clone();
        state.nodes.push(file_node);
        state.node_stack.push((file_path.to_string(), file_node_id));

        // Walk the AST.
        let root = tree.root_node();
        Self::visit_children(&mut state, root);

        state.node_stack.pop();
        Self::record_overload_evidence(&mut state);

        Self::build_result(state, start)
    }

    /// Parse source code into a tree-sitter AST.
    fn parse_source(source: &str) -> Result<Tree, String> {
        let mut parser = Parser::new();
        let language = crate::extraction::ts_provider::language("cpp");
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load C++ grammar: {e}"))?;
        parser
            .parse(source, None)
            .ok_or_else(|| "tree-sitter parse returned None".to_string())
    }

    /// Visit all children of a node.
    fn visit_children(state: &mut ExtractionState, node: TsNode<'_>) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                Self::visit_node(state, child);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Visit a single AST node, dispatching on its type.
    fn visit_node(state: &mut ExtractionState, node: TsNode<'_>) {
        match node.kind() {
            "function_definition" => Self::visit_function_definition(state, node),
            "declaration" => Self::visit_declaration(state, node),
            "type_definition" => Self::visit_type_definition(state, node),
            "class_specifier" => Self::visit_class_specifier(state, node),
            "struct_specifier" => Self::visit_struct_specifier(state, node),
            "union_specifier" => Self::visit_standalone_union(state, node),
            "enum_specifier" => Self::visit_standalone_enum(state, node),
            "namespace_definition" => Self::visit_namespace(state, node),
            "template_declaration" => Self::visit_template(state, node),
            "using_declaration" => Self::visit_using_declaration(state, node),
            "alias_declaration" => Self::visit_alias_declaration(state, node),
            "preproc_def" => {
                Self::record_macro(state, node);
                Self::visit_preproc_def(state, node);
            }
            "preproc_function_def" => Self::record_macro(state, node),
            "preproc_include" => Self::visit_preproc_include(state, node),
            "access_specifier" => Self::visit_access_specifier(state, node),
            // Both `extern "C" void foo() {}` and `extern "C" { ... }` parse
            // as `linkage_specification`, which carries no symbol itself --
            // unwrap it so the wrapped declaration(s) get visited.
            // `declaration_list` (the block form's body) only reaches here
            // via `extern "C"`; namespaces already unwrap their own
            // `declaration_list` before dispatch, so this can't double-visit
            // them.
            //
            // A preprocessor conditional likewise carries no symbol itself
            // while its body does. Without it every declaration inside an
            // `#if` / `#ifdef` is invisible -- which silently drops whole
            // files: the `#ifndef FOO_H` include-guard idiom wraps an entire
            // header, and build-config guards (`#if !NDEBUG` and friends)
            // wrap entire .cpp files. Both arms of an `#if/#else` are
            // extracted: deciding which one compiles needs a preprocessor,
            // and dropping both is strictly worse than reporting a symbol
            // that some configuration excludes.
            "linkage_specification"
            | "declaration_list"
            | "preproc_if"
            | "preproc_ifdef"
            | "preproc_else"
            | "preproc_elif"
            | "preproc_elifdef" => Self::visit_children(state, node),
            _ => {
                // For other node types, skip. Comments are picked up as docstrings.
            }
        }
    }

    // -------------------------------------------------------
    // function_definition (top-level or inside class body)
    // -------------------------------------------------------

    /// Extract a function definition (has a body).
    fn visit_function_definition(state: &mut ExtractionState, node: TsNode<'_>) {
        let in_class = state.class_depth > 0;
        let declared = Self::declared_function(state, node);

        // Check for constructor / destructor
        if in_class {
            if Self::is_constructor(state, node) {
                Self::visit_constructor(state, node);
                return;
            }
            if Self::is_destructor(state, node) {
                Self::visit_destructor(state, node);
                return;
            }
        }

        let is_static = Self::has_storage_class(state, node, "static");
        let is_pure_virtual = Self::is_pure_virtual(state, node);

        let visibility = if in_class {
            state.access_specifier.clone()
        } else if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        let qualified_name = Self::function_qualified_name(state, declared.as_ref());
        let name = declared.as_ref().map_or_else(
            || "<anonymous>".to_string(),
            |declared| declared.name.clone(),
        );
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;

        let kind = if in_class {
            if is_pure_virtual {
                NodeKind::AbstractMethod
            } else {
                NodeKind::Method
            }
        } else {
            NodeKind::Function
        };

        let id = generate_node_id(&state.file_path, &kind, &name, start_line);
        let metrics = count_complexity(node, &CPP_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // An out-of-line definition (`void Foo::own() {}`) belongs to `Foo`:
        // link it there, so callers and impact reach the class. The
        // god-class count does not double it with the in-class declaration.
        if !in_class {
            if let Some(declared) = &declared {
                if let Some(r) = declared.scope.as_deref().and_then(|scope| {
                    extension_ref(&id, scope, &[], declared.declarator, &state.file_path)
                }) {
                    state.unresolved_refs.push(r);
                }
            }
        }

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_annotations(state, node, &id);

        // Extract call sites from the function body.
        if let Some(body) = find_child_by_kind(node, "compound_statement") {
            Self::extract_call_sites(state, body, &id);
        }
    }

    /// Check if a `function_definition` is a constructor.
    fn is_constructor(state: &ExtractionState, node: TsNode<'_>) -> bool {
        let name = Self::extract_function_name(state, node);
        if let Some(name) = &name {
            if let Some((class_name, _)) = state.node_stack.last() {
                if name == class_name {
                    return true;
                }
            }
        }
        false
    }

    /// Check if a `function_definition` is a destructor.
    fn is_destructor(state: &ExtractionState, node: TsNode<'_>) -> bool {
        let name = Self::extract_function_name(state, node);
        if let Some(name) = &name {
            if name.starts_with('~') {
                return true;
            }
        }
        Self::find_descendant_by_kind(node, "destructor_name").is_some()
    }

    /// Visit a constructor definition.
    fn visit_constructor(state: &mut ExtractionState, node: TsNode<'_>) {
        let name =
            Self::extract_function_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Constructor, &name, start_line);
        let metrics = count_complexity(node, &CPP_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Constructor,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        if let Some(body) = find_child_by_kind(node, "compound_statement") {
            Self::extract_call_sites(state, body, &id);
        }
    }

    /// Visit a destructor definition.
    fn visit_destructor(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_function_name(state, node)
            .unwrap_or_else(|| Self::extract_destructor_name(state, node));
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Method, &name, start_line);
        let metrics = count_complexity(node, &CPP_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Method,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        if let Some(body) = find_child_by_kind(node, "compound_statement") {
            Self::extract_call_sites(state, body, &id);
        }
    }

    /// Extract the destructor name from a node.
    fn extract_destructor_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        if let Some(dtor) = Self::find_descendant_by_kind(node, "destructor_name") {
            return state.node_text(dtor);
        }
        if let Some((class_name, _)) = state.node_stack.last() {
            return format!("~{class_name}");
        }
        "~<unknown>".to_string()
    }

    /// The function that `node`, a definition or a declaration, declares.
    fn declared_function<'tree>(
        state: &ExtractionState,
        node: TsNode<'tree>,
    ) -> Option<DeclaredFunction<'tree>> {
        let declarator = Self::function_name_declarator(node)?;
        let mut is_global = false;
        let mut scope: Vec<String> = Vec::new();
        let mut leaf = declarator;
        // `A::B::run` nests: the scope `A`, then the name `B::run`.
        while leaf.kind() == "qualified_identifier" {
            // An unknown macro before a definition makes the parser read
            // `type name` as `type::name`, with the `::` missing, and
            // `type A::name` as `type::name`, with `A` as an error. All before
            // is the return type then.
            let separator = Self::scope_separator(leaf);
            if separator.is_none() || find_child_by_kind(leaf, "ERROR").is_some() {
                scope.clear();
                is_global = false;
            }
            if let Some(separator) = separator {
                let text = &state.source[leaf.start_byte()..separator.start_byte()];
                match Self::scope_segment(&String::from_utf8_lossy(text)) {
                    Some(segment) => scope.push(segment),
                    None => is_global |= scope.is_empty(),
                }
            }
            leaf = leaf.child_by_field_name("name")?;
        }
        let name = match leaf.kind() {
            "template_function" | "template_method" => {
                state.node_text(leaf.child_by_field_name("name")?)
            }
            "operator_name" => Self::operator_name(&state.node_text(leaf)),
            "operator_cast" => Self::conversion_operator_name(state, leaf),
            _ => state.node_text(leaf),
        };
        Some(DeclaredFunction {
            scope: (!scope.is_empty()).then(|| scope.join("::")),
            is_global,
            name,
            declarator,
        })
    }

    /// Finds the declarator that spells the name of the function that `node`
    /// declares.
    fn function_name_declarator(node: TsNode<'_>) -> Option<TsNode<'_>> {
        // A conversion operator has no function declarator of its own, and its
        // body may have others.
        if let Some(declarator) = node.child_by_field_name("declarator") {
            let is_conversion = match declarator.kind() {
                "operator_cast" => true,
                "qualified_identifier" => {
                    Self::find_descendant_by_kind(declarator, "operator_cast").is_some()
                }
                _ => false,
            };
            if is_conversion {
                return Some(declarator);
            }
        }
        let mut outer = Self::find_descendant_by_kind(node, "function_declarator")?;
        loop {
            let inner = outer
                .child_by_field_name("declarator")
                .or_else(|| Self::unnamed_inner_declarator(outer))?;
            match inner.kind() {
                "identifier"
                | "field_identifier"
                | "type_identifier"
                | "destructor_name"
                | "operator_name"
                | "template_function"
                | "template_method"
                | "qualified_identifier" => return Some(inner),
                // `WRAP(open)(int fd)`: only the macro knows the name.
                "function_declarator" if outer.kind() == "function_declarator" => return None,
                _ => outer = inner,
            }
        }
    }

    /// The declarator inside a reference or parenthesized declarator, for
    /// which the grammar has no field.
    fn unnamed_inner_declarator(node: TsNode<'_>) -> Option<TsNode<'_>> {
        let mut cursor = node.walk();
        let inner = node.named_children(&mut cursor).find(|child| {
            child.kind().ends_with("declarator")
                || matches!(
                    child.kind(),
                    "identifier" | "field_identifier" | "qualified_identifier" | "operator_name"
                )
        });
        inner
    }

    /// The `::` that ends the scope of `qualified`, if the source has it.
    fn scope_separator(qualified: TsNode<'_>) -> Option<TsNode<'_>> {
        let mut cursor = qualified.walk();
        let separator = qualified
            .children(&mut cursor)
            .find(|child| child.kind() == "::" && !child.is_missing());
        separator
    }

    /// One scope segment without its template arguments (`Vec` for `Vec<T>`).
    ///
    /// Only the last word counts: error recovery around CUDA qualifiers can
    /// fold the return type into the scope (`void Foo` in
    /// `__device__ void Foo::own()`).
    fn scope_segment(text: &str) -> Option<String> {
        let mut depth = 0usize;
        let plain: String = text
            .chars()
            .filter(|c| match c {
                '<' => {
                    depth += 1;
                    false
                }
                '>' => {
                    depth = depth.saturating_sub(1);
                    false
                }
                _ => depth == 0,
            })
            .collect();
        plain.split_whitespace().last().map(str::to_string)
    }

    /// `operator==` for `operator ==`, and `operator new` for `operator  new`.
    fn operator_name(text: &str) -> String {
        const KEYWORD: &str = "operator";
        let symbol = text.trim().strip_prefix(KEYWORD).unwrap_or(text).trim();
        if symbol.starts_with(|c: char| c.is_alphabetic()) {
            let symbol = crate::extraction::collapse_ws(symbol);
            format!("{KEYWORD} {symbol}")
        } else {
            let symbol: String = symbol.split_whitespace().collect();
            format!("{KEYWORD}{symbol}")
        }
    }

    /// `operator bool` for the declarator `operator bool() const`.
    fn conversion_operator_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        let end = Self::find_descendant_by_kind(node, "abstract_function_declarator")
            .map_or(node.end_byte(), |parameters| parameters.start_byte());
        let text = String::from_utf8_lossy(&state.source[node.start_byte()..end]);
        crate::extraction::collapse_ws(text.trim())
    }

    /// The qualified name of a function declared where the traversal stands.
    ///
    /// The scope in its declarator continues the enclosing namespaces:
    /// `void OpA::run()` inside `namespace cv` is `cv::OpA::run`. A class body
    /// declares its own members, so a scope adds nothing there.
    fn function_qualified_name(
        state: &ExtractionState,
        declared: Option<&DeclaredFunction<'_>>,
    ) -> String {
        let Some(declared) = declared else {
            return format!("{}::<anonymous>", state.qualified_prefix());
        };
        let name = &declared.name;
        if state.class_depth > 0 {
            return format!("{}::{name}", state.qualified_prefix());
        }
        let prefix = if declared.is_global {
            state.file_path.clone()
        } else {
            state.qualified_prefix()
        };
        match &declared.scope {
            Some(scope) => format!("{prefix}::{scope}::{name}"),
            None => format!("{prefix}::{name}"),
        }
    }

    /// Extract the function name from a `function_definition` or declaration node.
    fn extract_function_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        Self::declared_function(state, node).map(|declared| declared.name)
    }

    /// Extract the function signature (everything except the body).
    fn extract_function_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let mut function = node;
        while function.kind() == "template_declaration" {
            let Some(inner) = find_child_by_kind(function, "template_declaration")
                .or_else(|| find_child_by_kind(function, "function_definition"))
            else {
                break;
            };
            function = inner;
        }
        let body = function
            .child_by_field_name("body")
            .or_else(|| find_child_by_kind(function, "compound_statement"));
        let text = Self::text_without_comments(
            state,
            node,
            body.map_or(node.end_byte(), |body| body.start_byte()),
        );
        // The body of `Foo::Foo() try { ... }` is no field of the definition.
        let text = match text.find('{') {
            Some(brace) if body.is_none() && function.kind() == "function_definition" => {
                &text[..brace]
            }
            _ => text.as_str(),
        };
        crate::extraction::collapse_ws(text.trim().trim_end_matches(';').trim())
    }

    /// The source of `node` up to the byte `end`, with a space for each
    /// comment: a signature is one line, where `//` would hide its rest.
    fn text_without_comments(state: &ExtractionState, node: TsNode<'_>, end: usize) -> String {
        let mut text = Vec::with_capacity(end - node.start_byte());
        let mut copied = node.start_byte();
        let mut pending = vec![node];
        while let Some(current) = pending.pop() {
            if current.start_byte() >= end {
                continue;
            }
            if current.kind() == "comment" {
                text.extend_from_slice(&state.source[copied..current.start_byte()]);
                text.push(b' ');
                copied = current.end_byte();
                continue;
            }
            let mut cursor = current.walk();
            let children: Vec<TsNode<'_>> = current.children(&mut cursor).collect();
            pending.extend(children.into_iter().rev());
        }
        if copied < end {
            text.extend_from_slice(&state.source[copied..end]);
        }
        String::from_utf8_lossy(&text).into_owned()
    }

    // -------------------------------------------------------
    // declaration
    // -------------------------------------------------------

    /// Visit a declaration node.
    fn visit_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let in_class = state.class_depth > 0;

        // Check for class/struct/union/enum specifiers inside the declaration
        if has_child_kind(node, "class_specifier")
            || has_child_kind(node, "struct_specifier")
            || has_child_kind(node, "union_specifier")
            || has_child_kind(node, "enum_specifier")
        {
            Self::visit_children(state, node);
            return;
        }

        // Check if this is a function prototype
        if Self::find_descendant_by_kind(node, "function_declarator").is_some() {
            if in_class {
                Self::visit_class_method_declaration(state, node);
            } else {
                Self::visit_function_prototype(state, node);
            }
            return;
        }

        // If inside a class, treat as a field declaration
        if in_class {
            Self::visit_field_declaration_from_declaration(state, node);
            return;
        }

        // Otherwise, treat as a global variable
        Self::visit_global_variable(state, node);
    }

    /// Visit a method declaration (prototype) inside a class body.
    fn visit_class_method_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_pure_virtual = Self::is_pure_virtual(state, node);

        // `friend T* make<T>();` names a specialization of a function outside
        // the class, not a member.
        let is_friend_specialization = node
            .parent()
            .is_some_and(|parent| parent.kind() == "friend_declaration")
            && Self::function_name_declarator(node)
                .is_some_and(|declarator| declarator.kind() == "template_function");
        let name = Self::extract_function_name(state, node)
            .filter(|_| !is_friend_specialization)
            .unwrap_or_else(|| "<anonymous>".to_string());

        // Check if constructor
        if let Some((class_name, _)) = state.node_stack.last() {
            if name == *class_name {
                let signature = Some(Self::extract_function_signature(state, node));
                let docstring = Self::extract_docstring(state, node);
                let start_line = node.start_position().row as u32;
                let end_line = node.end_position().row as u32;
                let start_column = node.start_position().column as u32;
                let end_column = node.end_position().column as u32;
                let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
                let id =
                    generate_node_id(&state.file_path, &NodeKind::Constructor, &name, start_line);

                let metrics = count_complexity(node, &CPP_COMPLEXITY, &state.source);
                let graph_node = Node {
                    id: id.clone(),
                    kind: NodeKind::Constructor,
                    name,
                    qualified_name,
                    file_path: state.file_path.clone(),
                    start_line,
                    attrs_start_line: start_line,
                    end_line,
                    start_column,
                    end_column,
                    signature,
                    docstring,
                    visibility: state.access_specifier.clone(),
                    is_async: false,
                    branches: metrics.branches,
                    loops: metrics.loops,
                    returns: metrics.returns,
                    max_nesting: metrics.max_nesting,
                    unsafe_blocks: metrics.unsafe_blocks,
                    unchecked_calls: metrics.unchecked_calls,
                    assertions: metrics.assertions,
                    cognitive_complexity: metrics.cognitive_complexity,
                    distinct_operators: metrics.distinct_operators,
                    distinct_operands: metrics.distinct_operands,
                    total_operators: metrics.total_operators,
                    total_operands: metrics.total_operands,
                    updated_at: state.timestamp,
                    parent_id: None,
                };
                state.nodes.push(graph_node);

                if let Some(parent_id) = state.parent_node_id() {
                    state.edges.push(Edge {
                        source: parent_id.to_string(),
                        target: id,
                        kind: EdgeKind::Contains,
                        line: Some(start_line),
                        resolved_by: None,
                    });
                }
                return;
            }
        }

        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);

        let kind = if is_pure_virtual {
            NodeKind::AbstractMethod
        } else {
            NodeKind::Method
        };

        let id = generate_node_id(&state.file_path, &kind, &name, start_line);
        let metrics = count_complexity(node, &CPP_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_annotations(state, node, &id);
    }

    /// Visit a field-like declaration inside a class body (not a function).
    fn visit_field_declaration_from_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_variable_name(state, node);
        let Some(name) = name else { return };

        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Field, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Field,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: None,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a function prototype (declaration without body).
    fn visit_function_prototype(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_static = Self::has_storage_class(state, node, "static");
        let visibility = if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        let declared = Self::declared_function(state, node);
        let qualified_name = Self::function_qualified_name(state, declared.as_ref());
        let name = declared.map_or_else(|| "<anonymous>".to_string(), |declared| declared.name);
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let id = generate_node_id(&state.file_path, &NodeKind::Function, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Function,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_annotations(state, node, &id);
    }

    /// Extract a global variable declaration.
    fn visit_global_variable(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_static = Self::has_storage_class(state, node, "static");
        let visibility = if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        let Some(name) = Self::extract_variable_name(state, node) else {
            return;
        };

        let text = state.node_text(node);
        let signature = Some(crate::extraction::collapse_ws(
            text.trim().trim_end_matches(';').trim(),
        ));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Static, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Static,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring: None,
            visibility,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a variable name from a declaration node.
    fn extract_variable_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        if let Some(init_decl) = find_child_by_kind(node, "init_declarator") {
            if let Some(name) = Self::declarator_identifier(state, init_decl) {
                return Some(name);
            }
        }
        Self::declarator_identifier(state, node)
    }

    /// Declarators nest, so `const char* const T[]` wraps the identifier twice. `function_declarator`
    /// is deliberately absent - `visit_declaration` routes a prototype before the name is asked.
    fn declarator_identifier(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "identifier" => return Some(state.node_text(child)),
                    "pointer_declarator"
                    | "array_declarator"
                    | "reference_declarator"
                    | "parenthesized_declarator" => {
                        if let Some(name) = Self::declarator_identifier(state, child) {
                            return Some(name);
                        }
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        None
    }

    // -------------------------------------------------------
    // class_specifier
    // -------------------------------------------------------

    /// Visit a class specifier (default visibility: Private).
    fn visit_class_specifier(state: &mut ExtractionState, node: TsNode<'_>) {
        if find_child_by_kind(node, "field_declaration_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_class_node(state, &name, node, docstring, true);
    }

    /// Visit a struct specifier (default visibility: Pub).
    fn visit_struct_specifier(state: &mut ExtractionState, node: TsNode<'_>) {
        if find_child_by_kind(node, "field_declaration_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_struct_node(state, &name, node, docstring);
    }

    /// Create a Class node and walk its body.
    fn create_class_node(
        state: &mut ExtractionState,
        name: &str,
        node: TsNode<'_>,
        docstring: Option<String>,
        default_private: bool,
    ) {
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Class, name, start_line);
        let text = state.node_text(node);
        let signature = text
            .find('{')
            .map(|pos| crate::extraction::collapse_ws(text[..pos].trim()));

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Class,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_annotations(state, node, &id);
        // Extract base classes (inheritance).
        Self::extract_base_classes(state, node, &id);

        // Save and set access specifier state
        let old_access = state.access_specifier.clone();
        let old_in_class_default = state.in_class_default_private;
        let old_depth = state.class_depth;

        state.access_specifier = if default_private {
            Visibility::Private
        } else {
            Visibility::Pub
        };
        state.in_class_default_private = default_private;
        state.class_depth += 1;

        // Walk the class body
        state.node_stack.push((name.to_string(), id.clone()));
        if let Some(body) = find_child_by_kind(node, "field_declaration_list") {
            Self::visit_class_body(state, body);
        }
        state.node_stack.pop();

        // Restore state
        state.access_specifier = old_access;
        state.in_class_default_private = old_in_class_default;
        state.class_depth = old_depth;
    }

    /// Create a Struct node (C++ struct with default public).
    fn create_struct_node(
        state: &mut ExtractionState,
        name: &str,
        node: TsNode<'_>,
        docstring: Option<String>,
    ) {
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Struct, name, start_line);
        let text = state.node_text(node);
        let signature = text
            .find('{')
            .map(|pos| crate::extraction::collapse_ws(text[..pos].trim()));

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Struct,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_annotations(state, node, &id);
        // Extract base classes (inheritance).
        Self::extract_base_classes(state, node, &id);

        // Save and set access specifier state
        let old_access = state.access_specifier.clone();
        let old_in_class_default = state.in_class_default_private;
        let old_depth = state.class_depth;

        state.access_specifier = Visibility::Pub;
        state.in_class_default_private = false;
        state.class_depth += 1;

        // Walk the struct body
        state.node_stack.push((name.to_string(), id.clone()));
        if let Some(body) = find_child_by_kind(node, "field_declaration_list") {
            Self::visit_class_body(state, body);
        }
        state.node_stack.pop();

        // Restore state
        state.access_specifier = old_access;
        state.in_class_default_private = old_in_class_default;
        state.class_depth = old_depth;
    }

    /// Walk the body of a class/struct, handling access specifiers and members.
    fn visit_class_body(state: &mut ExtractionState, body: TsNode<'_>) {
        let mut cursor = body.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "access_specifier" => Self::visit_access_specifier(state, child),
                    "field_declaration" => Self::visit_field_declaration(state, child),
                    "function_definition" => Self::visit_function_definition(state, child),
                    "declaration" => Self::visit_declaration(state, child),
                    "class_specifier" => Self::visit_class_specifier(state, child),
                    "struct_specifier" => Self::visit_struct_specifier(state, child),
                    "union_specifier" => Self::visit_standalone_union(state, child),
                    "enum_specifier" => Self::visit_standalone_enum(state, child),
                    "type_definition" => Self::visit_type_definition(state, child),
                    "alias_declaration" => Self::visit_alias_declaration(state, child),
                    "using_declaration" => Self::visit_using_declaration(state, child),
                    "template_declaration" => Self::visit_template(state, child),
                    // Members of every branch are extracted, as at file scope: deciding which one
                    // compiles needs a preprocessor, and dropping all of them is strictly worse.
                    // A `friend` definition is a member the class body is the only place to find.
                    "preproc_if" | "preproc_ifdef" | "preproc_else" | "preproc_elif"
                    | "preproc_elifdef" | "friend_declaration" => {
                        Self::visit_class_body(state, child);
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Visit a `field_declaration` inside a class/struct body.
    fn visit_field_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        // A nested type arrives wrapped in the field_declaration that declares it, with or without
        // a member of it, so extract the type first, then fall through for the member.
        if let Some(specifier) = find_child_by_kind(node, "enum_specifier") {
            Self::visit_standalone_enum(state, specifier);
        }
        if let Some(specifier) = find_child_by_kind(node, "class_specifier") {
            Self::visit_class_specifier(state, specifier);
        }
        if let Some(specifier) = find_child_by_kind(node, "struct_specifier") {
            Self::visit_struct_specifier(state, specifier);
        }
        if let Some(specifier) = find_child_by_kind(node, "union_specifier") {
            Self::visit_standalone_union(state, specifier);
        }

        // Check if this is actually a method declaration (has a function_declarator).
        // `int (*Resolve)(const char*)` wraps its name in a parenthesized_declarator instead: a
        // function POINTER member, whose name a method visit never finds.
        if let Some(declarator) = Self::find_in_declarators(node, "function_declarator") {
            if find_child_by_kind(declarator, "parenthesized_declarator").is_none() {
                Self::visit_class_method_declaration(state, node);
                return;
            }
        }

        // It's a field
        // The members of an unnamed type without a declarator belong to the
        // outer class. This stores only the first one.
        let is_unnamed_type = node
            .child_by_field_name("type")
            .is_some_and(|specifier| specifier.child_by_field_name("name").is_none());
        let name = Self::find_in_declarators(node, "field_identifier")
            .or_else(|| {
                is_unnamed_type
                    .then(|| Self::find_descendant_by_kind(node, "field_identifier"))
                    .flatten()
            })
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        if name == "<anonymous>" {
            return;
        }

        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Field, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Field,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: None,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    // visit_field_method_declaration was identical to visit_class_method_declaration
    // and has been removed. Both call sites now use visit_class_method_declaration.

    // -------------------------------------------------------
    // access_specifier
    // -------------------------------------------------------

    /// Update the current access specifier based on an `access_specifier` node.
    fn visit_access_specifier(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state
            .node_text(node)
            .trim()
            .trim_end_matches(':')
            .trim()
            .to_string();
        state.access_specifier = match text.as_str() {
            "public" => Visibility::Pub,
            "private" => Visibility::Private,
            "protected" => Visibility::PubSuper,
            _ => state.access_specifier.clone(),
        };
    }

    // -------------------------------------------------------
    // namespace
    // -------------------------------------------------------

    /// Visit a namespace definition.
    fn visit_namespace(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .or_else(|| find_child_by_kind(node, "namespace_identifier"))
            .map(|n| state.node_text(n))
            .or_else(|| {
                find_child_by_kind(node, "nested_namespace_specifier")
                    .map(|nested| Self::nested_namespace_name(state, nested))
            })
            .unwrap_or_else(|| "<anonymous>".to_string());

        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Namespace, &name, start_line);
        let text = state.node_text(node);
        let signature = text
            .find('{')
            .map(|pos| crate::extraction::collapse_ws(text[..pos].trim()));

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Namespace,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Walk namespace body
        state.node_stack.push((name, id));
        if let Some(body) = find_child_by_kind(node, "declaration_list") {
            Self::visit_children(state, body);
        }
        state.node_stack.pop();
    }

    /// `a::b` for `namespace a::b` and `namespace a::inline b`.
    fn nested_namespace_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        let mut names = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "namespace_identifier" => names.push(state.node_text(child)),
                "nested_namespace_specifier" => {
                    names.push(Self::nested_namespace_name(state, child));
                }
                _ => {}
            }
        }
        names.join("::")
    }

    // -------------------------------------------------------
    // template
    // -------------------------------------------------------

    /// Visit a template declaration.
    fn visit_template(state: &mut ExtractionState, node: TsNode<'_>) {
        let declared = find_child_by_kind(node, "function_definition")
            .or_else(|| find_child_by_kind(node, "declaration"))
            .and_then(|inner| Self::declared_function(state, inner));
        let name = declared
            .as_ref()
            .map(|declared| declared.name.clone())
            .or_else(|| Self::template_class_name(state, node))
            .unwrap_or_else(|| "<anonymous>".to_string());

        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = match &declared {
            Some(_) => Self::function_qualified_name(state, declared.as_ref()),
            None => format!("{}::{}", state.qualified_prefix(), name),
        };
        let id = generate_node_id(&state.file_path, &NodeKind::Template, &name, start_line);
        let signature = if declared.is_some() {
            Some(Self::extract_function_signature(state, node))
        } else {
            let text = state.node_text(node);
            let end = text.find('{').unwrap_or(text.len());
            Some(crate::extraction::collapse_ws(
                text[..end].trim().trim_end_matches(';').trim(),
            ))
        };

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Template,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // If the template wraps a function, extract call sites
        if let Some(func_def) = find_child_by_kind(node, "function_definition") {
            if let Some(body) = find_child_by_kind(func_def, "compound_statement") {
                Self::extract_call_sites(state, body, &id);
            }
        }
    }

    /// Extract the name of the class or struct in a template.
    fn template_class_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let specifier = find_child_by_kind(node, "class_specifier")
            .or_else(|| find_child_by_kind(node, "struct_specifier"))?;
        find_child_by_kind(specifier, "type_identifier").map(|n| state.node_text(n))
    }

    // -------------------------------------------------------
    // type_definition (typedef)
    // -------------------------------------------------------

    /// Visit a `type_definition` node (typedef).
    fn visit_type_definition(state: &mut ExtractionState, node: TsNode<'_>) {
        if let Some(struct_spec) = find_child_by_kind(node, "struct_specifier") {
            Self::visit_typedef_struct(state, node, struct_spec);
            return;
        }
        if let Some(union_spec) = find_child_by_kind(node, "union_specifier") {
            Self::visit_typedef_union(state, node, union_spec);
            return;
        }
        if let Some(enum_spec) = find_child_by_kind(node, "enum_specifier") {
            Self::visit_typedef_enum(state, node, enum_spec);
            return;
        }
        if Self::find_descendant_by_kind(node, "function_declarator").is_some() {
            Self::visit_typedef_function_pointer(state, node);
            return;
        }
        Self::visit_simple_typedef(state, node);
    }

    /// Extract a typedef for a struct.
    fn visit_typedef_struct(
        state: &mut ExtractionState,
        typedef_node: TsNode<'_>,
        struct_spec: TsNode<'_>,
    ) {
        let typedef_name = Self::find_typedef_name(state, typedef_node)
            .unwrap_or_else(|| "<anonymous>".to_string());

        let start_line = typedef_node.start_position().row as u32;
        let end_line = typedef_node.end_position().row as u32;
        let start_column = typedef_node.start_position().column as u32;
        let end_column = typedef_node.end_position().column as u32;
        let text = state.node_text(typedef_node);
        let docstring = Self::extract_docstring(state, typedef_node);

        let typedef_qualified = format!("{}::{}", state.qualified_prefix(), typedef_name);
        let typedef_id = generate_node_id(
            &state.file_path,
            &NodeKind::Typedef,
            &typedef_name,
            start_line,
        );
        let typedef_graph_node = Node {
            id: typedef_id.clone(),
            kind: NodeKind::Typedef,
            name: typedef_name.clone(),
            qualified_name: typedef_qualified,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: docstring.clone(),
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(typedef_graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: typedef_id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        if find_child_by_kind(struct_spec, "field_declaration_list").is_some() {
            let struct_name = find_child_by_kind(struct_spec, "type_identifier")
                .map_or_else(|| typedef_name.clone(), |n| state.node_text(n));
            Self::create_struct_node(state, &struct_name, struct_spec, docstring);
        }
    }

    /// Extract a typedef for a union.
    fn visit_typedef_union(
        state: &mut ExtractionState,
        typedef_node: TsNode<'_>,
        union_spec: TsNode<'_>,
    ) {
        let typedef_name = Self::find_typedef_name(state, typedef_node)
            .unwrap_or_else(|| "<anonymous>".to_string());

        let start_line = typedef_node.start_position().row as u32;
        let end_line = typedef_node.end_position().row as u32;
        let start_column = typedef_node.start_position().column as u32;
        let end_column = typedef_node.end_position().column as u32;
        let text = state.node_text(typedef_node);
        let docstring = Self::extract_docstring(state, typedef_node);

        let typedef_qualified = format!("{}::{}", state.qualified_prefix(), typedef_name);
        let typedef_id = generate_node_id(
            &state.file_path,
            &NodeKind::Typedef,
            &typedef_name,
            start_line,
        );
        let typedef_graph_node = Node {
            id: typedef_id.clone(),
            kind: NodeKind::Typedef,
            name: typedef_name.clone(),
            qualified_name: typedef_qualified,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: docstring.clone(),
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(typedef_graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: typedef_id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        if find_child_by_kind(union_spec, "field_declaration_list").is_some() {
            let union_name = find_child_by_kind(union_spec, "type_identifier")
                .map_or_else(|| typedef_name.clone(), |n| state.node_text(n));
            Self::create_union_node(state, &union_name, union_spec, docstring);
        }
    }

    /// Extract a typedef for an enum.
    fn visit_typedef_enum(
        state: &mut ExtractionState,
        typedef_node: TsNode<'_>,
        enum_spec: TsNode<'_>,
    ) {
        let typedef_name = Self::find_typedef_name(state, typedef_node)
            .unwrap_or_else(|| "<anonymous>".to_string());

        let start_line = typedef_node.start_position().row as u32;
        let end_line = typedef_node.end_position().row as u32;
        let start_column = typedef_node.start_position().column as u32;
        let end_column = typedef_node.end_position().column as u32;
        let text = state.node_text(typedef_node);
        let docstring = Self::extract_docstring(state, typedef_node);

        let typedef_qualified = format!("{}::{}", state.qualified_prefix(), typedef_name);
        let typedef_id = generate_node_id(
            &state.file_path,
            &NodeKind::Typedef,
            &typedef_name,
            start_line,
        );
        let typedef_graph_node = Node {
            id: typedef_id.clone(),
            kind: NodeKind::Typedef,
            name: typedef_name.clone(),
            qualified_name: typedef_qualified,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: docstring.clone(),
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(typedef_graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: typedef_id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        if find_child_by_kind(enum_spec, "enumerator_list").is_some() {
            let enum_name = find_child_by_kind(enum_spec, "type_identifier")
                .map_or_else(|| typedef_name.clone(), |n| state.node_text(n));
            Self::create_enum_node(state, &enum_name, enum_spec, docstring);
        }
    }

    /// Extract a function pointer typedef.
    fn visit_typedef_function_pointer(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_function_pointer_typedef_name(state, node).unwrap_or_else(|| {
            Self::find_typedef_name(state, node).unwrap_or_else(|| "<anonymous>".to_string())
        });

        let text = state.node_text(node);
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Typedef, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Typedef,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract the name from a function pointer typedef.
    fn extract_function_pointer_typedef_name(
        state: &ExtractionState,
        node: TsNode<'_>,
    ) -> Option<String> {
        if let Some(func_decl) = Self::find_descendant_by_kind(node, "function_declarator") {
            if let Some(paren_decl) = find_child_by_kind(func_decl, "parenthesized_declarator") {
                if let Some(ident) = Self::find_descendant_by_kind(paren_decl, "identifier") {
                    return Some(state.node_text(ident));
                }
                if let Some(ident) = Self::find_descendant_by_kind(paren_decl, "type_identifier") {
                    return Some(state.node_text(ident));
                }
            }
        }
        None
    }

    /// Simple typedef.
    fn visit_simple_typedef(state: &mut ExtractionState, node: TsNode<'_>) {
        let name =
            Self::find_typedef_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());

        let text = state.node_text(node);
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Typedef, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Typedef,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Find the typedef name (last `type_identifier` direct child).
    fn find_typedef_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut last_type_id = None;
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "type_identifier" {
                    last_type_id = Some(state.node_text(child));
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        last_type_id
    }

    // -------------------------------------------------------
    // Standalone union / enum
    // -------------------------------------------------------

    /// Visit a standalone union specifier.
    fn visit_standalone_union(state: &mut ExtractionState, node: TsNode<'_>) {
        if find_child_by_kind(node, "field_declaration_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_union_node(state, &name, node, docstring);
    }

    /// Visit a standalone enum specifier.
    fn visit_standalone_enum(state: &mut ExtractionState, node: TsNode<'_>) {
        if find_child_by_kind(node, "enumerator_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_enum_node(state, &name, node, docstring);
    }

    // -------------------------------------------------------
    // using declaration
    // -------------------------------------------------------

    /// Visit a using declaration.
    /// `using Name = T;` names a type; `using_declaration` is the `using ns::Name;` form and does
    /// not.
    fn visit_alias_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let Some(name_node) = find_child_by_kind(node, "type_identifier") else {
            return;
        };
        let name = state.node_text(name_node);
        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::TypeAlias, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::TypeAlias,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: None,
            visibility: state.access_specifier.clone(),
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    fn visit_using_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state.node_text(node);
        let name = text
            .trim()
            .trim_start_matches("using")
            .trim()
            .trim_start_matches("namespace")
            .trim()
            .trim_end_matches(';')
            .trim()
            .to_string();

        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Use, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Use,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(
                text.trim().trim_end_matches(';').trim(),
            )),
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    // -------------------------------------------------------
    // Node creation helpers
    // -------------------------------------------------------

    /// Create a Union node.
    fn create_union_node(
        state: &mut ExtractionState,
        name: &str,
        spec_node: TsNode<'_>,
        docstring: Option<String>,
    ) {
        let start_line = spec_node.start_position().row as u32;
        let end_line = spec_node.end_position().row as u32;
        let start_column = spec_node.start_position().column as u32;
        let end_column = spec_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Union, name, start_line);
        let text = state.node_text(spec_node);
        let signature = text
            .find('{')
            .map(|pos| crate::extraction::collapse_ws(text[..pos].trim()));

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Union,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Create an Enum node with `EnumVariant` children.
    fn create_enum_node(
        state: &mut ExtractionState,
        name: &str,
        spec_node: TsNode<'_>,
        docstring: Option<String>,
    ) {
        let start_line = spec_node.start_position().row as u32;
        let end_line = spec_node.end_position().row as u32;
        let start_column = spec_node.start_position().column as u32;
        let end_column = spec_node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Enum, name, start_line);
        let text = state.node_text(spec_node);
        let signature = text
            .find('{')
            .map(|pos| crate::extraction::collapse_ws(text[..pos].trim()));

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Enum,
            name: name.to_string(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_enum_variants(state, spec_node);
        state.node_stack.pop();
    }

    // -------------------------------------------------------
    // Preprocessor
    // -------------------------------------------------------

    /// Notes whether a macro of this file may stand for several arguments.
    fn record_macro(state: &mut ExtractionState, node: TsNode<'_>) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let is_list = node
            .child_by_field_name("value")
            .is_some_and(|value| cpp_overloads::is_argument_list(&state.node_text(value)));
        // A name may have one definition for each branch of an `#if`.
        *state.macros.entry(state.node_text(name)).or_default() |= is_list;
    }

    /// Extract a preprocessor #define.
    fn visit_preproc_def(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(
            &state.file_path,
            &NodeKind::PreprocessorDef,
            &name,
            start_line,
        );

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::PreprocessorDef,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(text.trim())),
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract a preprocessor #include.
    fn visit_preproc_include(state: &mut ExtractionState, node: TsNode<'_>) {
        let path = find_child_by_kind(node, "string_literal")
            .or_else(|| find_child_by_kind(node, "system_lib_string"))
            .map_or_else(
                || "<unknown>".to_string(),
                |n| {
                    let text = state.node_text(n);
                    text.trim_matches(|c| c == '"' || c == '<' || c == '>')
                        .to_string()
                },
            );

        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), path);
        let id = generate_node_id(&state.file_path, &NodeKind::Include, &path, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Include,
            name: path,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(text.trim())),
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    // -------------------------------------------------------
    // Enum variant extraction
    // -------------------------------------------------------

    /// Extract enum variants from an `enum_specifier` node.
    fn extract_enum_variants(state: &mut ExtractionState, enum_spec: TsNode<'_>) {
        if let Some(enumerator_list) = find_child_by_kind(enum_spec, "enumerator_list") {
            let mut cursor = enumerator_list.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "enumerator" {
                        Self::extract_single_enumerator(state, child);
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    /// Extract a single enumerator as an `EnumVariant` node.
    fn extract_single_enumerator(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .map_or_else(|| "<anonymous>".to_string(), |n| state.node_text(n));

        let text = state.node_text(node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::EnumVariant, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::EnumVariant,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(crate::extraction::collapse_ws(text.trim())),
            docstring: None,
            visibility: Visibility::Pub,
            is_async: false,
            branches: 0,
            loops: 0,
            returns: 0,
            max_nesting: 0,
            unsafe_blocks: 0,
            unchecked_calls: 0,
            assertions: 0,
            cognitive_complexity: 0,
            distinct_operators: 0,
            distinct_operands: 0,
            total_operators: 0,
            total_operands: 0,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    // -------------------------------------------------------
    // Inheritance
    // -------------------------------------------------------

    /// Extract base classes from a class/struct specifier.
    fn extract_base_classes(state: &mut ExtractionState, node: TsNode<'_>, class_id: &str) {
        if let Some(base_clause) = find_child_by_kind(node, "base_class_clause") {
            let mut cursor = base_clause.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "type_identifier" {
                        let base_name = state.node_text(child);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: class_id.to_string(),
                            reference_name: base_name,
                            reference_kind: EdgeKind::Extends,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                    if child.kind() == "qualified_identifier" {
                        let base_name = state.node_text(child);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: class_id.to_string(),
                            reference_name: base_name,
                            reference_kind: EdgeKind::Extends,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    }

    // -------------------------------------------------------
    // Call site extraction
    // -------------------------------------------------------

    /// Recursively find `call_expression` nodes and create unresolved Calls references.
    fn extract_call_sites(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "call_expression" {
                    if let Some(callee) = child.named_child(0) {
                        let callee_name = state.node_text(callee);
                        Self::extract_godot_binding(state, child, &callee_name, fn_node_id);
                        let counted = Self::counted_call(state, child);
                        state.counted_calls.extend(counted);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: fn_node_id.to_string(),
                            reference_name: callee_name,
                            reference_kind: EdgeKind::Calls,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                    Self::extract_call_sites(state, child, fn_node_id);
                } else {
                    Self::extract_call_sites(state, child, fn_node_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Reads a call by plain or qualified name. `None` for any other callee.
    fn counted_call(state: &ExtractionState, call: TsNode<'_>) -> Option<CountedCall> {
        let callee = call.child_by_field_name("function")?;
        let mut leaf = callee;
        while leaf.kind() == "qualified_identifier" {
            leaf = leaf.child_by_field_name("name")?;
        }
        let is_operator = leaf.kind() == "operator_name";
        if !is_operator && leaf.kind() != "identifier" {
            return None;
        }
        let scope = String::from_utf8_lossy(&state.source[callee.start_byte()..leaf.start_byte()]);
        if scope.contains(|c: char| c == '<' || c.is_whitespace()) {
            return None;
        }
        let name = if is_operator {
            Self::operator_name(&state.node_text(leaf))
        } else {
            state.node_text(leaf)
        };
        let arguments = call.child_by_field_name("arguments")?;
        if arguments.kind() != "argument_list" || arguments.has_error() {
            return None;
        }
        let mut count = 0;
        let mut has_pack = false;
        let mut possible_macros = Vec::new();
        let mut cursor = arguments.walk();
        for argument in arguments.named_children(&mut cursor) {
            match argument.kind() {
                "comment" => continue,
                "parameter_pack_expansion" => has_pack = true,
                "identifier" => possible_macros.push(PossibleMacro {
                    name: state.node_text(argument),
                    is_call: false,
                }),
                "call_expression" => {
                    if let Some(function) = argument
                        .child_by_field_name("function")
                        .filter(|function| function.kind() == "identifier")
                    {
                        possible_macros.push(PossibleMacro {
                            name: state.node_text(function),
                            is_call: true,
                        });
                    }
                }
                _ => {}
            }
            count += 1;
        }
        Some(CountedCall {
            reference: state.unresolved_refs.len(),
            arguments: (!has_pack).then_some(count),
            possible_macros,
            spelling: format!("{scope}{name}"),
            is_operator,
        })
    }

    /// Adds the argument count to the calls that a name alone cannot settle:
    /// those by qualified name, whose declaration and definition are often in
    /// other files, and those that name the calling function or one declared
    /// more than once in this file. The count is unknown when an argument is a
    /// parameter pack or a macro that may stand for several arguments.
    ///
    /// By name and distance alone, `merge(a, 2)` inside `merge(int)` is a call
    /// of the caller. An operator called by name (`Base::operator=(other)`) is
    /// nearly always overloaded. Every other reference keeps its source
    /// spelling.
    fn record_overload_evidence(state: &mut ExtractionState) {
        let mut declarations: HashMap<&str, usize> = HashMap::new();
        let mut callers: HashMap<&str, &str> = HashMap::new();
        for node in &state.nodes {
            if cpp_overloads::is_overloadable(&node.kind) {
                *declarations.entry(node.name.as_str()).or_default() += 1;
                callers.insert(node.id.as_str(), node.name.as_str());
            }
        }
        for call in mem::take(&mut state.counted_calls) {
            let Some(reference) = state.unresolved_refs.get_mut(call.reference) else {
                continue;
            };
            let name = call.spelling.rsplit("::").next().unwrap_or_default();
            let is_overloaded = declarations.get(name).is_some_and(|count| *count > 1);
            let is_own_name = callers.get(reference.from_node_id.as_str()) == Some(&name);
            let is_qualified = call.spelling.contains("::");
            if is_qualified || call.is_operator || is_overloaded || is_own_name {
                let has_unknown_macro = call.possible_macros.iter().any(|argument| {
                    match state.macros.get(&argument.name) {
                        Some(is_list) => *is_list,
                        None => argument.is_call && is_macro_name(&argument.name),
                    }
                });
                let arguments = call.arguments.filter(|_| !has_unknown_macro);
                reference.reference_name = cpp_overloads::encode(arguments, &call.spelling);
            }
        }
    }

    /// Link godot-cpp `ClassDB::bind_method` / `bind_static_method` registrations
    /// to the C++ method they expose to the engine (issue #269).
    ///
    /// A `GDExtension` registers methods for `GDScript` inside `_bind_methods`:
    ///
    /// ```cpp
    /// ClassDB::bind_method(D_METHOD("register_item", "cfg"), &MyRegistry::register_item);
    /// ClassDB::bind_static_method("MyRegistry", D_METHOD("register_global"), &MyRegistry::register_global);
    /// ```
    ///
    /// The exposed method is passed as a pointer-to-member argument
    /// (`&Class::method`). The generic call-site walker only records the
    /// *callee* (`ClassDB::bind_method`, `D_METHOD`) — none of which resolve —
    /// so the bound method receives no incoming edge and is misreported as
    /// dead code, while `callers`/`impact` on it come back empty. Here we emit
    /// an extra `Calls` reference from the enclosing function (`_bind_methods`)
    /// to the qualified method name (`MyRegistry::register_item`), which the
    /// resolver links via its qualified-name match. `GDScript` call sites already
    /// resolve to the same method by its short name, because the `D_METHOD`
    /// exposed name matches the C++ method name by godot-cpp convention.
    ///
    /// Detection is name-based only (no type resolution): the callee's final
    /// path segment must be `bind_method` or `bind_static_method`, and only
    /// pointer-to-member arguments (`&Class::method`) are followed, which
    /// avoids picking up `DEFVAL(...)` default-argument expressions.
    fn extract_godot_binding(
        state: &mut ExtractionState,
        call_node: TsNode<'_>,
        callee_name: &str,
        fn_node_id: &str,
    ) {
        let last_segment = callee_name.rsplit("::").next().unwrap_or(callee_name);
        if last_segment != "bind_method" && last_segment != "bind_static_method" {
            return;
        }
        let Some(args) = call_node.child_by_field_name("arguments") else {
            return;
        };
        Self::collect_bound_method_pointers(state, args, fn_node_id);
    }

    /// Recursively scan `node` for pointer-to-member expressions (`&Class::method`)
    /// and emit a `Calls` reference from `fn_node_id` to each qualified method
    /// name found. Used by [`Self::extract_godot_binding`].
    fn collect_bound_method_pointers(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
    ) {
        let mut cursor = node.walk();
        if !cursor.goto_first_child() {
            return;
        }
        loop {
            let child = cursor.node();
            if child.kind() == "pointer_expression" {
                if let Some(qid) = Self::find_descendant_by_kind(child, "qualified_identifier") {
                    let name = state.node_text(qid);
                    if name.contains("::") {
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: fn_node_id.to_string(),
                            reference_name: name,
                            reference_kind: EdgeKind::Calls,
                            line: qid.start_position().row as u32,
                            column: qid.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                }
            } else {
                Self::collect_bound_method_pointers(state, child, fn_node_id);
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }

    // -------------------------------------------------------
    // Docstring extraction
    // -------------------------------------------------------

    /// Extract docstrings from preceding comment nodes.
    fn extract_docstring(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut comments = Vec::new();
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            if sibling.kind() == "comment" {
                let text = state.node_text(sibling);
                comments.push(text);
                current = sibling.prev_named_sibling();
            } else {
                break;
            }
        }
        if comments.is_empty() {
            return None;
        }
        comments.reverse();
        let cleaned: Vec<String> = comments.iter().map(|c| Self::clean_comment(c)).collect();
        let result = cleaned.join("\n").trim().to_string();
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Strip comment markers from a single C/C++ comment text.
    fn clean_comment(comment: &str) -> String {
        let trimmed = comment.trim();
        if let Some(stripped) = trimmed.strip_prefix("///") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if let Some(stripped) = trimmed.strip_prefix("//") {
            stripped.strip_prefix(' ').unwrap_or(stripped).to_string()
        } else if trimmed.starts_with("/*") && trimmed.ends_with("*/") {
            let inner = &trimmed[2..trimmed.len() - 2];
            inner
                .lines()
                .map(|line| {
                    let l = line.trim();
                    l.strip_prefix("* ")
                        .or_else(|| l.strip_prefix('*'))
                        .unwrap_or(l)
                })
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string()
        } else {
            trimmed.to_string()
        }
    }

    // -------------------------------------------------------
    // Utility helpers
    // -------------------------------------------------------

    /// Check if a declaration has a specific storage class specifier.
    fn has_storage_class(state: &ExtractionState, node: TsNode<'_>, class: &str) -> bool {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "storage_class_specifier" {
                    let text = state.node_text(child);
                    if text == class {
                        return true;
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        false
    }

    /// Check if a function/method declaration is pure virtual (= 0).
    fn is_pure_virtual(state: &ExtractionState, node: TsNode<'_>) -> bool {
        let text = state.node_text(node);
        text.contains("= 0")
    }

    /// Like `find_descendant_by_kind`, without the members of a type that the
    /// field declares: `struct Sink { void run(); } sink;` declares no `run`.
    fn find_in_declarators<'a>(node: TsNode<'a>, kind: &str) -> Option<TsNode<'a>> {
        let mut cursor = node.walk();
        let mut children = node.children(&mut cursor);
        children.find_map(|child| {
            if child.child_by_field_name("body").is_some() {
                None
            } else if child.kind() == kind {
                Some(child)
            } else {
                Self::find_descendant_by_kind(child, kind)
            }
        })
    }

    /// Find the first descendant of a node with a given kind (recursive search).
    fn find_descendant_by_kind<'a>(node: TsNode<'a>, kind: &str) -> Option<TsNode<'a>> {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == kind {
                    return Some(child);
                }
                if let Some(found) = Self::find_descendant_by_kind(child, kind) {
                    return Some(found);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // Annotations (C++ [[attributes]])
    // -----------------------------------------------------------------------

    /// Extract C++ attributes from a declaration node and create
    /// `AnnotationUsage` nodes and Annotates edges.
    ///
    /// C++ attributes appear as `attribute_declaration` children of the
    /// declaration node. Structure: `attribute_declaration` > attribute > identifier.
    fn extract_annotations(state: &mut ExtractionState, node: TsNode<'_>, target_id: &str) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "attribute_declaration" {
                    Self::extract_attributes_from_decl(state, child, target_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Walk an `attribute_declaration` node, iterating over attribute children
    /// to create `AnnotationUsage` nodes.
    fn extract_attributes_from_decl(
        state: &mut ExtractionState,
        attr_decl: TsNode<'_>,
        target_id: &str,
    ) {
        let mut cursor = attr_decl.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "attribute" {
                    let attr_name = Self::extract_cpp_attribute_name(state, child);
                    let start_line = child.start_position().row as u32;
                    let end_line = child.end_position().row as u32;
                    let start_column = child.start_position().column as u32;
                    let end_column = child.end_position().column as u32;
                    let qualified_name = format!("{}::@{}", state.qualified_prefix(), attr_name);
                    let id = generate_node_id(
                        &state.file_path,
                        &NodeKind::AnnotationUsage,
                        &attr_name,
                        start_line,
                    );

                    let graph_node = Node {
                        id: id.clone(),
                        kind: NodeKind::AnnotationUsage,
                        name: attr_name.clone(),
                        qualified_name,
                        file_path: state.file_path.clone(),
                        start_line,
                        attrs_start_line: start_line,
                        end_line,
                        start_column,
                        end_column,
                        signature: Some(format!("[[{}]]", state.node_text(child).trim())),
                        docstring: None,
                        visibility: Visibility::Private,
                        is_async: false,
                        branches: 0,
                        loops: 0,
                        returns: 0,
                        max_nesting: 0,
                        unsafe_blocks: 0,
                        unchecked_calls: 0,
                        assertions: 0,
                        cognitive_complexity: 0,
                        distinct_operators: 0,
                        distinct_operands: 0,
                        total_operators: 0,
                        total_operands: 0,
                        updated_at: state.timestamp,
                        parent_id: None,
                    };
                    state.nodes.push(graph_node);

                    // Annotates unresolved ref.
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: id.clone(),
                        reference_name: attr_name,
                        reference_kind: EdgeKind::Annotates,
                        line: start_line,
                        column: start_column,
                        file_path: state.file_path.clone(),
                    });

                    // Direct Annotates edge from annotation to target.
                    state.edges.push(Edge {
                        source: id,
                        target: target_id.to_string(),
                        kind: EdgeKind::Annotates,
                        line: Some(start_line),
                        resolved_by: None,
                    });
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract the name from a C++ attribute node.
    fn extract_cpp_attribute_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        if let Some(ident) = find_child_by_kind(node, "identifier") {
            return state.node_text(ident);
        }
        // Fallback: text before '('
        let text = state.node_text(node);
        text.split('(').next().unwrap_or(&text).trim().to_string()
    }

    /// Build the final `ExtractionResult` from the accumulated state.
    fn build_result(state: ExtractionState, start: Instant) -> ExtractionResult {
        ExtractionResult {
            nodes: state.nodes,
            edges: state.edges,
            unresolved_refs: state.unresolved_refs,
            errors: state.errors,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }
}

impl crate::extraction::LanguageExtractor for CppExtractor {
    fn extensions(&self) -> &[&str] {
        // `.inl`, `.ipp` and `.tcc` carry a template layer's definitions and are C++
        // by construction, so no dialect sniff is needed the way a `.h` needs one.
        &["cpp", "cc", "cxx", "hpp", "hxx", "hh", "inl", "ipp", "tcc"]
    }

    fn language_name(&self) -> &'static str {
        "C++"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        CppExtractor::extract_source(file_path, source)
    }
}
