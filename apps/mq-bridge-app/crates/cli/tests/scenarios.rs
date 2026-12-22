//! Runs the scenario files in `apps/mq-bridge-app/tests/scenarios` against the built binary,
//! one test per file: `cargo test --test scenarios kill9` runs the ones whose path contains
//! `kill9`. The file format is described in that directory's README.md.
//!
//! `MQB_TEST_BIN` and `MQB_TEST_PLUGIN` work as in the other CLI tests. `MQB_SCENARIO_KEEP=1`
//! keeps every scenario's directory; a failing one is always kept, and its report names it.
//! A scenario with `since` is ignored when `MQB_TEST_BIN`'s `--version` is older, one with
//! `requires` when Docker is not running.
mod common;

use common::{TestDir, cli, exit_within};
use libtest_mimic::{Arguments, Completion, Failed, Trial};
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const FIXTURE_PLUGIN: &str = "{{fixture_plugin}}";
const DIR: &str = "{{dir}}";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    /// What the scenario proves; printed when it fails.
    description: String,
    /// The first release with what the scenario needs; older binaries skip it.
    since: Option<String>,
    /// Services to start in Docker, by the name of their Compose file.
    #[serde(default)]
    requires: Vec<String>,
    /// Set for every command.
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    files: BTreeMap<String, Seed>,
    steps: Vec<Step>,
    #[serde(default)]
    expect: Vec<Expect>,
}

/// A file written before the first step: literal content, or numbered rows.
#[derive(Deserialize)]
#[serde(untagged)]
enum Seed {
    Content(String),
    Rows(Rows),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rows {
    /// `{"id":0,"name":"row-0"}` and so on, one per line.
    rows: u64,
    /// `id,name` CSV with a header instead of JSON lines.
    #[serde(default)]
    csv: bool,
}

/// One action. `run` waits for its `exit`; `spawn` leaves the process running for the
/// steps after it, until an `exit` step.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    run: Option<Vec<String>>,
    spawn: Option<Vec<String>>,
    wait_rows: Option<WaitRows>,
    signal: Option<Signal>,
    /// Lets a spawned process get further before the next step.
    sleep_ms: Option<u64>,
    exit: Option<Exit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitRows {
    /// Lines counted across these files together.
    files: Vec<String>,
    at_least: usize,
    /// Count distinct row ids instead of lines, so duplicates don't end the wait early.
    #[serde(default)]
    distinct: bool,
    #[serde(default = "default_within")]
    within: u64,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
enum Signal {
    Term,
    Int,
    Kill,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Exit {
    #[serde(default)]
    code: Code,
    #[serde(default = "default_within")]
    within: u64,
    /// Text the process's output (stdout and stderr together) must contain.
    #[serde(default)]
    output_contains: Vec<String>,
    #[serde(default)]
    output_not: Vec<String>,
}

impl Default for Exit {
    fn default() -> Self {
        Self {
            code: Code::default(),
            within: default_within(),
            output_contains: Vec::new(),
            output_not: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Code {
    Exactly(i32),
    Word(CodeWord),
}

impl Default for Code {
    fn default() -> Self {
        Self::Exactly(0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CodeWord {
    Nonzero,
    /// Ended by a signal it did not handle, such as `KILL`.
    Killed,
}

fn default_within() -> u64 {
    60
}

/// What the files hold once every step ran. Lines are rows; a row's id is its JSON `id`,
/// or its first CSV field.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    /// Read together, in this order.
    files: Vec<String>,
    /// Every id below this lands at least once, and no other id.
    ids: Option<u64>,
    #[serde(default)]
    max_duplicates: usize,
    /// Ids never go down from one row to the next.
    #[serde(default)]
    ordered: bool,
    /// Each file starts with this line, and no other line repeats it.
    header: Option<String>,
}

fn main() {
    let args = Arguments::from_args();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/scenarios");
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    let trials = files
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(&root)
                .unwrap_or(&path)
                .with_extension("")
                .to_string_lossy()
                .replace(['/', '\\'], "::");
            Trial::ignorable_test(name, move || run_file(&path))
        })
        .collect();
    let conclusion = libtest_mimic::run(&args, trials);
    if let Err(error) = services().keep_only(&[]) {
        eprintln!("{error}");
    }
    conclusion.exit();
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for path in entries.flatten().map(|entry| entry.path()) {
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "yaml") {
            files.push(path);
        }
    }
}

fn run_file(path: &Path) -> Result<Completion, Failed> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let scenario: Scenario =
        serde_yaml_ng::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    // The files write `file://{{dir}}/...` URIs and send signals, both Unix-only as written.
    if !cfg!(unix) {
        return Ok(Completion::ignored_with("the scenarios run on Unix"));
    }
    // The binary built here has what its tree has, even before the version is bumped.
    if let Some(since) = scenario.since.as_ref().filter(|_| tests_another_binary()) {
        let needed = version(since).ok_or_else(|| format!("since: {since:?} is no version"))?;
        let binary = binary_version()?;
        if binary < needed {
            return Ok(Completion::ignored_with(format!(
                "needs {since}, the binary is {}.{}.{}",
                binary.0, binary.1, binary.2
            )));
        }
    }
    let plugin = fixture_plugin();
    if text.contains(FIXTURE_PLUGIN) && !plugin.is_file() {
        let missing = format!(
            "{} is not built: cargo build -p mq-bridge-plugin-fixture",
            plugin.display()
        );
        return ignored_or_failed(missing);
    }
    // Held until the scenario is over: one that needs services has them to itself.
    let mut running = None;
    if !scenario.requires.is_empty() {
        if !docker_runs() {
            let needed = scenario.requires.join(", ");
            return ignored_or_failed(format!("needs Docker for {needed}"));
        }
        running.insert(services()).provide(&scenario.requires)?;
    }

    let mut runner = Runner {
        dir: TestDir::new(),
        plugin,
        child: None,
        log: PathBuf::new(),
        command: String::new(),
        started: 0,
    };
    let result = runner.play(&scenario);
    let keep = result.is_err() || std::env::var_os("MQB_SCENARIO_KEEP").is_some();
    let dir = runner.dir.path().to_path_buf();
    if let Some(mut child) = runner.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let report = result.map_err(|(step, error)| runner.report(&scenario, step, &error));
    if keep {
        std::mem::forget(runner.dir);
        eprintln!("kept {}", dir.display());
    }
    report.map(|()| Completion::Completed).map_err(Failed::from)
}

/// Something the scenario needs is not there: ignored, or failed where CI wants every file run.
fn ignored_or_failed(missing: String) -> Result<Completion, Failed> {
    match std::env::var_os("MQB_SCENARIO_REQUIRE_ALL") {
        Some(_) => Err(missing.into()),
        None => Ok(Completion::ignored_with(missing)),
    }
}

/// The services this run started, by name. One that already ran is used and left alone.
struct Services(Vec<String>);

fn services() -> MutexGuard<'static, Services> {
    static SERVICES: Mutex<Services> = Mutex::new(Services(Vec::new()));
    SERVICES.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Services {
    /// Starts what is missing. What only earlier scenarios needed stops first, to save memory.
    fn provide(&mut self, names: &[String]) -> Result<(), String> {
        self.keep_only(names)?;
        for name in names {
            // The stacks share one Compose project, so another file's services count as orphans.
            let running = compose(name, &["ps", "--orphans=false", "-q"])?;
            if self.0.contains(name) || !running.is_empty() {
                continue;
            }
            // Before the start, so that a half-started service is removed too.
            self.0.push(name.clone());
            compose(name, &["up", "-d", "--wait", "--wait-timeout", "300"])?;
        }
        Ok(())
    }

    fn keep_only(&mut self, names: &[String]) -> Result<(), String> {
        // Tracked until it is down, so that the final cleanup tries again after a failure.
        while let Some(at) = self.0.iter().position(|name| !names.contains(name)) {
            compose(&self.0[at], &["down", "-v"])?;
            self.0.remove(at);
        }
        Ok(())
    }
}

fn docker_runs() -> bool {
    static RUNS: OnceLock<bool> = OnceLock::new();
    *RUNS.get_or_init(|| {
        let info = Command::new("docker").arg("info").output();
        info.is_ok_and(|output| output.status.success())
    })
}

/// Runs `docker compose` on the engine's stack of that name and returns its stdout.
fn compose(name: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../tests/integration/docker-compose")
        .join(format!("{name}.yml"));
    let output = Command::new("docker")
        .args(["compose", "-f"])
        .arg(&file)
        .args(args)
        .output()
        .map_err(|e| format!("docker compose: {e}"))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    Err(format!("docker compose {} for {name}: {error}", args[0]))
}

fn tests_another_binary() -> bool {
    std::env::var_os("MQB_TEST_BIN").is_some()
}

/// `major.minor.patch` of a version, without a pre-release or build suffix.
fn version(text: &str) -> Option<(u64, u64, u64)> {
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|part| part.parse().ok());
    let triple = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(triple)
}

/// The binary under test's version, from the last word of its `--version` line.
fn binary_version() -> Result<(u64, u64, u64), String> {
    static VERSION: OnceLock<Result<(u64, u64, u64), String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let output = cli()
                .arg("--version")
                .output()
                .map_err(|e| format!("run --version: {e}"))?;
            let text = String::from_utf8_lossy(&output.stdout);
            text.split_whitespace()
                .last()
                .and_then(version)
                .ok_or_else(|| format!("no version in {:?}", text.trim()))
        })
        .clone()
}

/// The fixture plugin next to the binary under test's build, or `MQB_SCENARIO_FIXTURE`.
fn fixture_plugin() -> PathBuf {
    if let Some(path) = std::env::var_os("MQB_SCENARIO_FIXTURE") {
        return path.into();
    }
    let name = format!(
        "{}mq_bridge_plugin_fixture{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let binary = Path::new(env!("CARGO_BIN_EXE_mq-bridge-app"));
    binary.with_file_name(name)
}

struct Runner {
    dir: TestDir,
    plugin: PathBuf,
    child: Option<Child>,
    log: PathBuf,
    /// The last command, as a shell line to run it by hand.
    command: String,
    started: usize,
}

impl Runner {
    fn play(&mut self, scenario: &Scenario) -> Result<(), (usize, String)> {
        for (name, seed) in &scenario.files {
            let body = match seed {
                Seed::Content(content) => self.expand(content),
                Seed::Rows(rows) => numbered(rows),
            };
            let path = self.dir.file(name);
            let folder = path.parent().expect("a seeded file has a folder");
            std::fs::create_dir_all(folder)
                .and_then(|()| std::fs::write(&path, body))
                .map_err(|e| (0, format!("write {name}: {e}")))?;
        }
        for (index, step) in scenario.steps.iter().enumerate() {
            self.step(step, &scenario.env)
                .map_err(|error| (index + 1, error))?;
        }
        let steps = scenario.steps.len();
        for expect in &scenario.expect {
            self.check(expect).map_err(|error| (steps + 1, error))?;
        }
        Ok(())
    }

    fn step(&mut self, step: &Step, env: &BTreeMap<String, String>) -> Result<(), String> {
        let actions = [
            step.run.is_some(),
            step.spawn.is_some(),
            step.wait_rows.is_some(),
            step.signal.is_some(),
            step.sleep_ms.is_some(),
        ];
        match actions.iter().filter(|set| **set).count() {
            0 if step.exit.is_some() => {}
            1 if step.exit.is_none() || step.run.is_some() => {}
            _ => {
                return Err(
                    "a step is one of run, spawn, wait_rows, signal, sleep_ms or exit".into(),
                );
            }
        }
        if let Some(args) = step.run.as_ref().or(step.spawn.as_ref()) {
            if self.child.is_some() {
                return Err("the process started before has not exited".into());
            }
            self.start(args, env)?;
        }
        if let Some(wait) = &step.wait_rows {
            self.wait_rows(wait)?;
        }
        if let Some(ms) = step.sleep_ms {
            std::thread::sleep(Duration::from_millis(ms));
        }
        if let Some(signal) = step.signal {
            self.signal(signal)?;
        }
        match (&step.exit, step.run.is_some()) {
            (Some(exit), _) => self.exit(exit),
            (None, true) => self.exit(&Exit::default()),
            (None, false) => Ok(()),
        }
    }

    fn expand(&self, text: &str) -> String {
        text.replace(DIR, &self.dir.path().to_string_lossy())
            .replace(FIXTURE_PLUGIN, &self.plugin.to_string_lossy())
    }

    fn start(&mut self, args: &[String], env: &BTreeMap<String, String>) -> Result<(), String> {
        self.started += 1;
        self.log = self.dir.file(&format!("run-{}.log", self.started));
        let log = File::create(&self.log).map_err(|e| format!("create log: {e}"))?;
        let both = log.try_clone().map_err(|e| format!("share log: {e}"))?;
        let mut command = cli();
        command
            .args(args.iter().map(|arg| self.expand(arg)))
            .current_dir(self.dir.path())
            .env("MQB_PLUGIN_DISCOVERY", "0")
            .env("NO_COLOR", "1")
            .envs(env.iter().map(|(key, value)| (key, self.expand(value))))
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(both);
        self.command = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|arg| shell_quote(&arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ");
        let child = command
            .spawn()
            .map_err(|e| format!("start the binary: {e}"))?;
        self.child = Some(child);
        Ok(())
    }

    fn wait_rows(&mut self, wait: &WaitRows) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(wait.within);
        loop {
            let lines = wait.files.iter().flat_map(|f| self.lines(f));
            let count = match wait.distinct {
                true => lines
                    .filter_map(|line| row_id(&line))
                    .collect::<HashSet<_>>()
                    .len(),
                false => lines.count(),
            };
            if count >= wait.at_least {
                return Ok(());
            }
            if let Some(child) = self.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                return Err(format!(
                    "the process exited with {status} at {count} of {} rows",
                    wait.at_least
                ));
            }
            if Instant::now() > deadline {
                return Err(format!(
                    "{count} of {} rows after {}s",
                    wait.at_least, wait.within
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn signal(&mut self, signal: Signal) -> Result<(), String> {
        let child = self.child.as_mut().ok_or("no process is running")?;
        // A finished but unreaped process still takes the signal, so ask first.
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!(
                "the process exited with {status} before the signal"
            ));
        }
        let name = format!("{signal:?}").to_uppercase();
        let status = std::process::Command::new("kill")
            .args(["-s", &name, &child.id().to_string()])
            .status()
            .map_err(|e| format!("kill -s {name}: {e}"))?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| format!("kill -s {name} exited with {status}"))
    }

    fn exit(&mut self, exit: &Exit) -> Result<(), String> {
        let mut child = self.child.take().ok_or("no process is running")?;
        let Some(status) = exit_within(&mut child, Duration::from_secs(exit.within)) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("still running after {}s", exit.within));
        };
        if !code_matches(&exit.code, status) {
            return Err(format!("exited with {status}, expected {:?}", exit.code));
        }
        let output = std::fs::read_to_string(&self.log).unwrap_or_default();
        if let Some(missing) = exit.output_contains.iter().find(|t| !output.contains(*t)) {
            return Err(format!("the output does not contain {missing:?}"));
        }
        if let Some(found) = exit.output_not.iter().find(|t| output.contains(*t)) {
            return Err(format!("the output contains {found:?}"));
        }
        Ok(())
    }

    fn lines(&self, file: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.file(file))
            .map(|body| body.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    fn check(&self, expect: &Expect) -> Result<(), String> {
        let mut ids = Vec::new();
        for file in &expect.files {
            let mut lines = self.lines(file);
            if let Some(header) = &expect.header {
                if lines.first() != Some(header) {
                    return Err(format!("{file} does not start with {header:?}"));
                }
                lines.remove(0);
                if let Some(at) = lines.iter().position(|line| line == header) {
                    return Err(format!("{file} repeats its header at row {}", at + 1));
                }
            }
            for (row, line) in lines.iter().enumerate() {
                ids.push(
                    row_id(line).ok_or_else(|| format!("{file} row {row}: no id in {line:?}"))?,
                );
            }
        }
        let files = expect.files.join(", ");
        let mut seen: HashMap<u64, usize> = HashMap::new();
        ids.iter().for_each(|id| *seen.entry(*id).or_default() += 1);
        let duplicates = ids.len() - seen.len();
        if duplicates > expect.max_duplicates {
            return Err(format!(
                "{files}: {duplicates} duplicate rows, at most {} allowed",
                expect.max_duplicates
            ));
        }
        if let Some(count) = expect.ids {
            let missing: Vec<u64> = (0..count).filter(|id| !seen.contains_key(id)).collect();
            if let Some(first) = missing.first() {
                return Err(format!(
                    "{files}: {} of {count} ids missing, the first {first}",
                    missing.len()
                ));
            }
            if let Some(stray) = seen.keys().find(|id| **id >= count) {
                return Err(format!("{files}: id {stray} was never written"));
            }
        }
        if expect.ordered
            && let Some(at) = ids.windows(2).position(|pair| pair[0] > pair[1])
        {
            return Err(format!(
                "{files}: id {} comes after {}",
                ids[at + 1],
                ids[at]
            ));
        }
        Ok(())
    }

    fn report(&self, scenario: &Scenario, step: usize, error: &str) -> String {
        let place = match step {
            0 => "seeding files".to_string(),
            s if s > scenario.steps.len() => "checking the expectations".to_string(),
            s => format!("step {s}"),
        };
        let output = std::fs::read_to_string(&self.log).unwrap_or_default();
        let tail: Vec<&str> = output.lines().rev().take(30).collect();
        format!(
            "{}\n{place}: {error}\n\nlast command, from {}:\n  {}\nlast 30 lines of its output:\n{}",
            scenario.description.trim(),
            self.dir.path().display(),
            self.command,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        )
    }
}

fn numbered(rows: &Rows) -> String {
    let mut body = if rows.csv {
        "id,name\n".to_string()
    } else {
        String::new()
    };
    for id in 0..rows.rows {
        if rows.csv {
            body.push_str(&format!("{id},row-{id}\n"));
        } else {
            body.push_str(&format!("{{\"id\":{id},\"name\":\"row-{id}\"}}\n"));
        }
    }
    body
}

fn row_id(line: &str) -> Option<u64> {
    let line = line.trim();
    if line.starts_with('{') {
        let value: serde_json::Value = serde_json::from_str(line).ok()?;
        return match &value["id"] {
            serde_json::Value::String(id) => id.parse().ok(),
            id => id.as_u64(),
        };
    }
    line.split(',').next()?.trim_matches('"').parse().ok()
}

fn code_matches(code: &Code, status: ExitStatus) -> bool {
    match code {
        Code::Exactly(expected) => status.code() == Some(*expected),
        Code::Word(CodeWord::Nonzero) => status.code().is_some_and(|code| code != 0),
        Code::Word(CodeWord::Killed) => status.code().is_none(),
    }
}

fn shell_quote(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./=:,@".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}
