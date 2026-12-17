# planbench

Query-plan benchmark for set-based invalidation of resolver-written edges
(tokensave-core #78, PR #89).

```sh
cargo run --release              # full run
cargo run --release -- --quick   # smoke run: scale 0.25, cap 500 ms
cargo run --release -- --cap-ms 5000 --threads 1 --scale 2
```

The report is Markdown on stdout. Exit code 2 means a completed variant left
different edge IDs from the completed per-reference run. A cell is
`inconclusive` if the reference timed out or no other variant completed.

## What it measures

- **SQLite build:** `libsql-ffi = "=0.10.0"`, the version in tokensave-core's
  `Cargo.lock`. It compiles SQLite 3.47.0 with the product's flags,
  including `SQLITE_ENABLE_STAT4`, which changes plans after `ANALYZE`.
- **Shapes:**
  - broad graph with 30% of nodes sharing 20 popular names;
  - broad graph where each name is shared by 2 nodes (the PR's own
    benchmark);
  - one caller with 5,000 edges on distinct lines, unique target names;
  - the same caller with 10 popular target names.
- **Cells:** each shape runs with and without `ANALYZE`, on fresh indexes and
  with `edges(source, kind, line)` replacing the two-column source index.
  The plans for the earlier PR, the merged statement, and the site-first
  follow-up are also printed for migrated databases and for databases
  missing `idx_edges_unique`.
- **Variants:**
  - the PR's statement as of `473b4e3`;
  - the same statement with `CROSS JOIN`, caller first;
  - the same statement with `CROSS JOIN`, name first;
  - the name-first statement that merged in `b63e87b`, including its indexed
    `COALESCE(line, -1)` predicate;
  - the site-first follow-up, which probes the entire site and checks the
    target through its primary key;
  - the old per-reference `DELETE`;
  - a staged-keys CTE.
- **Check:** compare the exact sorted surviving IDs against the completed old
  per-reference run. The report counts deletions from that reference.

## How it runs

Fixtures are generated in SQLite in memory. Each test case gets a copy via
the backup API. Shapes run in parallel, and a progress handler caps slow
queries. Fast runs report the median of three trials.

Historical reference times before adding the merged and site-first variants (full run / `--quick`):

| Machine | Full | `--quick` |
|---|---|---|
| Apple Silicon Mac, native macOS, 4 threads | 28.1 s | 6.8 s |
| Apple Silicon Mac, arm64 Linux VM, Rust 1.91.1, 4 threads | 27.9 s | 6.7 s |
| x86_64 cloud VM, 2 threads | 59.5 s | 15 s |

Requires Rust 1.91 or later and a C compiler. `last-run.md` holds the latest
full report.

## Limits

- Only SQLite is measured, without the libsql async layer. The per-reference
  variant runs in one transaction, so it understates the real per-statement
  autocommit cost.
- With `--threads > 1`, shapes share the CPU. Ratios within a cell stay
  comparable. Use `--threads 1` for absolute timings.
