//! C code that the grammar cannot place: labels before a directive and
//! annotation macros next to a named return type (#134).

use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::debug_log;
use tokensave_core::extraction::CExtractor;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::ExtractionResult;
use tokensave_core::types::NodeKind;
use tokensave_core::types::Visibility;

fn names(result: &ExtractionResult, kind: NodeKind) -> Vec<&str> {
    result
        .nodes
        .iter()
        .filter(|node| node.kind == kind)
        .map(|node| node.name.as_str())
        .collect()
}

/// The shape of `madvise_cold_or_pageout_pte_range` in Linux `mm/madvise.c`.
/// Error recovery gives up only if enough code follows the label.
fn label_before_endif() -> String {
    let head = "\
static int scan_range(struct item *item, int count)
{
	int found = 0;

#ifdef CONFIG_HUGE
	if (is_huge(item)) {
		if (!lock(item))
			goto regular;
		return 0;
	}
regular:
#endif
	prepare(item);
";
    let scan = "\
	for (; count > 0; count--) {
		if (++found == LIMIT) {
			found = 0;
			if (needs_break()) {
				release(item);
				reset(item);
			}
		}
		if (is_large(item)) {
			found = batch(item, count);
			if (found < size(item)) {
				int err;

				if (is_shared(item))
					continue;
				err = split(item);
				if (!err)
					found = 0;
				continue;
			}
		}
		if (is_young(item) || is_dirty(item)) {
			clear(item, found);
			forget(item, found);
		}
	}
";
    let mut source = format!("{head}{}	return found;\n}}\n", scan.repeat(3));
    for index in 0..8 {
        source.push_str(&format!(
            "\nstatic int later_{index}(struct item *item)\n{{\n\treturn helper(item);\n}}\n"
        ));
    }
    source
}

#[test]
fn functions_after_a_label_before_endif_are_extracted() {
    let result = CExtractor::extract_source("mm/scan.c", &label_before_endif());
    let functions = names(&result, NodeKind::Function);
    assert_eq!(functions.len(), 9, "{functions:?}");
    assert_eq!(functions[0], "scan_range");
    assert_eq!(functions[8], "later_7");
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    for call in ["prepare", "split", "helper"] {
        assert!(
            result
                .unresolved_refs
                .iter()
                .any(|reference| reference.reference_name == call),
            "{call}"
        );
    }
}

#[test]
fn a_macro_next_to_a_named_return_type_keeps_the_function_name() {
    let source = "\
static noinline depot_stack_handle_t set_track_prepare(void)
{
	return 0;
}

static noinline int plain_type(void)
{
	return 0;
}

static foo_t __init macro_after_type(void)
{
	return 0;
}

noinline struct foo *tagged(void)
{
	return 0;
}
";
    let result = CExtractor::extract_source("mm/slub.c", source);
    let functions = names(&result, NodeKind::Function);
    assert_eq!(
        functions,
        [
            "set_track_prepare",
            "plain_type",
            "macro_after_type",
            "tagged"
        ]
    );
    let statics = names(&result, NodeKind::Static);
    assert!(statics.is_empty(), "{statics:?}");

    // The original text stays in the signature.
    let function = |name: &str| {
        result
            .nodes
            .iter()
            .find(|node| node.name == name)
            .expect("function was listed above")
    };
    let prepare = function("set_track_prepare");
    assert_eq!(
        prepare.signature.as_deref(),
        Some("static noinline depot_stack_handle_t set_track_prepare(void)")
    );
    assert_eq!(prepare.visibility, Visibility::Private);
    assert_eq!((prepare.start_line, prepare.end_line), (0, 3));
    assert_eq!(
        function("tagged").signature.as_deref(),
        Some("noinline struct foo *tagged(void)")
    );
}

/// Both arms of the conditional open the same block, which the grammar cannot
/// represent. The declarations after that function are still intact.
#[test]
fn declarations_after_an_unreadable_function_are_extracted_and_reported() {
    let source = "\
static int broken(struct item *item, int count)
{
#define STEP 1
	int local = 0;
	struct item *other;

#ifdef CONFIG_A
	if (count) {
#else
	if (!count) {
#endif
		while (local) {
#ifdef CONFIG_B
			if (count) {
#else
			if (!count) {
#endif
				local = 1;
			}
		}
	}
	return local;
}

static int limit = 3;

static int later(struct item *item)
{
	return helper(item);
}
";
    let result = CExtractor::extract_source("lib/broken.c", source);
    assert_eq!(names(&result, NodeKind::Function), ["later"]);
    assert_eq!(names(&result, NodeKind::PreprocessorDef), ["STEP"]);
    // Not the local variables of the unreadable function.
    assert_eq!(names(&result, NodeKind::Static), ["limit"]);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert!(
        result.errors[0].starts_with("partly indexed"),
        "{:?}",
        result.errors
    );
}

/// Signature, start line and docstring as in the source.
#[test]
fn annotated_functions_keep_type_start_and_docstring() {
    let source = "\
#include <windows.h>

/* entry */
BOOL WINAPI DllMain(HINSTANCE module, DWORD reason)
{
	return TRUE;
}

u64 notrace clock(void)
{
	return 0;
}

HRESULT
STDMETHODCALLTYPE
Release(int a)
{
	return 0;
}

cold int rare(void)
{
	return 0;
}
";
    for source in [source.to_string(), source.replace('\n', "\r\n")] {
        let result = CExtractor::extract_source("win/main.c", &source);
        let functions: Vec<_> = result
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Function)
            .map(|node| (node.start_line, node.signature.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            functions,
            [
                (3, "BOOL WINAPI DllMain(HINSTANCE module, DWORD reason)"),
                (8, "u64 notrace clock(void)"),
                (13, "HRESULT STDMETHODCALLTYPE Release(int a)"),
                (20, "cold int rare(void)"),
            ]
        );
        let main = &result.nodes[2];
        assert_eq!(main.name, "DllMain", "{:?}", result.nodes);
        assert_eq!(main.docstring.as_deref(), Some("entry"));
    }
}

/// Without any declaration the parser can place, the whole tree is one error.
#[test]
fn an_error_at_the_root_hides_no_function_and_adds_no_local_variable() {
    let source = "\
int broken(int a)
{
	int local = 0;
	struct item *other;
#ifdef A
	if (a) {
#else
	if (!a) {
#endif
	while (a) {
#ifdef B
	if (a) {
#else
	if (!a) {
#endif
	local = 1;
";
    let result = CExtractor::extract_source("lib/root.c", source);
    let statics = names(&result, NodeKind::Static);
    assert!(statics.is_empty(), "{statics:?}");
    assert!(
        result
            .errors
            .iter()
            .any(|error| error.starts_with("partly indexed")),
        "{:?}",
        result.errors
    );
}

#[test]
fn a_linkage_block_is_not_an_unreadable_declaration() {
    let source = "\
#ifdef __cplusplus
extern \"C\"
{
#endif
int first(int a);
int second(int a);
";
    let result = CExtractor::extract_source("include/first.h", source);
    assert_eq!(names(&result, NodeKind::Function), ["first", "second"]);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
}

#[test]
fn a_type_with_an_attribute_macro_is_extracted() {
    let source = "\
struct aligned {
	int (*open)(void);
} __aligned(8);

struct ops {
	int (*open)(void);
} default_ops;

struct result {
	int (*cb)(void);
} *make_result(void);

struct line {
	int a;
} __aligned(CACHE_LINE);

struct pair {
	int a;
} __make_pair(void);
";
    let result = CExtractor::extract_source("include/aligned.h", source);
    assert_eq!(
        names(&result, NodeKind::Struct),
        ["aligned", "ops", "result", "line", "pair"]
    );
    assert_eq!(
        names(&result, NodeKind::Function),
        ["make_result", "__make_pair"]
    );
}

/// The first word after the API macro was blanked is not in the first column.
#[test]
fn an_api_macro_does_not_hide_declarations_next_to_an_error() {
    let source = "\
#ifndef LIB_H
#ifdef __cplusplus
extern \"C\" {
#endif
LIB_API int first(int a);
LIB_API const char *second(int a);
LIB_API int limit;
struct unread {
** not a comment
";
    let result = CExtractor::extract_source("include/lib.h", source);
    assert_eq!(names(&result, NodeKind::Function), ["first", "second"]);
    assert_eq!(names(&result, NodeKind::Static), ["limit"]);
}

/// The whole block parses, so there is no error node.
#[test]
fn a_complete_linkage_block_is_read() {
    let source = "\
extern \"C\" {
	int first(int a);
	static int limit = 3;
}
";
    let result = CExtractor::extract_source("include/first.h", source);
    assert_eq!(names(&result, NodeKind::Function), ["first"]);
    assert_eq!(names(&result, NodeKind::Static), ["limit"]);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
}

/// A function that the parser cannot read, and more code after it.
fn after_an_unread_function(rest: &str) -> String {
    format!(
        "\
int broken(int a)
{{
	int local = 0;
#ifdef A
	if (a) {{
#else
	if (!a) {{
#endif
	while (a) {{
#ifdef B
	if (a) {{
#else
	if (!a) {{
#endif
{rest}"
    )
}

#[test]
fn functions_in_a_conditional_after_an_unread_function_are_extracted() {
    let source = after_an_unread_function(
        "\
#ifdef HAVE_TLS
static int inside(int a)
{
	return helper(a);
}
#endif
",
    );
    let result = CExtractor::extract_source("lib/tls.c", &source);
    assert_eq!(names(&result, NodeKind::Function), ["inside"]);
    assert!(names(&result, NodeKind::Static).is_empty());
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
}

#[test]
fn indented_functions_and_types_after_an_unread_function_are_extracted() {
    let source = after_an_unread_function(
        "\
  static int indented(int a) {
    return a;
  }
  int prototype(int a);
  struct item { int a; };
  long (*local_callback)(int a);
",
    );
    let result = CExtractor::extract_source("src/prim.c", &source);
    assert_eq!(
        names(&result, NodeKind::Function),
        ["indented", "prototype"]
    );
    assert_eq!(names(&result, NodeKind::Struct), ["item"]);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
}

/// glibc headers close with `__END_DECLS`, which the grammar does not know.
#[test]
fn the_last_function_before_end_decls_is_extracted() {
    let source = "\
#ifndef H
#define H
__BEGIN_DECLS

extern int flock (int fd, int op) __THROW;

__END_DECLS

#endif
";
    let result = CExtractor::extract_source("sys/file.h", source);
    assert_eq!(names(&result, NodeKind::Function), ["flock"]);
}

#[test]
fn an_unread_prototype_is_reported() {
    let source = "\
extern int first (int a) __THROW;

extern int last (int a) __THROW;
";
    let result = CExtractor::extract_source("sys/first.h", source);
    assert!(names(&result, NodeKind::Function).is_empty());
    let [error] = result.errors.as_slice() else {
        panic!("{:?}", result.errors);
    };
    assert!(error.ends_with("near line 1"), "{error}");
}

#[test]
fn a_return_type_before_a_blank_line_keeps_the_function() {
    let source = "\
gboolean

my_func(GtkWidget *w)
{
	return other(w);
}
";
    let result = CExtractor::extract_source("ui/widget.c", source);
    assert_eq!(names(&result, NodeKind::Function), ["my_func"]);
}

/// The shape of `pcre2_substitute`. The grammar ends the macro at its comment
/// and takes `while (0)` and the next word for a statement. Without
/// `CALL_CONVENTION`, that word would be the `int` of the function.
#[test]
fn a_function_that_only_the_original_text_shows_is_extracted() {
    let source = "\
#define STEP() \\
  do { \\
    /* Care! */ \\
    step(); \\
  } \\
  while (0)

LIB_EXPORT int CALL_CONVENTION
substitute(const code_t *code, SPTR subject, SIZE length,
  UCHAR *buffer, SIZE *blength)
{
int rc;
uint32_t options = 0;
int (*callback)(int) = NULL;
return helper(rc);
}

int later(int a)
{
return a;
}
";
    let result = CExtractor::extract_source("src/substitute.c", source);
    assert_eq!(names(&result, NodeKind::Function), ["substitute", "later"]);
    let statics = names(&result, NodeKind::Static);
    assert!(statics.is_empty(), "{statics:?}");
}

/// `__force` in the parameters is an error in both parses. With an annotation
/// before the type, the original text shows the function from there on only.
#[test]
fn a_function_with_an_unread_parameter_is_extracted_once() {
    for (head, signature, end_line) in [
        (
            "static __always_inline bool __must_check is_bad(__force const void *ptr)",
            "static __always_inline bool __must_check is_bad(__force const void *ptr)",
            3,
        ),
        (
            "static __always_inline bool\n__must_check is_bad(__force const void *ptr)",
            "static __always_inline bool __must_check is_bad(__force const void *ptr)",
            4,
        ),
        (
            "static INLINE foo_t PURE is_bad(const char* RESTRICT input, int n)",
            "static INLINE foo_t PURE is_bad(const char* RESTRICT input, int n)",
            3,
        ),
    ] {
        let source = format!("{head}\n{{\n\treturn check_value(ptr);\n}}\n");
        let result = CExtractor::extract_source("linux/err.h", &source);
        let [_file, function] = result.nodes.as_slice() else {
            panic!("{head}: {:?}", result.nodes);
        };
        assert_eq!(function.name, "is_bad");
        assert_eq!(function.signature.as_deref(), Some(signature));
        assert_eq!((function.start_line, function.end_line), (0, end_line));
        let calls: Vec<_> = result
            .unresolved_refs
            .iter()
            .map(|reference| reference.reference_name.as_str())
            .collect();
        assert_eq!(calls, ["check_value"], "{head}");
    }
}

/// The grammar reads `API type_t` as a variable without its semicolon.
#[test]
fn the_start_of_a_function_is_not_a_variable() {
    let source = "\
VKAPI_ATTR VkResult VKAPI_CALL vkCreate(int a);
XMLPUBFUN xmlChar * XMLCALL xmlCopy(int a);

foo_t limit;
foo_t *last;
int later(int a);
";
    let result = CExtractor::extract_source("vulkan/core.h", source);
    assert_eq!(
        names(&result, NodeKind::Function),
        ["vkCreate", "xmlCopy", "later"]
    );
    assert_eq!(names(&result, NodeKind::Static), ["limit", "last"]);
}

/// Error recovery invents nodes without any text.
#[test]
fn no_symbol_has_an_empty_name() {
    for source in [
        "typedef struct node { int a; }\nnode_t\n\n;\n",
        "typedef struct TAG TAG;\n",
        "typedef struct x { int a; } ;\n",
        "struct flags { int : 4; int b : 1; };\n",
        "typedef int;\n#define\n",
        "int = 3;\nint (*)(void);\n",
    ] {
        let result = CExtractor::extract_source("src/node.c", source);
        for node in &result.nodes {
            assert!(!node.name.is_empty(), "{source}: {node:?}");
        }
    }
    let source = "typedef struct node { int a; }\nnode_t\n\n;\n";
    let result = CExtractor::extract_source("src/node.c", source);
    assert_eq!(names(&result, NodeKind::Typedef), ["node_t"]);
}

const UNREADABLE: &str = "\
int broken(int a)
{
#ifdef A
	if (a) {
#else
	if (!a) {
#endif
		while (a) {
#ifdef B
			if (a) {
#else
			if (!a) {
#endif
			}
		}
	}
}

int later(int a)
{
	return a;
}
";

#[tokio::test]
async fn index_and_sync_report_partly_indexed_files() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().canonicalize().expect("canonical temp dir");
    fs::write(
        root.join("whole.c"),
        "int whole(int a)\n{\n\treturn a;\n}\n",
    )
    .expect("write");
    fs::write(root.join("broken.c"), UNREADABLE).expect("write");
    let graph = TokenSave::init(&root).await.expect("init");
    let indexed = graph.index_all().await.expect("index");
    let [(path, reason)] = indexed.partly_indexed.as_slice() else {
        panic!("{:?}", indexed.partly_indexed);
    };
    assert_eq!(path, "broken.c");
    assert!(reason.contains("near line 1"), "{reason}");

    // A sync reports the files it reads.
    let unchanged = graph.sync().await.expect("sync");
    assert!(unchanged.partly_indexed.is_empty());
    fs::write(root.join("another.c"), UNREADABLE).expect("write");
    let synced = graph.sync().await.expect("sync");
    let paths: Vec<_> = synced.partly_indexed.iter().map(|(path, _)| path).collect();
    assert_eq!(paths, ["another.c"]);
    assert!(synced.skipped_paths.is_empty());
}

/// The debug log promises to hold no paths. It goes to standard error, so the
/// test runs itself with the log turned on.
#[tokio::test]
async fn the_debug_log_counts_partly_indexed_files_without_paths() {
    const PROJECT: &str = "TOKENSAVE_TEST_LOG_PROJECT";
    if let Some(root) = std::env::var_os(PROJECT) {
        debug_log::configure(false, None, None);
        let graph = TokenSave::init(Path::new(&root)).await.expect("init");
        graph.index_all().await.expect("index");
        fs::write(Path::new(&root).join("another.c"), UNREADABLE).expect("write");
        graph.sync().await.expect("sync");
        let path = "third.c".to_string();
        fs::write(Path::new(&root).join(&path), UNREADABLE).expect("write");
        graph.sync_if_stale(&[path]).await.expect("targeted sync");
        return;
    }
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().canonicalize().expect("canonical temp dir");
    fs::write(root.join("broken.c"), UNREADABLE).expect("write");
    let output = Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "--exact",
            "--nocapture",
            "the_debug_log_counts_partly_indexed_files_without_paths",
        ])
        .env(PROJECT, &root)
        .env("TOKENSAVE_LOG", "warn")
        .output()
        .expect("run the test binary");
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    let fields: Vec<serde_json::Value> = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["operation"] == "partly_indexed")
        .map(|event| event["fields"].clone())
        .collect();
    // The index, the sync and the targeted sync.
    assert_eq!(fields, vec![serde_json::json!({ "files": 1 }); 3], "{log}");
}

#[tokio::test]
async fn an_existing_index_extracts_c_files_again() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().canonicalize().expect("canonical temp dir");
    fs::write(root.join("scan.c"), label_before_endif()).expect("write source");
    fs::write(root.join("other.rs"), "pub fn other() {}").expect("write source");
    let graph = TokenSave::init(&root).await.expect("init");
    graph.index_all().await.expect("index");

    // An index from before the fix: no revision, and a function is missing.
    for statement in [
        "DELETE FROM metadata WHERE key = 'c_extraction_revision'",
        "DELETE FROM nodes WHERE name = 'later_7'",
    ] {
        graph
            .db()
            .conn()
            .execute(statement, ())
            .await
            .expect("age the index");
    }
    let has_function =
        |nodes: Vec<tokensave_core::types::Node>| nodes.iter().any(|node| node.name == "later_7");
    assert!(!has_function(graph.get_all_nodes().await.expect("nodes")));

    let result = graph.sync().await.expect("sync");
    assert_eq!(result.modified_paths, ["scan.c"]);
    assert!(has_function(graph.get_all_nodes().await.expect("nodes")));
    let result = graph.sync().await.expect("sync");
    assert!(result.modified_paths.is_empty());
}
