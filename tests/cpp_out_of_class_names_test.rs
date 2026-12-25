//! C++ functions defined outside their class keep the class in their name,
//! and calls reach the overload and the definition they mean (#133).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::extraction::{CppExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, Node, NodeKind};

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, content) in files {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(path, content).expect("write fixture");
    }
}

async fn index(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    write(dir.path(), files);
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    (dir, ts)
}

/// `file:line name` of a node, with the line counted from 1.
fn site(node: &Node) -> String {
    let prefix = format!("{}::", node.file_path);
    let name = node
        .qualified_name
        .strip_prefix(&prefix)
        .unwrap_or(&node.qualified_name);
    format!("{}:{} {name}", node.file_path, node.start_line + 1)
}

/// Every edge of `kind` as `caller -> target`.
async fn links(ts: &TokenSave, kind: EdgeKind) -> BTreeSet<String> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .map_or_else(|| id.to_string(), site)
    };
    ts.db()
        .get_edges_by_kind(kind)
        .await
        .expect("edges")
        .iter()
        .map(|edge| format!("{} -> {}", label(&edge.source), label(&edge.target)))
        .collect()
}

async fn calls(ts: &TokenSave) -> BTreeSet<String> {
    links(ts, EdgeKind::Calls).await
}

fn set(links: &[&str]) -> BTreeSet<String> {
    links.iter().map(ToString::to_string).collect()
}

/// The qualified names of all functions and methods in `source`, in order.
fn function_names(source: &str) -> Vec<String> {
    let result = CppExtractor.extract("a.cpp", source);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let mut functions: Vec<&Node> = result
        .nodes
        .iter()
        .filter(|node| {
            matches!(
                node.kind,
                NodeKind::Function
                    | NodeKind::Method
                    | NodeKind::AbstractMethod
                    | NodeKind::Constructor
                    | NodeKind::Template
            )
        })
        .collect();
    functions.sort_by_key(|node| (node.start_line, node.start_column));
    functions
        .into_iter()
        .map(|node| {
            assert!(
                node.qualified_name.ends_with(&format!("::{}", node.name)),
                "{} is not the last segment of {}",
                node.name,
                node.qualified_name
            );
            node.qualified_name
                .strip_prefix("a.cpp::")
                .unwrap_or(&node.qualified_name)
                .to_string()
        })
        .collect()
}

const OPS_HPP: &str = "#pragma once
namespace cv {
struct OpA { void makeExpr(int); };
struct OpB { void makeExpr(int); };
void run(OpA& a);
}
";

const OPS_CPP: &str = "#include \"ops.hpp\"
namespace cv {
void OpA::makeExpr(int) {}
void OpB::makeExpr(int) {}
void run(OpA& a) { OpA::makeExpr(1); }
}
";

#[tokio::test]
async fn a_member_defined_outside_its_class_keeps_the_class_name() {
    let (_dir, ts) = index(&[("ops.hpp", OPS_HPP), ("ops.cpp", OPS_CPP)]).await;
    assert_eq!(
        calls(&ts).await,
        set(&["ops.cpp:5 cv::run -> ops.cpp:3 cv::OpA::makeExpr"])
    );
    assert_eq!(
        links(&ts, EdgeKind::Reopens).await,
        set(&[
            "ops.cpp:3 cv::OpA::makeExpr -> ops.hpp:3 cv::OpA",
            "ops.cpp:4 cv::OpB::makeExpr -> ops.hpp:4 cv::OpB",
        ])
    );
}

#[tokio::test]
async fn a_call_reaches_the_overload_with_its_argument_count() {
    let (_dir, ts) = index(&[(
        "merge.cpp",
        "namespace cv {
void merge(int a, int b) {}
void merge(int a) { merge(a, 2); }
void both() { merge(1); cv::merge(1, 2); }
}
",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&[
            "merge.cpp:3 cv::merge -> merge.cpp:2 cv::merge",
            "merge.cpp:4 cv::both -> merge.cpp:3 cv::merge",
            "merge.cpp:4 cv::both -> merge.cpp:2 cv::merge",
        ])
    );
}

#[test]
fn definitions_with_a_scope_are_named() {
    assert_eq!(
        function_names(
            "unsigned llvm::StringRef::edit_distance(int a) const { return 0; }
int free_function(int a) { return a; }
::ns::Type ns::make() { return {}; }
int* ns::Type::pointer() { return nullptr; }
const int& ns::Type::reference() const { return x; }
void (*ns::Type::callback())(int) { return nullptr; }
"
        ),
        [
            "llvm::StringRef::edit_distance",
            "free_function",
            "ns::make",
            "ns::Type::pointer",
            "ns::Type::reference",
            "ns::Type::callback",
        ]
    );
}

#[test]
fn special_members_are_named() {
    assert_eq!(
        function_names(
            "namespace cv {
Mat::Mat() : rows(0) {}
Mat::~Mat() {}
Mat& Mat::operator=(const Mat& other) { return *this; }
bool Mat::operator==(const Mat& other) const { return true; }
int Mat::operator()(int i) const { return i; }
Mat::operator bool() const { return true; }
bool operator<(const Mat& a, const Mat& b) { return true; }
}
"
        ),
        [
            "cv::Mat::Mat",
            "cv::Mat::~Mat",
            "cv::Mat::operator=",
            "cv::Mat::operator==",
            "cv::Mat::operator()",
            "cv::Mat::operator bool",
            "cv::operator<",
        ]
    );
}

#[test]
fn nested_scopes_continue_the_enclosing_namespaces() {
    assert_eq!(
        function_names(
            "namespace a::b {
void Outer::Inner::run() {}
namespace c { void C::run() {} }
}
namespace a { namespace d { void D::run() {} } }
void a::b::free_function() {}
"
        ),
        [
            "a::b::Outer::Inner::run",
            "a::b::c::C::run",
            "a::d::D::run",
            "a::b::free_function",
        ]
    );
}

#[test]
fn template_arguments_are_no_part_of_the_class_name() {
    let names = function_names(
        "namespace cv {
template <typename T> void Vec<T>::push(T value) {}
template <> void Vec<int>::clear() {}
template <typename T> T identity(T value) { return value; }
}
",
    );
    assert_eq!(names, ["cv::Vec::push", "cv::Vec::clear", "cv::identity"]);
}

#[test]
fn a_macro_is_no_scope_and_no_name() {
    // The parser reads `result_t open_record` as `result_t::open_record` here,
    // with the `::` missing.
    let names = function_names(
        "BEGIN_NAMESPACE
result_t open_record(int a) { return 0; }
",
    );
    assert_eq!(names, ["open_record"]);

    // Here the return type and the class share one scope.
    let names = function_names(
        "DEVICE void Bar::run() {}
DEVICE void ns::Bar::go() {}
DEVICE Vec<int> Bar::get() {}
",
    );
    assert_eq!(names, ["Bar::run", "ns::Bar::go", "Bar::get"]);

    let names = function_names("int WRAP(open)(const char* path, int flags) { return 0; }\n");
    assert_eq!(names, ["<anonymous>"]);
}

#[tokio::test]
async fn a_default_value_in_the_header_counts_for_the_definition() {
    let (_dir, ts) = index(&[
        (
            "io.hpp",
            "#pragma once
struct File {
    static void write(int a, int b = 0);
    static void write(int a, int b, int c);
};
",
        ),
        (
            "io.cpp",
            "#include \"io.hpp\"
void File::write(int a, int b) {}
void File::write(int a, int b, int c) { write(a); }
",
        ),
        (
            "user.cpp",
            "#include \"io.hpp\"
void user() { File::write(1); File::write(1, 2, 3); }
",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&[
            "io.cpp:3 File::write -> io.cpp:2 File::write",
            "user.cpp:2 user -> io.cpp:2 File::write",
            "user.cpp:2 user -> io.cpp:3 File::write",
        ])
    );
}

#[tokio::test]
async fn overloads_that_differ_by_type_stay_ambiguous() {
    let (_dir, ts) = index(&[(
        "show.cpp",
        "void show(int value) {}
void show(char* value) {}
void user(int value) { show(value); }
void show(float value) { show(static_cast<int>(value)); }
",
    )])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
    let ambiguous = ts.db().get_ambiguous_calls(None, 10).await.expect("ties");
    assert_eq!(ambiguous.len(), 2);
    for call in &ambiguous {
        assert_eq!(call.reference_name, "show", "evidence is not shown");
        assert_eq!(call.candidate_node_ids.len(), 3);
    }
}

#[tokio::test]
async fn a_name_in_std_is_no_project_function() {
    let (_dir, ts) = index(&[(
        "lerp.cpp",
        "struct Box { static float lerp(float a, float b, float t); };
float Box::lerp(float a, float b, float t) { return std::lerp(a, b, t); }
float user(float a, float b) { return std::lerp(a, b, 1) + ::lerp(a, b, 1); }
",
    )])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
}

#[tokio::test]
async fn an_unknown_default_value_is_no_evidence() {
    // Without the declaration of `install`, a call with one argument may mean
    // a template or an overload in the missing header.
    let (_dir, ts) = index(&[(
        "locale.cpp",
        "void Locale::install(int* facet, long id) {}
void Locale::fill() { install(make()); install(make(), 1); }
",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&["locale.cpp:2 Locale::fill -> locale.cpp:1 Locale::install"])
    );
    let edges = ts
        .db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("edges");
    assert_eq!(edges.len(), 1);
}

#[tokio::test]
async fn an_inherited_member_and_an_operator_resolve() {
    let (_dir, ts) = index(&[
        (
            "shape.hpp",
            "#pragma once
struct Base { void area(int a); void area(int a, int b); Base& operator=(const Base& o); };
struct Derived : Base { void area(int a); void run(); Derived& operator=(const Derived& o); };
",
        ),
        (
            "shape.cpp",
            "#include \"shape.hpp\"
void Base::area(int a) {}
void Base::area(int a, int b) {}
Base& Base::operator=(const Base& o) { return *this; }
void Derived::area(int a) { Base::area(a); }
void Derived::run() { area(1); Base::area(1, 2); }
Derived& Derived::operator=(const Derived& o) { Base::operator=(o); return *this; }
",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&[
            "shape.cpp:5 Derived::area -> shape.cpp:2 Base::area",
            "shape.cpp:6 Derived::run -> shape.cpp:5 Derived::area",
            "shape.cpp:6 Derived::run -> shape.cpp:3 Base::area",
            "shape.cpp:7 Derived::operator= -> shape.cpp:4 Base::operator=",
        ])
    );
    assert!(links(&ts, EdgeKind::Extends)
        .await
        .contains("shape.hpp:3 Derived -> shape.hpp:2 Base"));
}

const INHERITED: &str = "namespace ns {
struct Base { void update(int); void update(int, int); };
void Base::update(int a) {}
void Base::update(int a, int b) {}
struct Derived : Base { void run(); };
void Derived::run() { update(1); }
void put(int a) {}
void put(int a, int b) {}
}
using namespace ns;
void user() { put(1); }
";

#[tokio::test]
async fn a_function_near_the_caller_comes_before_an_unrelated_global_one() {
    let expected = set(&[
        "a.cpp:6 ns::Derived::run -> a.cpp:3 ns::Base::update",
        "a.cpp:11 user -> a.cpp:7 ns::put",
    ]);
    for other in [
        "static void update(int x) {}\nstatic void put(int x) {}\n",
        "void update(int x) {}\nvoid put(int x) {}\n",
        "namespace { void update(int x) {}\nvoid put(int x) {} }\n",
    ] {
        let (_dir, ts) = index(&[("a.cpp", INHERITED), ("b.cpp", other)]).await;
        assert_eq!(calls(&ts).await, expected, "{other}");
    }
}

#[tokio::test]
async fn a_function_in_an_included_header_comes_before_an_unrelated_one() {
    let base = "#pragma once
struct Base { void update(int a) {} };
";
    let run = "#include \"../base.hpp\"
struct Other {
  void update();
  void update(int a, int b);
};
struct Derived : Base { void run(); };
void Derived::run() { update(1); }
";
    let (_dir, ts) = index(&[
        ("base.hpp", base),
        ("src/run.cpp", run),
        ("b.cpp", "void update(int x) {}\n"),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&["src/run.cpp:7 Derived::run -> base.hpp:2 Base::update"])
    );
}

#[tokio::test]
async fn unrelated_functions_with_the_same_name_are_a_tie() {
    let (_dir, ts) = index(&[
        (
            "a.cpp",
            "void load(int a, int b, int c) { load(1); }
",
        ),
        ("b.cpp", "void load(int x) {}\n"),
        ("c.cpp", "namespace ns { void load(int x) {} }\n"),
    ])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
}

#[tokio::test]
async fn a_function_of_a_member_struct_is_no_member_of_the_outer_class() {
    let (_dir, ts) = index(&[(
        "sink.cpp",
        "struct Outer {
  struct Sink { void run(int a) {} int count; } sink;
  struct { void operator=(const void*) {} } any;
  union { int whole; char bytes[4]; };
};
",
    )])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let members: BTreeSet<String> = nodes
        .iter()
        .filter(|node| matches!(node.kind, NodeKind::Method | NodeKind::Field))
        .map(|node| node.qualified_name.replace("sink.cpp::", ""))
        .collect();
    assert!(members.contains("Outer::Sink::run"), "{members:?}");
    assert!(members.contains("Outer::Sink::count"), "{members:?}");
    assert!(members.contains("Outer::sink"), "{members:?}");
    assert!(members.contains("Outer::any"), "{members:?}");
    assert!(members.contains("Outer::whole"), "{members:?}");
    for ghost in ["Outer::run", "Outer::count", "Outer::operator="] {
        assert!(!members.contains(ghost), "{members:?}");
    }
}

#[tokio::test]
async fn a_qualified_return_type_after_a_macro_is_no_scope() {
    let (_dir, ts) = index(&[(
        "exp.cpp",
        "namespace special {
HD std::complex<double> exp(std::complex<double> z) { return std::exp(z); }
HD std::complex<double> Gamma::log(std::complex<double> z) { return z; }
void user(std::complex<double> z) { std::exp(z); exp(z); }
}
",
    )])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let functions: BTreeSet<&str> = nodes
        .iter()
        .filter(|node| node.kind == NodeKind::Function)
        .map(|node| node.qualified_name.trim_start_matches("exp.cpp::"))
        .collect();
    assert_eq!(
        functions,
        BTreeSet::from(["special::Gamma::log", "special::exp", "special::user"])
    );
    // Only the plain `exp(z)`. Neither `std::exp(z)` means this function.
    let targets: Vec<(String, Option<u32>)> = ts
        .get_all_edges()
        .await
        .expect("edges")
        .into_iter()
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .map(|edge| (edge.source, edge.line))
        .collect();
    assert_eq!(targets.len(), 1, "{targets:?}");
    assert_eq!(
        calls(&ts).await,
        set(&["exp.cpp:4 special::user -> exp.cpp:2 special::exp"])
    );
}

#[tokio::test]
async fn an_indirect_include_keeps_the_only_function_that_fits() {
    let (_dir, ts) = index(&[
        (
            "base.hpp",
            "#pragma once
namespace t { void put(int a, int b); }
",
        ),
        (
            "base.cpp",
            "#include \"base.hpp\"
namespace t {
void put(int a, int b) {}
}
",
        ),
        ("all.hpp", "#pragma once\n#include \"base.hpp\"\n"),
        (
            "use.cpp",
            "#include \"all.hpp\"
namespace t {
void put(int a) {}
void put(int a, int b, int c) {}
}
void user() { t::put(1, 2); }
void global() { ::t::put(1, 2); }
namespace t {
void inside() { t::put(1, 2); }
}
",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&[
            "use.cpp:6 user -> base.cpp:3 t::put",
            "use.cpp:7 global -> base.cpp:3 t::put",
            "use.cpp:9 t::inside -> base.cpp:3 t::put",
        ])
    );
}

#[tokio::test]
async fn a_plain_call_does_not_reach_a_class_of_the_same_name_elsewhere() {
    let (_dir, ts) = index(&[
        (
            "a.cpp",
            "struct S { void m(int a); void run(); };
void S::m(int a) {}
void S::run() { m(1, 2); }
",
        ),
        (
            "b.cpp",
            "struct S { void m(int a, int b); };
void S::m(int a, int b) {}
",
        ),
    ])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
}

#[tokio::test]
async fn a_definition_for_each_platform_leaves_the_declaration() {
    let definition = "#include \"signal.hpp\"
void Signal::dump(void* context) {}
";
    let (_dir, ts) = index(&[
        (
            "signal.hpp",
            "#pragma once
struct Signal { static void dump(void* context); };
",
        ),
        ("linux.cpp", definition),
        ("windows.cpp", definition),
        (
            "report.cpp",
            "#include \"signal.hpp\"
void report(void* context) { Signal::dump(context); }
",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&["report.cpp:2 report -> signal.hpp:2 Signal::dump"])
    );
}

#[tokio::test]
async fn an_operator_of_an_unknown_class_has_no_link() {
    let (_dir, ts) = index(&[
        (
            "mask.hpp",
            "#pragma once
struct Mask { Mask& operator=(const Mask& other) { return *this; } };
",
        ),
        (
            "pointer.hpp",
            "#pragma once
struct Pointer : Shared<int> {
  using Base = Shared<int>;
  void set(Pointer& other) { Base::operator=(other); }
};
",
        ),
    ])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
}

#[tokio::test]
async fn comments_and_literals_are_no_parameters() {
    let (_dir, ts) = index(&[
        (
            "conv.cpp",
            "void conv(int a /* rows, not cols */) {}
void conv(long a, long b = 0, long c = 0) {}
void sep(const char* s, char d = ',') {}
void sep(const char* s, char d, int n) {}
void user() { conv(1, 2); sep(\"a\"); }
",
        ),
        (
            "view.hpp",
            "#pragma once
struct View {
  void resize(int w, // width, in pixels
              int h = 0);
  void resize(int w, int h, int d);
};
",
        ),
        (
            "view.cpp",
            "#include \"view.hpp\"
void View::resize(int w, int h) {}
void View::resize(int w, int h, int d) { resize(w); }
",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&[
            "conv.cpp:5 user -> conv.cpp:2 conv",
            "conv.cpp:5 user -> conv.cpp:3 sep",
            "view.cpp:3 View::resize -> view.cpp:2 View::resize",
        ])
    );
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let signatures: Vec<&str> = nodes
        .iter()
        .filter(|node| node.file_path == "view.hpp" && node.name == "resize")
        .filter_map(|node| node.signature.as_deref())
        .collect();
    assert!(
        signatures.contains(&"void resize(int w, int h = 0)"),
        "{signatures:?}"
    );
}

#[tokio::test]
async fn a_macro_or_a_pack_leaves_the_count_open() {
    let (_dir, ts) = index(&[(
        "count.cpp",
        "#define NARG(a, b) a, b
#define TWICE(a) (a + a)
void one(int a) {}
void one(int a, int b) {}
void two(int a) {}
void two(int a, int b) {}
void user() { one(NARG(1, 2)); one(OTHER_FILE(1)); two(TWICE(1)); }
template <typename... Args> void pack(Args... args) { one(args...); }
",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&["count.cpp:7 user -> count.cpp:5 two"])
    );
    let ties = ts.db().get_ambiguous_calls(None, 10).await.expect("ties");
    assert!(ties.iter().any(|tie| tie.reference_name == "one"));
}

#[tokio::test]
async fn a_reserved_name_in_std_is_found_by_name() {
    let (_dir, ts) = index(&[(
        "throw.cpp",
        "BEGIN_NAMESPACE_STD
void __throw_error(int code) {}
void user() { std::__throw_error(1); }
",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        set(&["throw.cpp:3 user -> throw.cpp:2 __throw_error"])
    );
}

#[tokio::test]
async fn a_friend_specialization_is_no_target_for_other_languages() {
    let (_dir, ts) = index(&[
        (
            "internal.h",
            "#pragma once
namespace ssl {
template <typename T> T* New();
struct DC { friend DC* New<DC>(); };
}
",
        ),
        (
            "err.go",
            "package main

import \"errors\"

func fail() error { return errors.New(\"x\") }
",
        ),
    ])
    .await;
    assert_eq!(calls(&ts).await, set(&[]));
}

#[tokio::test]
async fn public_queries_return_the_source_spelling() {
    let (_dir, ts) = index(&[(
        "merge.cpp",
        "namespace cv {
void merge(int a, int b) {}
void merge(int a) { cv::merge(a, 2); }
}
",
    )])
    .await;
    let db = ts.db();
    let all = db.get_unresolved_refs().await.expect("all");
    let [call] = all.as_slice() else {
        panic!("one reference: {all:?}");
    };
    let source = call.from_node_id.clone();
    let page = db.get_unresolved_refs_after(0, 10).await.expect("page");
    let sources = std::slice::from_ref(&source);
    let from_source = db
        .get_unresolved_refs_for_sources(sources)
        .await
        .expect("by source");
    let at_site = db
        .get_unresolved_refs_at_sites(&[(source.clone(), call.line)])
        .await
        .expect("by site");
    let names: Vec<&str> = [call, &page[0].1, &from_source[0], &at_site[0]]
        .iter()
        .map(|reference| reference.reference_name.as_str())
        .collect();
    assert_eq!(names, ["cv::merge"; 4]);
}

/// Every node, edge and tie of the graph.
async fn graph(ts: &TokenSave) -> BTreeSet<String> {
    let mut graph: BTreeSet<String> = ts
        .get_all_nodes()
        .await
        .expect("nodes")
        .iter()
        .map(|node| format!("{} {}", node.kind.as_str(), site(node)))
        .collect();
    for kind in [EdgeKind::Calls, EdgeKind::Reopens, EdgeKind::Extends] {
        for link in links(ts, kind).await {
            graph.insert(format!("{} {link}", kind.as_str()));
        }
    }
    for tie in ts.db().get_ambiguous_calls(None, 100).await.expect("ties") {
        graph.insert(format!(
            "tie {}:{} {:?}",
            tie.file_path, tie.line, tie.candidate_node_ids
        ));
    }
    graph
}

#[tokio::test]
async fn a_sync_gives_the_graph_of_a_full_index() {
    // Overloads stand on their own lines: two on one line share a node ID, and
    // only one of them reaches the database.
    const USER: &str = "#include \"ops.hpp\"
void user() { cv::OpA::makeExpr(1); cv::OpA::makeExpr(1, 2); }
";
    const INCLUDING: &str = "#include \"b.hpp\"
struct Local {
    void put(int);
    void put(int, int);
    void run() { put(1); update(1); }
};
";
    let (dir, ts) = index(&[("ops.hpp", OPS_HPP), ("user.cpp", USER)]).await;
    let steps: [&[(&str, &str)]; 7] = [
        // The definition appears, then an overload, then the overload moves.
        &[("ops.cpp", OPS_CPP)],
        &[
            (
                "ops.hpp",
                "#pragma once
namespace cv {
struct OpA {
    static void makeExpr(int);
    static void makeExpr(int, int);
};
struct OpB { void makeExpr(int); };
void run(OpA& a);
}
",
            ),
            (
                "more.cpp",
                "#include \"ops.hpp\"
void cv::OpA::makeExpr(int a, int b) { makeExpr(a); }
",
            ),
        ],
        &[("more.cpp", "#include \"ops.hpp\"\n")],
        &[(
            "ops.cpp",
            "#include \"ops.hpp\"\nvoid cv::OpA::makeExpr(int) {}\n",
        )],
        // An unrelated function appears, then the caller includes its header.
        &[("a.cpp", INHERITED), ("b.hpp", "#pragma once\n")],
        &[(
            "b.hpp",
            "#pragma once\nvoid update(int x) {}\nvoid put(int x) {}\n",
        )],
        &[("a.cpp", INCLUDING)],
    ];
    for (step, files) in steps.into_iter().enumerate() {
        write(dir.path(), files);
        ts.sync().await.expect("sync");
        let synced = graph(&ts).await;

        let fresh = TempDir::new().expect("create temp dir");
        for entry in fs::read_dir(dir.path()).expect("read project") {
            let entry = entry.expect("entry");
            if entry.file_type().expect("file type").is_file() {
                fs::copy(entry.path(), fresh.path().join(entry.file_name())).expect("copy");
            }
        }
        let full = TokenSave::init(fresh.path()).await.expect("init");
        full.index_all().await.expect("index");
        assert_eq!(synced, graph(&full).await, "step {step}");
    }
    assert!(calls(&ts)
        .await
        .contains("user.cpp:2 user -> ops.cpp:2 cv::OpA::makeExpr"));
}

#[tokio::test]
async fn a_sync_selects_the_same_constructor_as_a_full_index() {
    let source = "struct Range {
  Range() {}
  Range(int first) {}
  Range(int first, int last) {}
  template <typename T> Range(T first, T last, int step) {}
  template <typename T> Range(T first, T last, int step, int limit) {}
};
void user() { Range(1, 2); }
";
    let (dir, ts) = index(&[("range.cpp", source)]).await;
    let expected = graph(&ts).await;
    assert_eq!(
        calls(&ts).await,
        set(&["range.cpp:8 user -> range.cpp:4 Range::Range"])
    );
    let edited = format!("{source}// The end.\n");
    write(dir.path(), &[("range.cpp", &edited)]);
    let result = ts.sync().await.expect("sync");
    assert_eq!(result.modified_paths, ["range.cpp"]);
    assert_eq!(graph(&ts).await, expected);
}

#[tokio::test]
async fn an_older_index_is_extracted_again_by_the_next_sync() {
    let (_dir, ts) = index(&[
        ("ops.hpp", OPS_HPP),
        ("ops.cpp", OPS_CPP),
        ("main.py", "def main():\n    pass\n"),
    ])
    .await;
    let expected = graph(&ts).await;
    // What an index written before the fix looks like.
    for statement in [
        "UPDATE nodes SET qualified_name = 'ops.cpp::cv::makeExpr' \
         WHERE file_path = 'ops.cpp' AND name = 'makeExpr'",
        "DELETE FROM edges WHERE kind = 'calls'",
        "DELETE FROM metadata WHERE key = 'cpp_extraction_revision'",
    ] {
        ts.db().conn().execute(statement, ()).await.expect("age");
    }
    assert_ne!(graph(&ts).await, expected);

    let first = ts.sync().await.expect("upgrade");
    assert_eq!(first.files_modified, 2, "only the C++ files");
    assert_eq!(graph(&ts).await, expected);

    let second = ts.sync().await.expect("second sync");
    assert_eq!(second.files_modified, 0, "the upgrade runs once");
}

/// The C recovery of #132 has its own revision, and a `.h` file needs both.
#[tokio::test]
async fn the_c_and_cpp_revisions_complete_an_index_together() {
    let (_dir, ts) = index(&[
        (
            "scan.c",
            "#include \"scan.h\"\nint scan(int a) { return a; }\n",
        ),
        ("scan.h", "#pragma once\nint scan(int a);\n"),
        ("ops.h", OPS_HPP),
        ("ops.cpp", OPS_CPP),
    ])
    .await;
    let expected = graph(&ts).await;
    let c = "c_extraction_revision";
    let cpp = "cpp_extraction_revision";
    for (missing, files) in [
        (vec![c, cpp], vec!["ops.cpp", "ops.h", "scan.c", "scan.h"]),
        (vec![c], vec!["ops.h", "scan.c", "scan.h"]),
        (vec![cpp], vec!["ops.cpp", "ops.h", "scan.h"]),
        (vec![], vec![]),
    ] {
        let conn = ts.db().conn();
        for key in &missing {
            conn.execute("DELETE FROM metadata WHERE key = ?1", [*key])
                .await
                .expect("remove the revision");
        }
        for file in &files {
            let age = "UPDATE nodes SET qualified_name = 'old', signature = 'old' \
                       WHERE file_path = ?1 AND kind != 'file'";
            conn.execute(age, [*file]).await.expect("age the file");
        }

        let mut refreshed = ts.sync().await.expect("sync").modified_paths;
        refreshed.sort();
        assert_eq!(refreshed, files, "missing {missing:?}");
        assert_eq!(graph(&ts).await, expected, "missing {missing:?}");
        for key in [c, cpp] {
            let revision = ts.db().get_metadata(key).await.expect("metadata");
            assert_eq!(revision.as_deref(), Some("1"), "{key}");
        }
        let second = ts.sync().await.expect("second sync").modified_paths;
        assert!(second.is_empty(), "missing {missing:?}: {second:?}");
    }
}
