#!/usr/bin/env python3
"""Process-level benchmark: original tokensave binary vs refactored binary.

Usage: cli_bench.py <dataset> <work> <out.json> name=/path/to/tokensave ...
Each implementation runs with its own isolated HOME; runs alternate between
implementations so machine drift affects both equally.
"""
import hashlib, json, os, shutil, statistics, subprocess, sys, time

SEARCH_QUERIES = ["TokenSave", "Database", "sync", "resolve", "extract", "config", "search",
                  "context", "graph", "migration", "branch", "worktree", "cancel", "token",
                  "parser", "language", "edge", "node", "impact", "callers"]
CONTEXT_TASKS = ["how does incremental sync detect changed files",
                 "where are database migrations applied",
                 "how are cross-file references resolved",
                 "how does the MCP server dispatch tool calls",
                 "how is the context for a task assembled and ranked"]
VERSION_RUNS, STATUS_RUNS, INDEX_REPS, SEARCH_ITERS, SYNC_REPS = 30, 20, 3, 5, 3
INCREMENTAL_FILES = 10

dataset, work, out = sys.argv[1], sys.argv[2], sys.argv[3]
impls = dict(arg.split("=", 1) for arg in sys.argv[4:])
os.makedirs(work, exist_ok=True)


def env_for(name):
    home = os.path.join(work, f"home-{name}")
    os.makedirs(home, exist_ok=True)
    env = dict(os.environ)
    env.update(HOME=home, USERPROFILE=home, TOKENSAVE_USER_CONFIG_DIR=home,
               TOKENSAVE_AUTO_INIT="0", TOKENSAVE_SKIP_AGENT_MAINTENANCE="1",
               TOKENSAVE_STATE_DIR="", TOKENSAVE_TELEMETRY="0", DO_NOT_TRACK="1",
               GIT_CONFIG_COUNT="1", GIT_CONFIG_KEY_0="core.hooksPath", GIT_CONFIG_VALUE_0="")
    return env


def run(name, args, cwd, timed=False):
    """Run the binary; return (seconds, stdout, rss_kb, cpu_s)."""
    cmd = [impls[name]] + args
    if timed:
        cmd = ["/usr/bin/time", "-f", "TIMEV %M %U %S"] + cmd
    start = time.perf_counter()
    proc = subprocess.run(cmd, cwd=cwd, env=env_for(name), capture_output=True, text=True)
    elapsed = time.perf_counter() - start
    if proc.returncode != 0:
        raise SystemExit(f"{name} {args} failed ({proc.returncode}): {proc.stderr[-2000:]}")
    rss = cpu = None
    if timed:
        line = [l for l in proc.stderr.splitlines() if l.startswith("TIMEV ")][-1]
        _, rss, user, sys_ = line.split()
        rss, cpu = int(rss), float(user) + float(sys_)
    return elapsed, proc.stdout, rss, cpu


def stats(samples):
    ms = sorted(s * 1000 for s in samples)
    pick = lambda p: ms[min(len(ms) - 1, round(p / 100 * (len(ms) - 1)))]
    return {"n": len(ms), "mean_ms": statistics.fmean(ms), "p50_ms": pick(50),
            "p95_ms": pick(95), "p99_ms": pick(99), "min_ms": ms[0], "max_ms": ms[-1]}


def fresh_copy(tag):
    path = os.path.join(work, tag)
    shutil.rmtree(path, ignore_errors=True)
    shutil.copytree(dataset, path, symlinks=True)
    return path


report = {name: {"binary": path} for name, path in impls.items()}
names = list(impls)

# Startup: the first invocation of a fresh copy of the binary, then warm runs.
for name in names:
    copy = os.path.join(work, f"bin-{name}")
    shutil.copy2(impls[name], copy)
    impls[name] = copy
    report[name]["version_first_ms"] = run(name, ["--version"], work)[0] * 1000
version = {n: [] for n in names}
for _ in range(VERSION_RUNS):
    for name in names:
        version[name].append(run(name, ["--version"], work)[0])
for name in names:
    report[name]["version_warm"] = stats(version[name])

# Full index (subprocess extraction, as shipped), with peak RSS and CPU time.
index = {n: [] for n in names}
roots = {}
for rep in range(INDEX_REPS):
    for name in names:
        root = fresh_copy(f"proj-{name}")
        elapsed, _, rss, cpu = run(name, ["init", "--no-git-hook", "."], root, timed=True)
        index[name].append((elapsed, rss, cpu))
        roots[name] = root
for name in names:
    report[name]["full_index"] = stats([e for e, _, _ in index[name]])
    report[name]["full_index_peak_rss_mb"] = max(r for _, r, _ in index[name]) / 1024
    report[name]["full_index_cpu_s"] = statistics.fmean(c for _, _, c in index[name])

# Status: open + stats per process.
status = {n: [] for n in names}
for _ in range(STATUS_RUNS):
    for name in names:
        status[name].append(run(name, ["status"], roots[name])[0])
for name in names:
    report[name]["status"] = stats(status[name])

# Search per process, output size and digest for parity.
search = {n: [] for n in names}
digests = {n: {} for n in names}
sizes = {n: 0 for n in names}
for query in SEARCH_QUERIES:
    for i in range(SEARCH_ITERS):
        for name in names:
            elapsed, stdout, _, _ = run(name, ["tool", "search", query, "--limit", "10"], roots[name])
            search[name].append(elapsed)
            if i == 0:
                digests[name][query] = hashlib.sha256(stdout.encode()).hexdigest()
                sizes[name] += len(stdout.encode())
for name in names:
    report[name]["search_process"] = stats(search[name])
    report[name]["search_output_bytes_total"] = sizes[name]
    report[name]["search_digests"] = digests[name]
    _, _, rss, cpu = run(name, ["tool", "search", "Database", "--limit", "10"], roots[name], timed=True)
    report[name]["search_peak_rss_mb"] = rss / 1024
    report[name]["search_cpu_s"] = cpu

# Context retrieval: latency, size, approximate tokens, digest.
context = {n: [] for n in names}
for task in CONTEXT_TASKS:
    for name in names:
        elapsed, stdout, rss, cpu = run(name, ["tool", "context", "--task", task], roots[name], timed=True)
        context[name].append(elapsed)
        entry = report[name].setdefault("context_outputs", {})
        entry[task] = {"bytes": len(stdout.encode()), "approx_tokens": len(stdout.encode()) // 4,
                       "sha256": hashlib.sha256(stdout.encode()).hexdigest(), "peak_rss_mb": rss / 1024}
for name in names:
    report[name]["context_process"] = stats(context[name])

# Incremental sync of 10 modified files.
sync = {n: [] for n in names}
for rep in range(SYNC_REPS):
    for name in names:
        src = os.path.join(roots[name], "src")
        files = sorted(f for f in os.listdir(src) if f.endswith(".rs"))[:INCREMENTAL_FILES]
        for f in files:
            with open(os.path.join(src, f), "a") as fh:
                fh.write(f"\npub fn cli_bench_added_{rep}() {{}}\n")
        elapsed, _, rss, cpu = run(name, ["sync"], roots[name], timed=True)
        sync[name].append(elapsed)
for name in names:
    report[name]["incremental_sync_10_files"] = stats(sync[name])

# Parity summary.
report["parity"] = {
    "search_outputs_identical": len({json.dumps(report[n]["search_digests"], sort_keys=True) for n in names}) == 1,
    "context_outputs_identical": len({json.dumps({t: v["sha256"] for t, v in report[n]["context_outputs"].items()}, sort_keys=True) for n in names}) == 1,
}
with open(out, "w") as fh:
    json.dump(report, fh, indent=2)
print(json.dumps(report["parity"]))
