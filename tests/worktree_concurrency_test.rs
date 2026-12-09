//! Concurrent agents in linked worktrees keep isolated, uncorrupted indexes
//! (#38, ADR 0001).
//!
//! Every agent works in its own checkout of one repository:
//! - nested in the main checkout, external, or on a detached `HEAD`;
//! - with staged, unstaged and untracked changes, a symbol rename and a
//!   symbol deletion.
//!
//! The tests run syncs and queries at the same time from threads and from
//! independent processes. Meanwhile they switch branches, remove and
//! recreate worktrees, and kill a sync mid-flight. They check two things:
//! - no agent ever sees another agent's symbols;
//! - each index ends up equal to an index rebuilt independently from the
//!   same checkout.
//!
//! Overlay-specific cases (tombstones, generation publication, pruning
//! bases while readers hold them) depend on #36, which ADR 0001 defers. The
//! independent-rebuild comparison here is the oracle that #36 must also
//! pass.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokensave_core::errors::TokenSaveError;
use tokensave_core::tokensave::TokenSave;

/// Set in a child process to the worktree it acts on.
const CHILD_ROOT: &str = "TOKENSAVE_TEST_WORKTREE_AGENT_ROOT";
/// Set in a child process to the agent index it plays.
const CHILD_AGENT: &str = "TOKENSAVE_TEST_WORKTREE_AGENT_INDEX";
/// Set in a child process to the action: `sync` or `sync-forever`.
const CHILD_ACTION: &str = "TOKENSAVE_TEST_WORKTREE_AGENT_ACTION";
const AGENTS: usize = 8;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git is required for worktree tests");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

const LIB: &str = "pub fn shared_base() {}\n\npub fn to_rename() {}\n\npub fn to_delete() {}\n";
const UTIL: &str = "pub fn util() {\n    crate::shared_base();\n}\n";

/// The main checkout at `<tmp>/main` with one commit.
fn repository(tmp: &Path) -> PathBuf {
    let main = tmp.join("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join(".gitignore"), ".tokensave/\n").unwrap();
    std::fs::write(main.join("src/lib.rs"), LIB).unwrap();
    std::fs::write(main.join("src/util.rs"), UTIL).unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "base"]);
    main
}

/// Agent `i`'s checkout. The layout cycles through nested, external and
/// detached worktrees.
fn add_worktree(main: &Path, tmp: &Path, i: usize) -> PathBuf {
    let (root, detached) = match i % 3 {
        0 => (main.join(".worktrees").join(format!("agent-{i}")), false),
        1 => (tmp.join(format!("external-{i}")), false),
        _ => (tmp.join(format!("detached-{i}")), true),
    };
    let path = root.to_str().unwrap();
    if detached {
        git(main, &["worktree", "add", "-q", "--detach", path]);
    } else {
        git(
            main,
            &["worktree", "add", "-q", "-b", &format!("agent-{i}"), path],
        );
    }
    root
}

/// Applies agent `i`'s divergence:
/// - staged: rename `to_rename`, delete `to_delete`;
/// - unstaged: add a function to `util.rs`;
/// - untracked: a new file.
fn diverge(root: &Path, i: usize) {
    let lib = LIB
        .replace("to_rename", &format!("agent_{i}_renamed"))
        .replace("pub fn to_delete() {}\n", "");
    std::fs::write(root.join("src/lib.rs"), lib).unwrap();
    git(root, &["add", "src/lib.rs"]);
    let util = format!("{UTIL}\npub fn agent_{i}_unstaged() {{}}\n");
    std::fs::write(root.join("src/util.rs"), util).unwrap();
    std::fs::write(
        root.join(format!("src/agent_{i}_untracked.rs")),
        format!("pub fn agent_{i}_untracked() {{\n    crate::shared_base();\n}}\n"),
    )
    .unwrap();
}

fn own_symbols(i: usize) -> [String; 3] {
    [
        format!("agent_{i}_renamed"),
        format!("agent_{i}_unstaged"),
        format!("agent_{i}_untracked"),
    ]
}

/// Asserts that `ts` answers with agent `i`'s symbols, without the symbols
/// its changes removed, and without any other agent's symbols.
async fn assert_isolated(ts: &TokenSave, i: usize) {
    for name in own_symbols(i) {
        assert!(
            !ts.get_nodes_by_name(&name).await.unwrap().is_empty(),
            "agent {i} is missing its own symbol {name}"
        );
    }
    for gone in ["to_rename", "to_delete"] {
        assert!(
            ts.get_nodes_by_name(gone).await.unwrap().is_empty(),
            "agent {i} still sees {gone}, which its checkout removed"
        );
    }
    assert_no_foreign(ts, i).await;
}

/// Asserts that no node of `ts` belongs to an agent other than `i`. A
/// worktree that has not synced yet has no agent symbols, which is not a
/// leak.
async fn assert_no_foreign(ts: &TokenSave, i: usize) {
    let own = format!("agent_{i}_");
    for node in ts.get_all_nodes().await.unwrap() {
        assert!(
            !node.name.starts_with("agent_") || node.name.starts_with(&own),
            "agent {i} sees foreign symbol {} from {}",
            node.name,
            node.file_path
        );
    }
}

/// Nodes and edges by stable names, independent of node IDs and of the
/// root that the index was built from.
async fn graph(ts: &TokenSave) -> BTreeSet<String> {
    let nodes = ts.get_all_nodes().await.unwrap();
    let names: HashMap<_, _> = nodes
        .iter()
        .map(|n| (n.id.clone(), n.qualified_name.clone()))
        .collect();
    let mut graph = BTreeSet::new();
    for node in &nodes {
        graph.insert(format!(
            "node {:?} {} {}:{}",
            node.kind, node.qualified_name, node.file_path, node.start_line
        ));
        for edge in ts.get_outgoing_edges(&node.id).await.unwrap() {
            let target = names.get(&edge.target).unwrap_or(&edge.target);
            graph.insert(format!(
                "edge {} -{:?}-> {target} @{:?}",
                node.qualified_name, edge.kind, edge.line
            ));
        }
    }
    graph
}

/// Copies a checkout's files, without its index, to `to`.
fn copy_checkout(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == ".tokensave" || name == ".worktrees" {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_checkout(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Asserts that the index at `root` equals an index rebuilt from scratch
/// out of a copy of the same checkout.
async fn assert_matches_rebuild(root: &Path, scratch: &Path) {
    let copy = scratch.join(format!(
        "rebuild-{}",
        root.file_name().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_dir_all(&copy);
    copy_checkout(root, &copy);
    let rebuilt = TokenSave::init(&copy).await.unwrap();
    rebuilt.index_all().await.unwrap();
    let live = TokenSave::open(root).await.unwrap();
    assert_eq!(
        graph(&live).await,
        graph(&rebuilt).await,
        "the index of {} differs from an independent rebuild",
        root.display()
    );
}

/// A repository with `AGENTS` worktrees, each indexed on its clean checkout
/// and then diverged, so that their next sync has to pick up the changes.
struct Fixture {
    tmp: tempfile::TempDir,
    main: PathBuf,
    agents: Vec<PathBuf>,
}

async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let main = repository(tmp.path());
    let main_ts = TokenSave::init(&main).await.unwrap();
    main_ts.index_all().await.unwrap();
    let mut agents = Vec::new();
    for i in 0..AGENTS {
        let root = add_worktree(&main, tmp.path(), i);
        let ts = TokenSave::init(&root).await.unwrap();
        ts.index_all().await.unwrap();
        diverge(&root, i);
        agents.push(root);
    }
    Fixture { tmp, main, agents }
}

/// Runs `sync` on every agent in `agents` concurrently. Readers query every
/// agent throughout, and fail on any foreign symbol or query error.
async fn sync_concurrently(roots: &[PathBuf], agents: &[usize]) {
    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for &i in agents {
        for _ in 0..2 {
            let (root, done) = (roots[i].clone(), done.clone());
            readers.push(tokio::spawn(async move {
                let ts = TokenSave::open(&root).await.unwrap();
                let mut rounds = 0;
                while !done.load(Ordering::Relaxed) || rounds == 0 {
                    ts.search("agent", 50).await.unwrap();
                    assert_no_foreign(&ts, i).await;
                    rounds += 1;
                    tokio::task::yield_now().await;
                }
            }));
        }
    }
    let writers: Vec<_> = agents
        .iter()
        .map(|&i| {
            let root = roots[i].clone();
            tokio::spawn(async move { TokenSave::open(&root).await.unwrap().sync().await })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap().unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for reader in readers {
        reader.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_threads_keep_every_worktree_isolated_with_1_2_4_8_agents() {
    let fx = fixture().await;
    // Each round adds agents, so rounds of 1, 2, 4 and 8 concurrent agents
    // run against the same repository. Earlier agents re-sync with nothing
    // new, which must also leave their index unchanged.
    for n in [1, 2, 4, 8] {
        let agents: Vec<usize> = (0..n).collect();
        sync_concurrently(&fx.agents, &agents).await;
        for &i in &agents {
            assert_isolated(&TokenSave::open(&fx.agents[i]).await.unwrap(), i).await;
        }
    }
    // The main checkout never saw any agent's changes.
    assert_no_foreign(&TokenSave::open(&fx.main).await.unwrap(), usize::MAX).await;
    for root in &fx.agents {
        assert_matches_rebuild(root, fx.tmp.path()).await;
    }
}

/// Child process body: acts on one worktree, then exits. Returns `false`
/// when this process is not a child.
async fn run_child() -> bool {
    let (Ok(root), Ok(agent), Ok(action)) = (
        std::env::var(CHILD_ROOT),
        std::env::var(CHILD_AGENT),
        std::env::var(CHILD_ACTION),
    ) else {
        return false;
    };
    let root = PathBuf::from(root);
    let i: usize = agent.parse().unwrap();
    let ts = TokenSave::open(&root).await.unwrap();
    match action.as_str() {
        "sync" => match ts.sync().await {
            Ok(_) => assert_isolated(&ts, i).await,
            // A peer process holds this worktree's writer lock: per-worktree
            // write serialization, the only acceptable failure.
            Err(TokenSaveError::SyncLock { .. }) => println!("lock-contended"),
            Err(e) => panic!("sync failed: {e}"),
        },
        "sync-forever" => {
            let ready = root.join(".tokensave").join("test-agent-ready");
            // The parent kills this loop; the bound only guards against a
            // parent that died first.
            for round in 0..100_000u64 {
                // Keep rewriting the graph until the parent kills us.
                std::fs::write(
                    root.join(format!("src/agent_{i}_untracked.rs")),
                    format!("pub fn agent_{i}_untracked() {{}}\n// round {round}\n"),
                )
                .unwrap();
                let _ = ts.sync().await;
                if round == 0 {
                    std::fs::write(&ready, b"").unwrap();
                }
            }
        }
        other => panic!("unknown child action {other}"),
    }
    true
}

fn child(test: &str, root: &Path, agent: usize, action: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(CHILD_ROOT, root)
        .env(CHILD_AGENT, agent.to_string())
        .env(CHILD_ACTION, action)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn independent_processes_sync_their_own_worktrees_concurrently() {
    const TEST: &str = "independent_processes_sync_their_own_worktrees_concurrently";
    if run_child().await {
        return;
    }
    let fx = fixture().await;
    for n in [1, 2, 4, 8] {
        // One process per agent, plus a second writer on agent 0's worktree
        // to contend for its writer lock.
        let mut children: Vec<_> = (0..n)
            .map(|i| child(TEST, &fx.agents[i], i, "sync").spawn().unwrap())
            .collect();
        children.push(child(TEST, &fx.agents[0], 0, "sync").spawn().unwrap());
        for c in children {
            let out = c.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "child failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    for (i, root) in fx.agents.iter().enumerate() {
        let ts = TokenSave::open(root).await.unwrap();
        ts.sync().await.unwrap();
        assert_isolated(&ts, i).await;
        drop(ts);
        assert_matches_rebuild(root, fx.tmp.path()).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_sync_recovers_to_the_rebuilt_index() {
    const TEST: &str = "a_killed_sync_recovers_to_the_rebuilt_index";
    if run_child().await {
        return;
    }
    let fx = fixture().await;
    let root = &fx.agents[1];
    let sibling_before = graph(&TokenSave::open(&fx.agents[0]).await.unwrap()).await;
    let mut process = child(TEST, root, 1, "sync-forever").spawn().unwrap();
    // Wait until the child has synced once and is looping through further
    // writes, then kill it.
    let ready = root.join(".tokensave").join("test-agent-ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !ready.exists() {
        if let Some(status) = process.try_wait().unwrap() {
            panic!("the child exited before syncing: {status}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the child never synced"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    std::thread::sleep(std::time::Duration::from_millis(150));
    process.kill().unwrap();
    process.wait().unwrap();

    // Restart: the dead writer's lock is reclaimed, and the index recovers.
    std::fs::write(
        root.join("src/agent_1_untracked.rs"),
        "pub fn agent_1_untracked() {\n    crate::shared_base();\n}\n",
    )
    .unwrap();
    let ts = TokenSave::open(root).await.unwrap();
    ts.sync().await.unwrap();
    assert_isolated(&ts, 1).await;
    drop(ts);
    assert_matches_rebuild(root, fx.tmp.path()).await;
    // The sibling's index was never touched.
    assert_eq!(
        graph(&TokenSave::open(&fx.agents[0]).await.unwrap()).await,
        sibling_before
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branch_switches_and_worktree_removal_leave_live_indexes_intact() {
    let fx = fixture().await;
    sync_concurrently(&fx.agents, &[0, 1, 2]).await;

    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let (root, done) = (fx.agents[0].clone(), done.clone());
        tokio::spawn(async move {
            let ts = TokenSave::open(&root).await.unwrap();
            while !done.load(Ordering::Relaxed) {
                assert_isolated(&ts, 0).await;
                tokio::task::yield_now().await;
            }
        })
    };

    // Agent 1 switches branch in its worktree (carrying its changes along)
    // and syncs; agent 2's worktree is removed, pruned and recreated at the
    // same path on a new branch.
    let main = fx.main.clone();
    let (one, two) = (fx.agents[1].clone(), fx.agents[2].clone());
    tokio::task::spawn_blocking(move || {
        git(&one, &["checkout", "-q", "-b", "agent-1-next"]);
        git(
            &main,
            &["worktree", "remove", "--force", two.to_str().unwrap()],
        );
        git(&main, &["worktree", "prune"]);
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "agent-2-again",
                two.to_str().unwrap(),
            ],
        );
    })
    .await
    .unwrap();
    TokenSave::open(&fx.agents[1])
        .await
        .unwrap()
        .sync()
        .await
        .unwrap();
    let recreated = TokenSave::init(&fx.agents[2]).await.unwrap();
    recreated.index_all().await.unwrap();

    done.store(true, Ordering::Relaxed);
    reader.await.unwrap();

    assert_isolated(&TokenSave::open(&fx.agents[0]).await.unwrap(), 0).await;
    assert_isolated(&TokenSave::open(&fx.agents[1]).await.unwrap(), 1).await;
    // The recreated worktree is a clean checkout: no agent symbols, and the
    // removed worktree's index did not survive into it.
    assert_no_foreign(&recreated, usize::MAX).await;
    assert!(!recreated
        .get_nodes_by_name("to_rename")
        .await
        .unwrap()
        .is_empty());
    for root in &fx.agents[..3] {
        assert_matches_rebuild(root, fx.tmp.path()).await;
    }
}

/// The same checkout reached through another spelling of its path is the
/// same index, not a second one.
#[tokio::test]
async fn an_aliased_path_opens_the_same_index() {
    let fx = fixture().await;
    let root = &fx.agents[1];
    TokenSave::open(root).await.unwrap().sync().await.unwrap();
    let expected = graph(&TokenSave::open(root).await.unwrap()).await;

    #[cfg(unix)]
    let alias = {
        let alias = fx.tmp.path().join("alias");
        std::os::unix::fs::symlink(root, &alias).unwrap();
        alias
    };
    #[cfg(windows)]
    let alias = PathBuf::from(root.to_string_lossy().to_uppercase());

    let aliased = TokenSave::open(&alias).await.unwrap();
    let result = aliased.sync().await.unwrap();
    assert_eq!(
        result.files_added + result.files_modified + result.files_removed,
        0,
        "the alias re-indexed files that the index already holds"
    );
    assert_eq!(graph(&aliased).await, expected);
}
