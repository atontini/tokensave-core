//! Call-site evidence shared by C++ extraction and project-wide resolution.
//!
//! C++ functions share a name with their overloads, and an out-of-line
//! definition shares it with its declaration. The extractor records the
//! argument count of a call that such a name leaves open, and the resolver
//! compares it with the parameter lists in the signatures.

use std::borrow::Cow;

use crate::types::NodeKind;

const PREFIX: &str = "<cpp-call:";
const SUFFIX: &str = ">::";

/// Every stored name with call evidence is at least this and below
/// [`EVIDENCE_RANGE_END`], so SQL can select them by range.
pub(crate) const EVIDENCE_RANGE_START: &str = PREFIX;
pub(crate) const EVIDENCE_RANGE_END: &str = "<cpp-call;";

/// Words that qualify a parameter type without changing which overload it
/// selects between a declaration and its definition.
const IGNORED_TYPE_WORDS: &[&str] = &[
    "const", "volatile", "struct", "class", "enum", "union", "typename", "register",
];

/// Type words that cannot be a parameter's name.
const BUILTIN_TYPE_WORDS: &[&str] = &[
    "void", "bool", "char", "wchar_t", "char8_t", "char16_t", "char32_t", "short", "int", "long",
    "signed", "unsigned", "float", "double", "auto",
];

/// Stands for the count of arguments that only the preprocessor or a template
/// instantiation knows.
const UNKNOWN_COUNT: &str = "?";

/// Prefixes `spelling` with the call's argument count, if it is known.
pub(super) fn encode(arguments: Option<usize>, spelling: &str) -> String {
    match arguments {
        Some(arguments) => format!("{PREFIX}{arguments}{SUFFIX}{spelling}"),
        None => format!("{PREFIX}{UNKNOWN_COUNT}{SUFFIX}{spelling}"),
    }
}

/// The argument count, if known, and the source spelling of a reference that
/// [`encode`] produced.
pub(crate) fn decode(reference: &str) -> Option<(Option<usize>, &str)> {
    let (arguments, spelling) = reference.strip_prefix(PREFIX)?.split_once(SUFFIX)?;
    if arguments == UNKNOWN_COUNT {
        return Some((None, spelling));
    }
    Some((Some(arguments.parse().ok()?), spelling))
}

/// Whether the `#define` in `directive` may stand for several arguments:
/// `#define PAIR(a, b) a, b` does.
pub(super) fn expands_to_several_arguments(directive: &str, name: &str) -> bool {
    let directive = mask_literals(directive);
    let rest = directive
        .split_once("define")
        .and_then(|(_, rest)| rest.trim_start().strip_prefix(name));
    let Some(rest) = rest else {
        return false;
    };
    // Only a parenthesis right after the name opens a parameter list.
    let body = if rest.starts_with('(') {
        rest.split_once(')').map_or("", |(_, body)| body)
    } else {
        rest
    };
    !top_level_positions(body, b',').is_empty()
}

/// The reference as written in the source, without its call evidence.
pub(crate) fn spelling(reference: &str) -> &str {
    decode(reference).map_or(reference, |(_, spelling)| spelling)
}

/// Node kinds that take part in overload resolution. A `Template` node may
/// also be a class, whose signature then has no parameter list.
pub(crate) fn is_overloadable(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Function | NodeKind::Method | NodeKind::AbstractMethod | NodeKind::Template
    )
}

/// The parameter list of one C++ function, read from its signature.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Parameters {
    /// Parameter types without names, qualifiers and default values, so that
    /// a declaration and its definition compare equal.
    pub types: Vec<String>,
    /// How many of them have no default value.
    pub required: usize,
    pub is_variadic: bool,
    /// Whether this is a `const` member function.
    pub is_const: bool,
}

impl Parameters {
    /// Reads the parameters of `name` from `signature`. `None` when the
    /// signature has no complete parameter list for it: extraction cuts a
    /// signature at the first brace, which may be a default value.
    pub fn from_signature(signature: &str, name: &str) -> Option<Self> {
        let signature = &mask_literals(signature);
        let (list, rest) = parameter_list(signature, name)?;
        let mut parameters = Self {
            types: Vec::new(),
            required: 0,
            is_variadic: false,
            is_const: rest.split(|c| !is_word(c)).find(|word| !word.is_empty()) == Some("const"),
        };
        for text in split_top_level(list) {
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            if text.contains("...") {
                parameters.is_variadic = true;
                continue;
            }
            let (declaration, has_default) = match default_value_start(text) {
                Some(at) => (&text[..at], true),
                None => (text, false),
            };
            let ty = parameter_type(declaration);
            if ty == "void" {
                continue;
            }
            parameters.types.push(ty);
            if !has_default {
                parameters.required += 1;
            }
        }
        Some(parameters)
    }

    /// Whether a call with this many arguments cannot select the function.
    pub fn rejects(&self, arguments: usize) -> bool {
        arguments < self.required || (arguments > self.types.len() && !self.is_variadic)
    }
}

/// Replaces the contents of character and string literals, whose commas and
/// brackets are no syntax, with underscores.
fn mask_literals(text: &str) -> Cow<'_, str> {
    if !text.contains(['\'', '"']) {
        return Cow::Borrowed(text);
    }
    let mut masked = String::with_capacity(text.len());
    let mut quote = None;
    let mut is_escaped = false;
    for c in text.chars() {
        match quote {
            Some(open) if c == open && !is_escaped => {
                quote = None;
                masked.push(c);
            }
            Some(_) => {
                is_escaped = c == '\\' && !is_escaped;
                masked.push('_');
            }
            // `1'000` has a digit separator, `u8',' ` a literal.
            None if c == '"' || (c == '\'' && !ends_with_number(&masked)) => {
                quote = Some(c);
                masked.push(c);
            }
            None => masked.push(c),
        }
    }
    Cow::Owned(masked)
}

fn ends_with_number(text: &str) -> bool {
    let start = text
        .rfind(|c: char| !is_word(c) && c != '\'')
        .map_or(0, |at| at + 1);
    text[start..].starts_with(|c: char| c.is_ascii_digit())
}

/// The text between the parentheses that follow `name`, and the text after
/// them.
fn parameter_list<'s>(signature: &'s str, name: &str) -> Option<(&'s str, &'s str)> {
    let bytes = signature.as_bytes();
    let open = signature.match_indices(name).find_map(|(at, _)| {
        let starts_word = !signature[..at].ends_with(is_word);
        let rest = &signature[at + name.len()..];
        let open = at + name.len() + (rest.len() - rest.trim_start().len());
        (starts_word && bytes.get(open) == Some(&b'(')).then_some(open)
    })?;
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((&signature[open + 1..at], &signature[at + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The byte positions of `target` outside every bracket pair of `text`.
fn top_level_positions(text: &str, target: u8) -> Vec<usize> {
    let mut depth = 0usize;
    let mut previous = b' ';
    let mut found = Vec::new();
    for (at, &byte) in text.as_bytes().iter().enumerate() {
        match byte {
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            // `->` closes nothing.
            b'>' if previous == b'-' => {}
            b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
            _ if byte == target && depth == 0 => found.push(at),
            _ => {}
        }
        previous = byte;
    }
    found
}

fn split_top_level(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    for comma in top_level_positions(list, b',') {
        parts.push(&list[start..comma]);
        start = comma + 1;
    }
    parts.push(&list[start..]);
    parts
}

fn default_value_start(parameter: &str) -> Option<usize> {
    top_level_positions(parameter, b'=').first().copied()
}

/// The type of a parameter without its name, namespaces and qualifiers:
/// `Mat&` for `const cv::Mat& image`, `int*` for `int values[4]`.
fn parameter_type(declaration: &str) -> String {
    let mut tokens = type_tokens(declaration);
    let mut depth = 0usize;
    let mut words = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.as_str() {
            "(" | "[" | "<" => depth += 1,
            ")" | "]" | ">" => depth = depth.saturating_sub(1),
            word if depth == 0 && word.starts_with(is_word) => words.push(index),
            _ => {}
        }
    }
    // `void (*done)(int)` names the parameter behind the first `(*`.
    let function_pointer = tokens
        .windows(3)
        .position(|window| window[0] == "(" && window[1] == "*" && window[2].starts_with(is_word));
    if let Some(at) = function_pointer {
        tokens.remove(at + 2);
    } else if let [_, .., last] = words.as_slice() {
        if !BUILTIN_TYPE_WORDS.contains(&tokens[*last].as_str()) {
            tokens.remove(*last);
        }
    }
    let mut ty = String::new();
    let mut in_extent = false;
    for token in tokens {
        match token.as_str() {
            "[" => {
                in_extent = true;
                ty.push('*');
            }
            "]" => in_extent = false,
            _ if in_extent => {}
            word => {
                if word.starts_with(is_word) && ty.ends_with(is_word) {
                    ty.push(' ');
                }
                ty.push_str(word);
            }
        }
    }
    ty
}

/// Splits a declaration into words and single symbols, dropping namespaces
/// and [`IGNORED_TYPE_WORDS`].
fn type_tokens(declaration: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = declaration.chars().peekable();
    while let Some(c) = chars.next() {
        if is_word(c) {
            let mut word = c.to_string();
            while let Some(next) = chars.next_if(|next| is_word(*next)) {
                word.push(next);
            }
            if !IGNORED_TYPE_WORDS.contains(&word.as_str()) {
                tokens.push(word);
            }
        } else if c == ':' {
            if chars.next_if_eq(&':').is_some()
                && tokens
                    .last()
                    .is_some_and(|token| token.starts_with(is_word))
            {
                tokens.pop();
            }
        } else if !c.is_whitespace() {
            tokens.push(c.to_string());
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parameters(signature: &str, name: &str) -> Parameters {
        Parameters::from_signature(signature, name)
            .unwrap_or_else(|| panic!("no parameters in {signature}"))
    }

    #[test]
    fn evidence_round_trips_and_stays_in_the_sql_range() {
        let encoded = encode(Some(2), "cv::merge");
        assert_eq!(decode(&encoded), Some((Some(2), "cv::merge")));
        assert_eq!(spelling(&encoded), "cv::merge");
        assert!((EVIDENCE_RANGE_START..EVIDENCE_RANGE_END).contains(&encoded.as_str()));
        assert_eq!(spelling("cv::merge"), "cv::merge");

        let unknown = encode(None, "merge");
        assert_eq!(decode(&unknown), Some((None, "merge")));
        assert!((EVIDENCE_RANGE_START..EVIDENCE_RANGE_END).contains(&unknown.as_str()));
    }

    #[test]
    fn a_declaration_and_its_definition_have_the_same_types() {
        for (declaration, definition) in [
            (
                "CV_EXPORTS void merge(const Mat* mv, size_t count, OutputArray dst)",
                "void cv::merge(const cv::Mat* _mv, size_t n, OutputArray _dst)",
            ),
            ("void merge(int, unsigned)", "void merge(int a, unsigned b)"),
            ("void merge(int values[])", "void merge(int *values)"),
            (
                "void merge(void (*)(int), std::map<int, int>)",
                "void merge(void (*done)(int), std::map<int, int> m)",
            ),
            ("void merge(void)", "void merge()"),
        ] {
            assert_eq!(
                parameters(declaration, "merge").types,
                parameters(definition, "merge").types,
                "{declaration}"
            );
        }
    }

    #[test]
    fn overloads_have_different_types() {
        let count = parameters("void write(int count)", "write");
        assert_ne!(
            count.types,
            parameters("void write(char* s)", "write").types
        );
        assert_ne!(
            count.types,
            parameters("void write(Count c)", "write").types
        );
    }

    #[test]
    fn tells_a_const_member_function_apart() {
        assert!(parameters("int get() const", "get").is_const);
        assert!(!parameters("const int& get()", "get").is_const);
    }

    #[test]
    fn counts_defaults_and_variadic_parameters() {
        let defaults = parameters(
            "void f(int a, std::pair<int, int> b = g(1, 2), int c = 0)",
            "f",
        );
        assert_eq!((defaults.required, defaults.types.len()), (1, 3));
        assert!(defaults.rejects(0) && !defaults.rejects(1) && !defaults.rejects(3));
        assert!(defaults.rejects(4));

        let variadic = parameters("int log(const char* format, ...)", "log");
        assert!(variadic.rejects(0) && !variadic.rejects(1) && !variadic.rejects(9));
    }

    #[test]
    fn a_literal_has_no_syntax() {
        for (signature, required, count) in [
            ("void f(const char* s, char d = ',')", 1, 2),
            ("void f(const char* s = \"a, (b\", int n = 0)", 0, 2),
            ("void f(char q = '\\'', char p = ')')", 0, 2),
            ("void f(int n = 1'000, wchar_t c = L',')", 0, 2),
        ] {
            let parameters = parameters(signature, "f");
            assert_eq!(
                (parameters.required, parameters.types.len()),
                (required, count),
                "{signature}"
            );
        }
    }

    #[test]
    fn a_macro_may_expand_to_several_arguments() {
        for (directive, expected) in [
            ("#define NARG(a, b) a, b", true),
            ("#define NARG 1, 2", true),
            ("#define NARG(a, b) max(a, b)", false),
            ("#define NARG(a, b) (a, b)", false),
            ("#define NARG ','", false),
            ("#define NARG", false),
        ] {
            assert_eq!(
                expands_to_several_arguments(directive, "NARG"),
                expected,
                "{directive}"
            );
        }
    }

    #[test]
    fn an_incomplete_signature_has_no_parameters() {
        // The signature ended at the brace of `Options o = {}`.
        assert_eq!(
            Parameters::from_signature("void f(int a, Options o =", "f"),
            None
        );
        assert_eq!(
            Parameters::from_signature("template <class T> class f", "f"),
            None
        );
    }
}
