/// Tree-sitter based SAP ABAP source code extractor (tokensave-cli#1355).
///
/// Handles `.abap`, the extension abapGit gives every source object
/// (`zcl_foo.clas.abap`, `zreport.prog.abap`, `zif_bar.intf.abap`, ...).
///
/// This is a first, structural version for plain ABAP, built on the
/// `mkoval1/tree-sitter-abap` grammar. It indexes:
///
/// - `REPORT` programs as `Module` nodes;
/// - `CLASS ... DEFINITION` as `Class` nodes, with an `Extends` reference for
///   `INHERITING FROM`, and their attributes (`DATA`, `CLASS-DATA`) as
///   `Field` nodes;
/// - `CLASS ... IMPLEMENTATION` as an `Impl` scope holding the `METHOD`
///   implementations as `Method` nodes;
/// - `INTERFACE` as `Interface` nodes with their declared methods;
/// - `FUNCTION` modules and `FORM` subroutines as `Function` nodes;
/// - `INCLUDE` statements as `Include` nodes with a `Uses` reference;
/// - `CALL FUNCTION 'NAME'`, `cls=>meth( )`, `obj->meth( )` and `PERFORM`
///   as `Calls` references from the enclosing method, function or form.
///
/// The grammar does not cover the whole language. It has no rule for
/// `FORM`/`PERFORM`, which it parses as macro calls; this extractor
/// recognises them from that shape. It also recovers class `INTERFACES`
/// declarations and normalizes empty literals and inline `DATA` assignments
/// before parsing. Unsupported statements may still become error nodes.
/// RAP behaviour definitions and CDS views are not covered.
///
/// ABAP is case-insensitive, and the grammar's tokens carry their leading
/// whitespace, so every name this extractor emits is trimmed and
/// lower-cased: `ZCL_Foo` and `zcl_foo` name one class.
use std::{sync::LazyLock, time::Instant};

use regex::Regex;
use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::extraction::ts_state::ExtractionState;
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Grammar key in `ts_provider`.
const GRAMMAR_KEY: &str = "abap";

/// Macro-call names under which the grammar parses subroutine statements.
const FORM_KEYWORD: &str = "form";
const ENDFORM_KEYWORD: &str = "endform";
const PERFORM_KEYWORD: &str = "perform";

/// Keyword that opens a method implementation.
const METHOD_KEYWORD: &str = "METHOD";

// Keep strings and comments opaque so normalization never rewrites their
// contents. Only the two constructs that hide subsequent AST nodes are changed.
static PARSER_TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?mx)
            ^\*[^\r\n]* | "[^\r\n]*                # comments
          | '(?:''|[^'\r\n])*'                     # single-quoted literal
          | \x60(?:\x60\x60|[^\x60\r\n])*\x60      # backtick literal
          | \|(?:\\.|[^|\\\r\n])*\|                # template
          | (?i:\bDATA)\(([A-Za-z_][A-Za-z_0-9]*)\)[\x20\t]*=
        "#,
    )
    .unwrap_or_else(|error| panic!("invalid ABAP normalization pattern: {error}"))
});

fn parser_source(source: &str) -> Vec<u8> {
    let mut bytes = source.as_bytes().to_vec();
    for token in PARSER_TOKENS.captures_iter(source) {
        let Some(whole) = token.get(0) else { continue };
        if whole.as_str() == "''" {
            // The grammar can consume following methods while looking for an
            // end quote. Use an opaque expression with the same byte length.
            bytes[whole.range()].copy_from_slice(b"0 ");
        } else if let Some(name) = token.get(1) {
            bytes[whole.start()..name.start()].fill(b' ');
            bytes[name.end()] = b' ';
        }
    }
    bytes
}

/// Extracts code graph nodes and edges from ABAP sources.
pub struct AbapExtractor;

impl AbapExtractor {
    pub fn extract_source(file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        let mut state = ExtractionState::new(file_path, source);

        let tree = match Self::parse_source(source) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return state.build_result(start);
            }
        };

        let file_node_id = generate_node_id(file_path, &NodeKind::File, file_path, 0);
        state.nodes.push(Self::make_node(
            file_node_id.clone(),
            NodeKind::File,
            file_path.to_string(),
            file_path.to_string(),
            (0, source.lines().count().saturating_sub(1) as u32),
            None,
            Visibility::Pub,
            &state,
        ));
        state.node_stack.push((file_path.to_string(), file_node_id));

        Self::visit_children(&mut state, tree.root_node(), &Visibility::Pub);

        state.node_stack.pop();
        state.build_result(start)
    }

    fn parse_source(source: &str) -> Result<Tree, String> {
        let language = crate::extraction::ts_provider::try_language(GRAMMAR_KEY)
            .ok_or_else(|| "ABAP grammar is not available".to_string())?;
        let mut parser = Parser::new();
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load ABAP grammar: {e}"))?;
        parser
            .parse(parser_source(source), None)
            .ok_or_else(|| "tree-sitter parse returned None".to_string())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "each argument is a separate field of the node being emitted"
    )]
    fn make_node(
        id: String,
        kind: NodeKind,
        name: String,
        qualified_name: String,
        (start_line, end_line): (u32, u32),
        signature: Option<String>,
        visibility: Visibility,
        state: &ExtractionState,
    ) -> Node {
        Node {
            id,
            kind,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column: 0,
            end_column: 0,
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
        }
    }

    /// Visits the children of `node` in order. `FORM name ... ENDFORM` is
    /// parsed as a flat run of sibling statements, so the statements between
    /// the two macro calls are visited inside the form's scope here.
    fn visit_children(state: &mut ExtractionState, node: TsNode<'_>, visibility: &Visibility) {
        let mut cursor = node.walk();
        let children: Vec<TsNode<'_>> = node.children(&mut cursor).collect();
        let mut index = 0;
        while index < children.len() {
            let child = children[index];
            if Self::macro_name(state, child).as_deref() == Some(FORM_KEYWORD) {
                let end = children[index + 1..]
                    .iter()
                    .position(|n| Self::macro_name(state, *n).as_deref() == Some(ENDFORM_KEYWORD))
                    .map(|offset| index + 1 + offset);
                let body_end = end.unwrap_or(children.len());
                let last = children[end.unwrap_or(children.len() - 1)];
                let pushed = Self::push_form(state, child, last);
                for body in &children[index + 1..body_end] {
                    Self::visit_node(state, *body, visibility);
                }
                if pushed {
                    state.node_stack.pop();
                }
                index = end.map_or(children.len(), |e| e + 1);
                continue;
            }
            Self::visit_node(state, child, visibility);
            index += 1;
        }
    }

    fn visit_node(state: &mut ExtractionState, node: TsNode<'_>, visibility: &Visibility) {
        match node.kind() {
            "report_statement" => {
                Self::visit_named(state, node, NodeKind::Module, None);
            }
            "include_statement" => Self::visit_include(state, node),
            "class_declaration" => {
                Self::visit_class(state, node);
            }
            "class_implementation" => {
                // `push_named` records the `Impl` node before its members.
                let impl_index = state.nodes.len();
                Self::visit_scope(state, node, NodeKind::Impl, Visibility::Pub);
                // `CLASS c IMPLEMENTATION` adds the method bodies of the class
                // declared by `CLASS c DEFINITION`: link it to that class.
                if let Some(implementation) = state
                    .nodes
                    .get(impl_index)
                    .filter(|n| n.kind == NodeKind::Impl)
                {
                    let r = UnresolvedRef {
                        from_node_id: implementation.id.clone(),
                        reference_name: implementation.name.clone(),
                        reference_kind: EdgeKind::Reopens,
                        line: implementation.start_line,
                        column: implementation.start_column,
                        file_path: state.file_path.clone(),
                    };
                    state.unresolved_refs.push(r);
                }
            }
            "interface_declaration" => {
                // In an error-recovered declaration the name field can point
                // at a member instead of the identifier in the header.
                let name = Self::declaration_name_after(state, node, "interface");
                Self::visit_scope_named(state, node, NodeKind::Interface, name, Visibility::Pub);
            }
            "public_section" => Self::visit_children(state, node, &Visibility::Pub),
            "protected_section" | "private_section" => {
                Self::visit_children(state, node, &Visibility::Private);
            }
            "method_implementation" => {
                let name = Self::method_name(state, node);
                Self::visit_scope_named(state, node, NodeKind::Method, name, visibility.clone());
            }
            "function_implementation" => {
                Self::visit_scope(state, node, NodeKind::Function, visibility.clone());
            }
            // A method declared in a class definition is indexed from its
            // implementation, which carries the same name; an interface has
            // no implementation, so its declarations are the methods.
            "method_declaration" | "class_method_declaration" => {
                if Self::in_kind(state, &NodeKind::Interface) {
                    Self::visit_named(state, node, NodeKind::Method, Some(visibility.clone()));
                }
            }
            "variable_declaration" => {
                if Self::in_kind(state, &NodeKind::Class) {
                    Self::visit_named(state, node, NodeKind::Field, Some(visibility.clone()));
                }
            }
            "call_function" => Self::visit_call_function(state, node),
            "call_method_static" => {
                Self::visit_static_call(state, node, "class_name", "method_name");
            }
            // A functional static call in an expression can be represented as
            // an attribute access followed by a separate argument list.
            "attribute_access_static"
                if state.source.get(node.end_byte()..).is_some_and(|tail| {
                    tail.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'(')
                }) =>
            {
                Self::visit_static_call(state, node, "class", "attribute");
            }
            "call_method_instance" => {
                if let Some(method) = node.child_by_field_name("method_name") {
                    let name = Self::name_of(state, method);
                    Self::push_call(state, node, name);
                }
            }
            "macro_include" => {
                if Self::macro_name(state, node).as_deref() == Some(PERFORM_KEYWORD) {
                    if let Some(form) = Self::macro_argument(state, node) {
                        Self::push_call(state, node, form);
                    }
                }
            }
            "name"
                if node.parent().is_some_and(|parent| parent.is_error())
                    && Self::in_kind(state, &NodeKind::Class)
                    && Self::name_of(state, node) == "interfaces" =>
            {
                Self::visit_interfaces(state, node);
            }
            _ => Self::visit_children(state, node, visibility),
        }
    }

    /// The trimmed, lower-cased text of a name token.
    fn name_of(state: &ExtractionState, node: TsNode<'_>) -> String {
        state.node_text(node).trim().to_lowercase()
    }

    /// The `name` field of `node`, or its first `name` child.
    fn declared_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let name_node = node.child_by_field_name("name").or_else(|| {
            let mut cursor = node.walk();
            let found = node.children(&mut cursor).find(|c| c.kind() == "name");
            found
        })?;
        let name = Self::name_of(state, name_node);
        (!name.is_empty()).then_some(name)
    }

    fn declaration_name_after(
        state: &ExtractionState,
        node: TsNode<'_>,
        keyword: &str,
    ) -> Option<String> {
        let text = state.node_text(node);
        let mut words = text.split_whitespace();
        if words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case(keyword))
        {
            if let Some(name) = words.next().map(|word| word.trim_end_matches('.')) {
                if matches!(
                    name.as_bytes().first(),
                    Some(b'a'..=b'z' | b'A'..=b'Z' | b'/')
                ) {
                    return Some(name.to_ascii_lowercase());
                }
            }
        }
        Self::declared_name(state, node)
    }

    /// For a `macro_include`, the lower-cased macro name (`form`,
    /// `perform`, ...).
    fn macro_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        if node.kind() != "macro_include" {
            return None;
        }
        node.child_by_field_name("name")
            .map(|n| Self::name_of(state, n))
    }

    /// The first argument of a macro call: the subroutine in `FORM name` or
    /// `PERFORM name`.
    fn macro_argument(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut cursor = node.walk();
        let list = node
            .children(&mut cursor)
            .find(|c| c.kind() == "parameter_list")?;
        let mut list_cursor = list.walk();
        let first = list
            .children(&mut list_cursor)
            .find(|c| c.kind() == "name")?;
        let name = Self::name_of(state, first);
        (!name.is_empty()).then_some(name)
    }

    /// True when the innermost scope is a node of `kind`.
    fn in_kind(state: &ExtractionState, kind: &NodeKind) -> bool {
        let Some(parent_id) = state.parent_node_id() else {
            return false;
        };
        state
            .nodes
            .iter()
            .rev()
            .find(|n| n.id == parent_id)
            .is_some_and(|n| n.kind == *kind)
    }

    /// The first line of a statement, for use as its signature.
    fn header_line(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        state
            .node_text(node)
            .lines()
            .next()
            .map(|line| line.trim().to_string())
    }

    /// Pushes a node, with its `Contains` edge, and returns its id.
    fn push_named(
        state: &mut ExtractionState,
        lines: (u32, u32),
        kind: NodeKind,
        name: &str,
        signature: Option<String>,
        visibility: Visibility,
    ) -> String {
        let id = generate_node_id(&state.file_path, &kind, name, lines.0);
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        state.nodes.push(Self::make_node(
            id.clone(),
            kind,
            name.to_string(),
            qualified_name,
            lines,
            signature,
            visibility,
            state,
        ));
        if let Some(parent_id) = state.parent_node_id() {
            let parent_id = parent_id.to_string();
            state.edges.push(Edge {
                source: parent_id,
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(lines.0),
                resolved_by: None,
            });
        }
        id
    }

    fn lines_of(node: TsNode<'_>) -> (u32, u32) {
        (
            node.start_position().row as u32,
            node.end_position().row as u32,
        )
    }

    /// Pushes a leaf node for a named statement, with the whole statement
    /// as its signature.
    fn visit_named(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        kind: NodeKind,
        visibility: Option<Visibility>,
    ) -> Option<String> {
        let name = Self::declared_name(state, node)?;
        let signature = Some(state.node_text(node).trim().to_string());
        Some(Self::push_named(
            state,
            Self::lines_of(node),
            kind,
            &name,
            signature,
            visibility.unwrap_or(Visibility::Pub),
        ))
    }

    /// The name of a `METHOD` implementation. The grammar has no rule for
    /// an interface method implemented in a class, `METHOD zif_a~run.`, and
    /// keeps only `zif_a` as the name, so the name is read from the header:
    /// the part after `~`, which is what calls name (`lo_a->run( )`).
    fn method_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let header = Self::header_line(state, node)?;
        let rest = header.get(METHOD_KEYWORD.len()..)?;
        if !header[..METHOD_KEYWORD.len()].eq_ignore_ascii_case(METHOD_KEYWORD) {
            return Self::declared_name(state, node);
        }
        let full = rest.trim().trim_end_matches('.').trim();
        let name = full
            .rsplit('~')
            .next()
            .unwrap_or(full)
            .trim()
            .to_lowercase();
        if name.is_empty() || name.contains(char::is_whitespace) {
            return Self::declared_name(state, node);
        }
        Some(name)
    }

    /// Pushes a named scope node and visits its body inside it.
    fn visit_scope(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        kind: NodeKind,
        visibility: Visibility,
    ) -> Option<()> {
        let name = Self::declared_name(state, node);
        Self::visit_scope_named(state, node, kind, name, visibility)
    }

    /// [`Self::visit_scope`] with the name already read.
    fn visit_scope_named(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        kind: NodeKind,
        name: Option<String>,
        visibility: Visibility,
    ) -> Option<()> {
        let name = name?;
        let id = Self::push_named(
            state,
            Self::lines_of(node),
            kind,
            &name,
            Self::header_line(state, node),
            visibility,
        );
        state.node_stack.push((name, id));
        Self::visit_children(state, node, &Visibility::Pub);
        state.node_stack.pop();
        Some(())
    }

    /// `CLASS zcl_a DEFINITION INHERITING FROM zcl_base.`: a `Class` node
    /// with an `Extends` reference to the superclass.
    fn visit_class(state: &mut ExtractionState, node: TsNode<'_>) -> Option<()> {
        let name = Self::declared_name(state, node)?;
        let id = Self::push_named(
            state,
            Self::lines_of(node),
            NodeKind::Class,
            &name,
            Self::header_line(state, node),
            Visibility::Pub,
        );
        if let Some(superclass) = node.child_by_field_name("superclass") {
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: id.clone(),
                reference_name: Self::name_of(state, superclass),
                reference_kind: EdgeKind::Extends,
                line: superclass.start_position().row as u32,
                column: superclass.start_position().column as u32,
                file_path: state.file_path.clone(),
            });
        }
        state.node_stack.push((name, id));
        Self::visit_children(state, node, &Visibility::Pub);
        state.node_stack.pop();
        Some(())
    }

    /// `FORM name ... ENDFORM.`: a `Function` node spanning the subroutine,
    /// pushed as the current scope. Returns false when the form has no name.
    fn push_form(state: &mut ExtractionState, form: TsNode<'_>, last: TsNode<'_>) -> bool {
        let Some(name) = Self::macro_argument(state, form) else {
            return false;
        };
        let lines = (
            form.start_position().row as u32,
            last.end_position().row as u32,
        );
        let id = Self::push_named(
            state,
            lines,
            NodeKind::Function,
            &name,
            Self::header_line(state, form),
            Visibility::Pub,
        );
        state.node_stack.push((name, id));
        true
    }

    /// `INCLUDE zprog_top.`: an `Include` node with a `Uses` reference to the
    /// included program.
    fn visit_include(state: &mut ExtractionState, node: TsNode<'_>) {
        let Some(id) = Self::visit_named(state, node, NodeKind::Include, None) else {
            return;
        };
        let Some(name) = Self::declared_name(state, node) else {
            return;
        };
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: id,
            reference_name: name,
            reference_kind: EdgeKind::Uses,
            line: node.start_position().row as u32,
            column: node.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    /// `CALL FUNCTION 'Z_NAME'`. A dynamic call (`CALL FUNCTION lv_name`)
    /// names a variable, not a function, and is skipped.
    fn visit_call_function(state: &mut ExtractionState, node: TsNode<'_>) {
        let Some(literal) = node
            .child_by_field_name("name")
            .filter(|n| n.kind() == "character_literal")
        else {
            return;
        };
        let name = Self::name_of(state, literal)
            .trim_matches(|c| c == '\'' || c == '`')
            .to_string();
        if !name.is_empty() {
            Self::push_call(state, node, name);
        }
    }

    /// An unresolved `Calls` reference from the enclosing scope.
    fn push_call(state: &mut ExtractionState, node: TsNode<'_>, name: String) {
        if name.is_empty() {
            return;
        }
        let Some(from_node_id) = state.parent_node_id().map(str::to_string) else {
            return;
        };
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id,
            reference_name: name,
            reference_kind: EdgeKind::Calls,
            line: node.start_position().row as u32,
            column: node.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    fn visit_static_call(state: &mut ExtractionState, node: TsNode<'_>, owner: &str, method: &str) {
        if let (Some(owner), Some(method)) = (
            node.child_by_field_name(owner),
            node.child_by_field_name(method),
        ) {
            let name = format!(
                "{}::{}",
                Self::name_of(state, owner),
                Self::name_of(state, method)
            );
            Self::push_call(state, node, name);
        }
        Self::visit_children(state, node, &Visibility::Pub);
    }

    /// The grammar keeps the INTERFACES keyword as a name inside an error
    /// node. Read the rest of that declaration, including chained names.
    fn visit_interfaces(state: &mut ExtractionState, keyword: TsNode<'_>) {
        let line_prefix = &state.source[..keyword.start_byte()];
        let line_prefix = line_prefix
            .rsplit(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default();
        if !matches!(
            line_prefix.iter().rfind(|byte| !byte.is_ascii_whitespace()),
            None | Some(b'.')
        ) {
            return;
        }
        let Ok(source) = std::str::from_utf8(&state.source[keyword.end_byte()..]) else {
            return;
        };
        let mut declaration = String::new();
        for line in source.lines() {
            let code = line.split('"').next().unwrap_or_default();
            if let Some((before, _)) = code.split_once('.') {
                declaration.push_str(before);
                break;
            }
            declaration.push_str(code);
            declaration.push(' ');
        }
        let chained = declaration.trim_start().starts_with(':');
        let names = declaration.trim_start().trim_start_matches(':').split(',');
        let Some(class) = state.parent_node_id().map(str::to_string) else {
            return;
        };
        for entry in names.take(if chained { usize::MAX } else { 1 }) {
            let Some(name) = entry.split_whitespace().next().filter(|name| {
                name.as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'/')
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'/'))
            }) else {
                continue;
            };
            state.unresolved_refs.push(UnresolvedRef {
                from_node_id: class.clone(),
                reference_name: name.to_ascii_lowercase(),
                reference_kind: EdgeKind::Implements,
                line: keyword.start_position().row as u32,
                column: keyword.start_position().column as u32,
                file_path: state.file_path.clone(),
            });
        }
    }
}

impl crate::extraction::LanguageExtractor for AbapExtractor {
    fn extensions(&self) -> &[&str] {
        &["abap"]
    }

    fn language_name(&self) -> &'static str {
        "ABAP"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        AbapExtractor::extract_source(file_path, source)
    }
}
