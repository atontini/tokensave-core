# Benchmarks: original CLI, standalone core, refactored CLI

Measured 2026-12-04 on one machine, under equivalent conditions for all
implementations: same dataset, queries, configuration and release profile.

## What was compared

| Label | Implementation | Commit |
|---|---|---|
| Original | `tokensave` CLI before the extraction (binary and library) | CLI `b498556c` |
| Core | `tokensave-core`, standalone library | core `ef7e29b` (engine code as of `801a487`) |
| Refactored | `tokensave` CLI consuming the core (binary and library) | CLI `3b044ceb` (code as of `ff0b45fd`) |

- **Machine:** Linux 7.0.0 x86_64, 8 CPUs, 30 GiB RAM, NVMe; rustc 1.100.1.
- **Builds:** release profile of the product (`lto = true`,
  `codegen-units = 1`) for every binary, same `Cargo.lock` versions.
- **Dataset:** the tokensave source tree at `b498556c` as its own git
  repository (1 177 indexed files, 674 `.rs`; 35 207 nodes, 58 543 edges).
- **Isolation:** every run used its own `HOME`, user-config and state
  directory; no user index was touched.
- **Harnesses** (in `benchmarks/`):
  - `engine-bench`: one source compiled against each library (the manifest
    renames it to `engine`), so all three run byte-identical benchmark code
    in-process. Full index ×3 on fresh copies, 10 opens, 20 queries ×30
    searches, 8 concurrent tasks × 10 rounds × 20 queries on one shared
    handle, callers/callees/impact/node lookup ×20 on 5 seeds, 5 context tasks
    ×5, incremental sync of 10 modified files ×3. Two full runs in opposite
    orders; tables show the mean of both.
  - `cli_bench.py`: the two release binaries as separate processes,
    alternating per iteration (`--version` ×30, `init` ×3, `status` ×20,
    `tool search` 20 queries ×5, `tool context` 5 tasks, `sync` ×3), with peak
    RSS and CPU time from `/usr/bin/time`.

## Correctness and parity

- Graph: identical node, edge and file counts in all runs.
- Search, graph traversal and context results: identical SHA-256 digests
  across all six in-process runs (3 implementations × 2 runs).
- Binaries: `tool search` and `tool context` output is **byte-identical**
  between the original and refactored binaries for every query and task.

## In-process engine (original library vs core vs refactored library)

| Metric | Original lib | Core | Refactored lib | Core vs original | Refactored vs original |
|---|---:|---:|---:|---:|---:|
| Full index, mean (ms) | 11499.051 | 11579.855 | 11577.911 | +0.7% | +0.7% |
| Full index, min (ms) | 11417.071 | 11492.301 | 11469.705 | +0.7% | +0.5% |
| Incremental sync, 10 files (ms) | 19676.206 | 19512.583 | 19458.933 | -0.8% | -1.1% |
| No-op sync (ms) | 494.810 | 492.568 | 494.083 | -0.5% | -0.1% |
| Open, first after index (ms) | 7.474 | 7.466 | 7.680 | -0.1% | +2.8% |
| Search p50 (ms) | 1.260 | 1.280 | 1.244 | +1.6% | -1.3% |
| Search p95 (ms) | 6.562 | 5.907 | 6.528 | -10.0% | -0.5% |
| Search p99 (ms) | 9.313 | 8.628 | 8.461 | -7.4% | -9.1% |
| Search throughput, sequential (qps) | 490.312 | 491.554 | 495.292 | +0.3% | +1.0% |
| 8-task concurrent search p50 (ms) | 20.221 | 19.889 | 18.737 | -1.6% | -7.3% |
| 8-task concurrent search p99 (ms) | 64.799 | 62.281 | 63.565 | -3.9% | -1.9% |
| 8-task concurrent throughput (qps) | 350.396 | 352.665 | 365.531 | +0.6% | +4.3% |
| Callers depth 2, p50 (ms) | 0.361 | 0.359 | 0.355 | -0.4% | -1.7% |
| Callees depth 2, p50 (ms) | 0.148 | 0.152 | 0.147 | +2.9% | -0.8% |
| Impact radius depth 2, p50 (ms) | 3.179 | 3.160 | 3.123 | -0.6% | -1.8% |
| DB node lookup p50 (ms) | 0.037 | 0.037 | 0.036 | -0.2% | -1.7% |
| DB node lookup p99 (ms) | 0.058 | 0.064 | 0.061 | +10.0% | +4.8% |
| Context assembly p50 (ms) | 10.279 | 10.060 | 9.842 | -2.1% | -4.2% |
| Context assembly p95 (ms) | 19.777 | 20.079 | 19.588 | +1.5% | -1.0% |

### Open latency investigation

In both full runs, warm `open` measured through the refactored library was
12–22 % slower (0.7–1.3 ms) than the original. Each figure came from 9 samples
taken right after that implementation's own indexing, in its own working
directory. A dedicated measurement (1 000 opens per implementation in 5
alternated rounds on one shared, pre-built index) shows no difference:

| Open (1000 opens, 5 alternated rounds) | Original lib | Core | Refactored lib |
|---|---:|---:|---:|
| p50, median of rounds (ms) | 5.323 | 5.286 | 5.278 |
| p95, median of rounds (ms) | 6.002 | 5.960 | 5.912 |
| mean, median of rounds (ms) | 5.412 | 5.378 | 5.368 |

The earlier gap was a measurement artefact, not a regression.

## Binaries (process level)

| Metric | Original binary | Refactored binary | Change |
|---|---:|---:|---:|
| `--version`, first run (ms) | 3.86 | 3.68 | -4.6% |
| `--version` p50 (ms) | 3.61 | 3.65 | +1.0% |
| `--version` p95 (ms) | 3.95 | 4.24 | +7.3% |
| `--version` p99 (ms) | 3.96 | 4.45 | +12.3% |
| `init` full index, mean (ms) | 11739.97 | 11658.98 | -0.7% |
| `init` full index, min (ms) | 11619.84 | 11537.24 | -0.7% |
| `init` peak RSS (MiB) | 393.86 | 384.12 | -2.5% |
| `init` CPU user+sys (s) | 14.64 | 14.59 | -0.4% |
| `sync`, 10 modified files (ms) | 19535.85 | 19548.18 | +0.1% |
| `status` p50 (ms) | 23.68 | 22.83 | -3.6% |
| `status` p95 (ms) | 27.03 | 24.40 | -9.7% |
| `status` p99 (ms) | 27.45 | 25.21 | -8.1% |
| `tool search` p50 (ms) | 16.67 | 17.02 | +2.1% |
| `tool search` p95 (ms) | 25.11 | 24.95 | -0.6% |
| `tool search` p99 (ms) | 31.99 | 27.06 | -15.4% |
| `tool search` peak RSS (MiB) | 34.38 | 34.38 | +0.0% |
| `tool search` output, 20 queries (bytes) | 21719.00 | 21719.00 | +0.0% |
| `tool context` p50 (ms) | 36.47 | 27.06 | -25.8% |
| `tool context` p95 (ms) | 40.05 | 43.44 | +8.5% |

Context retrieved through `tool context` (shipped defaults):

| Context task | Bytes | ≈ tokens (bytes/4) | Identical |
|---|---:|---:|---|
| how does incremental sync detect changed files | 1741 | 435 | yes |
| where are database migrations applied | 1576 | 394 | yes |
| how are cross-file references resolved | 1259 | 314 | yes |
| how does the MCP server dispatch tool calls | 967 | 241 | yes |
| how is the context for a task assembled and ranked | 1433 | 358 | yes |

In-process context (Markdown, default options):
| Context task | Bytes | ≈ tokens |
|---|---:|---:|
| how are cross-file references resolved | 3353 | 838 |
| how does incremental sync detect changed files | 1512 | 378 |
| how does the MCP server dispatch tool calls | 2340 | 585 |
| how is the context for a task assembled and ranked | 3836 | 959 |
| where are database migrations applied | 6349 | 1587 |


Token counts are estimates (bytes / 4); no tokenizer was available offline.
Retrieved context is identical between implementations, so token consumption
for equivalent queries is unchanged.

## Assessment

- No significant regression. Every in-process and process-level difference is
  within run-to-run noise. Full indexing differs by under 1 % in opposite
  directions in-process (+0.7 %) and in the binary (−0.7 %), and the two
  core-based builds (which run identical engine code) match each other.
- Memory: `init` peak RSS −2.5 %, `tool search` peak RSS unchanged.
  CPU time for `init` −0.4 %.
- Binary size: 178.84 MB vs 178.68 MB (+0.09 %).
- Release build time (cold, `--locked`): original 9 m 12 s; refactored CLI
  8 m 08 s including the core. Different cache states, so indicative only.
- Large relative swings in small-sample tails (`--version` p99 +12 %,
  `tool context` p50 −26 %) come from n = 30 and n = 5 samples of
  3–40 ms process runs and move in both directions.

## Not measured, and why

- **Embedding initialization, semantic search:** TokenSave has no embedding
  model. The `vectors` table is a reserved, never-populated schema slot and
  search is lexical (FTS plus ranking).
- **True cold start:** dropping the page cache needs root; "first run" is the
  first invocation of a freshly copied binary.
- **Other platforms:** Linux only; no macOS or Windows machine was available.

## Pre-existing observation (not caused by the migration)

Syncing 10 modified files takes about 19.5 s, longer than a full index of the
whole project (about 11.5 s), in all three implementations and in both
binaries. It looks worth investigating separately (probably project-wide
re-resolution after an incremental change), but it is unrelated to the
extraction and was left alone.

## Reproducing

```sh
# Build each harness against one implementation (see make-manifest.sh).
benchmarks/engine-bench/make-manifest.sh core . /tmp/h-core
cargo build --release --manifest-path /tmp/h-core/Cargo.toml
/tmp/h-core/target/release/engine-bench-core <dataset> <work-dir> result.json
# Open-only mode on an already indexed project:
/tmp/h-core/target/release/engine-bench-core <indexed-project> <work-dir> open.json open-only
# Binaries:
python3 benchmarks/cli_bench.py <dataset> <work-dir> out.json original=/path/to/old/tokensave refactored=/path/to/new/tokensave
```

Raw results are in `benchmarks/results/`.
