"""Process-tree sampler used by bench_suite.py (Python 3 stdlib only).

Runs one command in its own session and polls the process table every
~100 ms until it exits, then keeps polling while detached helpers that
belong to the benchmark (for example `naspeed __warm-incremental`, which
re-parents to launchd) are still alive. A process counts as part of the
measured run when it descends from the command, or when its arguments
mention one of the watched paths (the scratch checkout or the temp store).

Per run it reports wall time, time spent waiting for background helpers,
peak summed RSS of the whole set, peak concurrent rustc processes, and
linker invocations: every `cc`/`ld`-like process whose parent is rustc,
with the crate it links and how long it was seen alive (resolution is the
sampling interval, so links shorter than ~0.1 s are missed or rounded).
RSS over-counts pages shared between processes; on macOS it is the closest
cheap proxy for physical footprint across a process tree.
"""
import os
import re
import signal
import subprocess
import time

SAMPLE_INTERVAL_S = 0.1
LINKER_EXES = {
    "cc", "c++", "clang", "clang++", "gcc", "ld", "ld64", "ld-classic",
    "ld64.lld", "ld.lld", "rust-lld", "mold", "sold",
}
CRATE_NAME_RE = re.compile(r"--crate-name[ =](\S+)")
CRATE_TYPE_RE = re.compile(r"--crate-type[ =](\S+)")


def _exe_name(args):
    first = args.split(" ", 1)[0] if args else ""
    return os.path.basename(first)


def snapshot():
    """{pid: (ppid, rss_bytes, args)} for every visible process."""
    try:
        out = subprocess.run(
            ["ps", "-A", "-ww", "-o", "pid=,ppid=,rss=,args="],
            capture_output=True, text=True, errors="replace", timeout=10,
        ).stdout
    except (OSError, subprocess.TimeoutExpired):
        return {}
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 3:
            continue
        try:
            pid, ppid, rss = int(parts[0]), int(parts[1]), int(parts[2])
        except ValueError:
            continue
        procs[pid] = (ppid, rss * 1024, parts[3] if len(parts) == 4 else "")
    return procs


def _members(procs, root, watch):
    """Descendants of `root` plus any process whose args mention a watched path."""
    kids = {}
    for pid, (ppid, _, _) in procs.items():
        kids.setdefault(ppid, []).append(pid)
    out, stack = set(), [root] if root in procs else []
    while stack:
        pid = stack.pop()
        if pid in out:
            continue
        out.add(pid)
        stack.extend(kids.get(pid, []))
    me = os.getpid()
    for pid, (_, _, args) in procs.items():
        if pid != me and pid not in out and any(w in args for w in watch):
            # Include the helper's own children (rustc spawned by it).
            stack = [pid]
            while stack:
                p = stack.pop()
                if p in out:
                    continue
                out.add(p)
                stack.extend(kids.get(p, []))
    return out


class _LinkTracker:
    def __init__(self):
        self.links = {}  # pid -> dict

    def observe(self, procs, members, now):
        for pid in members:
            ppid, _, args = procs[pid]
            if _exe_name(args) not in LINKER_EXES or ppid not in procs:
                continue
            parent_args = procs[ppid][2]
            if not _exe_name(parent_args).startswith("rustc"):
                continue
            rec = self.links.get(pid)
            if rec is None:
                name = CRATE_NAME_RE.search(parent_args)
                ctype = CRATE_TYPE_RE.search(parent_args)
                kind = "test" if " --test" in parent_args else (ctype.group(1) if ctype else "?")
                self.links[pid] = {"crate": name.group(1) if name else "?", "kind": kind,
                                   "first": now, "last": now}
            else:
                rec["last"] = now

    def summary(self):
        links = [{"crate": r["crate"], "kind": r["kind"],
                  "seconds": round(r["last"] - r["first"] + SAMPLE_INTERVAL_S, 2)}
                 for r in self.links.values()]
        links.sort(key=lambda r: r["seconds"], reverse=True)
        final = [r for r in links if r["kind"] in ("bin", "test")]
        return {
            "count": len(links),
            "total_s": round(sum(r["seconds"] for r in links), 2),
            "max_final_s": final[0]["seconds"] if final else None,
            "max_final_crate": f'{final[0]["crate"]} ({final[0]["kind"]})' if final else None,
            "top": links[:8],
        }


def _kill_group(proc):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(proc.pid, sig)
        except (ProcessLookupError, PermissionError):
            return
        try:
            proc.wait(timeout=10)
            return
        except subprocess.TimeoutExpired:
            continue


def run_sampled(argv, cwd, env, log_path, watch, timeout_s, background_timeout_s,
                wrapper_path):
    """Run argv, sample its process set, return a metrics dict.

    The command's stdout/stderr go to `log_path`. `watch` is a list of path
    substrings that mark detached helpers as part of this run.
    """
    peak_rss = 0
    peak_rustc = 0
    wrapper_seen = 0
    foreign_wrapper_seen = 0
    links = _LinkTracker()
    counted = set()
    timed_out = False

    def tick(root):
        nonlocal peak_rss, peak_rustc, wrapper_seen, foreign_wrapper_seen
        procs = snapshot()
        members = _members(procs, root, watch)
        now = time.monotonic()
        peak_rss = max(peak_rss, sum(procs[p][1] for p in members))
        rustc = 0
        for pid in members:
            args = procs[pid][2]
            exe = _exe_name(args)
            if exe.startswith("rustc"):
                rustc += 1
            if pid not in counted and exe == "naspeed":
                counted.add(pid)
                if args.split(" ", 1)[0] == wrapper_path:
                    wrapper_seen += 1
                else:
                    foreign_wrapper_seen += 1
        peak_rustc = max(peak_rustc, rustc)
        links.observe(procs, members, now)
        return members

    with open(log_path, "wb") as log:
        t0 = time.monotonic()
        proc = subprocess.Popen(argv, cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT,
                                stdin=subprocess.DEVNULL, start_new_session=True)
        try:
            while proc.poll() is None:
                if time.monotonic() - t0 > timeout_s:
                    timed_out = True
                    _kill_group(proc)
                    break
                tick(proc.pid)
                time.sleep(SAMPLE_INTERVAL_S)
        except BaseException:
            _kill_group(proc)
            raise
        wall = time.monotonic() - t0
        rc = proc.wait()

    # Detached helpers that still reference this checkout or store.
    t1 = time.monotonic()
    background_timed_out = False
    while True:
        members = tick(-1)
        if not members:
            break
        if time.monotonic() - t1 > background_timeout_s:
            background_timed_out = True
            break
        time.sleep(SAMPLE_INTERVAL_S)
    return {
        "wall_s": round(wall, 2),
        "returncode": rc,
        "timed_out": timed_out,
        "background_s": round(time.monotonic() - t1, 2),
        "background_timed_out": background_timed_out,
        "peak_rss_bytes": peak_rss,
        "peak_rustc_procs": peak_rustc,
        "wrapper_procs_seen": wrapper_seen,
        "other_naspeed_procs_seen": foreign_wrapper_seen,
        "links": links.summary(),
    }
