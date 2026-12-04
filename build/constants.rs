//! Named values used by `build.rs`.
//!
//! Cargo compiles the build script separately from the crate, so it cannot
//! import crate modules; `build.rs` includes this file with `#[path]`.

/// Cargo-provided environment variables that the build script reads.
pub mod cargo_env {
    /// Package root, against which vendored grammar paths are resolved.
    pub const MANIFEST_DIR: &str = "CARGO_MANIFEST_DIR";
}

/// Directory, relative to the package root, that holds vendored grammars.
pub const VENDOR_DIR: &str = "vendor";
/// Directory inside each vendored grammar that holds its C sources.
pub const GRAMMAR_SOURCE_DIR: &str = "src";

/// A tree-sitter grammar compiled from vendored C sources.
pub struct VendoredGrammar {
    /// Cargo feature variable set when the grammar's feature is enabled.
    pub feature_env: &'static str,
    /// Directory name under [`VENDOR_DIR`].
    pub directory: &'static str,
    /// Name of the static library that `cc` produces.
    pub library: &'static str,
    /// C sources inside [`GRAMMAR_SOURCE_DIR`].
    pub sources: &'static [&'static str],
}

/// Grammars compiled only when their language feature is enabled.
pub const VENDORED_GRAMMARS: &[VendoredGrammar] = &[
    // Vendored sources avoid tree-sitter-wgsl 0.0.6, which was built against
    // the incompatible tree-sitter 0.20 API.
    VendoredGrammar {
        feature_env: "CARGO_FEATURE_LANG_WGSL",
        directory: "tree-sitter-wgsl",
        library: "tree_sitter_wgsl",
        sources: &["parser.c", "scanner.c"],
    },
    // tree-sitter-actionscript (jcs090218): parser only, no external scanner.
    VendoredGrammar {
        feature_env: "CARGO_FEATURE_LANG_ACTIONSCRIPT",
        directory: "tree-sitter-actionscript",
        library: "tree_sitter_actionscript",
        sources: &["parser.c"],
    },
    // tree-sitter-gdscript (PrestonKnopp): parser plus external scanner.
    VendoredGrammar {
        feature_env: "CARGO_FEATURE_LANG_GDSCRIPT",
        directory: "tree-sitter-gdscript",
        library: "tree_sitter_gdscript",
        sources: &["parser.c", "scanner.c"],
    },
];
