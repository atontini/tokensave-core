//! C code that the grammar cannot place: labels before a directive and
//! annotation macros next to a named return type (#134).

use std::fs;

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
    // Not the local variables of the unreadable function.
    assert_eq!(names(&result, NodeKind::Static), ["limit"]);
    assert_eq!(result.errors.len(), 1, "{:?}", result.errors);
    assert!(
        result.errors[0].starts_with("partly indexed"),
        "{:?}",
        result.errors
    );
}

#[tokio::test]
async fn an_existing_index_extracts_c_files_again() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().canonicalize().expect("canonical temp dir");
    fs::write(root.join("scan.c"), label_before_endif()).expect("write source");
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
