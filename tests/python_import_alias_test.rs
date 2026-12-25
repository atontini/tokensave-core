//! Python references through import aliases (#131).
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, UnresolvedRef};

const BASE: &str = r#"
class Serializer:
    @classmethod
    def create(cls):
        pass

    def dump(self):
        pass


def import_string(path):
    return path


def register(value):
    return value
"#;

/// Declares the same names as [`BASE`], so that a match by name alone is
/// wrong or tied.
const DECOY: &str = r#"
class Serializer:
    @classmethod
    def create(cls):
        pass

    def dump(self):
        pass


class BaseSerializer:
    pass


def import_string(path):
    return path


def register(value):
    return value


def zeros(n):
    return n
"#;

struct Project {
    dir: TempDir,
    graph: TokenSave,
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, source) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().expect("parent directory")).expect("create directory");
        fs::write(path, source).expect("write source");
    }
}

impl Project {
    /// Indexes `files` beside `pkg/base.py` and `other/decoy.py`.
    async fn new(files: &[(&str, &str)]) -> Self {
        let dir = TempDir::new().expect("create project");
        write(
            dir.path(),
            &[
                ("pkg/__init__.py", ""),
                ("pkg/base.py", BASE),
                ("other/__init__.py", ""),
                ("other/decoy.py", DECOY),
            ],
        );
        write(dir.path(), files);
        let graph = TokenSave::init(dir.path()).await.expect("init");
        graph.index_all().await.expect("index");
        Self { dir, graph }
    }

    /// Every edge of the graph, with its line and provenance.
    async fn edges(&self) -> BTreeSet<String> {
        edges(&self.graph).await
    }

    /// The resolved edges from `file`, without those of its import lines.
    async fn uses(&self, file: &str) -> Vec<String> {
        let prefix = format!("{file}::");
        let nodes = self.graph.get_all_nodes().await.expect("nodes");
        let nodes: HashMap<_, _> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut out = Vec::new();
        for edge in self.graph.get_all_edges().await.expect("edges") {
            let source = nodes[edge.source.as_str()];
            if source.file_path != file
                || edge.resolved_by.is_none()
                || source.kind.as_str() == "use"
            {
                continue;
            }
            let caller = source.qualified_name.trim_start_matches(&prefix);
            let target = nodes[edge.target.as_str()];
            out.push(format!(
                "{caller} {} {}",
                edge.kind.as_str(),
                target.qualified_name
            ));
        }
        out.sort();
        out.dedup();
        out
    }

    async fn ambiguous(&self) -> Vec<(String, usize)> {
        let calls = self.graph.db().get_ambiguous_calls(None, 100).await;
        let calls = calls.expect("ambiguous calls");
        let mut out: Vec<_> = calls
            .into_iter()
            .map(|call| (call.reference_name, call.candidate_node_ids.len()))
            .collect();
        out.sort();
        out
    }

    /// Changes files (an empty source removes one), syncs and compares the
    /// graph with a fresh index of the same files.
    async fn sync(&self, files: &[(&str, &str)]) {
        let root = self.dir.path();
        for (path, source) in files {
            if source.is_empty() {
                fs::remove_file(root.join(path)).expect("remove source");
            } else {
                write(root, &[(path, source)]);
            }
        }
        self.graph.sync().await.expect("sync");
        let fresh = TempDir::new().expect("create copy");
        copy_sources(root, fresh.path());
        let graph = TokenSave::init(fresh.path()).await.expect("init copy");
        graph.index_all().await.expect("index copy");
        assert_eq!(self.edges().await, edges(&graph).await);
        assert_eq!(
            self.ambiguous().await,
            Self { dir: fresh, graph }.ambiguous().await
        );
    }
}

fn copy_sources(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).expect("read directory") {
        let entry = entry.expect("directory entry");
        let target = to.join(entry.file_name());
        if entry.file_name() == ".tokensave" {
            continue;
        }
        if entry.path().is_dir() {
            fs::create_dir_all(&target).expect("create directory");
            copy_sources(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("copy source");
        }
    }
}

async fn edges(graph: &TokenSave) -> BTreeSet<String> {
    let nodes = graph.get_all_nodes().await.expect("nodes");
    let names: HashMap<_, _> = nodes
        .iter()
        .map(|n| {
            (
                n.id.as_str(),
                format!("{}:{}", n.qualified_name, n.start_line),
            )
        })
        .collect();
    let edges = graph.get_all_edges().await.expect("edges");
    edges
        .iter()
        .map(|edge| {
            format!(
                "{} {} {} {:?} {:?}",
                names[edge.source.as_str()],
                edge.kind.as_str(),
                names[edge.target.as_str()],
                edge.line,
                edge.resolved_by.map(|by| by.as_str())
            )
        })
        .collect()
}

#[tokio::test]
async fn calls_and_base_classes_use_the_imported_declaration() {
    let project = Project::new(&[(
        "pkg/use.py",
        r#"
from pkg.base import Serializer as BaseSerializer
from pkg.base import import_string as import_dotted_path


class JsonSerializer(BaseSerializer):
    pass


def get_namespace():
    return import_dotted_path("a.b")
"#,
    )])
    .await;
    assert_eq!(
        project.uses("pkg/use.py").await,
        [
            "JsonSerializer extends pkg/base.py::Serializer",
            "get_namespace calls pkg/base.py::import_string",
        ]
    );
    let (_, calls) = project
        .graph
        .get_call_references_by_name("import_string", 10)
        .await
        .expect("call references");
    let names: Vec<_> = calls
        .iter()
        .map(|call| call.reference.reference_name.as_str())
        .collect();
    assert_eq!(names, ["import_dotted_path"]);
    assert_eq!(calls[0].resolved_targets.len(), 1);
}

#[tokio::test]
async fn every_import_form_leads_to_its_module() {
    let project = Project::new(&[
        (
            "pkg/forms.py",
            r#"
import other.decoy, pkg.base as b
from pkg import base as m
from . import base as r, sub as s
from .base import (
    Serializer as First,  # not Serializer as Wrong
    import_string as load,
    register,
)


class A(b.Serializer): ...
class B(m.Serializer[int]): ...
class C(First[int]): ...


def calls():
    b.import_string("")
    r.register("")
    load("")
    register("")
    other.decoy.zeros(1)
    s.deep.work()


@b.register
def decorated(): ...


@load
def decorated_by_name(): ...
"#,
        ),
        (
            "pkg/sub/deep.py",
            "from .. import base as up\n\n\ndef work():\n    up.register(1)\n",
        ),
    ])
    .await;
    assert_eq!(
        project.uses("pkg/forms.py").await,
        [
            "@b.register calls pkg/base.py::register",
            "@load calls pkg/base.py::import_string",
            "A extends pkg/base.py::Serializer",
            "B extends pkg/base.py::Serializer",
            "C extends pkg/base.py::Serializer",
            "calls calls other/decoy.py::zeros",
            "calls calls pkg/base.py::import_string",
            "calls calls pkg/base.py::register",
            "calls calls pkg/sub/deep.py::work",
        ]
    );
    assert_eq!(
        project.uses("pkg/sub/deep.py").await,
        ["work calls pkg/base.py::register"]
    );
}

#[tokio::test]
async fn aliases_are_found_in_every_use() {
    let project = Project::new(&[(
        "pkg/use.py",
        r#"
from typing import TYPE_CHECKING

import pkg.base as b

if TYPE_CHECKING:
    from pkg.base import Serializer as Hinted

try:
    from pkg.base import Serializer as Tried
except ImportError:
    Tried = None

try:
    from pkg.base import register
except ImportError:
    pass

register(1)


def hinted(value: "str", item: Hinted):
    item.dump()


def module_hint(item: b.Serializer):
    item.dump()


def constructed():
    item = Tried()
    item.dump()


def tested(value):
    return isinstance(value, (Tried, int))


def static():
    Tried.create()


def local():
    from pkg.base import import_string as inner

    return [inner(x) for x in "ab"]
"#,
    )])
    .await;
    assert_eq!(
        project.uses("pkg/use.py").await,
        [
            "constructed calls pkg/base.py::Serializer::dump",
            "hinted calls pkg/base.py::Serializer::dump",
            "local calls pkg/base.py::import_string",
            "module_hint calls pkg/base.py::Serializer::dump",
            "pkg/use.py calls pkg/base.py::register",
            "static calls pkg/base.py::Serializer::create",
            "tested uses pkg/base.py::Serializer",
        ]
    );
}

#[tokio::test]
async fn an_alias_follows_the_exports_of_a_package() {
    let project = Project::new(&[
        (
            "api/__init__.py",
            "from .impl import *\nfrom pkg.base import register as public\n",
        ),
        (
            "api/impl.py",
            "from pkg.base import Serializer\n\n\ndef _hidden(): ...\n",
        ),
        ("api/loop.py", "from .loop import missing\n"),
        (
            "use.py",
            r#"
import api
import api.loop as loop
from api import Serializer as S, _hidden as h, public as p


class A(S): ...


def calls():
    p(1)
    api.public(1)
    h()
    loop.missing()
"#,
        ),
    ])
    .await;
    assert_eq!(
        project.uses("use.py").await,
        [
            "A extends pkg/base.py::Serializer",
            "calls calls pkg/base.py::register",
        ]
    );
}

#[tokio::test]
async fn another_binding_of_the_name_is_no_link() {
    let project = Project::new(&[(
        "pkg/use.py",
        r#"
from pkg.base import import_string as load
from pkg.base import register as open
from pkg.base import register as wrapped
from pkg.base import register as shared

wrapped = print(wrapped)


def parameter(load):
    load("")


def assigned():
    load = print
    load("")


def bound_by_loops(items):
    for load in items:
        load("")
    [open(1) for open in items]
    return lambda load: load("")


def set_shared():
    global shared
    shared = print


def calls():
    wrapped(1)
    shared(1)


def builtin():
    open(1)


class Holder:
    load = None

    def method(self):
        load("")
"#,
    )])
    .await;
    assert_eq!(
        project.uses("pkg/use.py").await,
        [
            "Holder::method calls pkg/base.py::import_string",
            "builtin calls pkg/base.py::register",
        ]
    );
}

#[tokio::test]
async fn a_module_outside_the_project_has_no_declarations() {
    let project = Project::new(&[
        (
            "app/use.py",
            r#"
import json as decoy
import numpy as np
import random as rnd
import requests as rq
from numpy.testing import import_string as load
from numpy import Serializer
from numpy import Serializer as Array


try:
    from numpy import import_string, zeros
except ImportError:
    zeros = None


class Mine(Array): ...
class Generic(Serializer[int]): ...


def calls(item: np.Serializer):
    np.zeros(1)
    load("")
    zeros(1)
    import_string("")
    item.dump()
    decoy.register(1)
    rnd.shuffle_all()
    rq.fetch()
"#,
        ),
        ("tools/random.py", "def shuffle_all(): ...\n"),
        ("fixtures/requests/__init__.py", "def fetch(): ...\n"),
    ])
    .await;
    assert_eq!(project.uses("app/use.py").await, [""; 0]);
}

#[tokio::test]
async fn a_source_directory_is_a_root() {
    let project = Project::new(&[
        ("src/app/__init__.py", ""),
        ("src/app/core.py", "def start_app(): ...\n"),
        ("tests/helpers.py", "def check_app(): ...\n"),
        (
            "tests/test_app.py",
            "import helpers as h\nfrom app import core as c\n\n\ndef test():\n    c.start_app()\n    h.check_app()\n",
        ),
    ])
    .await;
    assert_eq!(
        project.uses("tests/test_app.py").await,
        [
            "test calls src/app/core.py::start_app",
            "test calls tests/helpers.py::check_app",
        ]
    );
}

#[tokio::test]
async fn two_possible_imports_are_ambiguous() {
    let project = Project::new(&[
        ("pkg/win.py", "def run_it(): ...\n"),
        ("pkg/posix.py", "def run_it(): ...\n"),
        (
            "pkg/use.py",
            r#"
import sys

if sys.platform == "win32":
    from .win import run_it as run
else:
    from .posix import run_it as run

try:
    from ._native import import_string as load
except ImportError:
    from .base import import_string as load


def start():
    run()
    load("")
"#,
        ),
    ])
    .await;
    assert_eq!(
        project.uses("pkg/use.py").await,
        ["start calls pkg/base.py::import_string"]
    );
    assert_eq!(project.ambiguous().await, [("run".to_string(), 2)]);
}

const USE: &str = r#"
import api as facade
import pkg.base as b
from api import public as p


def calls():
    p(1)
    b.import_string("")
    b.later()
    facade.public(2)
"#;

#[tokio::test]
async fn a_sync_gives_the_graph_of_a_fresh_index() {
    let api = "from pkg.base import register as public\n";
    let project = Project::new(&[("api/__init__.py", api), ("use.py", USE)]).await;
    let register = "calls calls pkg/base.py::register";
    let import_string = "calls calls pkg/base.py::import_string";
    let later = "calls calls pkg/base.py::later";
    assert_eq!(project.uses("use.py").await, [import_string, register]);

    // The target moves, although the package exports it under another name.
    project
        .sync(&[("pkg/base.py", &format!("\n\n{BASE}"))])
        .await;
    assert_eq!(project.uses("use.py").await, [import_string, register]);

    let with_later = format!("{BASE}\n\ndef later(): ...\n");
    project.sync(&[("pkg/base.py", &with_later)]).await;
    assert_eq!(
        project.uses("use.py").await,
        [import_string, later, register]
    );

    // The package exports another declaration under the same name.
    project
        .sync(&[(
            "api/__init__.py",
            "from other.decoy import zeros as public\n",
        )])
        .await;
    assert_eq!(
        project.uses("use.py").await,
        ["calls calls other/decoy.py::zeros", import_string, later]
    );

    let renamed = BASE.replace("import_string", "load_string");
    project
        .sync(&[("pkg/base.py", &renamed), ("api/__init__.py", api)])
        .await;
    assert_eq!(project.uses("use.py").await, [register]);

    // A package replaces the module, then the module is gone.
    project
        .sync(&[("pkg/base/__init__.py", "def import_string(path): ...\n")])
        .await;
    assert_eq!(
        project.uses("use.py").await,
        ["calls calls pkg/base/__init__.py::import_string"]
    );
    project
        .sync(&[("pkg/base/__init__.py", ""), ("pkg/base.py", "")])
        .await;
    assert_eq!(project.uses("use.py").await, [""; 0]);

    project.sync(&[("pkg/base.py", BASE)]).await;
    project
        .sync(&[("use.py", &USE.replace("public as p", "missing as p"))])
        .await;
    assert_eq!(project.uses("use.py").await, [import_string, register]);
    project
        .sync(&[("use.py", &USE.replace("pkg.base as b", "other.decoy as b"))])
        .await;
    assert_eq!(
        project.uses("use.py").await,
        ["calls calls other/decoy.py::import_string", register]
    );
}

#[tokio::test]
async fn an_existing_index_extracts_python_files_again() {
    let project = Project::new(&[("use.py", USE), ("lib.rs", "pub fn lib() {}\n")]).await;
    let import_string = "calls calls pkg/base.py::import_string";
    assert_eq!(project.uses("use.py").await, [import_string]);

    // An index from before the fix: no revision, no evidence and no edge.
    for statement in [
        "DELETE FROM metadata WHERE key = 'python_import_revision'",
        "UPDATE unresolved_refs SET reference_name = reference_leaf",
        "DELETE FROM edges WHERE kind = 'calls'",
    ] {
        let conn = project.graph.db().conn();
        conn.execute(statement, ()).await.expect("age the index");
    }
    let result = project.graph.sync().await.expect("sync");
    let mut modified = result.modified_paths;
    modified.sort();
    let python = [
        "other/__init__.py",
        "other/decoy.py",
        "pkg/__init__.py",
        "pkg/base.py",
        "use.py",
    ];
    assert_eq!(modified, python);
    assert_eq!(project.uses("use.py").await, [import_string]);
    let result = project.graph.sync().await.expect("sync");
    assert!(result.modified_paths.is_empty());
}

#[tokio::test]
async fn renaming_a_declaration_leaves_its_aliases_alone() {
    let project = Project::new(&[(
        "pkg/use.py",
        "from pkg.base import register as reg\nimport pkg.base as b\n\n\ndef calls():\n    reg(1)\n    b.register(2)\n",
    )])
    .await;
    let nodes = project.graph.get_all_nodes().await.expect("nodes");
    let target = nodes
        .into_iter()
        .find(|node| node.qualified_name == "pkg/base.py::register")
        .expect("target");
    let incoming = project.graph.get_incoming_edges(&target.id).await;
    let calls = incoming.expect("edges");
    assert_eq!(
        calls.iter().filter(|e| e.kind == EdgeKind::Calls).count(),
        2
    );
    let plan = project
        .graph
        .plan_rename(target, Some("enroll"), None)
        .await
        .expect("plan");
    let lines: Vec<_> = plan
        .sites
        .iter()
        .filter(|site| site.file == "pkg/use.py")
        .map(|site| (site.line, site.confidence.as_str()))
        .collect();
    assert_eq!(lines, [(1, "exact"), (7, "exact")]);
}

#[tokio::test]
async fn public_queries_return_the_source_spelling() {
    let use_file = "from pkg.base import register as reg\n\n\ndef calls():\n    reg(1)\n";
    let project = Project::new(&[("use.py", use_file)]).await;
    let db = project.graph.db();
    let is_call = |reference: &UnresolvedRef| {
        reference.file_path == "use.py" && reference.reference_kind == EdgeKind::Calls
    };
    let mut all = db.get_unresolved_refs().await.expect("all");
    all.retain(is_call);
    let [call] = all.as_slice() else {
        panic!("one call: {all:?}");
    };
    let page = db.get_unresolved_refs_after(0, 100).await.expect("page");
    let page = page.into_iter().map(|(_, reference)| reference);
    let sources = [call.from_node_id.clone()];
    let by_source = db.get_unresolved_refs_for_sources(&sources).await;
    let sites = [(call.from_node_id.clone(), call.line)];
    let by_site = db.get_unresolved_refs_at_sites(&sites).await;
    let names: Vec<String> = page
        .chain(by_source.expect("by source"))
        .chain(by_site.expect("by site"))
        .filter(is_call)
        .chain([call.clone()])
        .map(|reference| reference.reference_name)
        .collect();
    assert_eq!(names, ["reg"; 4]);
}

#[tokio::test]
async fn large_aliased_reexport_matches_between_index_and_sync() {
    use std::fmt::Write as _;

    const NAMES: usize = 600;
    let mut declarations = String::new();
    let mut reexports = String::new();
    let mut calls = "import reexport as r\n\ndef run():\n".to_string();
    for i in 0..NAMES {
        writeln!(declarations, "def n{i}():\n    pass\n").expect("write decl");
        write!(reexports, "n{i} as n{i}, ").expect("write reexport");
        writeln!(calls, "    r.n{i}()").expect("write call");
    }
    let init = format!("from .impl import ({reexports})\nfrom .extra import *\n");
    let project = Project::new(&[
        ("reexport/__init__.py", &init),
        ("reexport/impl.py", &declarations),
        ("reexport/extra.py", "def extra_fn():\n    pass\n"),
        ("use.py", &format!("{calls}    r.extra_fn()\n")),
    ])
    .await;
    let uses = project.uses("use.py").await;
    assert_eq!(uses.len(), NAMES + 1);
    assert!(uses.contains(&"run calls reexport/impl.py::n0".to_string()));
    assert!(uses.contains(&"run calls reexport/impl.py::n599".to_string()));
    assert!(uses.contains(&"run calls reexport/extra.py::extra_fn".to_string()));

    // Rename one target declaration, change one alias, and add a new star export.
    let updated_declarations = format!("{declarations}\ndef replacement():\n    pass\n");
    let updated_init = init.replace("n7 as n7", "replacement as n7");
    project
        .sync(&[
            ("reexport/impl.py", &updated_declarations),
            ("reexport/__init__.py", &updated_init),
            (
                "reexport/extra.py",
                "def extra_fn():\n    pass\n\ndef added():\n    pass\n",
            ),
        ])
        .await;
    let uses = project.uses("use.py").await;
    assert!(uses.contains(&"run calls reexport/impl.py::replacement".to_string()));
    assert!(!uses.contains(&"run calls reexport/impl.py::n7".to_string()));
}

#[tokio::test]
async fn semicolon_cycles_conditionals_and_local_imports_sync_identically() {
    let project = Project::new(&[
        ("cycle/__init__.py", ""),
        (
            "cycle/a.py",
            "from .b import y as x\nfrom .b import *\nfrom .real import ok as ok\n",
        ),
        ("cycle/b.py", "from .a import x as y\nfrom .a import *\n"),
        (
            "cycle/real.py",
            "def ok():\n    pass\n\ndef alt():\n    pass\n",
        ),
        ("cycle/alt.py", "def ok():\n    pass\n"),
        (
            "cycle/semi.py",
            "from .real import ok as first; from .alt import ok as second\n\ndef local():\n    from .real import alt as hidden\n    hidden()\n",
        ),
        (
            "cycle/cond.py",
            "try:\n    from .real import ok as maybe\nexcept ImportError:\n    from .alt import ok as maybe\n",
        ),
        (
            "use.py",
            "import cycle.a as a\nimport cycle.semi as s\nimport cycle.cond as c\n\ndef run():\n    a.x()\n    a.missing()\n    a.ok()\n    s.first()\n    s.second()\n    s.hidden()\n    c.maybe()\n",
        ),
    ])
    .await;
    let run_id = project
        .graph
        .get_all_nodes()
        .await
        .expect("nodes")
        .into_iter()
        .find(|node| node.qualified_name == "use.py::run")
        .expect("run")
        .id;
    let nodes: HashMap<_, _> = project
        .graph
        .get_all_nodes()
        .await
        .expect("nodes")
        .into_iter()
        .map(|node| (node.id.clone(), node.qualified_name))
        .collect();
    let mut call_lines: Vec<_> = project
        .graph
        .get_all_edges()
        .await
        .expect("edges")
        .into_iter()
        .filter(|edge| edge.source == run_id && edge.kind == EdgeKind::Calls)
        .map(|edge| (edge.line.unwrap_or(0), nodes[&edge.target].clone()))
        .collect();
    call_lines.sort();
    // 0-indexed lines in `use.py`: 7=a.ok(), 8=s.first(), 9=s.second().
    // a.x() (5), a.missing() (6), s.hidden() (10) have no link; c.maybe() (11) is ambiguous.
    assert_eq!(
        call_lines,
        [
            (7, "cycle/real.py::ok".to_string()),
            (8, "cycle/real.py::ok".to_string()),
            (9, "cycle/alt.py::ok".to_string()),
        ]
    );
    // `c.maybe()` is ambiguous between `cycle/real.py::ok` and `cycle/alt.py::ok`,
    // and public ambiguity queries must strip `<py-import:...>` evidence.
    assert_eq!(project.ambiguous().await, [("c.maybe".to_string(), 2)]);
    let real_ok = project
        .graph
        .get_all_nodes()
        .await
        .expect("nodes")
        .into_iter()
        .find(|node| node.qualified_name == "cycle/real.py::ok")
        .expect("real ok");
    let naming = project
        .graph
        .db()
        .get_ambiguous_calls_naming(&real_ok.id)
        .await
        .expect("ambiguous naming");
    assert_eq!(naming.len(), 1);
    assert_eq!(naming[0].reference_name, "c.maybe");

    project
        .sync(&[(
            "cycle/semi.py",
            "from .alt import ok as first; from .real import ok as second\n",
        )])
        .await;
    project
        .sync(&[("cycle/cond.py", "from .real import ok as maybe\n")])
        .await;
    assert!(project.ambiguous().await.is_empty());
}
