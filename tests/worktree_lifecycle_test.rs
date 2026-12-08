//! Independent processes that initialize the same linked worktree at once
//! build its index exactly once (#34).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use tokensave_core::tokensave::{EnsureOutcome, TokenSave};

/// Set in a child process to the checkout it initializes.
const CHILD_ROOT: &str = "TOKENSAVE_TEST_ENSURE_ROOT";
const PROCESSES: usize = 4;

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
        .expect("git is required");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

#[tokio::test]
async fn concurrent_processes_initialize_a_worktree_once() {
    if let Ok(root) = std::env::var(CHILD_ROOT) {
        let (ts, outcome) = TokenSave::ensure_initialized(Path::new(&root))
            .await
            .unwrap();
        assert!(!ts.get_nodes_by_name("wt_only").await.unwrap().is_empty());
        println!("outcome={outcome:?}");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path().join("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    std::fs::write(main.join(".gitignore"), ".tokensave/\n").unwrap();
    std::fs::write(main.join("src/lib.rs"), "pub fn base() {}\n").unwrap();
    git(&main, &["add", "."]);
    git(&main, &["commit", "-q", "-m", "base"]);
    let (_, outcome) = TokenSave::ensure_initialized(&main).await.unwrap();
    assert_eq!(outcome, EnsureOutcome::Indexed);

    let wt: PathBuf = tmp.path().join("wt");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
    );
    std::fs::write(wt.join("src/wt.rs"), "pub fn wt_only() {}\n").unwrap();

    let children: Vec<_> = (0..PROCESSES)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "concurrent_processes_initialize_a_worktree_once",
                    "--nocapture",
                ])
                .env(CHILD_ROOT, &wt)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut outcomes = Vec::new();
    for child in children {
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "child failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let outcome = stdout
            .lines()
            .find_map(|l| l.strip_prefix("outcome="))
            .unwrap_or_else(|| panic!("no outcome in:\n{stdout}"))
            .to_owned();
        outcomes.push(outcome);
    }
    let built = outcomes.iter().filter(|o| o.starts_with("Seeded")).count();
    let reused = outcomes.iter().filter(|o| *o == "Existing").count();
    assert_eq!((built, reused), (1, PROCESSES - 1), "{outcomes:?}");

    // The main checkout's index never saw the worktree's file.
    let main_ts = TokenSave::open(&main).await.unwrap();
    assert!(main_ts
        .get_nodes_by_name("wt_only")
        .await
        .unwrap()
        .is_empty());
}
