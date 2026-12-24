//! Tracked files below default-excluded folders of a submodule (#137).

use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::config::{load_config, save_config};
use tokensave_core::tokensave::TokenSave;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git is installed");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().expect("fixture paths have a parent")).expect("mkdir");
    fs::write(path, body).expect("write fixture");
}

/// A committed repository at `root` that tracks `files`.
fn repository(root: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(root).expect("mkdir");
    git(root, &["init", "-q"]);
    for (path, body) in files {
        write(root, path, body);
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "initial"]);
}

async fn assert_indexed(graph: &TokenSave, path: &str, expected: bool) {
    let row = graph.db().get_file(path).await.expect("query file row");
    assert_eq!(row.is_some(), expected, "{path}");
}

/// `outer` holds the submodule `libs/in ner`, which holds the submodule `leaf`.
fn nested_submodules(base: &Path) -> std::path::PathBuf {
    repository(
        &base.join("leaf"),
        &[("src/build/leaf.rs", "pub fn leaf_build() {}")],
    );
    let inner = base.join("inner");
    repository(
        &inner,
        &[
            ("src/lib.rs", "pub fn plain() {}"),
            ("src/build/mod.rs", "pub fn inside_build() {}"),
            ("vendor/dep/lib.rs", "pub fn vendored() {}"),
        ],
    );
    git(&inner, &["submodule", "--quiet", "add", "../leaf", "leaf"]);
    git(&inner, &["commit", "-q", "-m", "add leaf"]);
    let outer = base.join("outer");
    repository(&outer, &[("own/build/own.rs", "pub fn own_build() {}")]);
    git(
        &outer,
        &["submodule", "--quiet", "add", "../inner", "libs/in ner"],
    );
    git(
        &outer,
        &["submodule", "--quiet", "update", "--init", "--recursive"],
    );
    git(&outer, &["commit", "-q", "-m", "add inner"]);
    outer
}

#[tokio::test]
async fn parent_index_holds_tracked_build_files_of_submodules() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path().canonicalize().expect("canonical temp dir");
    let outer = nested_submodules(&base);
    write(
        &outer,
        "libs/in ner/src/build/output.rs",
        "pub fn untracked() {}",
    );

    let graph = TokenSave::init(&outer).await.expect("init");
    graph.index_all().await.expect("index");
    for path in [
        "own/build/own.rs",
        "libs/in ner/src/lib.rs",
        "libs/in ner/src/build/mod.rs",
        "libs/in ner/vendor/dep/lib.rs",
        "libs/in ner/leaf/src/build/leaf.rs",
    ] {
        assert_indexed(&graph, path, true).await;
    }
    assert_indexed(&graph, "libs/in ner/src/build/output.rs", false).await;
    assert!(graph
        .watch_directories(&outer, 100)
        .expect("few directories")
        .contains(&outer.join("libs/in ner/src/build")));

    // The single-path check agrees with the scan, in both directions.
    let tracked = "libs/in ner/leaf/src/build/leaf.rs".to_string();
    let output = "libs/in ner/src/build/output.rs".to_string();
    assert!(graph
        .check_file_staleness(&[tracked.clone(), output.clone()])
        .await
        .is_empty());
    write(&outer, &tracked, "pub fn leaf_build_renamed() {}");
    graph
        .sync_if_stale(&[tracked.clone(), output.clone()])
        .await
        .expect("targeted sync");
    assert_indexed(&graph, &tracked, true).await;
    assert_indexed(&graph, &output, false).await;

    // The index of the submodule decides, not the one of the parent.
    let inner = outer.join("libs/in ner");
    git(&inner, &["add", "--", "src/build/output.rs"]);
    graph
        .sync_if_stale(std::slice::from_ref(&output))
        .await
        .expect("targeted sync");
    assert_indexed(&graph, &output, true).await;
    git(&inner, &["rm", "-q", "--cached", "src/build/output.rs"]);
    graph.sync().await.expect("full sync");
    assert_indexed(&graph, &output, false).await;
    assert_indexed(&graph, "libs/in ner/src/build/mod.rs", true).await;
}

#[tokio::test]
async fn submodules_below_a_vendor_folder_follow_the_tracked_file_rule() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path().canonicalize().expect("canonical temp dir");
    repository(&base.join("dep"), &[("lib.rs", "pub fn dep() {}")]);
    let outer = base.join("outer");
    repository(&outer, &[("main.rs", "fn main() {}")]);
    git(
        &outer,
        &["submodule", "--quiet", "add", "../dep", "vendor/dep"],
    );

    let graph = TokenSave::init(&outer).await.expect("init");
    graph.index_all().await.expect("index");
    assert_indexed(&graph, "vendor/dep/lib.rs", true).await;
    drop(graph);

    let mut config = load_config(&outer).expect("config");
    config.exclude.push("**/vendor/**".into());
    save_config(&outer, &config).expect("save config");
    let graph = TokenSave::open(&outer).await.expect("open");
    graph.sync().await.expect("sync");
    assert_indexed(&graph, "vendor/dep/lib.rs", false).await;
    assert_indexed(&graph, "main.rs", true).await;
}

/// A submodule that is absent or damaged must not hide the tracked files of
/// the parent or of its other submodules.
#[tokio::test]
async fn unavailable_submodules_do_not_affect_the_rest() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path().canonicalize().expect("canonical temp dir");
    repository(
        &base.join("dep"),
        &[("build/dep.rs", "pub fn dep_build() {}")],
    );
    let outer = base.join("outer");
    repository(&outer, &[("build/own.rs", "pub fn own_build() {}")]);
    for name in ["absent", "damaged", "healthy"] {
        git(&outer, &["submodule", "--quiet", "add", "../dep", name]);
    }
    git(&outer, &["commit", "-q", "-m", "add submodules"]);
    git(&outer, &["submodule", "--quiet", "deinit", "-f", "absent"]);
    fs::write(outer.join(".git/modules/damaged/index"), "not an index").expect("damage index");

    let graph = TokenSave::init(&outer).await.expect("init");
    graph.index_all().await.expect("index");
    assert_indexed(&graph, "build/own.rs", true).await;
    assert_indexed(&graph, "healthy/build/dep.rs", true).await;
    assert_indexed(&graph, "damaged/build/dep.rs", false).await;
    assert!(graph
        .check_file_staleness(&["absent/build/dep.rs".into(), "damaged/build/dep.rs".into()])
        .await
        .is_empty());
}

#[tokio::test]
async fn diagnostics_cover_submodule_files_the_scan_can_reach() {
    let temp = tempfile::tempdir().expect("temp dir");
    let base = temp.path().canonicalize().expect("canonical temp dir");
    repository(
        &base.join("dep"),
        &[
            (".hooks/check.py", "def check(): pass"),
            ("notes.unknown", "text"),
        ],
    );
    let outer = base.join("outer");
    repository(&outer, &[("main.rs", "fn main() {}")]);
    git(&outer, &["submodule", "--quiet", "add", "../dep", "dep"]);
    // A nested clone with its own `.git` directory is a project of its own,
    // even if the parent records a gitlink for it. The scan skips it.
    git(&outer, &["clone", "-q", "../dep", "clone"]);
    git(&outer, &["add", "clone"]);

    let graph = TokenSave::init(&outer).await.expect("init");
    graph.index_all().await.expect("index");
    let warning = graph.warn_skipped_hidden_dirs().expect("a hidden folder");
    assert!(warning.contains("(dep/.hooks: 1)"), "{warning}");
    let unindexed = graph
        .unindexed_tracked_files(&["main.rs"].into())
        .expect("git answers");
    assert_eq!(
        unindexed,
        [".gitmodules", "dep/.hooks/check.py", "dep/notes.unknown"]
    );
}
