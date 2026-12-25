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
