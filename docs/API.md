# TokenSave Core public API

Status: **unstable** (0.x). The surface below mirrors the modules extracted
from the `tokensave` CLI 7.18.1 and is what the CLI uses today. Generated reference
documentation: `cargo doc --no-deps --open`.

## Quick start

```rust,no_run
use std::path::Path;

use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::BuildContextOptions;

#[tokio::main]
async fn main() -> tokensave_core::errors::Result<()> {
    let root = Path::new("/path/to/repo");

    // No `host::set_version` call: only the `tokensave` CLI registers its
    // version. Other hosts stamp `host::DEFAULT_HOST_VERSION`.

    // Create `.tokensave/` and build the full index, or open an existing one.
    let project = match TokenSave::open(root).await {
        Ok(project) => project,
        Err(_) => {
            let project = TokenSave::init(root).await?;
            project.index_all().await?;
            project
        }
    };

    // Keep the index fresh: hashes files and re-extracts only what changed.
    let sync = project.sync().await?;
    println!("{} files changed", sync.files_added + sync.files_modified + sync.files_removed);

    // Lexical symbol search (FTS + ranking).
    for hit in project.search("Database", 10).await? {
        println!("{} {}:{}", hit.node.name, hit.node.file_path, hit.node.start_line);
    }

    // Graph traversal from a node ID.
    if let Some(hit) = project.search("open", 1).await?.into_iter().next() {
        let callers = project.get_callers(&hit.node.id, 2).await?;
        let impact = project.get_impact_radius(&hit.node.id, 2).await?;
        println!("{} callers, {} impacted", callers.len(), impact.nodes.len());
    }

    // AI-ready context for a task, rendered as Markdown.
    let context = project
        .build_context("how are migrations applied", &BuildContextOptions::default())
        .await?;
    println!("{}", tokensave_core::context::format_context_as_markdown(&context));
    Ok(())
}
```

## Supported entry points

| Item | Purpose |
|---|---|
| `tokensave::TokenSave::{init, init_with_cpu_usage, open, open_read_only}` | Create or open the engine for one project (runs the DB compatibility preflight and migrations). |
| `TokenSave::{index_all, index_all_with_progress, sync}` | Full and incremental indexing. Writers serialize on a cross-process sync lock. |
| `TokenSave::{search, get_node, get_callers, get_callees, get_impact_radius, get_stats, build_context, build_module_import_graph}` | Queries. All take `&self`; share one handle across concurrent requests. |
| `tokensave::{try_acquire_sync_lock, acquire_branch_operation_lock, sync_in_progress}` | Coordination with other processes. |
| `tokensave::{BranchRuntime, BranchLease}`, `branch`, `branch_meta`, `worktree` | Multi-branch indexes and git worktree detection. |
| `context::{ContextBuilder, format_context_as_markdown, format_context_as_json}` | Context assembly and rendering. |
| `graph::{GraphTraverser, ...}` | Lower-level graph algorithms. |
| `db::Database`, `db::compatibility::preflight` | Storage; every new open path must run the preflight first. |
| `config::{load_config, save_config, get_tokensave_dir, TokenSaveConfig}` | Project configuration and state layout. |
| `user_config::UserConfig` | Machine settings (`~/.tokensave`); `#[non_exhaustive]`, build with `load()`/`default()`. |
| `host::{set_version, version, is_beta, home_dir, bump_kind, is_newer_version}` | Host identity and version policy. |
| `profile::{Profiler, set_flush_hook, ...}` | Opt-in profiling; the engine never touches the network. |
| `cancel` | Process-wide cancellation flag polled by long operations. |
| `errors::{TokenSaveError, Result}` | Error type for every fallible call. |

Everything else is public because the CLI's MCP layer uses it, not because it
is a stable contract: `extraction::*` internals, `resolution::*`,
`db::queries`, `redundancy::tokenize`, `cpu::CpuUsage::run`, and the
`#[doc(hidden)]` `debug_log`.

## Host contract

1. Call `host::set_version` once, before any other call, **only** when the
   host is the `tokensave` CLI (or ships in lockstep with it), passing the
   CLI version. Otherwise leave it: `host::DEFAULT_HOST_VERSION` is stamped
   into index state, and the CLI's reindex policy (`bump_kind`) is defined
   against CLI versions. Never pass `host::CORE_VERSION`: the core is
   versioned independently.
2. Hold one `TokenSave` per project for the life of the process.
3. Extraction runs in-process unless the executable is named `tokensave` and
   implements the hidden `extract-worker` subcommand (the CLI does).
   `TOKENSAVE_DISABLE_SUBPROCESS=1` forces in-process.
4. Environment variables owned by the engine start with `TOKENSAVE_`
   (enforced by `tests/env_var_namespace_test.rs`).

## Features

`default = ["full"]`; `lite`, `medium`, `full` and `lang-*` select languages.
`clap` adds `clap::ValueEnum` derives for command-line front ends.
