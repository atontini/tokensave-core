# TokenSave Core

**The shared Rust engine for intelligent codebase indexing and context retrieval.**

TokenSave Core is the foundational library behind the [TokenSave](https://github.com/aovestdipaperino/tokensave) ecosystem, designed to provide efficient, repository-aware context retrieval for AI-powered development tools.

Its goal is to reduce unnecessary token consumption, improve context relevance and enable seamless integration with AI agents, local LLM platforms and developer tools.

## Project Status

> **Under development.** TokenSave Core is planned as an extraction of the reusable components of TokenSave into a standalone Rust library. Its public API is not yet stable.

## Goals

- Provide a reusable, high-performance Rust library.
- Reduce LLM token consumption through intelligent context retrieval.
- Support local-first and privacy-conscious workflows.
- Remain independent of specific AI agents and inference providers.
- Provide consistent interfaces across the TokenSave ecosystem.
- Minimize unnecessary dependencies and runtime overhead.
- Enable third-party integrations.

## Planned Features

- Codebase indexing
- Incremental indexing
- Semantic and lexical search
- Symbol-aware context retrieval
- Code relationship analysis
- Dependency and call graph analysis
- Context ranking and optimization
- Token estimation and budgeting
- Repository and workspace management
- Git worktree awareness
- Configurable storage backends
- Extensible search and embedding providers

## Architecture

```text
              AI Agents and Local LLM Platforms
                           |
              +------------+------------+
              |                         |
         TokenSave CLI          TokenSave Plugins
              |                         |
              +------------+------------+
                           |
                   TokenSave Core
                           |
          +----------------+----------------+
          |                |                |
       Indexing          Search         Context
          |                |                |
          +----------------+----------------+
                           |
                  Storage and Providers
```

TokenSave Core is intended to contain reusable engine functionality, while platform-specific behavior remains in the CLI, plugins and integration layers.

## Design Principles

| Principle | Description |
|---|---|
| Performance | Efficient CPU, memory and storage utilization |
| Modularity | Clearly defined component boundaries |
| Portability | Cross-platform compatibility |
| Privacy | Local-first processing and explicit data access |
| Reliability | Predictable behavior and comprehensive testing |
| Extensibility | Support for additional providers and integrations |
| Compatibility | Stable, versioned public interfaces once mature |
| Independence | No mandatory dependency on a specific AI platform |

## Supported Platforms

Target platforms:

- Linux
- macOS
- Windows

Additional platforms may be considered based on community demand and technical feasibility.

## Installation

Distribution through crates.io is planned once the library reaches an initial usable release.

## TokenSave Ecosystem

| Project | Description |
|---|---|
| [TokenSave](https://github.com/aovestdipaperino/tokensave) | CLI and AI-agent integrations |
| [TokenSave Core](https://github.com/tokensave-dev/tokensave-core) | Shared Rust indexing and retrieval engine |
| [TokenSave Plugins](https://github.com/tokensave-dev/tokensave-plugins) | Plugin development, distribution and integration registry |

## Roadmap

- [ ] Identify reusable components in TokenSave.
- [ ] Define public API boundaries.
- [ ] Extract the indexing engine.
- [ ] Extract search and context retrieval functionality.
- [ ] Introduce configurable storage interfaces.
- [ ] Establish integration and regression tests.
- [ ] Integrate TokenSave CLI with TokenSave Core.
- [ ] Enable consumption by TokenSave plugins.
- [ ] Publish API documentation.
- [ ] Establish a performance benchmark suite.
- [ ] Publish the initial release on crates.io.
- [ ] Stabilize the public API.

## Contributing

Contributions, suggestions and architectural discussions are welcome.

Before introducing substantial changes, please open an issue to discuss the proposed implementation.

Contributions should prioritize:

- Correctness and reliability
- Performance
- API consistency
- Cross-platform compatibility
- Comprehensive testing
- Clear documentation
- Backward compatibility where applicable

## Community

- [TokenSave Organization](https://github.com/tokensave-dev)
- [TokenSave Repository](https://github.com/aovestdipaperino/tokensave)
- [Issues and Feature Requests](https://github.com/tokensave-dev/tokensave-core/issues)

## License

The licensing terms will be defined consistently with the TokenSave ecosystem before the initial public release.
