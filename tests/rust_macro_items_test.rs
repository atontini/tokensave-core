//! Rust items declared inside item-position macro invocations (#130).

use std::collections::BTreeSet;
use std::fs;
use std::time::Instant;

use tempfile::TempDir;
use tokensave_core::extraction::RustExtractor;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;
use tokensave_core::types::NodeKind;

async fn init_and_sync(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (path, content) in files {
        write_fixture(dir.path(), path, content);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

fn write_fixture(root: &std::path::Path, rel_path: &str, content: &str) {
    let full = root.join(rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create fixture parent dir");
    }
    fs::write(full, content).expect("write fixture file");
}

async fn call_edges(ts: &TokenSave) -> BTreeSet<String> {
    let nodes = ts.get_all_nodes().await.expect("read nodes");
    let label = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| node.qualified_name.clone())
            .unwrap_or_else(|| id.to_string())
    };
    ts.db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("read call edges")
        .iter()
        .map(|edge| format!("{} -> {}", label(&edge.source), label(&edge.target)))
        .collect()
}

async fn graph_snapshot(ts: &TokenSave) -> (BTreeSet<String>, BTreeSet<String>) {
    let nodes = ts.get_all_nodes().await.expect("read nodes");
    let node_keys: BTreeSet<String> = nodes
        .iter()
        .map(|node| {
            format!(
                "{:?}:{}:{}:{}:{}:{}",
                node.kind,
                node.qualified_name,
                node.start_line,
                node.end_line,
                node.start_column,
                node.end_column
            )
        })
        .collect();
    let label = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .map(|node| format!("{:?}:{}", node.kind, node.qualified_name))
            .unwrap_or_else(|| id.to_string())
    };
    let edge_keys: BTreeSet<String> = ts
        .get_all_edges()
        .await
        .expect("read edges")
        .iter()
        .map(|edge| {
            format!(
                "{:?}:{} -> {}",
                edge.kind,
                label(&edge.source),
                label(&edge.target)
            )
        })
        .collect();
    (node_keys, edge_keys)
}

#[tokio::test]
async fn indexes_cfg_rt_function_and_links_caller() {
    let source = "\
macro_rules! cfg_rt { ($($item:item)*) => { $($item)* } }

cfg_rt! {
    pub fn spawn_task() {}
}

pub fn run() {
    spawn_task();
}
";
    let (_dir, ts) = init_and_sync(&[("src/lib.rs", source)]).await;
    let nodes = ts.get_all_nodes().await.expect("read nodes");
    let spawn = nodes
        .iter()
        .find(|node| node.kind == NodeKind::Function && node.name == "spawn_task")
        .expect("spawn_task should be indexed");
    assert_eq!(spawn.start_line, 3, "exact original start line");
    assert_eq!(spawn.end_line, 3, "exact original end line");
    assert_eq!(spawn.start_column, 4, "exact original start column");
    assert_eq!(spawn.end_column, 26, "exact original end column");
    assert_eq!(spawn.qualified_name, "src/lib.rs::spawn_task");

    let calls = call_edges(&ts).await;
    assert!(
        calls.contains("src/lib.rs::run -> src/lib.rs::spawn_task"),
        "expected run -> spawn_task in {calls:#?}"
    );
}

#[test]
fn extracts_pin_project_struct_and_enum() {
    let source = "\
pin_project! {
    #[derive(Debug)]
    #[project = ProjectedProj]
    pub struct Projected<T, U> {
        #[pin]
        pinned: T,
        unpinned: U,
    }

    #[project = StateProj]
    pub enum State<T> {
        Pending {
            #[pin]
            inner: T,
        },
        Done,
    }
}
";
    let result = RustExtractor::extract("src/lib.rs", source);
    assert!(result.errors.is_empty(), "errors: {:?}", result.errors);

    let projected = result
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Struct && node.name == "Projected")
        .expect("Projected struct should be extracted");
    assert_eq!(projected.start_line, 3);
    assert_eq!(projected.end_line, 7);
    assert_eq!(projected.start_column, 4);

    assert!(
        result.nodes.iter().any(|node| node.kind == NodeKind::Field
            && node.name == "pinned"
            && node.start_line == 5),
        "pinned field should be extracted"
    );
    assert!(
        result
            .unresolved_refs
            .iter()
            .any(|uref| uref.reference_kind == EdgeKind::DerivesMacro
                && uref.reference_name == "Debug"
                && uref.from_node_id == projected.id),
        "Debug derive should attach to Projected"
    );

    let state_enum = result
        .nodes
        .iter()
        .find(|node| node.kind == NodeKind::Enum && node.name == "State")
        .expect("State enum should be extracted");
    assert_eq!(state_enum.start_line, 10);
    assert_eq!(state_enum.end_line, 16);
}

#[tokio::test]
async fn extracts_cfg_if_branches_with_exact_positions_and_calls() {
    let source = "\
cfg_if::cfg_if! {
    if #[cfg(unix)] {
        /// Unix implementation
        pub fn platform_spawn() {}
    } // windows branch
    else if #[cfg(windows)] {
        pub fn windows_spawn() {}
    } else {
        pub fn fallback_spawn() {}
    }
}

pub fn launch() {
    platform_spawn();
    windows_spawn();
    fallback_spawn();
}

cfg_if! {
    if #[cfg(feature = \"extra\")] {
        pub fn extra_only() {}
    }
}
";
    let (_dir, ts) = init_and_sync(&[("src/lib.rs", source)]).await;
    let nodes = ts.get_all_nodes().await.expect("read nodes");

    for (name, line) in [
        ("platform_spawn", 3),
        ("windows_spawn", 6),
        ("fallback_spawn", 8),
        ("extra_only", 20),
    ] {
        let node = nodes
            .iter()
            .find(|node| node.kind == NodeKind::Function && node.name == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(node.start_line, line, "line mismatch for {name}");
        assert_eq!(node.start_column, 8, "column mismatch for {name}");
    }

    let platform = nodes
        .iter()
        .find(|node| node.name == "platform_spawn")
        .expect("platform_spawn exists");
    assert_eq!(
        platform.docstring.as_deref(),
        Some("Unix implementation"),
        "doc comment inside cfg_if branch should be preserved"
    );

    let calls = call_edges(&ts).await;
    for target in ["platform_spawn", "windows_spawn", "fallback_spawn"] {
        let expected = format!("src/lib.rs::launch -> src/lib.rs::{target}");
        assert!(
            calls.contains(&expected),
            "missing {expected} in {calls:#?}"
        );
    }
}

#[tokio::test]
async fn supports_nested_modules_impls_and_nested_item_macros() {
    let source = "\
cfg_outer! {
    cfg_inner! {
        pub fn doubly_wrapped() {}
    }
    cfg_if! {
        if #[cfg(unix)] {
            pub fn outer_cfg_unix() {}
        }
    }
}

mod sub {
    my_macro! {
        pub fn inside_mod() {}
    }
}

pub struct Worker;

impl Worker {
    method_macro! {
        pub fn execute(&self) {}
    }
}

pub fn entry(worker: &Worker) {
    doubly_wrapped();
    outer_cfg_unix();
    sub::inside_mod();
    worker.execute();
}

thread_local! {
    pub static COUNTER: u32 = 0;
}

cfg_rt! {
    pub const LIMIT: usize = 4;
    pub type TaskId = u64;
    pub use sub::inside_mod as reexported_mod_fn;
}
";
    let (_dir, ts) = init_and_sync(&[("src/lib.rs", source)]).await;
    let nodes = ts.get_all_nodes().await.expect("read nodes");

    let inside_mod = nodes
        .iter()
        .find(|node| node.kind == NodeKind::Function && node.name == "inside_mod")
        .expect("sub::inside_mod should be indexed");
    assert_eq!(inside_mod.qualified_name, "src/lib.rs::sub::inside_mod");

    let execute = nodes
        .iter()
        .find(|node| node.kind == NodeKind::Method && node.name == "execute")
        .expect("Worker::execute should be indexed as a method");
    assert_eq!(execute.qualified_name, "src/lib.rs::Worker::execute");

    for (kind, name) in [
        (NodeKind::Function, "doubly_wrapped"),
        (NodeKind::Function, "outer_cfg_unix"),
        (NodeKind::Static, "COUNTER"),
        (NodeKind::Const, "LIMIT"),
        (NodeKind::TypeAlias, "TaskId"),
        // Existing `visit_use` keeps the leading `pub ` prefix on `pub use` items.
        (
            NodeKind::Use,
            "pub use sub::inside_mod as reexported_mod_fn",
        ),
    ] {
        assert!(
            nodes
                .iter()
                .any(|node| node.kind == kind && node.name == name),
            "missing {kind:?} {name}"
        );
    }

    let calls = call_edges(&ts).await;
    for expected in [
        "src/lib.rs::entry -> src/lib.rs::doubly_wrapped",
        "src/lib.rs::entry -> src/lib.rs::outer_cfg_unix",
        "src/lib.rs::entry -> src/lib.rs::sub::inside_mod",
        "src/lib.rs::entry -> src/lib.rs::Worker::execute",
    ] {
        assert!(calls.contains(expected), "missing {expected} in {calls:#?}");
    }
}

#[test]
fn trait_item_macro_with_default_and_required_methods() {
    let source = "\
pub trait Runner {
    trait_macro! {
        fn required_method(&self);
        fn default_method(&self) {}
    }
}
";
    let result = RustExtractor::extract("src/lib.rs", source);
    assert!(result.errors.is_empty(), "errors: {:?}", result.errors);
    let methods: Vec<&str> = result
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Method)
        .map(|node| node.name.as_str())
        .collect();
    assert!(
        methods.contains(&"default_method"),
        "expected default_method in {methods:?}"
    );
    // Report whether bodyless trait signatures parse cleanly in standalone mode.
    assert!(
        methods.contains(&"required_method"),
        "expected required_method in {methods:?}"
    );
}

#[test]
fn rejects_macro_rules_dsls_and_function_body_macros() {
    let source = "\
macro_rules! def_template {
    () => {
        pub fn template_fn() {}
        cfg_rt! {
            pub fn nested_template_fn() {}
        }
    };
}

custom_dsl! {
    foo => bar -> baz
}

bitflags! {
    pub struct Flags: u32 {
        const A = 1;
    }
}

lazy_static! {
    pub static ref LAZY: u32 = 1;
}

compile_error!(\"pub fn fake_from_string() {}\");

fake_cfg_if! {
    if not_an_attr {
        pub fn not_cfg_if() {}
    }
}

pub fn holder() {
    my_macro! {
        pub fn local_macro_fn() {}
    }
}

cfg_rt! {
    macro_rules! inner_template {
        () => {
            pub fn inner_template_fn() {}
        };
    }
    pub fn real_after_rules() {}
}

broken_macro! { pub fn unclosed( {
";
    let result = RustExtractor::extract("src/lib.rs", source);
    let indexed: Vec<&str> = result
        .nodes
        .iter()
        .filter(|node| {
            matches!(
                node.kind,
                NodeKind::Function | NodeKind::Method | NodeKind::Struct | NodeKind::Static
            )
        })
        .map(|node| node.name.as_str())
        .collect();
    assert_eq!(indexed, vec!["LAZY", "holder", "real_after_rules"]);
    let lazy = result
        .nodes
        .iter()
        .find(|node| node.name == "LAZY")
        .expect("lazy_static declares static LAZY");
    assert_eq!(lazy.kind, NodeKind::Static);
    assert_eq!(lazy.visibility, tokensave_core::types::Visibility::Pub);
}

#[test]
fn enforces_macro_nesting_depth_cap() {
    let make_nested = |depth: usize, name: &str| {
        let mut s = String::new();
        for i in 0..depth {
            s.push_str(&format!("m{i}! {{\n"));
        }
        s.push_str(&format!("pub fn {name}() {{}}\n"));
        for _ in 0..depth {
            s.push_str("}\n");
        }
        s
    };

    let at_limit = RustExtractor::extract("src/lib.rs", &make_nested(8, "at_limit"));
    assert!(
        at_limit
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::Function && node.name == "at_limit"),
        "depth 8 should be extracted"
    );

    let beyond_limit = RustExtractor::extract("src/lib.rs", &make_nested(12, "too_deep"));
    assert!(
        !beyond_limit
            .nodes
            .iter()
            .any(|node| node.kind == NodeKind::Function && node.name == "too_deep"),
        "depth 12 should stop at the depth cap"
    );
}

#[test]
fn large_file_with_many_macro_calls_extracts_quickly() {
    let mut source = String::new();
    let count = 500;
    for i in 0..count {
        source.push_str(&format!(
            "// padding comment line for macro block {i} to grow the buffer size\n\
             cfg_rt! {{\n    pub fn gen_{i}() {{}}\n}}\n"
        ));
    }
    let start = Instant::now();
    let result = RustExtractor::extract("src/lib.rs", &source);
    let elapsed = start.elapsed();

    let fn_count = result
        .nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Function && node.name.starts_with("gen_"))
        .count();
    assert_eq!(fn_count, count);
    assert!(
        elapsed.as_secs() < 5,
        "extracting {count} macro calls took {elapsed:?}"
    );
}

#[tokio::test]
async fn incremental_sync_matches_fresh_index_for_macro_edits() {
    let v1 = "\
cfg_rt! {
    pub fn first_task() {}
}

pub fn run() {
    first_task();
}
";
    let v2 = "\
cfg_rt! {
    pub fn first_task() {}
    pub fn second_task() {}
}

pub fn run() {
    first_task();
    second_task();
}
";
    let v3 = "\
cfg_rt! {
    pub fn renamed_task() {}
}

pub fn run() {
    renamed_task();
}
";
    let v4 = "\
cfg_rt! {}

pub fn run() {}
";

    let (dir, ts) = init_and_sync(&[("src/lib.rs", v1)]).await;
    for version in [v2, v3, v4] {
        write_fixture(dir.path(), "src/lib.rs", version);
        ts.sync().await.expect("incremental sync");
        let actual = graph_snapshot(&ts).await;

        let (_fresh_dir, fresh_ts) = init_and_sync(&[("src/lib.rs", version)]).await;
        let expected = graph_snapshot(&fresh_ts).await;
        assert_eq!(
            actual, expected,
            "incremental sync diverged for:\n{version}"
        );
    }
}

#[tokio::test]
async fn rust_extraction_revision_reextracts_legacy_index() {
    let source = "\
cfg_rt! {
    pub fn spawn_task() {}
}

pub fn run() {
    spawn_task();
}
";
    let (_dir, ts) = init_and_sync(&[("src/lib.rs", source)]).await;
    let conn = ts.db().conn();
    conn.execute(
        "DELETE FROM metadata WHERE key = 'rust_extraction_revision'",
        (),
    )
    .await
    .expect("delete revision");
    conn.execute("DELETE FROM nodes WHERE name = 'spawn_task'", ())
        .await
        .expect("simulate pre-fix index missing spawn_task");

    let refreshed = ts.sync().await.expect("sync legacy index").modified_paths;
    assert_eq!(refreshed, vec!["src/lib.rs"]);

    let nodes = ts.get_all_nodes().await.expect("read nodes");
    assert!(
        nodes
            .iter()
            .any(|node| node.kind == NodeKind::Function && node.name == "spawn_task"),
        "legacy index should re-extract spawn_task"
    );
    let calls = call_edges(&ts).await;
    assert!(calls.contains("src/lib.rs::run -> src/lib.rs::spawn_task"));
}
