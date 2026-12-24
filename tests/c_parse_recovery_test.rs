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

#[test]
fn a_macro_on_an_earlier_line_does_not_join_the_next_declaration() {
    let source = "\
__BEGIN_DECLS

/* About foo. */
int foo(void);
";
    let result = CExtractor::extract_source("include/foo.h", source);
    let foo = result
        .nodes
        .iter()
        .find(|node| node.name == "foo")
        .expect("foo");
    assert_eq!(foo.signature.as_deref(), Some("int foo(void)"));
    assert_eq!(foo.start_line, 3);
    assert_eq!(foo.docstring.as_deref(), Some("About foo."));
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
";
    let result = CExtractor::extract_source("include/aligned.h", source);
    assert_eq!(
        names(&result, NodeKind::Struct),
        ["aligned", "ops", "result"]
    );
    assert_eq!(names(&result, NodeKind::Function), ["make_result"]);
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
    assert!(reason.contains("near line 2"), "{reason}");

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
