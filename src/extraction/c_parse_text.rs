//! The text the C grammar parses, with tokens blanked that it cannot place.
//!
//! The grammar knows neither the preprocessor nor the macros of a project.
//! Two common patterns make tree-sitter lose more than the token itself:
//!
//! - A label right before a directive, such as `out:` before `#endif`. The
//!   grammar wants a statement there. In a long function, error recovery then
//!   gives up on the function and puts the rest of the file into one `ERROR`
//!   node.
//! - An annotation macro next to a named return type, such as `noinline foo_t
//!   f(void)`. The grammar reads a variable `foo_t` of type `noinline`, and
//!   the function loses its name.
//!
//! Neither token carries a symbol. Each is replaced with as many spaces, so
//! every offset, line and column still addresses the real file. A macro that
//! starts a function becomes `const` and spaces, to keep the start of the node. Extractors take
//! names and signatures from the original text.

use crate::extraction::c_api_macro::blank;
use crate::extraction::c_api_macro::closing_paren;
use crate::extraction::c_api_macro::ident_end;
use crate::extraction::c_api_macro::skip_non_code;
use crate::extraction::c_api_macro::skip_space;

/// A parameter list longer than this is not worth the search for its end, and
/// the limit keeps the pass linear on text with unbalanced parentheses.
const MAX_PARAMETER_BYTES: usize = 16 * 1024;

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
const SPECIFIERS: [&[u8]; 17] = [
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

type Span = (usize, usize);

/// Replaces the tokens described in the module documentation with spaces.
/// `None` when there is nothing to replace.
pub(crate) fn blank_unplaceable_tokens(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut blanked = None;
    let mut depth = 0_usize;
    // Identifiers and `*` since the last other token outside of braces.
    let mut head: Vec<Span> = Vec::new();
    // A word that starts a statement, then the label it turns out to be.
    let mut statement_word: Option<Span> = None;
    let mut label: Option<Span> = None;
    let mut at_statement_start = true;
    let mut after_string = false;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if byte.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if byte == b'/' && matches!(bytes.get(i + 1), Some(b'/' | b'*')) {
            i = skip_space(bytes, i);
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
                let limit = bytes.len().min(i + MAX_PARAMETER_BYTES);
                if let Some(close) = closing_paren(&bytes[..limit], i) {
                    if declares_function(bytes, i, close) {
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

/// Writes a word the grammar accepts over the blanked `span`, so the function
/// still starts where its first macro does. A shorter macro stays blank.
fn hold_start(blanked: &mut Option<Vec<u8>>, (start, end): Span) {
    const PLACEHOLDER: &[u8] = b"const";

    if let Some(target) = blanked.as_mut().and_then(|out| out.get_mut(start..end)) {
        if let Some(target) = target.get_mut(..PLACEHOLDER.len()) {
            target.copy_from_slice(PLACEHOLDER);
        }
    }
}

/// Whether the parentheses at `open..close` are the parameters of a function
/// and not, for example, those of `foo_t table __aligned(8);`. A body shows it.
/// Of the prototypes, only `(void)` misleads the grammar, and it is clear.
fn declares_function(bytes: &[u8], open: usize, close: usize) -> bool {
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
            let limit = bytes.len().min(i + MAX_PARAMETER_BYTES);
            let Some(close) = closing_paren(&bytes[..limit], i) else {
                return false;
            };
            i = skip_space(bytes, close);
        }
    }
    false
}

/// The words of a function head that are neither its name nor its type.
///
/// Without a keyword to tell, one of several unknown words must be the type.
/// Which one stays does not matter to the grammar.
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
    if !names_type {
        let named_type = unknown
            .iter()
            .rposition(|span| !bytes[span.0..].starts_with(b"__"))
            .or(unknown.len().checked_sub(1));
        if let Some(index) = named_type {
            unknown.remove(index);
        }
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
                "static          foo_t f(void)\n{\n}",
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
                "extern \"C\" {\nconst    foo_t f(void);\n}",
            ),
        ] {
            assert_blanked(source, expected);
        }
    }

    #[test]
    fn keeps_declarations_without_an_annotation_macro() {
        for source in [
            "static foo_t f(void)\n{\n}",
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
            &format!("{head}const    foo_t g(void)\n{{\n}}"),
        );
    }
}
