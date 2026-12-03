//! `ns test`: `cargo test` with a test result cache.
//!
//! cargo builds as usual; naspeed is installed as the target runner
//! (`--config target.<triple>.runner`), so cargo starts every test binary as
//! `naspeed __test-run <binary> <args…>` with the package's env and cwd. The
//! runner keys the run (see `test_key`) and either replays the stored output
//! of an identical passing run or runs the binary and stores a pass.
//!
//! The key covers what naspeed can see up front (binary, args, declared and
//! source-named env vars, package trees, workspace binaries). What a test
//! reads at run time is recorded by the tracer (`trace`) and stored with
//! the pass; the pass replays only while every recorded input is unchanged.
//! A run the tracer could not follow falls back to hashing every workspace
//! file outside the packages.
//! Doctests run under rustdoc, not the runner, and always run.

pub mod hash_memo;
pub mod test_key;
pub mod test_plan;
pub mod trace;

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::Args;
use serde::{Deserialize, Serialize};

use crate::config::Settings;
use crate::project::Project;
use crate::store::usage_log::{self, Record};
use crate::store::{Store, now_secs, volume_root};
use crate::wrapper::execute::run_teed_env;
use crate::wrapper::{current_env, exit_code};
use test_key::RunContext;
use test_plan::{PLAN_ENV, TestPlan};

pub const TEST_RESULT_VERSION: u32 = 2;

/// Set by `ns test --explain` for the runners cargo starts.
pub const EXPLAIN_ENV: &str = "NASPEED_TEST_EXPLAIN";
/// Set by `ns test --summarize`: JSON lines file the runners append to.
pub const SUMMARY_ENV: &str = "NASPEED_TEST_SUMMARY";

#[derive(Debug, Args)]
pub struct TestArgs {
    /// Run every test binary even when an identical run already passed.
    #[arg(long)]
    pub no_cache: bool,
    /// Say for every test binary why it replays or runs (which input changed).
    #[arg(long)]
    pub explain: bool,
    /// Stop after the first failing test binary, as plain `cargo test` does.
    /// By default every binary runs (replays are nearly free), so one run
    /// reports every failure.
    #[arg(long)]
    pub fail_fast: bool,
    /// Write a JSON summary of the run (every binary: key parts, recorded
    /// inputs, replayed or ran and why) to `<target>/naspeed/test-runs/`.
    #[arg(long)]
    pub summarize: bool,
    /// Arguments for `cargo test` (put test-binary arguments after `--`).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub cargo_args: Vec<OsString>,
}

#[derive(Debug, Args)]
pub struct TestRunArgs {
    pub binary: PathBuf,
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<OsString>,
}

/// A stored passing run, replayed verbatim.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TestResult {
    pub version: u32,
    pub key: String,
    pub binary: String,
    pub stdout: String,
    pub stderr: String,
    pub run_ms: u64,
    pub created: u64,
    /// What the passing run read, as the tracer recorded it.
    #[serde(default)]
    pub inputs: Option<Vec<trace::Input>>,
    /// Untraced runs: hash of the workspace files outside the packages.
    #[serde(default)]
    pub workspace_files: Option<String>,
    /// Labelled parts of the key (hashed), for `--explain`.
    #[serde(default)]
    pub components: Vec<(String, String)>,
    /// `[test].bins = "scoped"` only: every workspace binary of the profile
    /// dir, recorded when the passing run was not fully traced (the trace
    /// then cannot prove which binaries the tests executed). Re-hashed on
    /// replay. Empty for fully traced runs, whose executed binaries sit in
    /// `inputs`.
    #[serde(default)]
    pub bins: Vec<BinWatch>,
}

/// A workspace binary an incompletely traced passing run may have run:
/// re-hashed on replay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BinWatch {
    pub name: String,
    pub path: PathBuf,
    pub hash: String,
}

/// The last key a test target ran under, so `--explain` can name the part
/// of the key that changed when there is no stored pass for the new one.
#[derive(Debug, Serialize, Deserialize)]
struct LastRun {
    key: String,
    components: Vec<(String, String)>,
}

/// `--target` values among the cargo args (before `--`).
fn targets(args: &[OsString]) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.iter().map(|a| a.to_string_lossy());
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if a == "--target" {
            out.extend(it.next().map(|t| t.into_owned()));
        } else if let Some(t) = a.strip_prefix("--target=") {
            out.push(t.to_owned());
        }
    }
    out
}

/// `target.<triple>.runner=["<naspeed>", "__test-run"]` (JSON strings are
/// valid TOML strings, so paths with spaces or quotes survive).
fn runner_config(triple: &str, exe: &Path) -> Result<String> {
    Ok(format!(
        "target.{triple}.runner=[{}, \"__test-run\"]",
        serde_json::to_string(&exe.to_string_lossy())?
    ))
}

/// `cargo test` with naspeed as the runner when the cache applies, up to
/// (not including) the caller's `cargo_args`; the plan file must outlive the
/// returned command.
pub fn cargo_test_command(
    project: &Project,
    no_cache: bool,
    cargo_args: &[OsString],
) -> Result<(Command, Option<PlanFile>)> {
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    if no_cache || !project.config.test.cache {
        cmd.arg("test");
        return Ok((cmd, None));
    }
    let settings = Settings::load();
    let Some(store_root) = volume_root::existing_ancestor(&project.graph.target_dir)
        .and_then(|dir| volume_root::store_for(dir, &settings.stores))
    else {
        tracing::debug!("no store on the target dir's volume: test cache off");
        cmd.arg("test");
        return Ok((cmd, None));
    };
    let plan = TestPlan::build(project, &store_root);
    let plan_file = PlanFile(plan.write()?);
    let exe = std::env::current_exe().context("locate naspeed")?;
    let mut triples = vec![crate::cross::host_triple()?];
    triples.extend(targets(cargo_args));
    triples.sort();
    triples.dedup();
    // A runner the project already uses (wasm, qemu, a DB wrapper) must
    // keep running its tests; those triples run uncached.
    let cargo_config = cargo_config2::Config::load_with_cwd(&project.graph.root).ok();
    for t in &triples {
        let own_runner = cargo_config
            .as_ref()
            .is_some_and(|c| c.runner(t.as_str()).ok().flatten().is_some());
        if own_runner {
            crate::ui_warn!(format!(
                "{t} has its own target runner; its tests run uncached"
            ));
        } else {
            cmd.arg("--config").arg(runner_config(t, &exe)?);
        }
    }
    cmd.arg("test").env(PLAN_ENV, &plan_file.0);
    Ok((cmd, Some(plan_file)))
}

/// Removes the plan file when the run is over.
pub struct PlanFile(pub PathBuf);

impl Drop for PlanFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Build and test counters of the store serving the project's target dir.
fn store_totals(project: &Project) -> Option<usage_log::Totals> {
    let settings = Settings::load();
    let root = volume_root::existing_ancestor(&project.graph.target_dir)
        .and_then(|dir| volume_root::store_for(dir, &settings.stores))?;
    let conn = usage_log::open_index(&root).ok()?;
    // Two days, so a run across midnight still diffs the same window.
    usage_log::totals(&root, &conn, 2).ok()
}

pub fn run(args: TestArgs) -> Result<u8> {
    // Zero-Cargo fast path: skips `cargo metadata` and `cargo test` when a
    // valid test build plan exists (Tier 0 ~10 ms cached replay; Tier 1 direct
    // in-process DAG rebuild + testcache run on `.rs` edits).
    if let Some(code) = crate::engine::direct_build::try_test(&args)? {
        return Ok(code);
    }

    let project = if args.no_cache {
        None
    } else {
        Some(Project::load_cwd()?)
    };
    let (mut cmd, plan) = match &project {
        Some(project) => cargo_test_command(project, false, &args.cargo_args)?,
        None => {
            let mut cmd = crate::dev::cargo_runner::cargo_command();
            cmd.arg("test");
            (cmd, None)
        }
    };
    let record_ctx = project.as_ref().and_then(|p| {
        if plan.is_some() {
            crate::engine::direct_build::prepare_test_recording(p, &args.cargo_args)
        } else {
            None
        }
    });
    if let Some(ref rec) = record_ctx {
        cmd.env(
            crate::engine::direct_build::RECORD_PLAN_ENV,
            &rec.units_file,
        );
        cmd.env(
            crate::engine::direct_build::RECORD_TEST_BINS_ENV,
            &rec.bins_file,
        );
        if std::env::var_os("RUSTC_WRAPPER").is_none()
            && let Some(wrapper) = crate::engine::direct_build::wrapper_exe()
        {
            cmd.env("RUSTC_WRAPPER", wrapper);
        }
    }
    let shown: Vec<String> = args
        .cargo_args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    crate::ui_info!("running cargo test"; args = shown.join(" "));
    let start = Instant::now();
    let before = project.as_ref().and_then(store_totals);
    // The test runners cargo starts print `(cached)` lines one level deeper.
    if args.explain {
        cmd.env(EXPLAIN_ENV, "1");
    }
    if !args.fail_fast && !before_separator(&args.cargo_args).any(|a| a == "--no-fail-fast") {
        cmd.arg("--no-fail-fast");
    }
    // The runners always report per binary; the lines feed the closing
    // "why ran" line and, with --summarize, the run summary.
    let summary = if let (Some(project), Some(_)) = (&project, &plan) {
        let dir = project.graph.target_dir.join("naspeed").join("test-runs");
        std::fs::create_dir_all(&dir).context("create test-runs dir")?;
        let id = format!("{}-{}", now_secs(), std::process::id());
        let lines = dir.join(format!("{id}.jsonl"));
        cmd.env(SUMMARY_ENV, &lines);
        Some((dir, id, lines))
    } else {
        None
    };
    let status = cmd
        .args(&args.cargo_args)
        .env(crate::ui::INDENT_ENV, (crate::ui::depth() + 1).to_string())
        .status()
        .context("run cargo test")?;
    let code = exit_code(status);
    if let (Some(project), Some(rec)) = (&project, record_ctx) {
        if code == 0
            && let Some(ref plan_file) = plan
        {
            crate::engine::direct_build::finish_test_recording(
                project,
                &args.cargo_args,
                &plan_file.0,
                rec,
            );
        } else {
            rec.cleanup();
        }
    }
    drop(plan);
    let binaries = summary
        .as_ref()
        .map(|(_, _, lines)| read_lines(lines))
        .unwrap_or_default();
    if let Some((dir, id, lines)) = &summary {
        if args.summarize {
            match write_summary(dir, id, &binaries, &shown, code, start) {
                Ok(path) => crate::ui_info!("run summary"; path = path.display()),
                Err(e) => crate::ui_warn!(format!("run summary not written: {e:#}")),
            }
        }
        let _ = std::fs::remove_file(lines);
    }
    if code == 0 {
        crate::ui_info!("cargo test passed");
    } else {
        crate::ui_error!("cargo test failed"; exit_code = code);
    }
    // What this run did, from the store's counters before and after.
    if let (Some(b), Some(a)) = (before, project.as_ref().and_then(store_totals)) {
        let _run = crate::ui::indent();
        crate::ui_info!("rustc"; hits = a.hits.saturating_sub(b.hits),
            misses = a.misses.saturating_sub(b.misses));
        crate::ui_info!("tests"; replayed = a.test_hits.saturating_sub(b.test_hits),
            ran = a.test_runs.saturating_sub(b.test_runs));
        let why = why_ran(&binaries);
        if !why.is_empty() {
            let _why = crate::ui::indent();
            crate::ui_info!("why ran"; reasons = why);
        }
        crate::ui::took(start);
    }
    Ok(code.clamp(0, 255) as u8)
}

/// Cargo args before `--` (the rest belong to the test binaries).
fn before_separator(args: &[OsString]) -> impl Iterator<Item = &OsString> {
    args.iter().take_while(|a| *a != "--")
}

/// The runners' JSON lines, one per test binary.
fn read_lines(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The parts of a runner's reason, as short labels: `env:DATABASE_URL`,
/// `dir:crates/core`, `file /repo/shared/x.toml`, `no earlier run`…
fn reason_labels(why: &str) -> Vec<String> {
    if let Some(parts) = why.strip_prefix("key changed: ") {
        return parts
            .split(", ")
            .map(|p| p.trim_end_matches(" (gone)").to_owned())
            .collect();
    }
    if why.starts_with("workspace files") {
        return vec!["workspace files".into()];
    }
    if let Some(input) = why.strip_suffix(" changed") {
        return vec![match input.strip_prefix("env ") {
            Some(name) => format!("env:{name}"),
            None => input.to_owned(),
        }];
    }
    vec![why.to_owned()]
}

/// The most common reasons binaries ran, with counts, most frequent first.
fn why_ran(binaries: &[serde_json::Value]) -> String {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for b in binaries.iter().filter(|b| b["status"] != "replayed") {
        if let Some(why) = b["why"].as_str() {
            for label in reason_labels(why) {
                *counts.entry(label).or_default() += 1;
            }
        }
    }
    let mut counts: Vec<(String, usize)> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let shown: Vec<String> = counts
        .iter()
        .take(3)
        .map(|(label, n)| format!("{label} ({n})"))
        .collect();
    let rest = counts.len().saturating_sub(3);
    if rest > 0 {
        format!("{}, +{rest} more (ns test --explain)", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

/// Fold the runners' JSON lines into `<dir>/<id>.json`.
fn write_summary(
    dir: &Path,
    id: &str,
    binaries: &[serde_json::Value],
    args: &[String],
    exit_code: i32,
    start: Instant,
) -> Result<PathBuf> {
    let count = |status: &str| binaries.iter().filter(|b| b["status"] == status).count();
    let saved: u64 = binaries
        .iter()
        .filter(|b| b["status"] == "replayed")
        .filter_map(|b| b["ms"].as_u64())
        .sum();
    let summary = serde_json::json!({
        "id": id,
        "args": args,
        "exit_code": exit_code,
        "duration_ms": start.elapsed().as_millis() as u64,
        "totals": {
            "replayed": count("replayed"),
            "passed": count("passed"),
            "failed": count("failed"),
            "saved_ms": saved,
        },
        "binaries": binaries,
    });
    let path = dir.join(format!("{id}.json"));
    std::fs::write(&path, serde_json::to_vec_pretty(&summary)?)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// One binary's line in the `--summarize` file, if one was asked for.
fn summarize(entry: serde_json::Value, summary_path: Option<&Path>) {
    let env_path = summary_path
        .is_none()
        .then(|| std::env::var_os(SUMMARY_ENV))
        .flatten();
    let Some(path) = summary_path.or_else(|| env_path.as_deref().map(Path::new)) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let mut line = entry.to_string();
        line.push('\n');
        let _ = f.write_all(line.as_bytes());
    }
}

fn components_json(parts: &[(String, String)]) -> serde_json::Value {
    serde_json::Value::Object(
        parts
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    )
}

fn passthrough(binary: &Path, args: &[OsString]) -> i32 {
    crate::wrapper::passthrough(binary, args)
}

/// `naspeed __test-run <binary> <args…>`, started by cargo.
pub fn run_binary(binary: &Path, args: &[OsString]) -> i32 {
    if let Some(rec) = std::env::var_os(crate::engine::direct_build::RECORD_TEST_BINS_ENV)
        && !rec.is_empty()
    {
        crate::engine::direct_build::record_test_bin_invocation(Path::new(&rec), binary, args);
    }
    let code = try_cached_run(binary, args);
    hash_memo::flush();
    match code {
        Some(code) => code,
        None => passthrough(binary, args),
    }
}

/// Run one test binary in-process with explicit `TestPlan`, `cwd`, and `env`
/// (used by Zero-Cargo `ns test` so cached replays spawn zero subprocesses).
pub(crate) fn run_binary_in(
    binary: &Path,
    args: &[OsString],
    plan: &TestPlan,
    cwd: &Path,
    env: &crate::wrapper::Env,
    explain: bool,
    summary_path: Option<&Path>,
) -> i32 {
    let code = try_cached_run_in(binary, args, plan, cwd, env, explain, summary_path, true);
    hash_memo::flush();
    match code {
        Some(code) => code,
        None => crate::wrapper::run_permitted_in(
            binary,
            args,
            cwd,
            env,
            None,
            crate::wrapper::StderrMode::Raw,
            None,
        ),
    }
}

/// A line under the cargo output, at the runner's depth.
fn note(level: crate::ui::Level, msg: &str, fields: &[(&str, &str)]) {
    let fields: Vec<(&str, &dyn std::fmt::Display)> = fields
        .iter()
        .map(|(k, v)| (*k, v as &dyn std::fmt::Display))
        .collect();
    let _ = writeln!(
        std::io::stderr().lock(),
        "{}",
        crate::ui::format_line(
            crate::ui::depth(),
            level,
            msg,
            &fields,
            crate::ui::color_enabled(),
        )
    );
}

/// Why a stored pass no longer applies; `None` when it does.
fn stale_reason(result: &TestResult, plan: &TestPlan, env: &crate::wrapper::Env) -> Option<String> {
    if let Some(inputs) = &result.inputs
        && let Some(i) = trace::changed(inputs, env)
    {
        return Some(format!("{} changed", i.describe()));
    }
    for bin in &result.bins {
        let now = match std::fs::metadata(&bin.path) {
            Ok(_) => hash_memo::hash(&bin.path).unwrap_or_default(),
            Err(_) => "\0missing".into(),
        };
        if now != bin.hash {
            return Some(format!("bin:{} changed", bin.name));
        }
    }
    // Untraced runs, and traced runs that started a program the tracer
    // could not follow, also depend on the workspace files.
    let recorded = result.workspace_files.as_deref()?;
    match test_key::workspace_files_hash(plan) {
        Ok(now) if now == recorded => None,
        Ok(_) => Some("workspace files outside the packages changed (run was not traced)".into()),
        Err(e) => Some(format!("workspace files unreadable: {e:#}")),
    }
}

/// Key parts that differ between the last run of this target and now.
fn changed_components(last: &LastRun, now: &[(String, String)]) -> Vec<String> {
    let before: std::collections::BTreeMap<&str, &str> = last
        .components
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let after: std::collections::BTreeMap<&str, &str> =
        now.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let mut out: Vec<String> = after
        .iter()
        .filter(|(k, v)| before.get(*k) != Some(*v))
        .map(|(k, _)| (*k).to_owned())
        .collect();
    out.extend(
        before
            .keys()
            .filter(|k| !after.contains_key(*k))
            .map(|k| format!("{k} (gone)")),
    );
    out
}

fn try_cached_run(binary: &Path, args: &[OsString]) -> Option<i32> {
    let plan = TestPlan::read(Path::new(&std::env::var_os(PLAN_ENV)?)).ok()?;
    let env = current_env();
    let cwd = std::env::current_dir().ok()?;
    let explain = std::env::var_os(EXPLAIN_ENV).is_some();
    try_cached_run_in(binary, args, &plan, &cwd, &env, explain, None, false)
}

#[allow(clippy::too_many_arguments)]
fn try_cached_run_in(
    binary: &Path,
    args: &[OsString],
    plan: &TestPlan,
    cwd: &Path,
    env: &crate::wrapper::Env,
    explain: bool,
    summary_path: Option<&Path>,
    explicit_env: bool,
) -> Option<i32> {
    hash_memo::init(&plan.store);
    let manifest_dir = PathBuf::from(env.get("CARGO_MANIFEST_DIR")?);
    let package = plan.packages.get(&manifest_dir)?;
    let str_args: Vec<String> = args
        .iter()
        .map(|a| a.to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    if !test_key::cacheable_args(&str_args) {
        return None;
    }
    let k = test_key::key(
        plan,
        package,
        &RunContext {
            binary,
            args: &str_args,
            env,
            cwd,
            manifest_dir: &manifest_dir,
        },
    )
    .inspect_err(|e| tracing::warn!("test key: {e:#}"))
    .ok()?;
    let settings = Settings::load();
    let store = Store::open(&plan.store, settings.cow_mode).ok()?;
    let name = binary
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // `deps/<target>-<hash>`: the target without cargo's hash suffix.
    let stem = name.rsplit_once('-').map_or(name.as_str(), |(s, _)| s);
    let last_id = blake3::hash(
        format!(
            "{}\0{stem}\0{}",
            manifest_dir.display(),
            str_args.join("\0")
        )
        .as_bytes(),
    )
    .to_hex()[..32]
        .to_string();
    let last_path = store
        .tests_dir()
        .join("last")
        .join(format!("{last_id}.json"));

    let path = store.test_result_path(&k.key);
    let stored = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<TestResult>(&b).ok())
        .filter(|r| r.version == TEST_RESULT_VERSION && r.key == k.key);
    let reason = match &stored {
        Some(result) => match stale_reason(result, plan, env) {
            None => {
                let _ = std::io::stdout().write_all(result.stdout.as_bytes());
                let _ = std::io::stdout().flush();
                let _ = std::io::stderr().write_all(result.stderr.as_bytes());
                let checked = match &result.inputs {
                    Some(i) => format!("{} recorded inputs", i.len()),
                    None => "workspace files".into(),
                };
                let took = crate::commands::stats::human_ms(result.run_ms);
                let mut fields = vec![("took", took.as_str())];
                if explain {
                    fields.push(("checked", checked.as_str()));
                }
                note(
                    crate::ui::Level::Info,
                    &format!("(cached) {name}: unchanged since a passing run, not re-run"),
                    &fields,
                );
                // mtime is the result's last use for gc.
                let _ = filetime::set_file_mtime(&path, filetime::FileTime::now());
                // gc renames the log away under the exclusive lock.
                let _lock = store.shared_lock();
                summarize(
                    serde_json::json!({
                        "binary": name,
                        "package": manifest_dir.strip_prefix(&plan.workspace_root).unwrap_or(&manifest_dir),
                        "key": k.key,
                        "status": "replayed",
                        "ms": result.run_ms,
                        "traced": result.inputs.is_some(),
                        "components": components_json(&k.components),
                        "inputs": result.inputs,
                    }),
                    summary_path,
                );
                store.append_usage(&Record::TestHit {
                    key: k.key,
                    saved_ms: result.run_ms,
                });
                return Some(0);
            }
            Some(why) => why,
        },
        None => match std::fs::read(&last_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<LastRun>(&b).ok())
        {
            Some(last) if last.key != k.key => {
                let parts = changed_components(&last, &k.components);
                format!("key changed: {}", parts.join(", "))
            }
            Some(_) => "last run did not pass".into(),
            None => "no earlier run".into(),
        },
    };
    if explain {
        note(
            crate::ui::Level::Info,
            &format!("running {name}"),
            &[("why", &reason)],
        );
    }

    let lib = if plan.trace {
        trace::library(&plan.store)
    } else {
        None
    };
    let log = store.tmp_path("trace");
    let child_env = lib
        .as_deref()
        .map(|l| trace::child_env(l, &log, env))
        .unwrap_or_default();
    let started = Instant::now();
    let output = if explicit_env {
        let mut merged = env.clone();
        for (k, v) in &child_env {
            merged.insert(
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            );
        }
        crate::wrapper::execute::run_teed_in(
            binary,
            args,
            cwd,
            &merged,
            None,
            crate::wrapper::StderrMode::Raw,
            None,
        )
    } else {
        run_teed_env(binary, args, &child_env)
    }
    .inspect_err(|e| crate::ui_error!(format!("failed to run {}: {e:#}", binary.display())))
    .ok()?;
    let run_ms = started.elapsed().as_millis() as u64;
    let code = exit_code(output.status);
    let summary_base = serde_json::json!({
        "binary": name,
        "package": manifest_dir.strip_prefix(&plan.workspace_root).unwrap_or(&manifest_dir),
        "key": k.key,
        "why": reason,
        "ms": run_ms,
        "components": components_json(&k.components),
    });
    if code != 0 {
        let mut e = summary_base.clone();
        e["status"] = "failed".into();
        e["exit_code"] = code.into();
        summarize(e, summary_path);
    }
    if code == 0
        && let (Some(stdout), Some(stderr)) = (output.stdout, output.stderr)
    {
        let traced = lib.as_ref().and_then(|_| {
            let mut excl = trace::Exclusions::new(&plan.target_dir, &plan.store, env);
            // Scoped plans track only the package's binaries in the key;
            // let the trace record executions of the others instead.
            if plan.bins == crate::project::ns_config::TestBinsMode::Scoped
                && let Some(profile) = test_key::profile_dir(binary)
            {
                excl.allow_profile_bins(profile, &plan.all_bins);
            }
            trace::collect(&log, binary, env, &excl)
        });
        let complete = traced.as_ref().is_some_and(|t| !t.partial);
        let workspace_files = if complete {
            None
        } else {
            test_key::workspace_files_hash(plan).ok()
        };
        if explain && lib.is_some() && !complete {
            note(
                crate::ui::Level::Warn,
                &format!("{name}: run not fully traced; also keyed on workspace files"),
                &[],
            );
        }
        let inputs = traced.map(|t| t.inputs);
        // Scoped plans leave other members' binaries out of the key; a run
        // the tracer could not follow might still have executed any of
        // them, so their content is recorded here and re-hashed on replay.
        let bins = if !complete && plan.bins == crate::project::ns_config::TestBinsMode::Scoped {
            test_key::profile_dir(binary)
                .map(|profile| {
                    plan.all_bins
                        .iter()
                        .map(|name| {
                            let path =
                                profile.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
                            let hash = std::fs::metadata(&path)
                                .ok()
                                .and_then(|_| hash_memo::hash(&path).ok())
                                .unwrap_or_else(|| "\0missing".into());
                            BinWatch {
                                name: name.clone(),
                                path,
                                hash,
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut e = summary_base;
        e["status"] = "passed".into();
        e["traced"] = (if complete {
            "complete"
        } else if inputs.is_some() {
            "partial"
        } else {
            "no"
        })
        .into();
        e["inputs"] = serde_json::to_value(&inputs).unwrap_or_default();
        summarize(e, summary_path);
        let result = TestResult {
            version: TEST_RESULT_VERSION,
            key: k.key.clone(),
            binary: name,
            stdout,
            stderr,
            run_ms,
            created: now_secs(),
            inputs,
            workspace_files,
            bins,
            components: k.components.clone(),
        };
        let last = LastRun {
            key: k.key.clone(),
            components: k.components,
        };
        match serde_json::to_vec(&result)
            .map_err(anyhow::Error::from)
            .and_then(|b| store.write_file(&path, &b))
            .and_then(|()| store.write_file(&last_path, &serde_json::to_vec(&last)?))
        {
            Ok(()) => {
                let _lock = store.shared_lock();
                store.append_usage(&Record::TestRun { key: k.key, run_ms })
            }
            Err(e) => tracing::warn!("test result not stored: {e:#}"),
        }
    }
    let _ = std::fs::remove_file(&log);
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_watched_binary_stales_the_replay() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tool");
        std::fs::write(&bin, "v1").unwrap();
        let result = TestResult {
            version: TEST_RESULT_VERSION,
            key: "k".into(),
            binary: "tool-tests".into(),
            stdout: String::new(),
            stderr: String::new(),
            run_ms: 0,
            created: 0,
            inputs: None,
            workspace_files: None,
            bins: vec![BinWatch {
                name: "tool".into(),
                path: bin.clone(),
                hash: crate::testcache::hash_memo::hash(&bin).unwrap(),
            }],
            components: Vec::new(),
        };
        let plan = TestPlan::default();
        let env = crate::wrapper::Env::new();
        assert!(stale_reason(&result, &plan, &env).is_none());
        std::fs::write(&bin, "v2").unwrap();
        assert_eq!(
            stale_reason(&result, &plan, &env).as_deref(),
            Some("bin:tool changed")
        );
    }

    #[test]
    fn finds_targets_before_the_separator() {
        let args: Vec<OsString> = [
            "-p",
            "x",
            "--target",
            "a",
            "--target=b",
            "--",
            "--target",
            "c",
        ]
        .iter()
        .map(OsString::from)
        .collect();
        assert_eq!(targets(&args), vec!["a", "b"]);
    }

    #[test]
    fn reasons_become_counted_labels() {
        assert_eq!(
            reason_labels("key changed: env:DATABASE_URL, dir:crates/core"),
            vec!["env:DATABASE_URL", "dir:crates/core"]
        );
        assert_eq!(
            reason_labels("env TEST_DATABASE_URL changed"),
            vec!["env:TEST_DATABASE_URL"]
        );
        assert_eq!(
            reason_labels("file /r/shared/a.toml changed"),
            vec!["file /r/shared/a.toml"]
        );
        let lines = |whys: &[&str]| -> Vec<serde_json::Value> {
            whys.iter()
                .map(|w| serde_json::json!({"status": "passed", "why": w}))
                .chain(std::iter::once(serde_json::json!({"status": "replayed"})))
                .collect()
        };
        assert_eq!(
            why_ran(&lines(&[
                "key changed: env:DATABASE_URL",
                "key changed: env:DATABASE_URL, binary",
                "no earlier run"
            ])),
            "env:DATABASE_URL (2), binary (1), no earlier run (1)"
        );
        assert_eq!(why_ran(&lines(&[])), "");
    }

    #[test]
    fn runner_value_is_a_toml_array() {
        let v = runner_config("x86_64-unknown-linux-gnu", Path::new("/a b/naspeed")).unwrap();
        assert_eq!(
            v,
            r#"target.x86_64-unknown-linux-gnu.runner=["/a b/naspeed", "__test-run"]"#
        );
        let parsed: toml::Table = v.replacen('=', " = ", 1).parse().unwrap();
        assert!(parsed["target"]["x86_64-unknown-linux-gnu"]["runner"].is_array());
    }
}
