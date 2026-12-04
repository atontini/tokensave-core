//! In-process engine benchmark, compiled unchanged against each
//! implementation (the manifest renames it to `engine`):
//! the original CLI library, tokensave-core, and the refactored CLI library.
//!
//! Usage: engine-bench-<impl> <dataset-dir> <work-dir> <out.json>
//! The dataset is copied into fresh directories under <work-dir>; it is never
//! modified.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::tokensave::TokenSave;
use engine::types::BuildContextOptions;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const SEARCH_QUERIES: &[&str] = &[
    "TokenSave", "Database", "sync", "resolve", "extract", "config", "search",
    "context", "graph", "migration", "branch", "worktree", "cancel", "token",
    "parser", "language", "edge", "node", "impact", "callers",
];
const CONTEXT_TASKS: &[&str] = &[
    "how does incremental sync detect changed files",
    "where are database migrations applied",
    "how are cross-file references resolved",
    "how does the MCP server dispatch tool calls",
    "how is the context for a task assembled and ranked",
];
const SEARCH_LIMIT: usize = 10;
const SEARCH_ITERATIONS: usize = 30;
const GRAPH_ITERATIONS: usize = 20;
const OPEN_ITERATIONS: usize = 10;
const INDEX_REPETITIONS: usize = 3;
const INCREMENTAL_FILES: usize = 10;
const CONCURRENT_TASKS: usize = 8;
const CONCURRENT_ROUNDS: usize = 10;
const GRAPH_DEPTH: usize = 2;

fn copy_tree(from: &Path, to: &Path) {
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()
        .expect("run cp");
    assert!(status.success(), "copy dataset");
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = ((p / 100.0) * (sorted.len() as f64 - 1.0)).round() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn summary(mut samples: Vec<Duration>) -> Value {
    let mut ms: Vec<f64> = samples.drain(..).map(|d| d.as_secs_f64() * 1000.0).collect();
    ms.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let mean = ms.iter().sum::<f64>() / ms.len() as f64;
    json!({
        "n": ms.len(), "mean_ms": mean, "p50_ms": percentile(&ms, 50.0),
        "p95_ms": percentile(&ms, 95.0), "p99_ms": percentile(&ms, 99.0),
        "min_ms": ms[0], "max_ms": ms[ms.len() - 1],
    })
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dataset = PathBuf::from(&args[1]);
    let work = PathBuf::from(&args[2]);
    let out = PathBuf::from(&args[3]);
    // `open-only`: <dataset> is an already indexed project; time OPEN_ONLY_RUNS opens.
    if args.get(4).map(String::as_str) == Some("open-only") {
        const OPEN_ONLY_RUNS: usize = 200;
        let mut opens = Vec::new();
        for _ in 0..OPEN_ONLY_RUNS {
            let start = Instant::now();
            let project = TokenSave::open(&dataset).await.expect("open");
            opens.push(start.elapsed());
            drop(project);
        }
        std::fs::write(&out, summary(opens).to_string()).expect("write");
        return;
    }
    std::fs::create_dir_all(&work).expect("work dir");
    let mut report = serde_json::Map::new();
    report.insert("implementation".into(), json!(env!("CARGO_PKG_NAME")));

    // Full indexing on fresh copies.
    let mut index_times = Vec::new();
    let mut project_root = PathBuf::new();
    for rep in 0..INDEX_REPETITIONS {
        let root = work.join(format!("full-{rep}"));
        let _ = std::fs::remove_dir_all(&root);
        copy_tree(&dataset, &root);
        let start = Instant::now();
        let project = TokenSave::init(&root).await.expect("init");
        project.index_all().await.expect("index_all");
        index_times.push(start.elapsed());
        drop(project);
        project_root = root;
    }
    report.insert("full_index".into(), summary(index_times));

    // Open latency: the first open after indexing, then repeated opens.
    let mut opens = Vec::new();
    for _ in 0..OPEN_ITERATIONS {
        let start = Instant::now();
        let project = TokenSave::open(&project_root).await.expect("open");
        opens.push(start.elapsed());
        drop(project);
    }
    report.insert("open_first_ms".into(), json!(opens[0].as_secs_f64() * 1000.0));
    report.insert("open_warm".into(), summary(opens[1..].to_vec()));

    let project = Arc::new(TokenSave::open(&project_root).await.expect("open"));
    let stats = project.get_stats().await.expect("stats");
    report.insert(
        "graph".into(),
        json!({"nodes": stats.node_count, "edges": stats.edge_count, "files": stats.file_count}),
    );

    // Search latency, results digest for parity.
    let mut search_samples = Vec::new();
    let mut search_digests = BTreeMap::new();
    let search_start = Instant::now();
    for query in SEARCH_QUERIES {
        for i in 0..SEARCH_ITERATIONS {
            let start = Instant::now();
            let results = project.search(query, SEARCH_LIMIT).await.expect("search");
            search_samples.push(start.elapsed());
            if i == 0 {
                let text: Vec<String> = results
                    .iter()
                    .map(|r| format!("{}|{}|{}|{:.6}", r.node.name, r.node.file_path, r.node.start_line, r.score))
                    .collect();
                search_digests.insert(query.to_string(), digest(&text.join("\n")));
            }
        }
    }
    let total = search_samples.len();
    let elapsed = search_start.elapsed();
    report.insert("search".into(), summary(search_samples));
    report.insert("search_throughput_qps".into(), json!(total as f64 / elapsed.as_secs_f64()));
    report.insert("search_digests".into(), json!(search_digests));

    // Concurrent searches on one shared handle.
    let start = Instant::now();
    let mut handles = Vec::new();
    for _ in 0..CONCURRENT_TASKS {
        let project = Arc::clone(&project);
        handles.push(tokio::spawn(async move {
            let mut latencies = Vec::new();
            for _ in 0..CONCURRENT_ROUNDS {
                for query in SEARCH_QUERIES {
                    let s = Instant::now();
                    project.search(query, SEARCH_LIMIT).await.expect("search");
                    latencies.push(s.elapsed());
                }
            }
            latencies
        }));
    }
    let mut concurrent = Vec::new();
    for handle in handles {
        concurrent.extend(handle.await.expect("task"));
    }
    let wall = start.elapsed();
    let n = concurrent.len();
    report.insert("concurrent_search".into(), summary(concurrent));
    report.insert("concurrent_throughput_qps".into(), json!(n as f64 / wall.as_secs_f64()));

    // Graph traversal and point lookups on top search hits.
    let seeds: Vec<String> = {
        let mut ids = Vec::new();
        for query in ["TokenSave", "Database", "sync", "resolve", "search"] {
            if let Some(hit) = project.search(query, 1).await.expect("search").into_iter().next() {
                ids.push(hit.node.id);
            }
        }
        ids
    };
    let (mut callers, mut callees, mut impact, mut lookups) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut graph_digest = String::new();
    for id in &seeds {
        for i in 0..GRAPH_ITERATIONS {
            let s = Instant::now();
            let c = project.get_callers(id, GRAPH_DEPTH).await.expect("callers");
            callers.push(s.elapsed());
            let s = Instant::now();
            let e = project.get_callees(id, GRAPH_DEPTH).await.expect("callees");
            callees.push(s.elapsed());
            let s = Instant::now();
            let r = project.get_impact_radius(id, GRAPH_DEPTH).await.expect("impact");
            impact.push(s.elapsed());
            let s = Instant::now();
            project.get_node(id).await.expect("node");
            lookups.push(s.elapsed());
            if i == 0 {
                graph_digest.push_str(&format!("{id}:{}:{}:{}\n", c.len(), e.len(), r.nodes.len()));
            }
        }
    }
    report.insert("callers".into(), summary(callers));
    report.insert("callees".into(), summary(callees));
    report.insert("impact".into(), summary(impact));
    report.insert("db_node_lookup".into(), summary(lookups));
    report.insert("graph_digest".into(), json!(digest(&graph_digest)));

    // Context assembly: latency, size and parity.
    let options = BuildContextOptions::default();
    let mut context_samples = Vec::new();
    let mut context_sizes = BTreeMap::new();
    let mut context_digests = BTreeMap::new();
    for task in CONTEXT_TASKS {
        for i in 0..5 {
            let s = Instant::now();
            let context = project.build_context(task, &options).await.expect("context");
            context_samples.push(s.elapsed());
            if i == 0 {
                let text = engine::context::format_context_as_markdown(&context);
                context_sizes.insert(task.to_string(), json!({"bytes": text.len(), "approx_tokens": text.len() / 4}));
                context_digests.insert(task.to_string(), digest(&text));
            }
        }
    }
    report.insert("context".into(), summary(context_samples));
    report.insert("context_sizes".into(), json!(context_sizes));
    report.insert("context_digests".into(), json!(context_digests));
    drop(project);

    // Incremental sync: modify files, sync, then restore and sync again.
    let project = TokenSave::open(&project_root).await.expect("open");
    let mut rust_files: Vec<PathBuf> = std::fs::read_dir(project_root.join("src"))
        .expect("src")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();
    rust_files.sort();
    rust_files.truncate(INCREMENTAL_FILES);
    let originals: Vec<String> = rust_files.iter().map(|p| std::fs::read_to_string(p).expect("read")).collect();
    let mut incremental = Vec::new();
    for round in 0..3 {
        for (path, original) in rust_files.iter().zip(&originals) {
            std::fs::write(path, format!("{original}\npub fn bench_added_{round}() {{}}\n")).expect("write");
        }
        let s = Instant::now();
        let result = project.sync().await.expect("sync");
        incremental.push(s.elapsed());
        assert_eq!(result.files_modified, rust_files.len(), "sync saw every change");
    }
    for (path, original) in rust_files.iter().zip(&originals) {
        std::fs::write(path, original).expect("restore");
    }
    let s = Instant::now();
    project.sync().await.expect("sync");
    let restore = s.elapsed();
    let s = Instant::now();
    project.sync().await.expect("noop sync");
    let noop = s.elapsed();
    report.insert("incremental_sync_10_files".into(), summary(incremental));
    report.insert("restore_sync_ms".into(), json!(restore.as_secs_f64() * 1000.0));
    report.insert("noop_sync_ms".into(), json!(noop.as_secs_f64() * 1000.0));

    std::fs::write(&out, serde_json::to_string_pretty(&Value::Object(report)).expect("json")).expect("write report");
}
