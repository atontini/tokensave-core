/// Tree-sitter based C source code extractor.
///
/// Parses C source files and emits nodes and edges for the code graph.
/// Handles `.c` and `.h` files.
use std::mem;
use std::time::Instant;

use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::extraction::c_parse_text::blank_unplaceable_tokens;
use crate::extraction::complexity::{count_complexity, C_COMPLEXITY};
use crate::extraction::ts_state::{find_child_by_kind, has_child_kind, ExtractionState};
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Extracts code graph nodes and edges from C source files using tree-sitter.
pub struct CExtractor;

/// The file-level declarations of a parse tree, in the order of the source.
#[derive(Default)]
struct Declarations<'tree> {
    nodes: Vec<TsNode<'tree>>,
    /// Braces, and variables inside of them, of declarations that did not parse.
    unread: Vec<TsNode<'tree>>,
    /// The number of those braces that are open. A variable in there is local.
    depth: usize,
}

impl CExtractor {
    /// Extract code graph nodes and edges from a C source file.
    ///
    /// `file_path` is used for qualified names and node IDs (not for I/O).
    /// `source` is the C source code to parse.
    pub fn extract_source(file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        // Space-for-byte, so every offset below still addresses the real file.
        let blanked = crate::extraction::c_api_macro::blank_declaration_macros(source);
        let source = blanked.as_deref().unwrap_or(source);
        let mut state = ExtractionState::new(file_path, source);

        // Names and signatures come from `source`, which keeps these tokens.
        let parse_text = blank_unplaceable_tokens(source);
        let tree = match Self::parse_source(parse_text.as_deref().unwrap_or(source)) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return state.build_result(start);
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
        let mut declarations = Declarations::default();
        Self::collect_declarations(&state, tree.root_node(), &mut declarations);
        // A change of the text can make error recovery give up elsewhere. The
        // original text then shows what is missing.
        let original_tree = parse_text
            .as_deref()
            .filter(|text| {
                tree.root_node().has_error() && Self::has_unread_change(&state, &declarations, text)
            })
            .and_then(|_| Self::parse_source(source).ok());
        if let Some(original_tree) = &original_tree {
            let mut original = Declarations::default();
            Self::collect_declarations(&state, original_tree.root_node(), &mut original);
            declarations.nodes = Self::add_lost(&state, declarations.nodes, original.nodes);
        }
        for node in &declarations.nodes {
            Self::visit_node(&mut state, *node);
        }
        if let Some(node) = Self::first_missing(&state, &declarations) {
            state.errors.push(format!(
                "partly indexed: the C parser could not read the declaration near line {}",
                node.start_position().row + 1,
            ));
        }

        state.node_stack.pop();

        state.build_result(start)
    }

    /// Parse source code into a tree-sitter AST.
    fn parse_source(source: &str) -> Result<Tree, String> {
        let mut parser = Parser::new();
        let language = crate::extraction::ts_provider::language("c");
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load C grammar: {e}"))?;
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
            "struct_specifier" => Self::visit_standalone_struct(state, node),
            "union_specifier" => Self::visit_standalone_union(state, node),
            "enum_specifier" => Self::visit_standalone_enum(state, node),
            "preproc_def" => Self::visit_preproc_def(state, node),
            "preproc_include" => Self::visit_preproc_include(state, node),
            _ => {
                // For other node types, skip. Comments are picked up as docstrings.
            }
        }
    }

    /// Collect the file-level declarations among the children of `node`.
    ///
    /// When a function defeats error recovery, its head, its statements and
    /// everything after it, often the rest of the file, end up as siblings,
    /// mostly in one `ERROR` node. The later declarations are intact there.
    /// Only the variables of the lost function are left out.
    fn collect_declarations<'tree>(
        state: &ExtractionState,
        node: TsNode<'tree>,
        found: &mut Declarations<'tree>,
    ) {
        let mut after_string = false;
        let mut after_head_part = false;
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if mem::take(&mut after_head_part)
                && matches!(child.kind(), "function_definition" | "declaration")
                && Self::function_declarator(child).is_some()
            {
                found.nodes.pop();
            }
            let previous_string = mem::replace(&mut after_string, child.kind() == "string_literal");
            match child.kind() {
                // A conditional block carries no symbol itself, but its body does.
                // Without this every declaration inside an `#if` / `#ifdef` is
                // invisible -- which silently drops whole files: the `#ifndef FOO_H`
                // include-guard idiom wraps an entire header. Both arms of an
                // `#if/#else` are extracted: deciding which one compiles needs a
                // preprocessor, and dropping both is strictly worse.
                "preproc_if" | "preproc_ifdef" | "preproc_else" | "preproc_elif"
                | "preproc_elifdef" | "ERROR" => Self::collect_declarations(state, child, found),
                // `extern "C" { ... }`. Without the closing brace, which can be
                // in another `#ifdef`, the parts are siblings.
                "linkage_specification" | "declaration_list" => {
                    Self::collect_declarations(state, child, found);
                }
                "{" | "}" if node.kind() == "declaration_list" => {}
                "{" if previous_string => {}
                // Every other brace belongs to a declaration that has no node.
                "{" => {
                    found.depth += 1;
                    found.unread.push(child);
                }
                "}" => found.depth = found.depth.saturating_sub(1),
                "function_declarator" => found.unread.push(child),
                "declaration" if found.depth > 0 && Self::is_local_variable(child) => {
                    found.unread.push(child);
                }
                "function_definition"
                | "declaration"
                | "type_definition"
                | "struct_specifier"
                | "union_specifier"
                | "enum_specifier"
                | "preproc_def"
                | "preproc_include" => {
                    found.nodes.push(child);
                    after_head_part = Self::may_be_head_part(state, child);
                }
                _ => {}
            }
            // Both arms of an `#if` can open a brace that is closed once. By
            // convention, a brace in the first column ends the declaration.
            let end = child.end_byte();
            if child.end_position().column == 1 && state.source.get(end - 1..end) == Some(b"}") {
                found.depth = 0;
            }
        }
    }

    /// Whether `parse_text` differs from the source outside of the declarations
    /// that the parser could read.
    fn has_unread_change(
        state: &ExtractionState,
        declarations: &Declarations<'_>,
        parse_text: &str,
    ) -> bool {
        let nodes = &declarations.nodes;
        let mut read_until = 0;
        for (index, (byte, original)) in parse_text.bytes().zip(&state.source).enumerate() {
            if byte == *original || index < read_until {
                continue;
            }
            let next = nodes.partition_point(|node| node.end_byte() <= index);
            let Some(node) = nodes
                .get(next)
                .filter(|node| node.start_byte() <= index && Self::is_intact(state, **node))
            else {
                return true;
            };
            read_until = node.end_byte();
        }
        false
    }

    /// Whether `node` may be the start of the function after it. Of `API type_t
    /// CALL f(int a);`, the grammar reads `API type_t` as a variable without its
    /// semicolon.
    fn may_be_head_part(state: &ExtractionState, node: TsNode<'_>) -> bool {
        let last = node.child_count().checked_sub(1);
        node.kind() == "declaration"
            && last
                .and_then(|index| node.child(index as u32))
                .is_some_and(|semicolon| semicolon.is_missing())
            && state.source[node.byte_range()].iter().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || byte.is_ascii_whitespace()
                    || matches!(byte, b'_' | b'*')
            })
    }

    /// Adds to `found` the declarations from the parse of the original text that
    /// have no counterpart there. `found` wins where it has an intact
    /// declaration, because the original text can be misread.
    fn add_lost<'tree>(
        state: &ExtractionState,
        found: Vec<TsNode<'tree>>,
        original: Vec<TsNode<'tree>>,
    ) -> Vec<TsNode<'tree>> {
        let mut is_replaced = vec![false; found.len()];
        let mut lost = Vec::new();
        for node in original {
            let first = found.partition_point(|other| other.end_byte() <= node.start_byte());
            let count =
                found[first..].partition_point(|other| other.start_byte() < node.end_byte());
            let overlap = first..first + count;
            let is_function = node.kind() == "function_definition" && Self::is_intact(state, node);
            let name = Self::extract_function_name(state, node);
            let has_counterpart = found[overlap.clone()].iter().any(|other| {
                // An annotation before the type can start the same function
                // elsewhere in the two parses.
                let is_same = if name.is_some() {
                    Self::extract_function_name(state, *other) == name
                } else {
                    other.start_byte() == node.start_byte() && other.kind() == node.kind()
                };
                // What is left of the statements of a function is no counterpart.
                let is_part = is_function
                    && !matches!(other.kind(), "function_definition" | "type_definition")
                    && (other.kind() != "declaration" || Self::is_variable(*other));
                is_same || (Self::is_intact(state, *other) && !is_part)
            });
            if !has_counterpart {
                lost.push(node);
                if is_function {
                    is_replaced[overlap].fill(true);
                }
            }
        }
        let mut nodes: Vec<_> = found
            .into_iter()
            .zip(is_replaced)
            .filter_map(|(node, is_replaced)| (!is_replaced).then_some(node))
            .chain(lost)
            .collect();
        nodes.sort_by_key(TsNode::start_byte);
        nodes
    }

    /// Whether the parser could read a declaration. A function has to have a
    /// name, and its head must not contain other code. The grammar allows
    /// old-style parameters before the body, and then whole functions with an
    /// error can end up there.
    fn is_intact(state: &ExtractionState, node: TsNode<'_>) -> bool {
        if node.kind() != "function_definition" {
            return !node.has_error();
        }
        let mut cursor = node.walk();
        let has_other_code = node.children(&mut cursor).any(|child| {
            child.has_error()
                && match child.kind() {
                    "declaration" => true,
                    "compound_statement" => false,
                    _ => state.node_text(child).contains(['{', ';']),
                }
        });
        !has_other_code && Self::extract_function_name(state, node).is_some()
    }

    /// The first token of an unread declaration that none of the collected
    /// functions contains.
    fn first_missing<'tree>(
        state: &ExtractionState,
        declarations: &Declarations<'tree>,
    ) -> Option<TsNode<'tree>> {
        declarations.unread.iter().copied().find(|unread| {
            let nodes = &declarations.nodes;
            let next = nodes.partition_point(|node| node.start_byte() <= unread.start_byte());
            !next.checked_sub(1).is_some_and(|index| {
                nodes[index].end_byte() >= unread.end_byte() && Self::is_intact(state, nodes[index])
            })
        })
    }

    /// Whether a declaration inside of an unread one only declares a variable.
    /// One that starts in the first column is not indented like the body of a
    /// function, so the braces were counted wrong.
    fn is_local_variable(declaration: TsNode<'_>) -> bool {
        let mut cursor = declaration.walk();
        declaration.start_position().column > 0
            && Self::is_variable(declaration)
            && !declaration
                .children(&mut cursor)
                .any(|child| Self::defines_type(child))
    }

    /// Whether a declaration declares no function. A pointer to one is a variable.
    fn is_variable(declaration: TsNode<'_>) -> bool {
        let Some(function) = Self::function_declarator(declaration) else {
            return true;
        };
        find_child_by_kind(function, "parenthesized_declarator").is_some_and(|inner| {
            Self::find_descendant_by_kind(inner, "pointer_declarator").is_some()
                && Self::find_descendant_by_kind(inner, "function_declarator").is_none()
        })
    }

    // -------------------------------------------------------
    // function_definition
    // -------------------------------------------------------

    /// Extract a function definition (has a body).
    fn visit_function_definition(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_static = Self::has_storage_class(state, node, "static");
        let visibility = if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        let name =
            Self::extract_function_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let signature = Some(Self::extract_function_signature(state, node));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = generate_node_id(&state.file_path, &NodeKind::Function, &name, start_line);
        let metrics = count_complexity(node, &C_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Function,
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

        // Extract call sites from the function body.
        if let Some(body) = find_child_by_kind(node, "compound_statement") {
            Self::extract_call_sites(state, body, &id);
        }
    }

    /// The declarator of the function that a declaration declares or defines. A
    /// type defined in the same declaration can hold function pointers of its own.
    fn function_declarator(node: TsNode<'_>) -> Option<TsNode<'_>> {
        let mut cursor = node.walk();
        let declarator = node
            .children(&mut cursor)
            .filter(|child| !Self::defines_type(*child))
            .find_map(|child| {
                if child.kind() == "function_declarator" {
                    Some(child)
                } else {
                    Self::find_descendant_by_kind(child, "function_declarator")
                }
            });
        declarator
    }

    /// Extract the function name from a `function_definition` or declaration node.
    /// The name is typically inside a `function_declarator` -> `identifier`.
    fn extract_function_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        if let Some(declarator) = Self::function_declarator(node) {
            // The function name is the identifier child of the function_declarator
            if let Some(ident) = find_child_by_kind(declarator, "identifier") {
                return Self::name_text(state, ident);
            }
            // Could also be inside a pointer_declarator -> function_declarator
            if let Some(ident) = find_child_by_kind(declarator, "parenthesized_declarator") {
                // For function pointer patterns, try finding identifier deeper
                if let Some(inner_ident) = Self::find_descendant_by_kind(ident, "identifier") {
                    return Self::name_text(state, inner_ident);
                }
            }
        }
        None
    }

    /// The text of a node that names a symbol. Error recovery invents
    /// identifiers without any text, and no symbol may have an empty name.
    fn name_text(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let name = state.node_text(node);
        (!name.is_empty()).then_some(name)
    }

    /// Extract the function signature (everything except the body).
    fn extract_function_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        if let Some(brace_pos) = text.find('{') {
            crate::extraction::collapse_ws(text[..brace_pos].trim())
        } else {
            // For declarations without a body (prototypes), use the full text without semicolon
            crate::extraction::collapse_ws(text.trim().trim_end_matches(';').trim())
        }
    }

    // -------------------------------------------------------
    // declaration (prototypes, variables, etc.)
    // -------------------------------------------------------

    /// Visit a declaration node. This can be a function prototype, global variable,
    /// or other declaration.
    fn visit_declaration(state: &mut ExtractionState, node: TsNode<'_>) {
        // A prototype.
        if Self::function_declarator(node).is_some() {
            let mut cursor = node.walk();
            let types: Vec<_> = node
                .children(&mut cursor)
                .filter(|child| Self::defines_type(*child))
                .collect();
            for node in &types {
                Self::visit_node(state, *node);
            }
            // `struct foo { ... } __aligned(8);` only looks like a prototype.
            let is_attribute = !types.is_empty() && Self::is_attribute_macro(state, node);
            if !is_attribute {
                Self::visit_function_prototype(state, node);
            }
            return;
        }

        // Check if this is a standalone struct/union/enum declaration
        // (e.g., `struct Foo { ... };`)
        if has_child_kind(node, "struct_specifier")
            || has_child_kind(node, "union_specifier")
            || has_child_kind(node, "enum_specifier")
        {
            // These are handled by their own visitor when they appear as standalone declarations
            // with a body. Visit children to catch them.
            Self::visit_children(state, node);
            return;
        }

        // Otherwise, treat as a global variable declaration
        Self::visit_global_variable(state, node);
    }

    /// Whether the declarator of `declaration` is a macro call such as
    /// `__aligned(8)`. Parameters tell a function, unless a constant such as
    /// `__aligned(SMP_CACHE_BYTES)` looks like the type of one.
    fn is_attribute_macro(state: &ExtractionState, declaration: TsNode<'_>) -> bool {
        const TAKE_A_CONSTANT: [&str; 3] = ["__aligned", "__mode", "__section"];
        let Some(name) = Self::extract_function_name(state, declaration) else {
            return false;
        };
        TAKE_A_CONSTANT.contains(&name.as_str())
            || (name.starts_with("__")
                && Self::function_declarator(declaration)
                    .is_some_and(|declarator| declarator.has_error()))
    }

    /// Whether `node` is a struct, union or enum with a body.
    fn defines_type(node: TsNode<'_>) -> bool {
        matches!(
            node.kind(),
            "struct_specifier" | "union_specifier" | "enum_specifier"
        ) && node.child_by_field_name("body").is_some()
    }

    /// Extract a function prototype (declaration without body).
    fn visit_function_prototype(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_static = Self::has_storage_class(state, node, "static");
        let visibility = if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        let name =
            Self::extract_function_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let text = state.node_text(node);
        let signature = Some(crate::extraction::collapse_ws(
            text.trim().trim_end_matches(';').trim(),
        ));
        let docstring = Self::extract_docstring(state, node);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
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

        // Contains edge from parent.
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

    /// Extract a global variable declaration.
    fn visit_global_variable(state: &mut ExtractionState, node: TsNode<'_>) {
        let is_static = Self::has_storage_class(state, node, "static");
        let visibility = if is_static {
            Visibility::Private
        } else {
            Visibility::Pub
        };

        // Get the variable name from init_declarator or direct declarator
        let Some(name) = Self::extract_variable_name(state, node) else {
            return;
        };

        let text = state.node_text(node);
        let signature = Some(crate::extraction::collapse_ws(
            text.trim().trim_end_matches(';').trim(),
        ));
        let docstring = Self::extract_docstring(state, node);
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

        // Contains edge from parent.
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
        // Look for init_declarator first (e.g., `int x = 0;`)
        if let Some(init_decl) = find_child_by_kind(node, "init_declarator") {
            if let Some(name) = Self::declarator_identifier(state, init_decl) {
                return Some(name);
            }
        }
        // No initializer (e.g., `int x;`, `char *name;`, `const char* const T[];`)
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
                    "identifier" => {
                        if let Some(name) = Self::name_text(state, child) {
                            return Some(name);
                        }
                    }
                    "pointer_declarator" | "array_declarator" | "parenthesized_declarator" => {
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
    // type_definition (typedef)
    // -------------------------------------------------------

    /// Visit a `type_definition` node (typedef).
    fn visit_type_definition(state: &mut ExtractionState, node: TsNode<'_>) {
        // Check for typedef struct { ... } Name;
        if let Some(struct_spec) = find_child_by_kind(node, "struct_specifier") {
            Self::visit_typedef_struct(state, node, struct_spec);
            return;
        }

        // Check for typedef union { ... } Name;
        if let Some(union_spec) = find_child_by_kind(node, "union_specifier") {
            Self::visit_typedef_union(state, node, union_spec);
            return;
        }

        // Check for typedef enum { ... } Name;
        if let Some(enum_spec) = find_child_by_kind(node, "enum_specifier") {
            Self::visit_typedef_enum(state, node, enum_spec);
            return;
        }

        // Check for function pointer typedef: typedef int (*name)(args);
        if Self::find_descendant_by_kind(node, "function_declarator").is_some() {
            Self::visit_typedef_function_pointer(state, node);
            return;
        }

        // Simple typedef: typedef old_type new_name;
        Self::visit_simple_typedef(state, node);
    }

    /// Extract a typedef for a struct.
    fn visit_typedef_struct(
        state: &mut ExtractionState,
        typedef_node: TsNode<'_>,
        struct_spec: TsNode<'_>,
    ) {
        // Get the typedef name (the type_identifier at the end)
        let typedef_name = Self::find_typedef_name(state, typedef_node)
            .unwrap_or_else(|| "<anonymous>".to_string());

        let start_line = typedef_node.start_position().row as u32;
        let end_line = typedef_node.end_position().row as u32;
        let start_column = typedef_node.start_position().column as u32;
        let end_column = typedef_node.end_position().column as u32;
        let text = state.node_text(typedef_node);
        let docstring = Self::extract_docstring(state, typedef_node);

        // Create Typedef node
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

        // Also create a Struct node if it has a body
        if find_child_by_kind(struct_spec, "field_declaration_list").is_some() {
            let struct_name = find_child_by_kind(struct_spec, "type_identifier")
                .and_then(|n| Self::name_text(state, n))
                .unwrap_or_else(|| typedef_name.clone());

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

        // Create Typedef node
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

        // Also create a Union node if it has a body
        if find_child_by_kind(union_spec, "field_declaration_list").is_some() {
            let union_name = find_child_by_kind(union_spec, "type_identifier")
                .and_then(|n| Self::name_text(state, n))
                .unwrap_or_else(|| typedef_name.clone());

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

        // Create Typedef node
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

        // Also create an Enum node if it has a body
        if find_child_by_kind(enum_spec, "enumerator_list").is_some() {
            let enum_name = find_child_by_kind(enum_spec, "type_identifier")
                .and_then(|n| Self::name_text(state, n))
                .unwrap_or_else(|| typedef_name.clone());

            Self::create_enum_node(state, &enum_name, enum_spec, docstring);
        }
    }

    /// Extract a function pointer typedef.
    fn visit_typedef_function_pointer(state: &mut ExtractionState, node: TsNode<'_>) {
        // For `typedef int (*compare_fn)(const void *, const void *);`
        // The name is inside the parenthesized_declarator within the function_declarator
        let name = Self::extract_function_pointer_typedef_name(state, node).unwrap_or_else(|| {
            // Fallback: try the standard typedef name extraction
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
        // In `typedef int (*name)(args)`, the name is inside
        // function_declarator -> parenthesized_declarator -> pointer_declarator -> identifier
        // or function_declarator -> parenthesized_declarator -> identifier
        if let Some(func_decl) = Self::find_descendant_by_kind(node, "function_declarator") {
            if let Some(paren_decl) = find_child_by_kind(func_decl, "parenthesized_declarator") {
                if let Some(ident) = Self::find_descendant_by_kind(paren_decl, "identifier") {
                    return Self::name_text(state, ident);
                }
                if let Some(ident) = Self::find_descendant_by_kind(paren_decl, "type_identifier") {
                    return Self::name_text(state, ident);
                }
            }
        }
        None
    }

    /// Extract a simple typedef (e.g., `typedef unsigned long ulong;`).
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

    /// Find the typedef name, which is usually the last `type_identifier` child of the
    /// `type_definition` node.
    fn find_typedef_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        // The typedef name is typically the last type_identifier direct child
        let mut last_type_id = None;
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "type_identifier" {
                    last_type_id = Self::name_text(state, child).or(last_type_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        last_type_id
    }

    // -------------------------------------------------------
    // Standalone struct/union/enum (inside a declaration)
    // -------------------------------------------------------

    /// Visit a standalone struct specifier (e.g., `struct Point { int x; int y; };`).
    fn visit_standalone_struct(state: &mut ExtractionState, node: TsNode<'_>) {
        // Only handle if it has a body (field_declaration_list)
        if find_child_by_kind(node, "field_declaration_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

        // Skip anonymous structs that are not inside a typedef
        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_struct_node(state, &name, node, docstring);
    }

    /// Visit a standalone union specifier.
    fn visit_standalone_union(state: &mut ExtractionState, node: TsNode<'_>) {
        if find_child_by_kind(node, "field_declaration_list").is_none() {
            return;
        }
        let name = find_child_by_kind(node, "type_identifier")
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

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
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

        if name == "<anonymous>" {
            return;
        }

        let docstring = Self::extract_docstring(state, node);
        Self::create_enum_node(state, &name, node, docstring);
    }

    // -------------------------------------------------------
    // Node creation helpers
    // -------------------------------------------------------

    /// Create a Struct node and its field children.
    fn create_struct_node(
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
        let id = generate_node_id(&state.file_path, &NodeKind::Struct, name, start_line);
        let text = state.node_text(spec_node);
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

        // Extract fields.
        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_struct_fields(state, spec_node);
        state.node_stack.pop();
    }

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

        // Extract fields (same as struct).
        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_struct_fields(state, spec_node);
        state.node_stack.pop();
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

        // Extract enum variants.
        state.node_stack.push((name.to_string(), id.clone()));
        Self::extract_enum_variants(state, spec_node);
        state.node_stack.pop();
    }

    // -------------------------------------------------------
    // Preprocessor
    // -------------------------------------------------------

    /// Extract a preprocessor #define.
    fn visit_preproc_def(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = find_child_by_kind(node, "identifier")
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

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

        // Contains edge from parent.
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
        // The include path is in a string_literal or system_lib_string child
        let path = find_child_by_kind(node, "string_literal")
            .or_else(|| find_child_by_kind(node, "system_lib_string"))
            .map_or_else(
                || "<unknown>".to_string(),
                |n| {
                    let text = state.node_text(n);
                    // Strip quotes/angle brackets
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

        // Contains edge from parent.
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
    // Field and enum variant extraction
    // -------------------------------------------------------

    /// Extract fields from a struct or union specifier.
    fn extract_struct_fields(state: &mut ExtractionState, spec_node: TsNode<'_>) {
        if let Some(field_list) = find_child_by_kind(spec_node, "field_declaration_list") {
            Self::extract_fields_in(state, field_list);
        }
    }

    /// A guarded member is extracted from every branch, as at file scope, since deciding which one
    /// compiles needs a preprocessor.
    fn extract_fields_in(state: &mut ExtractionState, list: TsNode<'_>) {
        let mut cursor = list.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "field_declaration" => Self::extract_single_field(state, child),
                    "preproc_if" | "preproc_ifdef" | "preproc_else" | "preproc_elif"
                    | "preproc_elifdef" => Self::extract_fields_in(state, child),
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a single field from a `field_declaration` node.
    fn extract_single_field(state: &mut ExtractionState, node: TsNode<'_>) {
        // In C, the field name is a field_identifier child of the field_declaration
        // or inside a field_declarator child.
        let name = Self::find_descendant_by_kind(node, "field_identifier")
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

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

        // Contains edge from parent (the struct/union).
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
            .and_then(|n| Self::name_text(state, n))
            .unwrap_or_else(|| "<anonymous>".to_string());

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

        // Contains edge from parent (the enum).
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
    // Call site extraction
    // -------------------------------------------------------

    /// Recursively find `call_expression` nodes and create unresolved Calls references.
    fn extract_call_sites(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "call_expression" {
                    // Get the callee: the first named child (usually an identifier)
                    if let Some(callee) = child.named_child(0) {
                        let callee_name = state.node_text(callee);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: fn_node_id.to_string(),
                            reference_name: callee_name,
                            reference_kind: EdgeKind::Calls,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                    // Also recurse into the call expression for nested calls.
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
        // Comments are collected in reverse order (closest first).
        comments.reverse();
        let cleaned: Vec<String> = comments.iter().map(|c| Self::clean_comment(c)).collect();
        let result = cleaned.join("\n").trim().to_string();
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Strip comment markers from a single C comment text.
    fn clean_comment(comment: &str) -> String {
        let trimmed = comment.trim();
        if let Some(stripped) = trimmed.strip_prefix("//") {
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

    /// Check if a declaration has a specific storage class specifier (e.g., "static").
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

    /// Find the first descendant of a node with a given kind (recursive search).
    fn find_descendant_by_kind<'a>(node: TsNode<'a>, kind: &str) -> Option<TsNode<'a>> {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == kind {
                    return Some(child);
                }
                // Recurse into children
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
}

impl crate::extraction::LanguageExtractor for CExtractor {
    fn extensions(&self) -> &[&str] {
        &["c", "h"]
    }

    fn language_name(&self) -> &'static str {
        "C"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        CExtractor::extract_source(file_path, source)
    }
}
