//! Quick start from `docs/API.md`, kept compiling as an example.
//!
//! Run: `cargo run --example quickstart -- /path/to/repo`
use std::path::Path;

use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::BuildContextOptions;

#[tokio::main]
async fn main() -> tokensave_core::errors::Result<()> {
    let root_arg = std::env::args().nth(1).unwrap_or_else(|| ".".to_owned());
    let root = Path::new(&root_arg);

    // Once per process, only if the host ships in lockstep with the CLI.
    tokensave_core::host::set_version(tokensave_core::host::CORE_VERSION);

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
    println!(
        "{} files changed",
        sync.files_added + sync.files_modified + sync.files_removed
    );

    // Lexical symbol search (FTS + ranking).
    for hit in project.search("Database", 10).await? {
        println!(
            "{} {}:{}",
            hit.node.name, hit.node.file_path, hit.node.start_line
        );
    }

    // Graph traversal from a node ID.
    if let Some(hit) = project.search("open", 1).await?.into_iter().next() {
        let callers = project.get_callers(&hit.node.id, 2).await?;
        let impact = project.get_impact_radius(&hit.node.id, 2).await?;
        println!("{} callers, {} impacted", callers.len(), impact.nodes.len());
    }

    // AI-ready context for a task, rendered as Markdown.
    let context = project
        .build_context(
            "how are migrations applied",
            &BuildContextOptions::default(),
        )
        .await?;
    println!(
        "{}",
        tokensave_core::context::format_context_as_markdown(&context)
    );
    Ok(())
}
