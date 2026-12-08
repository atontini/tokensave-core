# ADR 0001: Repository-scoped engine, worktree isolation and multi-agent concurrency

- **Status:** accepted
- **Date:** 2026-12-08
- **Issue:** #39. Constrains #34, #35, #36, #37 and #38.

## Context

Several agents increasingly work on one repository at the same time, each in
its own linked Git worktree. Today:

- Each checkout that runs `init` gets its own `.tokensave/` state, with one
  database per tracked branch (`branch-meta.json`, `branches/*.db`).
  `branch::track_branch_copy` seeds a new branch database by copying the
  nearest tracked ancestor's database and then syncing.
- `config::discover_project` treats a linked worktree's `.git` file as no
  boundary. A worktree nested inside its main checkout therefore *borrows*
  the main checkout's index. Only a notice reports this, and the
  `strict_tree` refusal is opt-in.
- Every host (CLI command, MCP server, native plugin) embeds the engine
  in-process. Processes coordinate through files:
  - `sync.lock` holds the PID of the single writer and is reclaimed when that
    process has died.
  - The hook slot lock stops hook syncs from piling up.
  - The per-database `dirty` sentinel detects interrupted writes.
  - SQLite WAL lets readers run concurrently with the writer.

The issue proposes a repository-scoped shared engine with immutable,
commit-keyed base indexes and isolated worktree overlays. This ADR measures
the alternatives available today and fixes the decisions that the
correctness work (#34, #35, #38) needs. It also sets the conditions under
which the overlay work (#36) and cross-process scheduling (#37) may proceed.

## Decision

1. **Identity.**
   - **Repository identity** is the canonical path of the Git common
     directory (`git rev-parse --git-common-dir`, resolved against the
     worktree and canonicalized).
   - **Checkout identity** is the canonical toplevel of the working tree
     (`git rev-parse --show-toplevel`). It is never the branch name.
   - Separate clones have different common directories and remain different
     repositories. They are never shared.
   - Canonicalization resolves symlinks. On Windows it also removes the
     `\\?\` verbatim prefix and compares case-insensitively, so that
     `C:\Repo`, `c:\repo` and `\\?\C:\Repo` name the same checkout. Core
     owns this logic. The CLI, tokensave-mcp and the native plugins call it
     and do not reimplement it.
2. **Storage topology now: one independent index per checkout.**
   - Every checkout, main or linked, has its own state directory, its own
     databases and its own `sync.lock`.
   - A new linked worktree *may* be seeded by copying a compatible index of
     the same repository, then syncing its delta. This is the existing
     branch-copy reuse path applied across checkouts.
   - The seed is a starting point only. After the copy, the two indexes share
     nothing.
3. **No implicit cross-checkout serving.**
   - A query is answered from the index of the caller's checkout identity, or
     it is refused with initialization guidance.
   - Serving another checkout's index (the legacy "borrowed" layout) needs an
     explicit opt-in, and every such answer carries the provenance of the
     index it came from (#35).
4. **Process topology: embedded and per host; no daemon.**
   - The engine stays a library. Each agent's host process opens the
     indexes it needs.
   - A host *may* serve several checkouts of one repository from a single
     process. That is a host choice, not a requirement of the core.
   - Core adds no IPC protocol, central service or machine-wide database.
5. **Concurrency policy.**
   - Reads are concurrent and snapshot-consistent: SQLite WAL gives every
     read transaction a stable snapshot.
   - Writes are serialized per database by the existing PID-checked
     `sync.lock`, with a bounded wait.
   - No lock spans more than one checkout. Independent checkouts never
     serialize against each other.
   - Machine-wide budgets (#37) are deferred until measurements under real
     agent load show contention that per-checkout serialization does not
     bound.
6. **Overlays (#36) are deferred, not rejected.** They become worth their
   complexity only when disk space, not time or memory, is the binding
   constraint. The design constraints below are binding if they are built.

## Measurements

The harness is
[`examples/worktree_topologies.rs`](../../examples/worktree_topologies.rs). It
clones a repository into a scratch directory, adds N linked worktrees that
each change 5 files, and measures:

- independent full indexing versus copying the base index and syncing the
  delta;
- N agent processes, each with its own worktree index, versus one process
  serving all N worktrees.

Each agent runs 300 queries (search, plus a depth-2 callers query on every
third query).

**Setup:**

- Linux 7.0.0 x86_64, 8 CPUs, 30 GiB RAM, NVMe, rustc 1.100.1.
- Release profile, `lite` features.
- Dataset: tokensave-core at `96a5295` (244 files, 10 772 nodes,
  18 374 edges).
- Two complete runs. The first run is shown; where the runs differ, the
  range covers both.

### Storage: N worktrees indexed concurrently

| N | Strategy | Wall time (ms) | Disk, worktrees (MiB) | Disk incl. base (MiB) |
|---:|---|---:|---:|---:|
| 1 | independent | 2 972–3 620 | 55 | 55 |
| 1 | copy + sync | 1 635–1 785 | 56 | 126 |
| 2 | independent | 3 842–5 088 | 110 | 110 |
| 2 | copy + sync | 2 396–3 204 | 112 | 182 |
| 4 | independent | 6 889–8 686 | 219 | 219 |
| 4 | copy + sync | 4 690–5 051 | 224 | 294 |
| 8 | independent | 12 638–12 646 | 438 | 438 |
| 8 | copy + sync | 10 440–11 489 | 449 | 519 |

The harness also checks isolation. A copied and synced index finds its own
worktree's new symbols and none of its siblings'.

### Process topology: N agents, 300 queries each

| N | Topology | Throughput (q/s) | p50 (ms) | p95 (ms) | Peak RSS, total (MiB) |
|---:|---|---:|---:|---:|---:|
| 1 | process per agent | 551–899 | 0.94–1.46 | 2.34–3.94 | 20 |
| 1 | one shared process | 603–920 | 0.94–1.29 | 2.34–3.77 | 19–20 |
| 2 | process per agent | 1 655–1 659 | 0.99–1.02 | 2.43–2.54 | 39 |
| 2 | one shared process | 1 529–1 539 | 1.06–1.11 | 2.60–2.71 | 28 |
| 4 | process per agent | 2 694–3 028 | 1.12–1.18 | 2.80–3.08 | 78–79 |
| 4 | one shared process | 1 521–1 949 | 1.61–1.96 | 3.62–5.74 | 46 |
| 8 | process per agent | 2 410–3 292 | 1.99–2.15 | 5.26–6.36 | 158–159 |
| 8 | one shared process | 1 133–1 424 | 5.02–6.01 | 9.62–13.59 | 81–82 |

### What the numbers say

- **Seeding by copy roughly halves the cost of indexing one new worktree:**
  45–51 % faster at N = 1 and 2, and 32–42 % at N = 4. The advantage shrinks
  at N = 8 (9–17 %), where 8 concurrent syncs compete for 8 CPUs. Seeding
  saves no disk: each copy is a full database. That is acceptable because
  copying needs no new machinery and keeps every index independent.
- **Disk grows linearly with independent indexes:** about 55 MiB per
  worktree for this repository. An overlay design could cut this to roughly
  the base plus per-worktree deltas. This is the only cost that overlays
  clearly reduce, and it is the cost that justifies #36 when it matters.
- **One shared process halves resident memory but does not scale reads.** At
  8 agents it delivers 43–47 % of the per-process throughput, with 2–3× the
  p95 latency. The engine's in-process query path does not yet scale across
  tasks as well as independent processes do. A mandatory shared process would
  therefore make concurrent agents slower today. That rules out making it the
  default, and it is an input to #37: profile the shared-process read path
  before adding any scheduler.
- At this scale, memory is not the binding constraint: 8 independent agent
  processes peak at about 160 MiB in total.

## Alternatives considered

| Alternative | Verdict |
|---|---|
| Per-agent process, independent per-checkout index | **Chosen** for process and storage topology now. Simplest, scales reads, isolates crashes, needs no IPC. |
| Per-worktree process (one server per checkout shared by its agents) | Allowed as a host choice. It is the same storage contract with fewer processes, and it needs no core support beyond what exists. |
| Per-repository process (shared engine) | Allowed as a host choice, not mandated. It halves RSS but lowers throughput 2× at 8 agents today. A crash takes down every worktree's agent. |
| Machine-wide daemon | Rejected for core. It needs IPC, authentication between users and processes, lifecycle management and a single point of failure. The ADR's constraints forbid it. |
| Shared immutable base + physical overlay databases (`ATTACH`) | Deferred (#36). Every graph query would need to union layers and filter tombstones in SQL. Reverse edges that cross layers need both layers' indexes. |
| Shared base + logical overlay (layer column in one database) | Rejected. One database file would carry every worktree's writes, so independent checkouts would serialize on one writer lock. That contradicts point 5 of the decision. |
| Copy-on-write file clones (reflink) of a base index | Worth trying inside #36 as a cheap first step. It saves disk on Btrfs, XFS, APFS and ReFS with no query changes, and falls back to a plain copy elsewhere. |

## Detailed design

### Ownership

Core owns all of the following:

- identity resolution (repository, checkout, canonical paths);
- the discovery policy (which index a path is served from, and when to
  refuse);
- seeding;
- locks and crash recovery.

Hosts own the user-facing side. tokensave-mcp owns refusal messages and
transport. The CLI owns commands, configuration UX and the hooks that call
core. No host reimplements the decision logic, so the CLI, the MCP server and
the native plugins behave the same.

### Access: embedded, with file-based coordination

There is no IPC. Processes coordinate only through the state directory:

- `sync.lock` (one writer per database);
- the hook slot lock;
- the dirty sentinel;
- SQLite's own locks.

New per-checkout coordination files, such as an initialization lock (#34),
follow the same pattern: create exclusively, record the PID, and reclaim the
lock when that PID is dead. The pattern works on Windows, Linux and macOS
without advisory-lock differences.

### Crash recovery

- An interrupted write leaves the dirty sentinel. The next open checks
  integrity and refuses destructive recovery. This behavior is unchanged.
- An interrupted *initialization* must never pass for a complete index.
  #34 keeps the PID-checked `init.lock` in place until the index is
  complete, so the lock marks unfinished work:
  - When the next caller finds a dead holder, it completes the index with a
    sync.
  - A build that fails deletes its database.
  - A seed copy is a `VACUUM INTO` snapshot, renamed into place.

### Security boundaries

- An index is served only to the checkout that it belongs to, unless the
  caller opts in explicitly.
- Git runs only in trusted directories: the indexed checkout, never a path
  supplied by a caller. Git reads the configuration of the repository it
  runs in.
- Seeding copies only from checkouts of the *same* repository identity (the
  same common directory). Never from another clone, and never across users'
  state directories.
- Explicit cross-tree answers carry provenance, the checkout identity of
  the index used, so an agent can tell which tree answered.

### Compatibility and migration

- Existing `.tokensave/` layouts, `branch-meta.json`, per-branch databases
  and the database schema are unchanged. No migration runs.
- The one behavior change is #35. A linked worktree that has no index of its
  own is no longer served its main checkout's index implicitly.
  - #35 adds a separate setting, `share_with_worktrees` (default `false`), on
    the checkout whose index would be shared. It leaves `strict_tree`'s type
    alone, so hosts that read it as a `bool` keep compiling. `strict_tree`
    still decides whether a shared or drifted index warns or refuses.
  - Users who rely on the shared layout keep it by setting
    `share_with_worktrees` to `true`.
  - A config file written before the change has no such key, so the new
    default applies to it.
  - The change is documented in the CLI guide when the core version that
    ships it is adopted.
- CLI and native plugins stay compatible through the public engine API. New
  functions are additive.

### Snapshot semantics (now, and binding for #36)

- A request reads one snapshot: one SQLite read transaction, or the handle
  pinned by `BranchRuntime` for the duration of the request. It never mixes
  generations.
- A sync publishes atomically: readers see the old graph or the new graph,
  never a partial one.
- With overlays, a snapshot is the pair (base generation, overlay
  generation), pinned together for the request.

### Overlay constraints (binding for #36 if built)

- **Base key:** repository identity, commit SHA, schema version and
  index-relevant configuration (excludes, enabled languages, feature tier).
  An incompatible base is never used; the fallback is full indexing.
- **Precedence:** overlay over base, by file path. An overlay entry for a
  path *shadows* every base node, edge and file row for that path.
  - A deleted file is a *tombstone* in the overlay. It shadows the path and
    contributes nothing.
  - A rename is a tombstone for the old path plus an entry for the new one.
- **Cross-layer traversal:**
  - Edges whose source lies in a shadowed path are dropped.
  - Reverse lookups (callers, impact) must check the overlay's
    unresolved-reference table as well as the base edges, because an
    overlay file can newly call a base symbol.
  - Every result must equal what a full independent index of the checkout
    returns. #38's comparison tests enforce this.
- **Base selection:** the merge-base of the checkout's `HEAD` with the commits
  that already have bases; otherwise build a new base.
  - A detached `HEAD` uses its commit directly.
  - Staged, unstaged and untracked changes always live in the overlay.
- **Rebase or checkout:** when the selected base changes, build a new
  overlay against the new base, then publish it. Readers keep the old pair
  until their request ends.
- **Pruning:** a base or overlay generation is deleted only when no
  checkout references it and no lease (a PID-checked reader record) holds it.
  A removed worktree releases its references; it never deletes a base that
  another checkout uses.

### Detached HEAD

A detached checkout has a checkout identity like any other. Its index is
keyed by checkout, not by branch, so it never borrows another checkout's
index. Within one checkout, the existing default-index policy for detached
`HEAD` is unchanged.

## Consequences

- #35, #34 and #38 proceed on independent per-checkout indexes, with no new
  storage machinery:
  - #35 makes core's discovery strict by default and adds checkout identity.
  - #34 adds lazy, idempotent, lock-protected initialization with seeding by
    copy.
  - #38 adds the concurrency and isolation regression suite.
- #36 is unblocked only under the overlay constraints above, after reflink
  seeding has been evaluated, and when disk space is shown to be the binding
  cost.
- #37 starts by profiling the shared-process read path. It adds
  per-repository scheduling before considering machine-wide budgets.
- Disk use stays linear in the number of checkouts, until #36.

## Reproducing

```text
TOKENSAVE_STATE_DIR= TOKENSAVE_AUTO_TRACK=0 TOKENSAVE_SKIP_AGENT_MAINTENANCE=1 \
GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0= \
cargo run --release --no-default-features --features lite \
  --example worktree_topologies -- <repo> <empty-scratch-dir>
```

Peak RSS is read from `/proc/self/status`, so the RSS column is Linux-only.
The other columns are portable.
