#!/usr/bin/env python3
"""Reproducible naspeed benchmark suite (Python 3 stdlib only; run with `python3 -I`).

For every project profile in scripts/bench_projects.json it copies the
project's committed tree (`git archive HEAD`, so never the user's checkout or
its target/) into a scratch directory and measures, through this repo's
naspeed binary as RUSTC_WRAPPER and a fresh temporary store:

  cold             empty store, fresh copy, fresh target dir (N runs, new store each)
  second_checkout  copy at a different path, store warmed by the last cold run
  noop             rebuild with nothing changed (in the second checkout)
  leaf_edit        append a comment to a leaf crate's lib.rs, rebuild
  deep_edit        same in a crate many others depend on
  test             `ns test` once (builds and runs), then N replays

Per run: wall time, time waiting for detached naspeed helpers, peak summed
RSS of the process tree, store hits/misses (from the store's usage.log),
passthrough reasons and hit/miss crates (from NASPEED_LOG), units cargo
rebuilt with their durations (`cargo build --timings` HTML), and linker
invocations seen under rustc. Medians, machine info, naspeed version and
git HEADs go into one JSON file; a short table is printed.

The user's real store and ~/.config/naspeed are never touched:
NASPEED_STORE and NASPEED_CONFIG_DIR point into the scratch dir and peers
are disabled. Scratch copies and stores are deleted at the end unless
--keep-scratch; naspeed/cargo logs are kept under <scratch>/logs/.

Example:
  python3 -I scripts/bench_suite.py --projects nazz-core \\
      --out /tmp/baseline.json --cold-runs 2 --edit-runs 3
"""
import argparse
import datetime
import json
import os
import tempfile
import platform
import re
import shutil
import signal
import statistics
import subprocess
import sys
import time

# `-I` drops the script dir from sys.path; the sampler lives next to us.
sys.dont_write_bytecode = True  # keep the repo free of bytecode caches
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import bench_sampler  # noqa: E402

SCHEMA_VERSION = "bench-suite/1"
REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ALL_SCENARIOS = ["cold", "second_checkout", "noop", "leaf_edit", "deep_edit", "test"]
MEDIAN_KEYS = ["wall_s", "background_s", "peak_rss_bytes", "peak_rustc_procs",
               "hits", "misses", "test_hits", "test_runs", "units_built",
               "link_max_final_s", "link_total_s"]


# ------------------------------------------------------------------ small helpers

def out_of(argv, cwd=None, env=None):
    try:
        p = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True,
                           errors="replace", timeout=120)
    except (OSError, subprocess.TimeoutExpired) as e:
        return f"error: {e}"
    return (p.stdout or p.stderr).strip()


def du_bytes(path):
    if not os.path.exists(path):
        return 0
    text = out_of(["du", "-sk", path])
    try:
        return int(text.split()[0]) * 1024
    except (ValueError, IndexError):
        return 0


def swap_used_mb():
    m = re.search(r"used = ([\d.]+)M", out_of(["sysctl", "-n", "vm.swapusage"]))
    return float(m.group(1)) if m else None


def median(values):
    vals = [v for v in values if isinstance(v, (int, float))]
    return statistics.median(vals) if vals else None


def git_head(path):
    return out_of(["git", "-C", path, "rev-parse", "HEAD"])


def git_dirty(path):
    return bool(out_of(["git", "-C", path, "status", "--porcelain"]))


def human_bytes(n):
    if not isinstance(n, (int, float)):
        return "-"
    return f"{n / 1e9:.2f}G" if n >= 1e9 else f"{n / 1e6:.0f}M"


def fmt(v, suffix=""):
    if v is None:
        return "-"
    if isinstance(v, float):
        return f"{v:.1f}{suffix}"
    return f"{v}{suffix}"


# ------------------------------------------------------------------ machine / env

def machine_info():
    sysctl = lambda key: out_of(["sysctl", "-n", key])  # noqa: E731
    info = {
        "os": platform.system(),
        "os_version": out_of(["sw_vers", "-productVersion"]) if platform.system() == "Darwin"
        else platform.release(),
        "arch": platform.machine(),
        "cpu": sysctl("machdep.cpu.brand_string"),
        "cores": os.cpu_count(),
        "perf_cores": sysctl("hw.perflevel0.physicalcpu"),
        "efficiency_cores": sysctl("hw.perflevel1.physicalcpu"),
        "load_avg_start": list(os.getloadavg()),
        "swap_used_mb_start": swap_used_mb(),
    }
    try:
        info["ram_bytes"] = int(sysctl("hw.memsize"))
    except ValueError:
        info["ram_bytes"] = None
    return info


def cargo_global_config():
    """Settings from ~/.cargo/config.toml that change build timing (jobs, wrapper)."""
    import tomllib
    path = os.path.join(os.environ.get("CARGO_HOME", os.path.expanduser("~/.cargo")),
                        "config.toml")
    try:
        with open(path, "rb") as f:
            doc = tomllib.load(f)
    except (OSError, tomllib.TOMLDecodeError):
        return {}
    build = doc.get("build", {})
    return {"build.jobs": build.get("jobs"), "build.rustc-wrapper": build.get("rustc-wrapper"),
            "profile.dev.package.*": doc.get("profile", {}).get("dev", {}).get("package", {})
            .get("*")}


def bench_env(naspeed, store, config_dir, log_file, jobs):
    env = {k: v for k, v in os.environ.items()
           if not k.startswith("NASPEED_")
           and k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "RUSTC",
                         "RUSTC_WORKSPACE_WRAPPER", "CARGO_INCREMENTAL", "RUSTFLAGS",
                         "CARGO_BUILD_RUSTFLAGS")}
    env.update({
        # Env wins over build.rustc-wrapper in ~/.cargo/config.toml.
        "RUSTC_WRAPPER": naspeed,
        "NASPEED_STORE": store,
        "NASPEED_CONFIG_DIR": config_dir,
        "NASPEED_REMOTES": "",
        "NASPEED_UPDATE_CHECK": "0",
        "NASPEED_LOG": "naspeed=debug",
        "NASPEED_LOG_FILE": log_file,
        "CARGO_TERM_COLOR": "never",
    })
    if jobs:
        env["CARGO_BUILD_JOBS"] = str(jobs)
    return env


# ------------------------------------------------------------------ copies

def make_copy(profile, dest_root):
    """git archive <revision> (default HEAD) of the project and its siblings into dest_root."""
    os.makedirs(dest_root, exist_ok=True)
    srcs = [profile["path"]] + [os.path.join(os.path.dirname(profile["path"]), s)
                                for s in profile.get("siblings", [])]
    for src in srcs:
        dest = os.path.join(dest_root, os.path.basename(src))
        os.makedirs(dest)
        archive = subprocess.Popen(["git", "-C", src, "archive", "--format=tar",
                                    profile.get("revision", "HEAD")],
                                   stdout=subprocess.PIPE)
        untar = subprocess.run(["tar", "-x", "-C", dest], stdin=archive.stdout)
        archive.stdout.close()
        if archive.wait() != 0 or untar.returncode != 0:
            raise RuntimeError(f"copying {src} with git archive failed")
    copy = os.path.join(dest_root, os.path.basename(profile["path"]))
    if profile.get("offline", True):
        # Unmeasured: put every locked crate (dev-deps included) in ~/.cargo so
        # the measured `--offline` builds never wait on the network.
        fetch = subprocess.run(["cargo", "fetch", "--locked"], cwd=copy, capture_output=True,
                               text=True, errors="replace")
        if fetch.returncode != 0:
            raise RuntimeError(f"cargo fetch failed: {fetch.stderr.strip()[-500:]}")
    return copy


def stop_stragglers(root):
    """SIGTERM, then SIGKILL, any process still referencing this project's scratch dir."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        pids = [pid for pid, (_, _, a) in bench_sampler.snapshot().items()
                if root + os.sep in a and pid != os.getpid()]
        if not pids:
            return
        for pid in pids:
            try:
                os.kill(pid, sig)
            except (ProcessLookupError, PermissionError):
                pass
        time.sleep(2)


def remove_tree(path):
    if os.path.exists(path):
        shutil.rmtree(path, ignore_errors=True)
        if os.path.exists(path):  # read-only files left by some build scripts
            subprocess.run(["chmod", "-R", "u+w", path], capture_output=True)
            shutil.rmtree(path, ignore_errors=True)


# ------------------------------------------------------------------ result parsing

STATS_KEYS = ("hits", "misses", "saved_ms", "compile_ms", "test_hits", "test_runs",
              "test_saved_ms", "remote_hits")


def store_counters(naspeed, store, env):
    """Cumulative counters of `store` from `naspeed stats --json`.

    The wrapper's usage.log is folded into index.sqlite by auto-GC while a
    build runs, so byte offsets into it are not reliable; stats reads both.
    """
    env = {**env, "NASPEED_STORE": store}
    env.pop("NASPEED_LOG", None)
    text = out_of([naspeed, "stats", "--json", "--days", "1"], env=env)
    try:
        rows = json.loads(text)
    except json.JSONDecodeError:
        return {k: 0 for k in STATS_KEYS}
    row = next((r for r in rows if os.path.realpath(r.get("store", "")) ==
                os.path.realpath(store)), None)
    return {k: int((row or {}).get(k) or 0) for k in STATS_KEYS}


CRATE_FIELD = re.compile(r'crate_name=(?:Some\()?"?([\w\-]+)')
REASON_FIELD = re.compile(r"reason=(.*?)(?:\s+\w+=|$)")


def naspeed_log_summary(path):
    """Passthrough reasons and hit/miss crates from the wrapper's debug log."""
    passthrough, hits, stored, warnings = {}, set(), set(), []
    stored_count = 0
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            lines = f.readlines()
    except OSError:
        return {}
    for line in lines:
        crate = CRATE_FIELD.search(line)
        name = crate.group(1) if crate else "?"
        if " passthrough" in line:
            reason = REASON_FIELD.search(line)
            key = reason.group(1).strip() if reason else "?"
            passthrough.setdefault(key, set()).add(name)
        elif " hit" in line and "build script hit" not in line:
            hits.add(name)
        elif "build script hit" in line:
            hits.add(f"{name} (build script)")
        elif "miss stored" in line or "build script stored" in line:
            stored_count += 1
            stored.add(name if "miss stored" in line else f"{name} (build script)")
        elif " WARN " in line and len(warnings) < 10:
            warnings.append(line.strip()[:300])
    return {
        "passthrough": {r: sorted(c)[:40] for r, c in passthrough.items()},
        "passthrough_count": sum(len(c) for c in passthrough.values()),
        "hit_crates_count": len(hits),
        "stored_count": stored_count,
        "stored_crates": sorted(stored)[:80],
        "warnings": warnings,
    }


UNIT_DATA = re.compile(r"const UNIT_DATA = (\[.*?\]);\s*const ", re.S)


def timings_summary(target_dir):
    path = os.path.join(target_dir, "cargo-timings", "cargo-timing.html")
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            text = f.read()
        units = json.loads(UNIT_DATA.search(text).group(1))
    except (OSError, AttributeError, json.JSONDecodeError) as e:
        return {"status": "unsupported", "reason": f"no cargo timings: {e}"}
    rows = sorted(({"unit": f'{u["name"]}{u.get("target", "")}'.replace('"', ""),
                    "seconds": u.get("duration", 0)} for u in units),
                  key=lambda r: r["seconds"], reverse=True)
    # Cargo labels these "<pkg> build-script (run)" (older: "build script (run)").
    build_scripts = [r for r in rows if re.search(r"build[- ]script \(run\)", r["unit"])]
    return {
        "units_built": len(rows),
        "unit_seconds_sum": round(sum(r["seconds"] for r in rows), 2),
        "build_script_run_seconds_sum": round(sum(r["seconds"] for r in build_scripts), 2),
        "top_units": rows[:12],
    }


# ------------------------------------------------------------------ one measured run

class Runner:
    def __init__(self, args, naspeed, ns, logs_dir):
        self.args = args
        self.naspeed = naspeed
        self.ns = ns
        self.logs_dir = logs_dir

    def run(self, label, argv, cwd, store, config_dir, watch):
        log_base = os.path.join(self.logs_dir, label)
        naspeed_log = log_base + ".naspeed.log"
        env = bench_env(self.naspeed, store, config_dir, naspeed_log, self.args.jobs)
        before = store_counters(self.naspeed, store, env)
        # `ns test` does not pass --timings; never report a previous build's file.
        timings_html = os.path.join(cwd, "target", "cargo-timings", "cargo-timing.html")
        if os.path.exists(timings_html):
            os.unlink(timings_html)
        swap0 = swap_used_mb()
        load = list(os.getloadavg())
        print(f"  [{datetime.datetime.now():%H:%M:%S}] {label}: {' '.join(argv)}", flush=True)
        m = bench_sampler.run_sampled(
            argv, cwd, env, log_base + ".out.log", watch,
            timeout_s=self.args.timeout_min * 60,
            background_timeout_s=self.args.background_timeout_min * 60,
            wrapper_path=self.naspeed)
        after = store_counters(self.naspeed, store, env)
        cache = {k: after[k] - before[k] for k in STATS_KEYS}
        sample = {
            **m,
            "command": argv,
            "load_avg": load,
            "swap_used_mb_before": swap0,
            "swap_used_mb_after": swap_used_mb(),
            "cache": cache,
            "naspeed_log": naspeed_log_summary(naspeed_log),
            "timings": timings_summary(os.path.join(cwd, "target")),
            "ok": m["returncode"] == 0 and not m["timed_out"],
        }
        if not sample["ok"]:
            with open(log_base + ".out.log", encoding="utf-8", errors="replace") as f:
                sample["output_tail"] = f.read().splitlines()[-40:]
        sample["hits"], sample["misses"] = cache["hits"], cache["misses"]
        sample["test_hits"], sample["test_runs"] = cache["test_hits"], cache["test_runs"]
        sample["units_built"] = sample["timings"].get("units_built")
        sample["link_max_final_s"] = m["links"]["max_final_s"]
        sample["link_total_s"] = m["links"]["total_s"]
        print(f"      wall {m['wall_s']}s bg {m['background_s']}s rc {m['returncode']} "
              f"hits {cache['hits']} misses {cache['misses']} "
              f"peak {human_bytes(m['peak_rss_bytes'])}", flush=True)
        return sample


def summarize(scenario, samples, extra=None):
    ok = [s for s in samples if s["ok"]]
    result = {
        "scenario": scenario,
        "runs": len(samples),
        "ok_runs": len(ok),
        "median": {k: median([s.get(k) for s in ok]) for k in MEDIAN_KEYS},
        "samples": samples,
    }
    if extra:
        result.update(extra)
    return result


# ------------------------------------------------------------------ per project

def bench_project(name, profile, runner, args, scratch):
    # A profile may lower repetitions for secondary projects.
    args = argparse.Namespace(**{**vars(args),
                                 "cold_runs": profile.get("cold_runs", args.cold_runs),
                                 "edit_runs": profile.get("edit_runs", args.edit_runs)})
    scenarios = [s for s in profile.get("scenarios", ALL_SCENARIOS)
                 if not args.scenarios or s in args.scenarios]
    root = os.path.join(scratch, name)
    if os.path.exists(root):
        raise SystemExit(f"scratch dir {root} already exists; remove it or pick --scratch")
    os.makedirs(root)
    config_dir = os.path.join(root, "naspeed-config")
    os.makedirs(config_dir)
    cargo = ["cargo", "build", "--timings", "--locked"]
    if profile.get("offline", True):
        cargo.append("--offline")
    build = cargo + profile["build_args"]
    result = {
        "path": profile["path"],
        "git_head": git_head(profile["path"]),
        "source_dirty_ignored": git_dirty(profile["path"]),
        "copied_with": f'git archive {profile.get("revision", "HEAD")}',
        "notes": profile.get("notes", []),
        "cold_runs": args.cold_runs,
        "edit_runs": args.edit_runs,
        "build_command": build,
        "scenarios": {},
        "errors": [],
    }
    store = None
    try:
        # cold: every run gets an empty store and a fresh copy.
        if "cold" in scenarios or "second_checkout" in scenarios:
            samples = []
            for i in range(max(1, args.cold_runs if "cold" in scenarios else 1)):
                if store:
                    remove_tree(store)
                store = os.path.join(root, f"store-{i}")
                os.makedirs(store)
                copy = make_copy(profile, os.path.join(root, f"cold-{i}"))
                result.setdefault("rustc", out_of(["rustc", "-V"], cwd=copy))
                samples.append(runner.run(f"{name}.cold.{i}", build, copy, store, config_dir,
                                          [os.path.dirname(copy), store]))
                result["target_bytes_cold"] = du_bytes(os.path.join(copy, "target"))
                remove_tree(os.path.dirname(copy))
            result["store_bytes_after_cold"] = du_bytes(store)
            result["scenarios"]["cold"] = summarize("cold", samples)

        second = make_copy(profile, os.path.join(root, "second"))
        if store is None:
            store = os.path.join(root, "store-0")
            os.makedirs(store)
        watch = [os.path.dirname(second), store]

        def build_in_second(label):
            return runner.run(f"{name}.{label}", build, second, store, config_dir, watch)

        if "second_checkout" in scenarios:
            s = build_in_second("second_checkout")
            result["scenarios"]["second_checkout"] = summarize("second_checkout", [s], {
                "hit_rate": (s["hits"] / (s["hits"] + s["misses"]))
                if s["hits"] + s["misses"] else None})
        elif any(x in scenarios for x in ("noop", "leaf_edit", "deep_edit")):
            build_in_second("prepare")  # unmeasured: edits need a built tree

        if "noop" in scenarios:
            result["scenarios"]["noop"] = summarize(
                "noop", [build_in_second(f"noop.{i}") for i in range(args.edit_runs)])

        for scenario, key in (("leaf_edit", "leaf_file"), ("deep_edit", "deep_file")):
            if scenario not in scenarios:
                continue
            target = os.path.join(second, profile[key])
            if not os.path.isfile(target):
                result["errors"].append(f"{scenario}: {profile[key]} does not exist")
                continue
            samples = []
            for i in range(args.edit_runs):
                with open(target, "a", encoding="utf-8") as f:
                    f.write(f"\n// naspeed-bench edit {i} {time.time_ns()}\n")
                samples.append(build_in_second(f"{scenario}.{i}"))
            result["scenarios"][scenario] = summarize(scenario, samples,
                                                      {"edited_file": profile[key]})

        if "test" in scenarios:
            test = [runner.ns, "test", "--locked"] + profile.get("test_args", [])
            first = runner.run(f"{name}.test.first", test, second, store, config_dir, watch)
            replays = [runner.run(f"{name}.test.replay.{i}", test, second, store, config_dir,
                                  watch) for i in range(args.edit_runs)]
            result["scenarios"]["test_first"] = summarize("test_first", [first])
            result["scenarios"]["test_replay"] = summarize("test_replay", replays)

        result["store_bytes_final"] = du_bytes(store)
        result["target_bytes_second"] = du_bytes(os.path.join(second, "target"))
        status_env = bench_env(runner.naspeed, store, config_dir, os.devnull, None)
        status_env.pop("NASPEED_LOG")
        result["naspeed_status"] = [
            line for line in out_of([runner.naspeed, "status"], env=status_env).splitlines()
            if re.search(r"store|unshared|logical|hit", line, re.I)][:20]
    except (RuntimeError, OSError, KeyError) as e:
        result["errors"].append(f"{type(e).__name__}: {e}")
    finally:
        stop_stragglers(root)
        if not args.keep_scratch:
            remove_tree(root)
    return result


# ------------------------------------------------------------------ report

def table(results):
    lines = [f"{'project':<16} {'scenario':<16} {'runs':>4} {'wall s':>8} {'bg s':>6} "
             f"{'hits':>5} {'miss':>5} {'tests ran/replayed':>18} {'units':>5} {'link s':>6} "
             f"{'peak RSS':>9}"]
    for project, res in results.items():
        for scen, s in res.get("scenarios", {}).items():
            m = s["median"]
            lines.append(
                f"{project:<16} {scen:<16} {s['ok_runs']:>2}/{s['runs']:<1} "
                f"{fmt(m['wall_s']):>8} {fmt(m['background_s']):>6} {fmt(m['hits']):>5} "
                f"{fmt(m['misses']):>5} {fmt(m['test_runs']) + '/' + fmt(m['test_hits']):>18} "
                f"{fmt(m['units_built']):>5} "
                f"{fmt(m['link_max_final_s']):>6} {human_bytes(m['peak_rss_bytes']):>9}")
        lines.append(f"{project:<16} store {human_bytes(res.get('store_bytes_final'))}, "
                     f"second target {human_bytes(res.get('target_bytes_second'))}"
                     + (f", errors: {res['errors']}" if res.get("errors") else ""))
    return "\n".join(lines)


def write_json(path, doc):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    tmp = path + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(doc, f, indent=2)
        f.write("\n")
    os.replace(tmp, path)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--projects", default="",
                    help="comma-separated profile names from --profiles (default: all)")
    local = os.path.join(REPO, "scripts", "bench_projects.local.json")
    ap.add_argument("--profiles",
                    default=local if os.path.exists(local)
                    else os.path.join(REPO, "scripts", "bench_projects.json"),
                    help="profile file; scripts/bench_projects.local.json (gitignored) wins "
                         "when it exists. Relative paths resolve against the naspeed repo")
    ap.add_argument("--naspeed", default=os.path.join(REPO, "target", "release", "naspeed"),
                    help="naspeed binary used as RUSTC_WRAPPER and (via an `ns` symlink) CLI")
    ap.add_argument("--scratch",
                    default=os.environ.get("NASPEED_BENCH_SCRATCH",
                                           os.path.join(tempfile.gettempdir(), "naspeed-bench")),
                    help="scratch root (env NASPEED_BENCH_SCRATCH); put it on the same volume "
                         "as the projects so copies can be cloned")
    ap.add_argument("--out", default=os.path.join(REPO, "target", "bench", "bench.json"))
    ap.add_argument("--cold-runs", type=int, default=2,
                    help="default; a profile's cold_runs wins")
    ap.add_argument("--edit-runs", type=int, default=3,
                    help="default; a profile's edit_runs wins")
    ap.add_argument("--scenarios", default="",
                    help=f"comma-separated subset of {','.join(ALL_SCENARIOS)}")
    ap.add_argument("--jobs", type=int, default=None,
                    help="CARGO_BUILD_JOBS (default: cargo config / cores)")
    ap.add_argument("--timeout-min", type=float, default=60)
    ap.add_argument("--background-timeout-min", type=float, default=15)
    ap.add_argument("--keep-scratch", action="store_true")
    args = ap.parse_args()
    args.scenarios = [s for s in args.scenarios.split(",") if s]
    unknown = set(args.scenarios) - set(ALL_SCENARIOS)
    if unknown:
        ap.error(f"unknown scenarios: {sorted(unknown)}")

    naspeed = os.path.abspath(args.naspeed)
    if not os.access(naspeed, os.X_OK):
        ap.error(f"{naspeed} is not executable; run `cargo build --release --locked` first")
    with open(args.profiles, encoding="utf-8") as f:
        profiles = json.load(f)
    for prof in profiles.values():
        prof["path"] = os.path.normpath(os.path.join(REPO, os.path.expanduser(prof["path"])))
    names = [n for n in args.projects.split(",") if n] or list(profiles)
    missing = [n for n in names if n not in profiles]
    if missing:
        ap.error(f"unknown projects {missing}; known: {sorted(profiles)}")
    scratch = os.path.abspath(args.scratch)
    for n in names:
        p = os.path.abspath(profiles[n]["path"])
        if scratch == p or scratch.startswith(p + os.sep):
            ap.error(f"--scratch must not be inside the project {p}")

    run_id = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
    logs_dir = os.path.join(scratch, "logs", run_id)
    bin_dir = os.path.join(scratch, "bin", run_id)
    os.makedirs(logs_dir)
    os.makedirs(bin_dir)
    ns = os.path.join(bin_dir, "ns")
    os.symlink(naspeed, ns)

    doc = {
        "schema_version": SCHEMA_VERSION,
        "started_at": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
        "command": [sys.executable, "-I"] + sys.argv,
        "settings": {"cold_runs": args.cold_runs, "edit_runs": args.edit_runs,
                     "jobs_override": args.jobs, "sample_interval_s":
                     bench_sampler.SAMPLE_INTERVAL_S, "scratch": scratch, "logs_dir": logs_dir},
        "machine": machine_info(),
        "cargo_global_config": cargo_global_config(),
        "cargo": out_of(["cargo", "-V"]),
        "naspeed": {"path": naspeed, "version": out_of([naspeed, "--version"]),
                    "git_head": git_head(REPO), "git_dirty": git_dirty(REPO)},
        "projects": {},
    }
    runner = Runner(args, naspeed, ns, logs_dir)

    def on_term(signum, _frame):
        # Unwind through the `finally` blocks: kill the build's process group,
        # delete scratch copies, write the partial JSON.
        raise KeyboardInterrupt(f"signal {signum}")
    signal.signal(signal.SIGTERM, on_term)
    try:
        for name in names:
            print(f"== {name}", flush=True)
            doc["projects"][name] = bench_project(name, profiles[name], runner, args, scratch)
            write_json(args.out, doc)
    finally:
        doc["finished_at"] = datetime.datetime.now().astimezone().isoformat(timespec="seconds")
        write_json(args.out, doc)
        remove_tree(bin_dir)
        try:
            os.rmdir(os.path.dirname(bin_dir))
        except OSError:
            pass
    print()
    print(table(doc["projects"]))
    print(f"\nJSON: {args.out}\nlogs: {logs_dir}")
    return 1 if any(p.get("errors") for p in doc["projects"].values()) else 0


if __name__ == "__main__":
    sys.exit(main())
