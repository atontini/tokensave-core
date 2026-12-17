//! Members declared outside a type's body are linked to that type and counted
//! by `get_god_classes`, in every language that has such a construct
//! (extension functions, categories, helpers, implementation parts,
//! out-of-line definitions, trait / mixin uses, …).
//!
//! `P*` tests check that the member is linked and counted; `N*` tests check
//! that nothing is linked where the language does not add a member.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, Node};

async fn index(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        let full = dir.path().join(name);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

/// `(source "kind:name", target "kind:name")` for every edge of `kind`.
async fn edges(ts: &TokenSave, kind: EdgeKind) -> Vec<(String, String)> {
    let nodes: Vec<Node> = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| format!("{}:{}", n.kind.as_str(), n.name))
            .unwrap_or_else(|| id.to_string())
    };
    let mut out: Vec<(String, String)> = ts
        .db()
        .get_edges_by_kind(kind)
        .await
        .expect("edges")
        .iter()
        .map(|e| (label(&e.source), label(&e.target)))
        .collect();
    out.sort();
    out
}

async fn reopens(ts: &TokenSave) -> Vec<(String, String)> {
    edges(ts, EdgeKind::Reopens).await
}

fn has(edges: &[(String, String)], source: &str, target: &str) -> bool {
    edges.iter().any(|(s, t)| s == source && t == target)
}

/// Every god-class row of `name`: `(methods, fields, total)`.
async fn god_rows(ts: &TokenSave, name: &str) -> Vec<(u64, u64, u64)> {
    ts.get_god_classes(None, 1000)
        .await
        .expect("god classes")
        .into_iter()
        .filter(|(n, _, _, _)| n.name == name)
        .map(|(_, m, f, t)| (m, f, t))
        .collect()
}

// ---------------------------------------------------------------------------
// Kotlin
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p01_kotlin_extension_function_and_property_count_towards_receiver() {
    let (_d, ts) = index(&[
        (
            "Foo.kt",
            "package p\nclass Foo {\n    val a: Int = 1\n    fun own() {}\n}\n",
        ),
        (
            "FooExt.kt",
            "package p\nfun Foo.extra() {}\nval Foo.extraProp: Int get() = a\nfun <T> T.gen() {}\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "function:extra", "class:Foo"), "{r:?}");
    assert!(has(&r, "property:extraProp", "class:Foo"), "{r:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 2, 4)]);
}

#[tokio::test]
async fn n01_kotlin_generic_receiver_extends_no_declared_type() {
    let (_d, ts) = index(&[
        ("T.kt", "package p\nclass T\n"),
        ("Gen.kt", "package p\nfun <T> T.gen() {}\n"),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(!r.iter().any(|(s, _)| s == "function:gen"), "{r:?}");
}

#[tokio::test]
async fn kotlin_object_can_receive_extension_members() {
    let (_dir, ts) = index(&[("Obj.kt", "object Obj { fun own() {} }\nfun Obj.extra() {}")]).await;
    let links = reopens(&ts).await;
    assert!(
        has(&links, "function:extra", "kotlin_object:Obj"),
        "{links:?}"
    );
    assert_eq!(god_rows(&ts, "Obj").await, vec![(2, 0, 2)]);
}

// ---------------------------------------------------------------------------
// Scala
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p02_scala_extension_clause_and_implicit_class_methods_count() {
    let (_d, ts) = index(&[
        ("Foo.scala", "class Foo {\n  val a: Int = 1\n  def own(): Unit = ()\n}\n"),
        (
            "FooSyntax.scala",
            "object FooSyntax {\n  extension (f: Foo) def extra(): Unit = ()\n  implicit class RichFoo(val f: Foo) {\n    def rich(): Unit = ()\n  }\n}\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "method:extra", "class:Foo"), "{r:?}");
    assert!(has(&r, "method:rich", "class:Foo"), "{r:?}");
    // The wrapper's own parameter `f` is not a member of `Foo`.
    assert_eq!(god_rows(&ts, "Foo").await, vec![(3, 1, 4)]);
}

// ---------------------------------------------------------------------------
// Dart
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-dart")]
#[tokio::test]
async fn p03_dart_extension_on_type_adds_its_members() {
    let (_d, ts) = index(&[
        ("lib/foo.dart", "class Foo {\n  int a = 1;\n  void own() {}\n}\n"),
        (
            "lib/foo_ext.dart",
            "import 'foo.dart';\nextension FooExt on Foo {\n  void extra() {}\n  int get extraProp => a;\n}\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "extension:FooExt", "class:Foo"), "{r:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(3, 1, 4)]);
}

// ---------------------------------------------------------------------------
// Objective-C
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-objc")]
#[tokio::test]
async fn p04_objc_category_and_implementations_merge_into_the_class() {
    let (_d, ts) = index(&[
        ("Foo.h", "@interface Foo : NSObject\n@property int a;\n- (void)own;\n@end\n"),
        ("Foo+Extra.h", "#import \"Foo.h\"\n@interface Foo (Extra)\n- (void)extra;\n@end\n"),
        (
            "Foo.m",
            "#import \"Foo.h\"\n@implementation Foo\n- (void)own {}\n@end\n@implementation Foo (Extra)\n- (void)extra {}\n@end\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "impl:Foo", "class:Foo"), "{r:?}");
    assert!(
        has(&r, "class:Foo", "class:Foo"),
        "category → main interface: {r:?}"
    );
    // Declarations and their definitions count once: own, extra, property a.
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 1, 3)]);
}

#[tokio::test]
async fn n04_reopens_edges_never_loop_on_one_node() {
    let (_d, ts) = index(&[
        #[cfg(feature = "lang-objc")]
        (
            "Foo.h",
            "@interface Foo : NSObject\n@end\n@interface Foo (Extra)\n@end\n",
        ),
        ("Model.swift", "class Model {}\nextension Model {}\n"),
    ])
    .await;
    let raw = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .expect("edges");
    assert!(raw.iter().all(|e| e.source != e.target), "{raw:?}");
}

// ---------------------------------------------------------------------------
// VB.NET
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-vbnet")]
#[tokio::test]
async fn p05_vbnet_extension_methods_and_partial_parts_count_once() {
    let (_d, ts) = index(&[
        ("Foo.vb", "Public Class Foo\n    Public A As Integer\n    Public Sub Own()\n    End Sub\nEnd Class\n"),
        (
            "FooExtensions.vb",
            "Imports System.Runtime.CompilerServices\nPublic Module FooExtensions\n    <Extension()>\n    Public Sub Extra(f As Foo)\n    End Sub\n    Public Sub NotExtension(f As Foo)\n    End Sub\nEnd Module\n",
        ),
        ("FooPart.vb", "Partial Public Class Foo\n    Public Sub PartTwo()\n    End Sub\nEnd Class\n"),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "method:Extra", "class:Foo"), "{r:?}");
    assert!(!r.iter().any(|(s, _)| s == "method:NotExtension"), "{r:?}");
    // Own + PartTwo + Extra, one row for the partial type.
    assert_eq!(god_rows(&ts, "Foo").await, vec![(3, 1, 4)]);
}

// ---------------------------------------------------------------------------
// C#: an extension on a partial type reaches the canonical part
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p06_csharp_extension_on_partial_type_counts_once() {
    let (_d, ts) = index(&[
        ("CartA.cs", "namespace App;\npublic partial class Cart { public void Add() {} }\n"),
        ("CartB.cs", "namespace App;\npublic partial class Cart { public void Clear() {} }\n"),
        (
            "CartExtensions.cs",
            "namespace App;\npublic static class CartExtensions { public static int Count(this Cart c) => 0; }\n",
        ),
    ])
    .await;
    assert_eq!(god_rows(&ts, "Cart").await, vec![(3, 0, 3)]);
}

// ---------------------------------------------------------------------------
// PHP traits, Ruby mixins / refinements / reopenings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn csharp_reopens_respects_qualified_receivers_and_skips_arrays() {
    let (_dir, ts) = index(&[
        (
            "A.cs",
            "namespace A; public class Foo { public void Own() {} }",
        ),
        (
            "B.cs",
            "namespace B; public class Foo { public void Own() {} }",
        ),
        (
            "Extensions.cs",
            "public static class Extensions {
                public static void Extra(this global::B.Foo value) {}
                public static void ArrayExtra(this B.Foo[] values) {}
                public static void Missing(this C.Foo value) {}
                public static void Ambiguous(this Foo value) {}
            }",
        ),
    ])
    .await;
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 0, 2), (1, 0, 1)]);
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let target = nodes
        .iter()
        .find(|n| n.name == "Foo" && n.file_path == "B.cs")
        .unwrap();
    let source = nodes.iter().find(|n| n.name == "Extra").unwrap();
    let links = ts.db().get_edges_by_kind(EdgeKind::Reopens).await.unwrap();
    assert_eq!(links.len(), 1, "{links:?}");
    assert_eq!(links[0].source, source.id);
    assert_eq!(links[0].target, target.id);
}

#[cfg(feature = "lang-php")]
#[tokio::test]
async fn p07_php_trait_members_count_in_the_using_class() {
    let (_d, ts) = index(&[
        (
            "Ext.php",
            "<?php\ntrait Layer { public function nested() {} }
            trait Left { use Layer; }
            trait Right { use Layer; }
            trait Ext { use Left, Right; public function extra() {} }",
        ),
        (
            "Foo.php",
            "<?php\nclass Foo {\n    use Ext;\n    public $a;\n    public function own() {}\n}\n",
        ),
    ])
    .await;
    let i = edges(&ts, EdgeKind::Implements).await;
    assert!(has(&i, "class:Foo", "trait:Ext"), "{i:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(3, 1, 4)]);
}

#[cfg(feature = "lang-ruby")]
#[tokio::test]
async fn p08_ruby_reopening_mixin_and_refinement_count_once() {
    let (_d, ts) = index(&[
        ("foo.rb", "class Foo\n  attr_accessor :a\n  def own; end\nend\n"),
        (
            "foo_ext.rb",
            "class Foo\n  def extra; end\nend\n\nmodule Ref\n  refine Foo do\n    def refined; end\n  end\nend\n\nmodule Mixin\n  def mixed; end\nend\n\nclass Foo\n  include Mixin\nend\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "method:refined", "class:Foo"), "{r:?}");
    // a, a=, own, extra, mixed, refined — one row for the reopened class.
    assert_eq!(god_rows(&ts, "Foo").await, vec![(6, 0, 6)]);
}

// ---------------------------------------------------------------------------
// Go, Pascal / Delphi, ABAP, Fortran
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p09_go_receiver_methods_count_towards_the_struct() {
    let (_d, ts) = index(&[
        ("go.mod", "module example.com/p\n\ngo 1.22\n"),
        (
            "foo.go",
            "package p\n\ntype Foo struct {\n\tA int\n}\n\nfunc (f *Foo) Own() {}\n",
        ),
        ("foo_ext.go", "package p\n\nfunc (f Foo) Extra() {}\n"),
    ])
    .await;
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 1, 3)]);
}

#[cfg(feature = "lang-pascal")]
#[tokio::test]
async fn p10_pascal_class_helper_and_implementations_count_once() {
    let (_d, ts) = index(&[(
        "FooU.pas",
        "unit FooU;\ninterface\ntype\n  TFoo = class\n    A: Integer;\n    procedure Own;\n  end;\n  TFooHelper = class helper for TFoo\n    procedure Extra;\n  end;\nimplementation\nprocedure TFoo.Own;\nbegin\nend;\nprocedure TFooHelper.Extra;\nbegin\nend;\nend.\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "type_alias:TFooHelper", "class:TFoo"), "{r:?}");
    // Own (declared and implemented) and Extra (through the helper).
    assert_eq!(god_rows(&ts, "TFoo").await, vec![(2, 1, 3)]);
}

#[cfg(feature = "lang-abap")]
#[tokio::test]
async fn p11_abap_implementation_adds_its_methods_to_the_definition() {
    let (_d, ts) = index(&[(
        "zfoo.abap",
        "CLASS lcl_foo DEFINITION.\n  PUBLIC SECTION.\n    DATA a TYPE i.\n    METHODS own.\nENDCLASS.\n\nCLASS lcl_foo IMPLEMENTATION.\n  METHOD own.\n  ENDMETHOD.\nENDCLASS.\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "impl:lcl_foo", "class:lcl_foo"), "{r:?}");
    assert_eq!(god_rows(&ts, "lcl_foo").await, vec![(1, 1, 2)]);
}

#[cfg(feature = "lang-fortran")]
#[tokio::test]
async fn p12_fortran_type_bound_procedures_count_towards_the_type() {
    let (_d, ts) = index(&[(
        "m.f90",
        "module m\n  type :: Foo\n    integer :: a\n  contains\n    procedure :: own\n    procedure, pass :: run => foo_run\n  end type Foo\ncontains\n  subroutine own(self)\n    class(Foo) :: self\n  end subroutine own\n  integer function foo_run(self)\n    class(Foo), intent(in) :: self\n    foo_run = 1\n  end function foo_run\n  subroutine unrelated()\n  end subroutine unrelated\nend module m\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "function:own", "struct:Foo"), "{r:?}");
    assert!(has(&r, "function:foo_run", "struct:Foo"), "{r:?}");
    assert!(!r.iter().any(|(s, _)| s == "function:unrelated"), "{r:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 1, 3)]);
}

// ---------------------------------------------------------------------------
// Perl
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-perl")]
#[tokio::test]
async fn p13_perl_qualified_subs_and_reopened_packages_link_to_the_package() {
    let (_d, ts) = index(&[
        (
            "lib/Foo.pm",
            "package Foo;\nsub new { bless {}, shift }\nsub own { 1 }\n1;\n",
        ),
        (
            "lib/Foo/Ext.pm",
            "package Foo;\nsub extra { 1 }\npackage main;\nsub Foo::extra2 { 1 }\n1;\n",
        ),
        ("script.pl", "package main;\nsub run { 1 }\n1;\n"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    assert!(
        nodes.iter().any(|n| n.name == "extra2"),
        "qualified sub is indexed by its own name"
    );
    assert!(
        !nodes
            .iter()
            .any(|n| n.name == "Foo" && n.kind.as_str() == "function"),
        "`sub Foo::extra2` must not create a function named Foo"
    );
    let r = reopens(&ts).await;
    assert!(has(&r, "function:extra2", "module:Foo"), "{r:?}");
    assert!(
        has(&r, "module:Foo", "module:Foo"),
        "reopened package: {r:?}"
    );
    assert!(
        !r.iter()
            .any(|(s, t)| s == "module:main" || t == "module:main"),
        "{r:?}"
    );
}

// ---------------------------------------------------------------------------
// C++ / CUDA
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p14_cpp_out_of_line_definitions_link_without_double_counting() {
    let (_d, ts) = index(&[
        ("Foo.h", "class Foo {\npublic:\n    int a;\n    void own();\n};\n"),
        (
            "Foo.cpp",
            "#include \"Foo.h\"\nnamespace util { void helper(); }\nvoid Foo::own() { a = 1; }\nvoid util::helper() {}\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "function:own", "class:Foo"), "{r:?}");
    assert!(
        !r.iter().any(|(s, _)| s == "function:helper"),
        "a namespace is no type: {r:?}"
    );
    assert_eq!(god_rows(&ts, "Foo").await, vec![(1, 1, 2)]);
}

#[cfg(feature = "lang-cuda")]
#[tokio::test]
async fn cuda_qualified_out_of_line_definition_links_to_its_class() {
    let (_d, ts) = index(&[
        (
            "kernel.cu",
            "class Bar {\npublic:\n    int b;\n    __device__ void run();\n};\n__device__ void Bar::run() { b = 1; }\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(
        has(&r, "function:run", "class:Bar"),
        "CUDA qualifier: {r:?}"
    );
}

// ---------------------------------------------------------------------------
// Lean
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-lean")]
#[tokio::test]
async fn p15_lean_dot_definitions_link_to_the_structure() {
    let (_d, ts) = index(&[(
        "Foo.lean",
        "structure Foo where\n  a : Nat\n\ndef Foo.extra (f : Foo) : Nat := f.a\n\nnamespace Foo\ndef inner (f : Foo) : Nat := f.a\nend Foo\n\ndef Nat.twice (n : Nat) : Nat := n + n\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "function:Foo.extra", "struct:Foo"), "{r:?}");
    assert!(has(&r, "function:inner", "struct:Foo"), "{r:?}");
    assert!(!r.iter().any(|(s, _)| s == "function:Nat.twice"), "{r:?}");
}

// ---------------------------------------------------------------------------
// TypeScript / JavaScript
// ---------------------------------------------------------------------------

#[tokio::test]
async fn p16_typescript_augmentation_and_prototype_method_count_once() {
    let (_d, ts) = index(&[
        ("src/foo.ts", "export class Foo {\n  a = 1;\n  own() {}\n}\n"),
        (
            "src/augment.ts",
            "import { Foo } from './foo';\ndeclare module './foo' {\n  interface Foo { extra(): void; }\n}\nFoo.prototype.extra = function () {};\n",
        ),
    ])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "interface:Foo", "class:Foo"), "{r:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 1, 3)]);
}

#[tokio::test]
async fn typescript_augmentation_only_links_to_the_named_module() {
    let (_dir, ts) = index(&[
        ("src/a.ts", "export class Foo { own() {} }"),
        ("src/b.ts", "export class Foo { own() {} }"),
        (
            "src/augment.ts",
            "export {}; declare module './b.js' { interface Foo { extra(): void } }",
        ),
        (
            "src/a.d.ts",
            "declare module 'first' { interface Foo { fromA(): void } }",
        ),
        (
            "src/b.d.ts",
            "declare module 'second' { interface Foo { fromB(): void } }",
        ),
        (
            "src/pkg.ts",
            "export {}; declare module 'second' { interface Foo { augmentsB(): void } }",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let path = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .unwrap()
            .file_path
            .as_str()
    };
    let mut links: Vec<_> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .unwrap()
        .iter()
        .map(|edge| (path(&edge.source), path(&edge.target)))
        .collect();
    links.sort_unstable();
    assert_eq!(
        links,
        vec![("src/augment.ts", "src/b.ts"), ("src/pkg.ts", "src/b.d.ts")]
    );
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 0, 2), (1, 0, 1)]);
}

#[tokio::test]
async fn p17_javascript_prototype_assignment_is_a_method_of_the_class() {
    let (_d, ts) = index(&[(
        "foo.js",
        "class Foo {\n  own() {}\n}\nFoo.prototype.extra = function () {};\nconst bar = { x: 1 };\nbar.y = function () {};\nmodule.exports = { Foo };\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "method:extra", "class:Foo"), "{r:?}");
    assert!(
        !r.iter().any(|(s, _)| s == "method:y"),
        "only `X.prototype.m` adds a method: {r:?}"
    );
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 0, 2)]);
}

// ---------------------------------------------------------------------------
// SystemVerilog, Clojure, Elixir
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-systemverilog")]
#[tokio::test]
async fn p18_systemverilog_out_of_class_bodies_belong_to_the_class() {
    let (_d, ts) = index(&[(
        "foo.sv",
        "class Foo;\n  int a;\n  extern function void own();\n  extern task run();\nendclass\n\nfunction void Foo::own();\nendfunction\n\ntask Foo::run();\nendtask\n",
    )])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    assert!(
        !nodes
            .iter()
            .any(|n| n.name == "Foo" && n.kind.as_str() != "class"),
        "the class scope must not name the subroutine"
    );
    let r = reopens(&ts).await;
    assert!(has(&r, "function:own", "class:Foo"), "{r:?}");
    assert!(has(&r, "function:run", "class:Foo"), "{r:?}");
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 0, 2)]);
}

#[cfg(feature = "lang-clojure")]
#[tokio::test]
async fn p19_clojure_extend_type_and_extend_protocol_methods_link_to_the_type() {
    let (_d, ts) = index(&[(
        "src/p/core.clj",
        "(ns p.core)\n(defprotocol Loud (shout [this]) (whisper [this]))\n(defrecord Foo [a])\n(defrecord Bar [b])\n(extend-type Foo Loud (shout [this] \"!\"))\n(extend-protocol Loud Bar (whisper [this] \"...\"))\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(has(&r, "method:shout", "class:Foo"), "{r:?}");
    assert!(has(&r, "method:whisper", "class:Bar"), "{r:?}");
    assert!(
        !r.iter().any(|(_, t)| t == "class:Loud"),
        "a protocol is no target: {r:?}"
    );
}

#[cfg(feature = "lang-elixir")]
#[tokio::test]
async fn p20_elixir_defimpl_functions_link_to_the_implementing_module() {
    let (_d, ts) = index(&[(
        "lib/foo.ex",
        "defmodule Foo do\n  defstruct [:a]\n  def own(f), do: f.a\nend\n\ndefimpl String.Chars, for: Foo do\n  def to_string(_f), do: \"foo\"\nend\n",
    )])
    .await;
    let r = reopens(&ts).await;
    assert!(
        r.iter()
            .any(|(s, t)| s.starts_with("function:to_string") && t == "module:Foo"),
        "{r:?}"
    );
}

// ---------------------------------------------------------------------------
// Method counting scope
// ---------------------------------------------------------------------------

#[tokio::test]
async fn n21_function_children_of_a_type_keep_their_classification() {
    // `function` counts as a method only when it extends the type from
    // outside its body; a type's own `function` child is a member (total)
    // but not a method, as before.
    let (_d, ts) = index(&[
        ("Foo.kt", "package p\nclass Foo {\n    fun own() {}\n}\n"),
        ("FooExt.kt", "package p\nfun Foo.extra() {}\n"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let foo = nodes
        .iter()
        .find(|n| n.name == "Foo" && n.kind.as_str() == "class")
        .expect("class Foo");
    let mut inner = foo.clone();
    inner.id = format!("function:synthetic-inner-{}", foo.id);
    inner.kind = tokensave_core::types::NodeKind::Function;
    inner.name = "inner".to_string();
    inner.qualified_name = format!("{}::inner", foo.qualified_name);
    inner.parent_id = Some(foo.id.clone());
    ts.db()
        .insert_nodes(&[inner])
        .await
        .expect("insert synthetic child");

    // Methods: own (method) + extra (external function); inner only in total.
    assert_eq!(god_rows(&ts, "Foo").await, vec![(2, 0, 3)]);
}

// ---------------------------------------------------------------------------
// Incremental sync: a `.h` header rebuilds the reopening table only when it
// declares (or declared) Objective-C class parts, and the result matches a
// fresh index of the same files.
// ---------------------------------------------------------------------------

#[cfg(feature = "lang-objc")]
const OBJC_MAIN_H: &str = "@interface Foo : NSObject\n- (void)own;\n@end\n";
#[cfg(feature = "lang-objc")]
const OBJC_CATEGORY_H: &str = "@interface Foo (Extra)\n- (void)extra;\n@end\n";
#[cfg(feature = "lang-objc")]
const OBJC_IMPL_M: &str =
    "#import \"Foo.h\"\n@implementation Foo\n- (void)own {}\n@end\n@implementation Foo (Extra)\n- (void)extra {}\n@end\n";
#[cfg(feature = "lang-objc")]
const CPP_H: &str = "class Widget {\npublic:\n    void draw();\n};\n";

/// `reopens` edges as `(source kind:name@file, target kind:name@file)`.
#[cfg(feature = "lang-objc")]
async fn reopens_with_files(ts: &TokenSave) -> Vec<(String, String)> {
    let nodes: Vec<Node> = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| format!("{}:{}@{}", n.kind.as_str(), n.name, n.file_path))
            .unwrap_or_else(|| id.to_string())
    };
    let mut out: Vec<(String, String)> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .expect("edges")
        .iter()
        .map(|e| (label(&e.source), label(&e.target)))
        .collect();
    out.sort();
    out
}

/// Applies `changes` (`None` deletes the file) to an indexed project, syncs
/// incrementally, and checks the `reopens` edges against a fresh index of
/// the final files.
#[cfg(feature = "lang-objc")]
async fn assert_incremental_matches_fresh(
    initial: &[(&str, &str)],
    changes: &[(&str, Option<&str>)],
) -> Vec<(String, String)> {
    let (dir, ts) = index(initial).await;
    for (name, content) in changes {
        let path = dir.path().join(name);
        match content {
            Some(text) => fs::write(&path, text).expect("write change"),
            None => fs::remove_file(&path).expect("remove file"),
        }
    }
    ts.sync().await.expect("incremental sync");
    let incremental = reopens_with_files(&ts).await;

    let mut final_files: Vec<(String, String)> = initial
        .iter()
        .map(|(n, c)| ((*n).to_string(), (*c).to_string()))
        .collect();
    for (name, content) in changes {
        final_files.retain(|(n, _)| n != name);
        if let Some(text) = content {
            final_files.push(((*name).to_string(), (*text).to_string()));
        }
    }
    let refs: Vec<(&str, &str)> = final_files
        .iter()
        .map(|(n, c)| (n.as_str(), c.as_str()))
        .collect();
    let (_fresh_dir, fresh) = index(&refs).await;
    assert_eq!(
        incremental,
        reopens_with_files(&fresh).await,
        "incremental sync diverged from a fresh index"
    );
    incremental
}

#[cfg(feature = "lang-objc")]
#[tokio::test]
async fn n22_removing_the_main_interface_from_a_header_relinks_the_parts() {
    // `Foo.h` stops declaring `@interface Foo`: the parts must link to the
    // next canonical part, exactly as a fresh index does.
    let edges = assert_incremental_matches_fresh(
        &[
            ("Foo.h", OBJC_MAIN_H),
            ("Foo+Extra.h", OBJC_CATEGORY_H),
            ("Foo.m", OBJC_IMPL_M),
        ],
        &[("Foo.h", Some("// moved\n"))],
    )
    .await;
    assert!(
        !edges.is_empty(),
        "the remaining parts are still linked: {edges:?}"
    );
}

#[cfg(feature = "lang-objc")]
#[tokio::test]
async fn n23_deleting_an_objc_header_relinks_the_parts() {
    assert_incremental_matches_fresh(
        &[
            ("Foo.h", OBJC_MAIN_H),
            ("Foo+Extra.h", OBJC_CATEGORY_H),
            ("Foo.m", OBJC_IMPL_M),
        ],
        &[("Foo.h", None)],
    )
    .await;
}

#[cfg(feature = "lang-objc")]
#[tokio::test]
async fn n24_adding_a_category_header_links_it() {
    let edges = assert_incremental_matches_fresh(
        &[("Foo.h", OBJC_MAIN_H), ("Foo.m", OBJC_IMPL_M)],
        &[("Foo+Extra.h", Some(OBJC_CATEGORY_H))],
    )
    .await;
    assert!(
        edges.iter().any(|(s, _)| s == "class:Foo@Foo+Extra.h"),
        "the new category links to the main interface: {edges:?}"
    );
}

#[cfg(feature = "lang-objc")]
#[tokio::test]
async fn n25_editing_a_cpp_header_keeps_the_reopening_table_correct() {
    assert_incremental_matches_fresh(
        &[
            ("Foo.h", OBJC_MAIN_H),
            ("Foo+Extra.h", OBJC_CATEGORY_H),
            ("Foo.m", OBJC_IMPL_M),
            ("Widget.h", CPP_H),
        ],
        &[(
            "Widget.h",
            Some("class Widget {\npublic:\n    void draw();\n    void hide();\n};\n"),
        )],
    )
    .await;
}
