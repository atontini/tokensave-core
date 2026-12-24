//! The text the C grammar parses, with tokens blanked that it cannot place.
//!
//! The grammar knows neither the preprocessor nor the macros of a project.
//! Three common patterns make tree-sitter lose more than the token itself:
//!
//! - A label right before a directive, such as `out:` before `#endif`. The
//!   grammar wants a statement there. In a long function, error recovery then
//!   gives up on the function and puts the rest of the file into one `ERROR`
//!   node.
//! - An annotation macro next to a named return type, such as `noinline foo_t
//!   f(void)`. The grammar reads a variable `foo_t` of type `noinline`, and
//!   the function loses its name.
//! - A macro on a line of its own, such as `__BEGIN_DECLS`. The grammar takes it
//!   for the type of the next declaration, which then starts there.
//!
//! None of these tokens carries a symbol. Each is replaced with as many spaces,
//! so every offset, line and column still addresses the real file. A macro that
//! starts a function becomes `const` and spaces, to keep the start of the node.
//! Extractors take names and signatures from the original text.

use crate::extraction::c_api_macro::blank;
use crate::extraction::c_api_macro::ident_end;
use crate::extraction::c_api_macro::skip_non_code;
use crate::extraction::c_api_macro::skip_space;

/// Annotations after a parameter list, as in `f(void) __releases(lock) {`.
const MAX_TRAILING_ANNOTATIONS: usize = 8;

const TYPE_KEYWORDS: [&[u8]; 11] = [
    b"void",
    b"char",
    b"short",
    b"int",
    b"long",
    b"float",
    b"double",
    b"signed",
    b"unsigned",
    b"bool",
    b"_Bool",
];

const TAG_KEYWORDS: [&[u8]; 3] = [b"struct", b"union", b"enum"];

/// Words the grammar accepts in front of a type.
const SPECIFIERS: [&[u8]; 19] = [
    b"static",
    b"extern",
    b"inline",
    b"__inline",
    b"__inline__",
    b"__forceinline",
    b"const",
    b"volatile",
    b"register",
    b"auto",
    b"restrict",
    b"__restrict__",
    b"__extension__",
    b"_Atomic",
    b"_Noreturn",
    b"noreturn",
    b"constexpr",
    b"thread_local",
    b"_Thread_local",
];

/// Words that show the text is not the start of a C function.
const NOT_IN_A_FUNCTION_HEAD: [&[u8]; 17] = [
    b"typedef",
    b"return",
    b"else",
    b"do",
    b"goto",
    b"case",
    b"sizeof",
    b"asm",
    b"__asm__",
    b"class",
    b"namespace",
    b"template",
    b"typename",
    b"using",
    b"operator",
    b"new",
    b"delete",
];

/// Written over a macro that starts a function, so the function still starts
/// there for the grammar.
const PLACEHOLDER: &[u8] = b"const";

type Span = (usize, usize);

/// The pairs of parentheses outside of comments, literals and directives.
struct Parentheses(Vec<(usize, Option<usize>)>);

impl Parentheses {
    fn new(bytes: &[u8]) -> Self {
        let mut pairs = Vec::new();
        let mut open = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if let Some(next) = skip_non_code(bytes, i) {
                i = next;
                continue;
            }
            match bytes[i] {
                b'(' => {
                    open.push(pairs.len());
                    pairs.push((i, None));
                }
                b')' => {
                    if let Some(pair) = open.pop().and_then(|index| pairs.get_mut(index)) {
                        pair.1 = Some(i + 1);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        Self(pairs)
    }

    /// The position after the parenthesis that closes the one at `open`.
    fn end_of(&self, open: usize) -> Option<usize> {
        let index = self.0.binary_search_by_key(&open, |pair| pair.0).ok()?;
        self.0[index].1
    }
}

/// Replaces the tokens described in the module documentation with spaces.
/// `None` when there is nothing to replace.
pub(crate) fn blank_unplaceable_tokens(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let parentheses = Parentheses::new(bytes);
    let mut blanked = None;
    let mut depth = 0_usize;
    // Identifiers and `*` since the last other token outside of braces.
    let mut head: Vec<Span> = Vec::new();
    // A word that starts a statement, then the label it turns out to be.
    let mut statement_word: Option<Span> = None;
    let mut label: Option<Span> = None;
    let mut at_statement_start = true;
    let mut after_string = false;
    let mut line_breaks = 0;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            line_breaks += usize::from(byte == b'\n');
            i += 1;
            continue;
        }
        let is_comment = byte == b'/' && matches!(bytes.get(i + 1), Some(b'/' | b'*'));
        // A blank line or a comment on its own line ends what came before.
        let gap = std::mem::take(&mut line_breaks);
        if gap >= if is_comment { 1 } else { 2 } {
            if gap >= 2 {
                if let Some(span) = lone_macro(bytes, &head) {
                    blank(bytes, &mut blanked, span);
                }
            }
            head.clear();
        }
        if is_comment {
            i = skip_non_code(bytes, i).unwrap_or(i + 1);
            continue;
        }
        let previous_label = label.take();
        let previous_word = statement_word.take();
        let previous_string = std::mem::take(&mut after_string);
        if let Some(next) = skip_non_code(bytes, i) {
            at_statement_start = byte == b'#';
            if at_statement_start {
                if let Some(span) = previous_label {
                    blank(bytes, &mut blanked, span);
                }
            }
            after_string = byte == b'"';
            head.clear();
            i = next;
            continue;
        }
        if let Some(end) = ident_end(bytes, i) {
            if depth == 0 {
                head.push((i, end));
            } else if at_statement_start && !matches!(&bytes[i..end], b"default" | b"case") {
                statement_word = Some((i, end));
            }
            at_statement_start = false;
            i = end;
            continue;
        }
        at_statement_start = matches!(byte, b';' | b'{' | b'}');
        let at_line_start = i == 0 || bytes[i - 1] == b'\n';
        match byte {
            b'*' if depth == 0 => {
                head.push((i, i + 1));
                i += 1;
                continue;
            }
            b'(' if depth == 0 => {
                if let Some(close) = parentheses.end_of(i) {
                    let name = head.last().map_or(&b""[..], |span| &bytes[span.0..span.1]);
                    if declares_function(bytes, &parentheses, name, i, close) {
                        for span in annotation_macros(bytes, &head) {
                            blank(bytes, &mut blanked, span);
                            if head.first() == Some(&span) {
                                hold_start(&mut blanked, span);
                            }
                        }
                    }
                    head.clear();
                    i = close;
                    continue;
                }
            }
            b':' => {
                if let Some((start, _)) = previous_word {
                    label = Some((start, i + 1));
                    at_statement_start = true;
                }
            }
            // `extern "C" {` holds declarations.
            b'{' if depth == 0 && previous_string => {}
            b'{' => depth += 1,
            // Both arms of an `#if` can open a brace that is closed once. By
            // convention, a brace in the first column ends the declaration.
            b'}' if at_line_start => depth = 0,
            b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        head.clear();
        i += 1;
    }
    blanked.and_then(|out| String::from_utf8(out).ok())
}

/// A macro on a line of its own, such as `__BEGIN_DECLS`. The grammar would
/// read it as the type of the next declaration.
fn lone_macro(bytes: &[u8], head: &[Span]) -> Option<Span> {
    let &[span] = head else {
        return None;
    };
    let word = &bytes[span.0..span.1];
    let is_known = TYPE_KEYWORDS.contains(&word)
        || TAG_KEYWORDS.contains(&word)
        || SPECIFIERS.contains(&word)
        || NOT_IN_A_FUNCTION_HEAD.contains(&word);
    let starts_line = span.0 == 0 || bytes[span.0 - 1] == b'\n';
    (word != b"*" && starts_line && !is_known).then_some(span)
}

/// Writes [`PLACEHOLDER`] over the blanked `span`.
fn hold_start(blanked: &mut Option<Vec<u8>>, (start, end): Span) {
    if let Some(target) = blanked.as_mut().and_then(|out| out.get_mut(start..end)) {
        if let Some(target) = target.get_mut(..PLACEHOLDER.len()) {
            target.copy_from_slice(PLACEHOLDER);
        }
    }
}

/// Whether the parentheses at `open..close` are the parameters of a function
/// and not, for example, those of `foo_t table __aligned(8);`. A body shows it.
/// Of the prototypes, only `(void)` misleads the grammar, and it is clear.
fn declares_function(
    bytes: &[u8],
    parentheses: &Parentheses,
    name: &[u8],
    open: usize,
    close: usize,
) -> bool {
    let mut i = skip_space(bytes, close);
    if bytes.get(i) == Some(&b';') {
        return bytes[open + 1..close - 1].trim_ascii() == b"void";
    }
    for _ in 0..=MAX_TRAILING_ANNOTATIONS {
        if bytes.get(i) == Some(&b'{') {
            return true;
        }
        let Some(end) = ident_end(bytes, i) else {
            return false;
        };
        let word = &bytes[i..end];
        if TYPE_KEYWORDS.contains(&word)
            || TAG_KEYWORDS.contains(&word)
            || SPECIFIERS.contains(&word)
        {
            // The next declaration, after a macro call without a semicolon.
            return false;
        }
        i = skip_space(bytes, end);
        if bytes.get(i) == Some(&b'(') {
            // In `static void WINAPIV PRINTF_ATTR(2, 3) print(...) {`, the
            // function is `print`.
            if is_upper_case(name) || !(word.starts_with(b"__") || is_upper_case(word)) {
                return false;
            }
            let Some(close) = parentheses.end_of(i) else {
                return false;
            };
            i = skip_space(bytes, close);
        }
    }
    false
}

fn is_upper_case(word: &[u8]) -> bool {
    !word.iter().any(u8::is_ascii_lowercase)
}

/// The words of a function head that are neither its name nor its type.
///
/// Without a keyword to tell, one of several unknown words must be the type.
/// The grammar accepts any of them. The first one stays, because the function
/// starts there, unless its name marks it as an annotation.
fn annotation_macros(bytes: &[u8], head: &[Span]) -> Vec<Span> {
    let Some((_name, before_name)) = head.split_last() else {
        return Vec::new();
    };
    let mut unknown = Vec::new();
    let mut after_pointer = Vec::new();
    let mut names_type = false;
    let mut after_tag_keyword = false;
    let mut in_pointer = false;
    for &span in before_name {
        let word = &bytes[span.0..span.1];
        if NOT_IN_A_FUNCTION_HEAD.contains(&word) {
            return Vec::new();
        }
        if word == b"*" {
            in_pointer = true;
        } else if TAG_KEYWORDS.contains(&word) {
            names_type = true;
            after_tag_keyword = true;
            continue;
        } else if TYPE_KEYWORDS.contains(&word) {
            names_type = true;
        } else if !SPECIFIERS.contains(&word) && !after_tag_keyword {
            if in_pointer {
                after_pointer.push(span);
            } else {
                unknown.push(span);
            }
        }
        after_tag_keyword = false;
    }
    // The placeholder does not fit there, and the start must not move.
    let has_short_start = unknown
        .first()
        .is_some_and(|span| head.first() == Some(span) && span.1 - span.0 < PLACEHOLDER.len());
    let kept = if has_short_start {
        Some(0)
    } else if names_type || unknown.is_empty() {
        None
    } else {
        let named_type = unknown
            .iter()
            .position(|span| !bytes[span.0..].starts_with(b"__"));
        named_type.or(Some(0))
    };
    if let Some(index) = kept {
        unknown.remove(index);
    }
    unknown.extend(after_pointer);
    unknown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_blanked(source: &str, expected: &str) {
        let out = blank_unplaceable_tokens(source).unwrap_or_else(|| source.to_string());
        assert_eq!(out, expected);
        assert_eq!(out.len(), source.len(), "{source}");
    }

    #[test]
    fn blanks_a_label_before_a_directive() {
        for (source, expected) in [
            (
                "void f(void)\n{\n#ifdef A\nout:\n#endif\n\tg();\n}\n",
                "void f(void)\n{\n#ifdef A\n    \n#endif\n\tg();\n}\n",
            ),
            (
                "void f(void)\n{\n\tg();\nout: /* all */\n#ifdef A\n\tg();\n#endif\n}\n",
                "void f(void)\n{\n\tg();\n     /* all */\n#ifdef A\n\tg();\n#endif\n}\n",
            ),
        ] {
            assert_blanked(source, expected);
        }
    }

    #[test]
    fn keeps_other_colons() {
        for source in [
            "void f(void)\n{\nout:\n\tg();\n#ifdef A\n#endif\n}\n",
            "void f(int a)\n{\n\tswitch (a) {\n\tcase B:\n#ifdef A\n\tdefault:\n#endif\n\t}\n}\n",
            "int f(int a)\n{\n\treturn a ? b :\n#ifdef A\n\t1;\n#else\n\t2;\n#endif\n}\n",
        ] {
            assert_blanked(source, source);
        }
    }

    #[test]
    fn blanks_annotation_macros_of_functions() {
        for (source, expected) in [
            (
                "static noinline foo_t f(void)\n{\n}",
                "static noinline       f(void)\n{\n}",
            ),
            ("BOOL WINAPI f(int a) {\n}", "BOOL        f(int a) {\n}"),
            (
                "BOOL\r\nWINAPI\r\nf(int a)\r\n{\r\n}",
                "BOOL\r\n      \r\nf(int a)\r\n{\r\n}",
            ),
            ("u64 notrace f(void)\n{\n}", "u64         f(void)\n{\n}"),
            ("__u8 __init f(void)\n{\n}", "__u8        f(void)\n{\n}"),
            (
                "__visible noinline foo_t f(void)\n{\n}",
                "const     noinline       f(void)\n{\n}",
            ),
            (
                "__BEGIN_DECLS\r\n\r\n/* f */\r\nint f(int a);",
                "             \r\n\r\n/* f */\r\nint f(int a);",
            ),
            (
                "noinline\nfoo_t\nf(void)\n{\n}",
                "noinline\n     \nf(void)\n{\n}",
            ),
            (
                "/* \u{e9}\u{4e2d} */ foo_t WINAPI f(void)\n{\n}",
                "/* \u{e9}\u{4e2d} */ foo_t        f(void)\n{\n}",
            ),
            (
                "static foo_t __init f(void);",
                "static foo_t        f(void);",
            ),
            (
                "noinline struct foo *f(int a) __must_hold(&l)\n{\n}",
                "const    struct foo *f(int a) __must_hold(&l)\n{\n}",
            ),
            (
                "foo_t * __init f(void)\n{\n}",
                "foo_t *        f(void)\n{\n}",
            ),
            (
                "extern \"C\" {\nnoinline foo_t f(void);\n}",
                "extern \"C\" {\nnoinline       f(void);\n}",
            ),
        ] {
            assert_blanked(source, expected);
        }
    }

    #[test]
    fn keeps_declarations_without_an_annotation_macro() {
        for source in [
            "static foo_t f(void)\n{\n}",
            "cold int f(void)\n{\n}",
            "static void WINAPIV PRINTF_ATTR(2, 3) print(int a, ...)\n{\n}",
            "static void WINAPIV PRINTF_ATTR(2, 3) __print(int a, ...)\n{\n}",
            "constexpr foo_t f(void)\n{\n}",
            "foo_t\n/* f */\nf(void)\n{\n}",
            "static\n\nint f(void);",
            "__BEGIN_DECLS\r\n// f\r\nint f(void);",
            "static const struct foo *f(int a)\n{\n}",
            "unsigned long long f(void)\n{\n}",
            "static foo_t table __aligned(8);",
            "static struct foo table __section(\".x\") = { 1 };",
            "typedef foo_t bar_t fn(void);",
            "SYSCALL_DEFINE1(close, unsigned int, fd)\n{\n}",
            "void f(void)\n{\n\tg foo_t h(void);\n}",
        ] {
            assert_blanked(source, source);
        }
    }

    #[test]
    fn finds_the_next_function_after_unbalanced_braces() {
        let head = "void f(int a)\n{\n#ifdef A\n\tif (a) {\n#else\n\tif (!a) {\n#endif\n\t}\n}\n";
        assert_blanked(
            &format!("{head}noinline foo_t g(void)\n{{\n}}"),
            &format!("{head}noinline       g(void)\n{{\n}}"),
        );
    }

    /// Each search for the end of a parameter list used to read far ahead.
    #[test]
    fn unbalanced_parentheses_stay_cheap() {
        let start = std::time::Instant::now();
        for source in ["(".repeat(400_000), "(((((((((()".repeat(40_000)] {
            assert!(blank_unplaceable_tokens(&source).is_none());
        }
        let elapsed = start.elapsed();
        assert!(elapsed.as_secs() < 5, "{elapsed:?}");
    }
}
