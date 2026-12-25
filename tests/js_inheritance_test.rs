//! `extends` links of JavaScript classes (#135).

#![allow(clippy::expect_used)]

use std::fs;
use std::path::Path;

use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

struct Project {
    _temp: tempfile::TempDir,
    graph: TokenSave,
}

fn write(root: &Path, file: &str, source: &str) {
    let path = root.join(file);
    fs::create_dir_all(path.parent().expect("parent")).expect("create directory");
    fs::write(path, source).expect("write source");
}

impl Project {
    async fn new(files: &[(&str, &str)]) -> Self {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().canonicalize().expect("canonical temp dir");
        for (file, source) in files {
            write(&root, file, source);
        }
        let graph = TokenSave::init(&root).await.expect("init");
        graph.index_all().await.expect("index");
        Self { _temp: temp, graph }
    }

    fn root(&self) -> &Path {
        self.graph.project_root()
    }

    /// Every `extends` link as `file:Class > file:Base`.
    async fn links(&self) -> Vec<String> {
        links(&self.graph).await
    }

    /// Applies the changes with a sync and checks that a fresh index of the
    /// same files has the same links.
    async fn change(&self, files: &[(&str, Option<&str>)]) -> Vec<String> {
        for (file, source) in files {
            match source {
                Some(source) => write(self.root(), file, source),
                None => fs::remove_file(self.root().join(file)).expect("remove"),
            }
        }
        self.graph.sync().await.expect("sync");
        let synced = self.links().await;
        self.graph.index_all().await.expect("index");
        assert_eq!(synced, self.links().await, "the sync differs from an index");
        synced
    }
}

async fn links(graph: &TokenSave) -> Vec<String> {
    let nodes = graph.get_all_nodes().await.expect("nodes");
    let name = |id: &str| {
        let node = nodes.iter().find(|node| node.id == id).expect("node");
        format!("{}:{}", node.file_path, node.name)
    };
    let edges = graph.get_all_edges().await.expect("edges");
    let mut links: Vec<_> = edges
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Extends)
        .map(|edge| format!("{} > {}", name(&edge.source), name(&edge.target)))
        .collect();
    links.sort();
    links
}

#[tokio::test]
async fn the_example_of_the_issue_has_both_links() {
    let project = Project::new(&[
        ("base.mjs", "export class Base {}\n"),
        (
            "use.mjs",
            "import { Base } from \"./base.mjs\";\nclass Local {}\nexport class FromImport extends Base {}\nexport class FromSameFile extends Local {}\n",
        ),
    ])
    .await;
    assert_eq!(
        project.links().await,
        [
            "use.mjs:FromImport > base.mjs:Base",
            "use.mjs:FromSameFile > use.mjs:Local"
        ]
    );
}

#[tokio::test]
async fn every_way_to_import_a_base_class_is_followed() {
    // `other/base.js` has a class of the same name that nothing imports.
    let base = "class Base {}\nclass Second {}\nmodule.exports = { Base, Second };\n";
    let esm = "export default class Base {}\nexport class Second {}\n";
    let project = Project::new(&[
        ("lib/base.cjs", base),
        ("lib/esm.js", esm),
        ("other/base.js", base),
        ("only.js", "module.exports = class extends Object {};\n"),
        (
            "a/esm.jsx",
            "import Renamed, { Second as Two } from '../lib/esm.js';\nimport * as ns from '../lib/esm';\nimport Anonymous from '../only';\nclass A extends Renamed {}\nclass B extends Two {}\nclass C extends ns.Second {}\nclass D extends Anonymous {}\n",
        ),
        (
            "a/common.cjs",
            "const { Base, Second: Two } = require('../lib/base.cjs');\nconst base = require('../lib/base.cjs');\nvar Direct = require('../lib/base.cjs').Second;\nclass A extends Base {}\nclass B extends Two {}\nclass C extends base.Base {}\nclass D extends Direct {}\n",
        ),
    ])
    .await;
    assert_eq!(
        project.links().await,
        [
            "a/common.cjs:A > lib/base.cjs:Base",
            "a/common.cjs:B > lib/base.cjs:Second",
            "a/common.cjs:C > lib/base.cjs:Base",
            "a/common.cjs:D > lib/base.cjs:Second",
            "a/esm.jsx:B > lib/esm.js:Second",
            "a/esm.jsx:C > lib/esm.js:Second",
            "a/esm.jsx:D > only.js:<anonymous>",
        ],
        "`Renamed` may be either class of lib/esm.js, so A has no link"
    );
}

#[tokio::test]
async fn class_expressions_are_classes() {
    let project = Project::new(&[
        ("base.js", "class Base {}\nmodule.exports = Base;\n"),
        (
            "null.js",
            "const Base = require('./base');\nclass Null extends Base {}\nNull.Template = class NullTemplate extends Base {};\nmodule.exports = Null;\n",
        ),
        (
            "use.js",
            "const Base = require('./base');\nconst Null = require('./null');\nconst A = class extends Base { run() {} };\nvar B = class Inner extends A {};\nexports.C = class extends B {};\nA.Template = class ATemplate extends (\n  /* long */ Null.Template\n) {};\n",
        ),
        (
            "default.mjs",
            "import Base from './base.js';\nexport default class extends Base {}\n",
        ),
        (
            "mixed.mjs",
            "import Anonymous from './default.mjs';\nexport class Mixed extends Anonymous {}\n",
        ),
    ])
    .await;
    assert_eq!(
        project.links().await,
        [
            "default.mjs:<anonymous> > base.js:Base",
            "mixed.mjs:Mixed > default.mjs:<anonymous>",
            "null.js:Null > base.js:Base",
            "null.js:NullTemplate > base.js:Base",
            "use.js:A > base.js:Base",
            "use.js:ATemplate > null.js:NullTemplate",
            "use.js:B > use.js:A",
            "use.js:C > use.js:B",
        ]
    );
}

/// The calls in a class expression that are outside its methods belong to it,
/// as they do to any other constant.
#[tokio::test]
async fn a_class_expression_keeps_the_calls_of_its_constant() {
    let project = Project::new(&[(
        "a.js",
        "function mixin(base) { return base; }\nfunction make() {}\nclass Base {}\nconst A = class extends mixin(Base) {\n  field = make();\n  run() { make(); }\n};\n",
    )])
    .await;
    assert!(project.links().await.is_empty());
    let nodes = project.graph.get_all_nodes().await.expect("nodes");
    let name = |id: &str| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .expect("node")
            .name
            .as_str()
    };
    let edges = project.graph.get_all_edges().await.expect("edges");
    let mut calls: Vec<_> = edges
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Calls)
        .map(|edge| (name(&edge.source), name(&edge.target)))
        .collect();
    calls.sort_unstable();
    assert_eq!(calls, [("A", "make"), ("A", "mixin"), ("run", "make")]);
}

#[tokio::test]
async fn a_base_class_outside_the_project_has_no_link() {
    let project = Project::new(&[
        (
            "lib/events/emitter.js",
            "export class EventEmitter {}\nexport class Plugin {}\nexport class Error {}\nexport class Base {}\nexport class React {}\nexport class Component {}\n",
        ),
        (
            "lib/events/use.js",
            "import { EventEmitter } from 'events';\nimport React from 'react';\nconst { Plugin } = require('@acme/emitter');\nconst Base = makeBase();\nclass A extends EventEmitter {}\nclass B extends Plugin {}\nclass C extends Error {}\nclass D extends Base {}\nclass E extends React.Component {}\nclass F extends mixin(Base) {}\nclass G extends unknown.Base {}\n",
        ),
        // `Owner.Base` is not the only class called `Base`.
        (
            "owner.js",
            "class Owner {}\nclass Part {}\nOwner.Base = Part;\nmodule.exports = Owner;\n",
        ),
        (
            "owned.js",
            "const Owner = require('./owner');\nclass A extends Owner.Base {}\n",
        ),
        (
            "missing.js",
            "import { Base } from './generated/base.js';\nclass A extends Base {}\n",
        ),
    ])
    .await;
    assert!(
        project.links().await.is_empty(),
        "{:?}",
        project.links().await
    );
}

#[tokio::test]
async fn re_exports_workspace_packages_and_aliases_are_followed() {
    let project = Project::new(&[
        ("packages/core/src/base.js", "export class Base {}\n"),
        (
            "packages/core/src/index.js",
            "export { Base } from './base.js';\n",
        ),
        (
            "packages/app/src/a.js",
            "import { Base } from '../../core/src/index.js';\nexport class A extends Base {}\n",
        ),
        (
            "packages/app/src/b.js",
            "import { Base } from '@acme/core';\nexport class B extends Base {}\n",
        ),
        (
            "packages/app/src/c.js",
            "import B from '@/src/b';\nexport class C extends B {}\n",
        ),
    ])
    .await;
    assert_eq!(
        project.links().await,
        [
            "packages/app/src/a.js:A > packages/core/src/base.js:Base",
            "packages/app/src/b.js:B > packages/core/src/base.js:Base",
            "packages/app/src/c.js:C > packages/app/src/b.js:B",
        ]
    );
}

#[tokio::test]
async fn component_scripts_link_base_classes_too() {
    let script = "import { Base } from './base.js';\nclass A extends Base {}\n";
    let project = Project::new(&[
        ("base.js", "export class Base {}\n"),
        ("a.vue", &format!("<script>\n{script}</script>\n")),
        (
            "b.vue",
            "<script>\nimport { Base } from './base.js';\n</script>\n<script setup>\nclass A extends Base {}\n</script>\n",
        ),
        ("c.svelte", &format!("<script>\n{script}</script>\n")),
        ("d.astro", &format!("---\n{script}---\n")),
    ])
    .await;
    assert_eq!(
        project.links().await,
        [
            "a.vue:A > base.js:Base",
            "b.vue:A > base.js:Base",
            "c.svelte:A > base.js:Base",
            "d.astro:A > base.js:Base",
        ]
    );
}

#[tokio::test]
async fn a_sync_follows_the_base_class() {
    let project = Project::new(&[
        ("lib/base.js", "export class Base {}\n"),
        (
            "use.js",
            "import { Base } from './lib/base.js';\nimport Other from './lib/other.js';\nclass A extends Base {}\nclass B extends Other {}\n",
        ),
        ("elsewhere.js", "class Other {}\n"),
    ])
    .await;
    let base = "use.js:A > lib/base.js:Base".to_string();
    assert_eq!(project.links().await, [base.as_str()]);

    // Added later, under a name that the importer does not use.
    let other = "export default class Source {}\n";
    assert_eq!(
        project.change(&[("lib/other.js", Some(other))]).await,
        [base.clone(), "use.js:B > lib/other.js:Source".to_string()]
    );
    // A TypeScript source does not take the place of the file that is named.
    let typed = "export default class Typed {}\n";
    assert_eq!(
        project.change(&[("lib/other.ts", Some(typed))]).await.len(),
        2
    );
    assert_eq!(
        project.change(&[("lib/other.js", None)]).await,
        [base, "use.js:B > lib/other.ts:Typed".to_string()]
    );
    // Renamed, then removed.
    let renamed = "export class Renamed {}\n";
    assert_eq!(
        project.change(&[("lib/base.js", Some(renamed))]).await,
        ["use.js:B > lib/other.ts:Typed"]
    );
    let restored = "export class Base {}\nexport class Renamed {}\n";
    assert_eq!(
        project
            .change(&[("lib/base.js", Some(restored)), ("lib/other.ts", None)])
            .await,
        ["use.js:A > lib/base.js:Base"]
    );
    assert!(project.change(&[("lib/base.js", None)]).await.is_empty());
}

/// A sync loads the nodes without most of their signatures.
#[tokio::test]
async fn a_sync_finds_assigned_classes_and_passed_on_modules() {
    let project = Project::new(&[
        (
            "null.js",
            "class Null {}\nNull.Template = class NullTemplate {};\nmodule.exports = Null;\n",
        ),
        (
            "main.js",
            "class Helper {}\nmodule.exports = class Main {};\n",
        ),
        ("lib/base.js", "class Base {}\nmodule.exports = Base;\n"),
        (
            "lib/index.js",
            "const Base = require('./base');\nmodule.exports = { Base };\n",
        ),
        (
            "use.js",
            "const Null = require('./null');\nconst Entry = require('./main');\nconst { Base } = require('./lib');\nclass A extends Null.Template {}\nclass B extends Entry {}\nclass C extends Base {}\n",
        ),
    ])
    .await;
    let expected = [
        "use.js:A > null.js:NullTemplate",
        "use.js:B > main.js:Main",
        "use.js:C > lib/base.js:Base",
    ];
    assert_eq!(project.links().await, expected);
    for file in ["null.js", "main.js", "lib/base.js", "lib/index.js"] {
        let source = fs::read_to_string(project.root().join(file)).expect("read");
        let changed = format!("// changed\n{source}");
        assert_eq!(
            project.change(&[(file, Some(&changed))]).await,
            expected,
            "after a change of {file}"
        );
    }
}

/// The link moves to another class while its old target stays in the index.
#[tokio::test]
async fn a_sync_replaces_a_link_whose_target_still_exists() {
    let project = Project::new(&[
        ("dir/index.js", "export default class FromIndex {}\n"),
        (
            "use.js",
            "import Local from './dir';\nclass A extends Local {}\n",
        ),
    ])
    .await;
    assert_eq!(project.links().await, ["use.js:A > dir/index.js:FromIndex"]);
    let nearer = "export default class FromFile {}\n";
    assert_eq!(
        project.change(&[("dir.js", Some(nearer))]).await,
        ["use.js:A > dir.js:FromFile"]
    );
}

#[tokio::test]
async fn an_existing_index_gets_the_links_with_the_next_sync() {
    let project = Project::new(&[
        ("a.js", "class Base {}\nclass A extends Base {}\n"),
        ("b.vue", "<script>\nclass B {}\n</script>\n"),
        ("c.ts", "class C {}\n"),
    ])
    .await;
    // An index from before the fix.
    for statement in [
        "DELETE FROM metadata WHERE key = 'js_extraction_revision'",
        "DELETE FROM edges WHERE kind = 'extends'",
        "DELETE FROM unresolved_refs WHERE reference_kind = 'extends'",
    ] {
        let connection = project.graph.db().conn();
        connection
            .execute(statement, ())
            .await
            .expect("age the index");
    }
    let mut refreshed = project.graph.sync().await.expect("sync").modified_paths;
    refreshed.sort();
    assert_eq!(refreshed, ["a.js", "b.vue"]);
    assert_eq!(project.links().await, ["a.js:A > a.js:Base"]);
    let again = project.graph.sync().await.expect("sync");
    assert!(again.modified_paths.is_empty());
}

#[tokio::test]
async fn anonymous_classes_do_not_cross_link_this_calls() {
    let project = Project::new(&[
        ("a/plugin.js", "module.exports = class { apply() {} };\n"),
        (
            "z/other.js",
            "module.exports = class { run() { this.apply(); } };\n",
        ),
        (
            "z/has_own.js",
            "module.exports = class { run() { this.apply(); } apply() {} };\n",
        ),
        (
            "dir/a.js",
            "module.exports = class { apply() {} };\n",
        ),
        (
            "dir/z.js",
            "module.exports = class { run() { this.apply(); } };\n",
        ),
        (
            "same.js",
            "module.exports = class { m() {} };\nmodule.exports = class { run() { this.m(); } };\nconst arr = [class { n() {} }, class { go() { this.n(); } }];\n",
        ),
    ])
    .await;

    let call_edges = |nodes: &[tokensave_core::types::Node],
                      edges: &[tokensave_core::types::Edge]| {
        let label = |id: &str| {
            let node = nodes.iter().find(|n| n.id == id).expect("node");
            format!("{}:{}", node.file_path, node.name)
        };
        let mut calls: Vec<_> = edges
            .iter()
            .filter(|e| e.kind == EdgeKind::Calls)
            .map(|e| format!("{} -> {}", label(&e.source), label(&e.target)))
            .collect();
        calls.sort();
        calls
    };

    let nodes = project.graph.get_all_nodes().await.expect("nodes");
    let edges = project.graph.get_all_edges().await.expect("edges");
    let calls = call_edges(&nodes, &edges);
    assert_eq!(
        calls,
        ["z/has_own.js:run -> z/has_own.js:apply"],
        "{calls:?}"
    );

    // Verify incremental sync produces the exact same call graph.
    let updated = "module.exports = class { run() { this.apply(); } };\n// touched\n";
    write(project.root(), "z/other.js", updated);
    project.graph.sync().await.expect("sync");
    let nodes = project.graph.get_all_nodes().await.expect("nodes");
    let edges = project.graph.get_all_edges().await.expect("edges");
    let synced_calls = call_edges(&nodes, &edges);
    assert_eq!(synced_calls, calls);
}

#[test]
fn anonymous_legacy_qualified_ref_never_cross_links_via_suffix_cache() {
    use tokensave_core::resolution::ReferenceResolver;
    use tokensave_core::types::{Node, NodeKind, UnresolvedRef, Visibility};

    fn node(
        id: &str,
        kind: NodeKind,
        name: &str,
        qn: &str,
        file: &str,
        parent: Option<&str>,
    ) -> Node {
        Node {
            id: id.to_string(),
            kind,
            name: name.to_string(),
            qualified_name: qn.to_string(),
            file_path: file.to_string(),
            start_line: 0,
            attrs_start_line: 0,
            end_line: 0,
            start_column: 0,
            end_column: 0,
            signature: None,
            docstring: None,
            visibility: Visibility::Private,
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
            updated_at: 0,
            parent_id: parent.map(str::to_string),
        }
    }

    let nodes = vec![
        node(
            "class:a",
            NodeKind::Class,
            "<anonymous>",
            "a/plugin.js::<anonymous>",
            "a/plugin.js",
            None,
        ),
        node(
            "m:a_apply",
            NodeKind::Method,
            "apply",
            "a/plugin.js::<anonymous>::apply",
            "a/plugin.js",
            Some("class:a"),
        ),
        node(
            "class:z",
            NodeKind::Class,
            "<anonymous>",
            "z/other.js::<anonymous>",
            "z/other.js",
            None,
        ),
        node(
            "m:z_run",
            NodeKind::Method,
            "run",
            "z/other.js::<anonymous>::run",
            "z/other.js",
            Some("class:z"),
        ),
        node(
            "class:own",
            NodeKind::Class,
            "<anonymous>",
            "z/has_own.js::<anonymous>",
            "z/has_own.js",
            None,
        ),
        node(
            "m:own_run",
            NodeKind::Method,
            "run",
            "z/has_own.js::<anonymous>::run",
            "z/has_own.js",
            Some("class:own"),
        ),
        node(
            "m:own_apply",
            NodeKind::Method,
            "apply",
            "z/has_own.js::<anonymous>::apply",
            "z/has_own.js",
            Some("class:own"),
        ),
    ];
    let resolver = ReferenceResolver::from_nodes(&nodes);

    let cross_file = UnresolvedRef {
        from_node_id: "m:z_run".to_string(),
        reference_name: "<anonymous>::apply".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 0,
        column: 0,
        file_path: "z/other.js".to_string(),
    };
    assert!(resolver.resolve_one(&cross_file).is_none());

    let own_class = UnresolvedRef {
        from_node_id: "m:own_run".to_string(),
        reference_name: "<anonymous>::apply".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 0,
        column: 0,
        file_path: "z/has_own.js".to_string(),
    };
    let resolved = resolver.resolve_one(&own_class).expect("own-class method");
    assert_eq!(resolved.target_node_id, "m:own_apply");
}

#[tokio::test]
async fn barrel_reexports_follow_real_exports_without_external_fallback() {
    let project = Project::new(&[
        ("test/fixtures/fake.js", "export class ExternalBase {}\nexport class ExternalCjs {}\nexport class DestExt {}\n"),
        ("reexport_ext.js", "export { ExternalBase } from 'external-npm-pkg';\n"),
        ("reexport_cjs_ext.js", "const ExternalCjs = require('external-npm-pkg');\nmodule.exports = { ExternalCjs };\n"),
        ("reexport_dest_ext.js", "const { DestExt } = require('external-npm-pkg');\nmodule.exports = { DestExt };\n"),
        ("real.js", "export class SiblingBase {}\nexport class Internal {}\n"),
        ("def.js", "export default class DefaultImpl {}\n"),
        ("star.js", "export class StarBase {}\n"),
        (
            "barrel.js",
            "export class Helper {}\nexport { SiblingBase } from './real.js';\nexport { Internal as AliasedBase } from './real.js';\nexport { default as DefaultAsBase } from './def.js';\nexport * from './star.js';\n",
        ),
        ("shadow_src.js", "export class Shadowed {}\nexport class UnexportedShadow {}\n"),
        (
            "shadow.js",
            "export let Shadowed = 1;\nlet UnexportedShadow = 1;\nexport * from './shadow_src.js';\n",
        ),
        ("cjs_target.js", "class TargetNamed {}\nmodule.exports = { TargetNamed };\n"),
        ("cjs_def.js", "class DefClass {}\nmodule.exports = DefClass;\n"),
        ("cjs_barrel.js", "module.exports = require('./cjs_target.js');\n"),
        ("cjs_def_barrel.js", "module.exports = require('./cjs_def.js');\n"),
        ("cjs_prop.js", "exports.PropBase = require('./cjs_target.js').TargetNamed;\n"),
        ("cjs_let.js", "let LetReq = require('./cjs_def.js');\nmodule.exports = { LetReq };\n"),
        ("cjs_var.js", "var VarReq = require('./cjs_def.js');\nmodule.exports = { VarReq };\n"),
        ("cjs_comment.js", "const CommentReq /* c */ = /* c */ require('./cjs_def.js');\nmodule.exports = { CommentReq };\n"),
        ("cycle_a.js", "export * from './cycle_b.js';\nexport { Missing } from './cycle_b.js';\n"),
        ("cycle_b.js", "export * from './cycle_a.js';\nexport { Missing } from './cycle_a.js';\n"),
        (
            "use.js",
            "import { ExternalBase } from './reexport_ext.js';\nimport { ExternalCjs } from './reexport_cjs_ext.js';\nimport { DestExt } from './reexport_dest_ext.js';\nimport { SiblingBase, AliasedBase, DefaultAsBase, StarBase } from './barrel.js';\nimport { Shadowed, UnexportedShadow } from './shadow.js';\nimport { TargetNamed } from './cjs_barrel.js';\nimport DefViaBarrel from './cjs_def_barrel.js';\nimport { PropBase } from './cjs_prop.js';\nimport { LetReq } from './cjs_let.js';\nimport { VarReq } from './cjs_var.js';\nimport { CommentReq } from './cjs_comment.js';\nimport { Missing } from './cycle_a.js';\nclass A extends ExternalBase {}\nclass B extends ExternalCjs {}\nclass C extends DestExt {}\nclass D extends SiblingBase {}\nclass E extends AliasedBase {}\nclass F extends DefaultAsBase {}\nclass G extends StarBase {}\nclass H extends Shadowed {}\nclass I extends UnexportedShadow {}\nclass J extends TargetNamed {}\nclass K extends DefViaBarrel {}\nclass L extends PropBase {}\nclass M extends LetReq {}\nclass N extends VarReq {}\nclass O extends CommentReq {}\nclass P extends Missing {}\n",
        ),
    ])
    .await;

    let expected = [
        "use.js:D > real.js:SiblingBase",
        "use.js:E > real.js:Internal",
        "use.js:F > def.js:DefaultImpl",
        "use.js:G > star.js:StarBase",
        "use.js:I > shadow_src.js:UnexportedShadow",
        "use.js:J > cjs_target.js:TargetNamed",
        "use.js:K > cjs_def.js:DefClass",
        "use.js:L > cjs_target.js:TargetNamed",
        "use.js:M > cjs_def.js:DefClass",
        "use.js:N > cjs_def.js:DefClass",
        "use.js:O > cjs_def.js:DefClass",
    ];
    assert_eq!(project.links().await, expected);

    // Sync parity after modifying barrel files, comment-spaced requires, and
    // leaf files hidden behind aliases or `module.exports = require(...)`.
    for file in [
        "barrel.js",
        "cjs_prop.js",
        "cjs_comment.js",
        "shadow.js",
        "real.js",
        "def.js",
        "star.js",
        "cjs_target.js",
        "cjs_def.js",
    ] {
        let source = fs::read_to_string(project.root().join(file)).expect("read");
        let changed = format!("// changed\n{source}");
        assert_eq!(
            project.change(&[(file, Some(&changed))]).await,
            expected,
            "after sync of {file}"
        );
    }
}

#[tokio::test]
async fn package_specifier_matching_rejects_external_and_matches_workspace_paths() {
    let project = Project::new(&[
        ("src/router/base.js", "export default class Router {}\n"),
        ("src/core/plugin.js", "export class Plugin {}\n"),
        ("x/a/y/b/z/bar.js", "export class Bar {}\n"),
        ("packages/pkg/src/foo.js", "export class Foo {}\n"),
        ("packages/pkg/src/foo.test.js", "export class FooTest {}\n"),
        ("packages/pkg/src/sub/file.js", "export class Sub {}\n"),
        (
            "app/assets/javascripts/discourse/app/routes/discourse.js",
            "export class DiscourseRoute {}\n",
        ),
        (
            "use.js",
            "import Router from 'router';\nimport { Plugin } from '@babel/core';\nimport { Bar } from 'a/b';\nimport { Foo } from '@pkg/foo';\nimport { FooTest } from '@pkg/foo';\nimport { Sub } from '@scope/pkg/sub/file';\nimport { DiscourseRoute } from 'discourse/routes/discourse';\nclass A extends Router {}\nclass B extends Plugin {}\nclass C extends Bar {}\nclass D extends Foo {}\nclass E extends FooTest {}\nclass F extends Sub {}\nclass G extends DiscourseRoute {}\n",
        ),
    ])
    .await;

    assert_eq!(
        project.links().await,
        [
            "use.js:D > packages/pkg/src/foo.js:Foo",
            "use.js:F > packages/pkg/src/sub/file.js:Sub",
            "use.js:G > app/assets/javascripts/discourse/app/routes/discourse.js:DiscourseRoute",
        ]
    );
}

#[tokio::test]
async fn commonjs_export_precedence_and_class_substring_targets() {
    let project = Project::new(&[
        (
            "mod.js",
            "exports.Other = class Base {};\nexports.Base = class Impl {};\nexports.subclass = class SubImpl {};\nmodule.exports.my_class = class MyClassImpl {};\n",
        ),
        ("only_other.js", "exports.Other = class OnlyBase {};\n"),
        (
            "use.js",
            "const { Base, Other, subclass, my_class } = require('./mod.js');\nconst { OnlyBase } = require('./only_other.js');\nclass A extends Base {}\nclass B extends Other {}\nclass C extends subclass {}\nclass D extends my_class {}\nclass E extends OnlyBase {}\n",
        ),
    ])
    .await;

    let expected = [
        "use.js:A > mod.js:Impl",
        "use.js:B > mod.js:Base",
        "use.js:C > mod.js:SubImpl",
        "use.js:D > mod.js:MyClassImpl",
    ];
    assert_eq!(project.links().await, expected);

    let changed = format!(
        "// changed\n{}",
        fs::read_to_string(project.root().join("mod.js")).expect("read")
    );
    assert_eq!(
        project.change(&[("mod.js", Some(&changed))]).await,
        expected
    );
}

#[tokio::test]
async fn extraction_handles_export_var_assignment_calls_builtins_and_vue_order() {
    let project = Project::new(&[
        ("base.js", "export class Base {}\n"),
        ("var_export.js", "import { Base } from './base.js';\nexport var VarCls = class extends Base {};\n"),
        (
            "assign_calls.js",
            "function mixin(b) { return b; }\nfunction make() {}\nclass B {}\nexports.A = class extends mixin(B) {\n  field = make();\n  run() { make(); }\n};\n",
        ),
        ("user_error.js", "class Error {}\n"),
        ("classic.js", "class MyErr extends Error {}\n"),
        ("local_error.js", "class Error {}\nclass LocalErr extends Error {}\n"),
        (
            "reversed.vue",
            "<script setup>\nclass A extends Base {}\n</script>\n<script>\nimport { Base } from './base.js';\n</script>\n",
        ),
    ])
    .await;

    assert_eq!(
        project.links().await,
        [
            "local_error.js:LocalErr > local_error.js:Error",
            "reversed.vue:A > base.js:Base",
            "var_export.js:VarCls > base.js:Base",
        ]
    );

    let nodes = project.graph.get_all_nodes().await.expect("nodes");
    let edges = project.graph.get_all_edges().await.expect("edges");
    let name = |id: &str| {
        let n = nodes.iter().find(|n| n.id == id).expect("node");
        (n.file_path.as_str(), n.name.as_str())
    };
    let mut assign_calls: Vec<_> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::Calls && name(&e.source).0 == "assign_calls.js")
        .map(|e| (name(&e.source).1, name(&e.target).1))
        .collect();
    assign_calls.sort_unstable();
    assert_eq!(
        assign_calls,
        [("A", "make"), ("A", "mixin"), ("run", "make")]
    );
}

#[tokio::test]
async fn js_backfill_ignores_extensionless_names() {
    let project = Project::new(&[
        ("base.js", "export class Base {}\n"),
        (
            "use.js",
            "import { Base } from './base.js';\nclass Sub extends Base {}\n",
        ),
        ("comp.vue", "<script>\nclass V {}\n</script>\n"),
        ("js", "class Plain {}\n"),
        ("vue", "class PlainVue {}\n"),
    ])
    .await;

    for statement in [
        "DELETE FROM metadata WHERE key = 'js_extraction_revision'",
        "DELETE FROM edges WHERE kind = 'extends'",
        "DELETE FROM unresolved_refs WHERE reference_kind = 'extends'",
    ] {
        project
            .graph
            .db()
            .conn()
            .execute(statement, ())
            .await
            .expect("age the index");
    }

    let mut refreshed = project.graph.sync().await.expect("sync").modified_paths;
    refreshed.sort();
    assert_eq!(refreshed, ["base.js", "comp.vue", "use.js"]);
    assert_eq!(project.links().await, ["use.js:Sub > base.js:Base"]);
}

#[tokio::test]
async fn large_js_file_with_many_class_expressions_resolves_cleanly() {
    use std::fmt::Write as _;

    let mut big = String::from("export class Base {}\n");
    for i in 0..1_000 {
        let _ = writeln!(
            big,
            "export const C{i} = class extends Base {{ m() {{}} }};"
        );
    }
    let mut use_big = String::from("import {\n");
    for i in 0..200 {
        let _ = writeln!(use_big, "  C{i},");
    }
    use_big.push_str("} from './big.js';\n");
    for i in 0..200 {
        let _ = writeln!(use_big, "class U{i} extends C{i} {{}}");
    }

    let project = Project::new(&[("big.js", &big), ("use_big.js", &use_big)]).await;
    assert_eq!(project.links().await.len(), 1_200);
}
