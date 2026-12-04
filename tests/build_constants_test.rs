//! Checks the build-script constants in `build/constants.rs` against the
//! vendored grammar sources they name (moved from the CLI with the grammars).

use std::path::Path;

#[allow(
    dead_code,
    reason = "the module is shared with build.rs, which uses every item"
)]
#[path = "../build/constants.rs"]
mod constants;

fn package_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn vendored_grammar_sources_exist() {
    for grammar in constants::VENDORED_GRAMMARS {
        assert!(
            grammar.feature_env.starts_with("CARGO_FEATURE_LANG_"),
            "{} is not a language feature variable",
            grammar.feature_env
        );
        let source_dir = package_root()
            .join(constants::VENDOR_DIR)
            .join(grammar.directory)
            .join(constants::GRAMMAR_SOURCE_DIR);
        for source in grammar.sources {
            let path = source_dir.join(source);
            assert!(path.is_file(), "missing grammar source {}", path.display());
        }
    }
}
