//! Compiles the vendored tree-sitter grammars whose language feature is on.
//!
//! Moved from the `tokensave` CLI build script: only the crate that owns the
//! extractors may compile these grammars, or the final link would see each
//! `tree_sitter_*` symbol twice.
use std::path::PathBuf;

#[path = "build/constants.rs"]
mod constants;

fn compile_vendored_grammars() {
    let manifest_dir: PathBuf = std::env::var_os(constants::cargo_env::MANIFEST_DIR)
        .unwrap_or_else(|| ".".into())
        .into();
    for grammar in constants::VENDORED_GRAMMARS {
        if std::env::var_os(grammar.feature_env).is_none() {
            continue;
        }
        let source_dir = manifest_dir
            .join(constants::VENDOR_DIR)
            .join(grammar.directory)
            .join(constants::GRAMMAR_SOURCE_DIR);
        let mut build = cc::Build::new();
        build.include(&source_dir).warnings(false);
        for source in grammar.sources {
            let path = source_dir.join(source);
            println!("cargo::rerun-if-changed={}", path.display());
            build.file(path);
        }
        build.compile(grammar.library);
    }
}

fn main() {
    compile_vendored_grammars();
}
