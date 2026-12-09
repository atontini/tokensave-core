//! Measurements behind `docs/adr/0001-repository-scoped-engine.md` (#39).
//!
//! Compares, for N linked worktrees of one repository (N = 1, 2, 4, 8):
//!
//! - storage: an independent full index per worktree versus copying the
//!   base checkout's index and syncing only the worktree's delta (the reuse
//!   path `branch::track_branch_copy` already takes for branches);
//! - process topology: one process per agent, each opening its own worktree
//!   index, versus one repository-scoped process serving every worktree.
//!
//! Run (Linux; peak RSS comes from `/proc/self/status`):
//!
//! ```text
//! TOKENSAVE_STATE_DIR= TOKENSAVE_AUTO_TRACK=0 GIT_CONFIG_COUNT=1 \
//! GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0= \
//! cargo run --release --example worktree_topologies -- <repo> <scratch-dir>
//! ```
//!
//! `<repo>` is cloned into `<scratch-dir>`; the original is never modified.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokensave_core::tokensave::TokenSave;

const AGENT_COUNTS: [usize; 4] = [1, 2, 4, 8];
const QUERIES_PER_AGENT: usize = 300;
const DIVERGED_FILES: usize = 5;
const TERMS: [&str; 12] = [
    "open", "sync", "search", "Database", "resolve", "branch", "config", "Node", "Edge", "parse",
    "lease", "context",
];

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--serve") => serve(&args[1..]).await,
        Some(_) if args.len() == 2 => run(Path::new(&args[0]), Path::new(&args[1])).await,
        _ => Err("usage: worktree_topologies <repo> <scratch-dir>".into()),
    }
}

fn git(dir: &Path, args: &[&str]) -> Res<()> {
    let status = Command::new("git").args(args).current_dir(dir).status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed in {}", dir.display()).into());
    }
    Ok(())
}

fn dir_size(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => dir_size(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    })
}

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn copy_dir(from: &Path, to: &Path) -> Res<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Appends a function to the first `DIVERGED_FILES` Rust files, so every
/// worktree differs from the base and from its siblings.
fn diverge(worktree: &Path, tag: usize) -> Res<()> {
    let mut changed = 0;
    let mut stack = vec![worktree.join("src")];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir)?
            .flatten()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") && changed < DIVERGED_FILES {
                let mut text = std::fs::read_to_string(&path)?;
                text.push_str(&format!(
                    "\npub fn worktree_{tag}_marker_{changed}() {{}}\n"
                ));
                std::fs::write(&path, text)?;
                changed += 1;
            }
        }
    }
    Ok(())
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx].as_secs_f64() * 1000.0
}

/// One agent: a query mix against a handle. Returns per-query latencies.
async fn query_mix(ts: &TokenSave, seed: usize) -> Res<Vec<Duration>> {
    let mut lat = Vec::with_capacity(QUERIES_PER_AGENT);
    for i in 0..QUERIES_PER_AGENT {
        let term = TERMS[(i + seed) % TERMS.len()];
        let t = Instant::now();
        let hits = ts.search(term, 10).await?;
        if i % 3 == 0 {
            if let Some(hit) = hits.first() {
                ts.get_callers(&hit.node.id, 2).await?;
            }
        }
        lat.push(t.elapsed());
    }
    Ok(lat)
}

/// Child process: opens every given worktree index in this one process and
/// runs one agent's query mix per worktree concurrently. Prints
/// `peak_rss_kib latency_us...`.
async fn serve(roots: &[String]) -> Res<()> {
    let mut tasks = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        let root = PathBuf::from(root);
        tasks.push(tokio::spawn(async move {
            let ts = Arc::new(TokenSave::open(&root).await?);
            query_mix(&ts, i).await
        }));
    }
    let mut lat = Vec::new();
    for task in tasks {
        lat.extend(task.await??);
    }
    let lat: Vec<String> = lat.iter().map(|d| d.as_micros().to_string()).collect();
    println!("{} {}", peak_rss_kib(), lat.join(" "));
    Ok(())
}

async fn run(repo: &Path, scratch: &Path) -> Res<()> {
    std::fs::create_dir_all(scratch)?;
    let base = scratch.join("base");
    if !base.exists() {
        git(
            scratch,
            &["clone", "-q", &repo.display().to_string(), "base"],
        )?;
    }
    let base = std::fs::canonicalize(base)?;

    // Base index, built once.
    let t = Instant::now();
    let base_ts = TokenSave::init(&base).await?;
    base_ts.index_all().await?;
    let stats = base_ts.get_stats().await?;
    let base_ms = t.elapsed().as_millis();
    let base_disk = dir_size(&base.join(".tokensave"));
    drop(base_ts);
    println!(
        "base: {} files, {} nodes, {} edges; index {base_ms} ms; disk {} KiB",
        stats.file_count,
        stats.node_count,
        stats.edge_count,
        base_disk / 1024
    );

    let max = *AGENT_COUNTS.iter().max().unwrap();
    let mut worktrees = Vec::new();
    for i in 0..max {
        let wt = scratch.join(format!("wt-{i}"));
        if !wt.exists() {
            let branch = format!("agent-{i}");
            git(
                &base,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &branch,
                    &wt.display().to_string(),
                ],
            )?;
            diverge(&wt, i)?;
        }
        worktrees.push(std::fs::canonicalize(wt)?);
    }

    println!("\n## Storage: N worktrees indexed concurrently");
    println!("| N | strategy | wall ms | disk KiB (worktrees) | disk KiB incl. base |");
    println!("|---:|---|---:|---:|---:|");
    for &n in &AGENT_COUNTS {
        for strategy in ["independent", "copy+sync"] {
            for wt in &worktrees[..n] {
                let _ = std::fs::remove_dir_all(wt.join(".tokensave"));
            }
            let t = Instant::now();
            let mut tasks = Vec::new();
            for wt in &worktrees[..n] {
                let wt = wt.clone();
                let base = base.clone();
                tasks.push(tokio::spawn(async move {
                    if strategy == "independent" {
                        let ts = TokenSave::init(&wt).await?;
                        ts.index_all().await?;
                    } else {
                        copy_dir(&base.join(".tokensave"), &wt.join(".tokensave"))?;
                        TokenSave::open(&wt).await?.sync().await?;
                    }
                    Res::Ok(())
                }));
            }
            for task in tasks {
                task.await??;
            }
            let wall = t.elapsed().as_millis();
            let disk: u64 = worktrees[..n]
                .iter()
                .map(|w| dir_size(&w.join(".tokensave")))
                .sum();
            let with_base = if strategy == "copy+sync" {
                disk + base_disk
            } else {
                disk
            };
            println!(
                "| {n} | {strategy} | {wall} | {} | {} |",
                disk / 1024,
                with_base / 1024
            );
        }
    }

    // Correctness of the reuse path: the copied+synced index answers like a
    // fresh one for this worktree's own marker and none of its siblings'.
    for (i, wt) in worktrees[..2].iter().enumerate() {
        let ts = TokenSave::open(wt).await?;
        let own = ts.search(&format!("worktree_{i}_marker_0"), 5).await?;
        let foreign = ts
            .search(&format!("worktree_{}_marker_0", 1 - i), 5)
            .await?;
        assert!(own
            .iter()
            .any(|h| h.node.name == format!("worktree_{i}_marker_0")));
        assert!(!foreign
            .iter()
            .any(|h| h.node.name.starts_with(&format!("worktree_{}_", 1 - i))));
    }
    println!("\ncopy+sync isolation check: ok (own symbols present, sibling symbols absent)");

    println!("\n## Process topology: N agents, {QUERIES_PER_AGENT} queries each");
    println!("| N | topology | wall ms | throughput q/s | p50 ms | p95 ms | peak RSS MiB (sum) |");
    println!("|---:|---|---:|---:|---:|---:|---:|");
    let exe = std::env::current_exe()?;
    for &n in &AGENT_COUNTS {
        // One process per agent, each on its own worktree index, versus
        // one repository-scoped process serving all N worktrees.
        let per_agent: Vec<Vec<&PathBuf>> = worktrees[..n].iter().map(|w| vec![w]).collect();
        let shared: Vec<Vec<&PathBuf>> = vec![worktrees[..n].iter().collect()];
        for (topology, groups) in [
            ("process per agent", per_agent),
            ("shared repository process", shared),
        ] {
            let t = Instant::now();
            let children = groups
                .iter()
                .map(|group| {
                    Command::new(&exe)
                        .arg("--serve")
                        .args(group.iter().map(|w| w.as_os_str()))
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut lat = Vec::new();
            let mut rss = 0u64;
            for child in children {
                let out = child.wait_with_output()?;
                let text = String::from_utf8(out.stdout)?;
                let mut fields = text.split_whitespace();
                rss += fields
                    .next()
                    .ok_or("agent printed nothing")?
                    .parse::<u64>()?;
                for f in fields {
                    lat.push(Duration::from_micros(f.parse()?));
                }
            }
            report(n, topology, t.elapsed(), &mut lat, rss);
        }
    }
    Ok(())
}

fn report(n: usize, topology: &str, wall: Duration, lat: &mut [Duration], rss_kib: u64) {
    lat.sort();
    println!(
        "| {n} | {topology} | {} | {:.0} | {:.2} | {:.2} | {:.0} |",
        wall.as_millis(),
        lat.len() as f64 / wall.as_secs_f64(),
        percentile(lat, 0.50),
        percentile(lat, 0.95),
        rss_kib as f64 / 1024.0
    );
}
