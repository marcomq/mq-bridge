# CLI scenarios

Each `.yaml` file here is one test of the built binary: it seeds files, runs steps
(start the CLI, wait for rows, send a signal, wait for the exit) and then checks what
landed. `crates/cli/tests/scenarios.rs` runs them, one test per file:

```sh
# from the repository root (see apps/mq-bridge-app/AGENTS.md for why)
cargo test --manifest-path apps/mq-bridge-app/Cargo.toml -p mq-bridge-app --test scenarios
cargo test --manifest-path apps/mq-bridge-app/Cargo.toml -p mq-bridge-app --test scenarios -- kill9
```

A failure prints the scenario's description, the step, the last command as a shell line
and the end of its output, and keeps the scenario's directory. `MQB_SCENARIO_KEEP=1` keeps
every directory. `MQB_TEST_BIN` runs the files against another binary, such as a release
or an older version; `MQB_TEST_PLUGIN` loads plugins as in the other CLI tests.

Comparing releases: run the files against the old binary and read the failures. A
scenario that needs a config key, flag or syntax the old release lacks carries `since`, so
it is reported as ignored there (`since` applies only with `MQB_TEST_BIN`: the binary built
here has everything its tree has); a scenario without it that fails on the old release shows
behaviour that changed since.

```sh
MQB_TEST_BIN=/path/to/mq-bridge-app-1.7.0 cargo test --manifest-path apps/mq-bridge-app/Cargo.toml -p mq-bridge-app --test scenarios
```

Scenarios using `{{fixture_plugin}}` need `cargo build -p mq-bridge-plugin-fixture` (from
the repository root) first; without it they are ignored, or fail with
`MQB_SCENARIO_REQUIRE_ALL=1`, as CI sets.

Scenarios with `requires` need Docker; without it they are ignored, or fail with
`MQB_SCENARIO_REQUIRE_ALL=1`. The runner starts each service from
`tests/integration/docker-compose/<name>.yml` and stops it again. Such scenarios run one at a
time. A service that is already running is used and left running, so write tables with
`--load-mode replace` (rows of an earlier run may still be there) and don't expect a generated
`id`, which goes on counting.

To turn a bug report into a test, write it down here first, see it fail, then fix it.

The scenarios run on Unix only: elsewhere they are reported as ignored.

## Format

Unknown keys are an error. Add a key to the runner only when a scenario needs it, and to
`scenario.schema.json` with it. Each file starts with
`# yaml-language-server: $schema=../scenario.schema.json`, which gives editors that schema
instead of one they would guess from the folder name.

```yaml
description: |            # what the scenario proves; printed when it fails
  ...
since: "2.0.0"            # first release with what it needs; older binaries skip it
requires: [postgres]      # services to start in Docker, named like their Compose files
env:                      # set for every command
  MQB_PLUGIN_CALL_TIMEOUT_SECS: "1"
files:                    # written into the scenario's directory before the first step, with their folders
  in.jsonl: {rows: 2000}  # {"id":0,"name":"row-0"} ... one per line
  in.csv: {rows: 10, csv: true}   # id,name header, then 0,row-0 ...
  config.yaml: |          # literal content
    routes: ...
steps:                    # each step is one of:
  - run: [copy, --from, ..., --drain]   # start the binary, wait for it to exit
    exit: {code: 0}                     # optional, the default
  - spawn: [--no-ui, --config, config.yaml]   # start it and go on
  - wait_rows: {files: [out.jsonl], at_least: 300, within: 60}   # distinct: true counts ids, not lines
  - sleep_ms: 500
  - signal: TERM          # TERM, INT or KILL, to the spawned process
  - exit:                 # wait for the spawned process
      code: 0             # a number, `nonzero`, or `killed` (ended by a signal)
      within: 60          # seconds
      output_contains: [...]   # stdout and stderr together
      output_not: [...]
expect:                   # after the last step; lines are rows, a row's id is its JSON
  - files: [out.csv, dlq.csv]   # `id` or first CSV field; files read together
    ids: 2000             # each id below 2000 at least once, and no other
    max_duplicates: 0     # the default
    ordered: false        # ids never go down from one row to the next
    header: id,name       # each file starts with it, and never repeats it
```

Arguments, `env` values and file contents may use `{{dir}}`, the scenario's directory (also the
working directory of every command), and `{{fixture_plugin}}`, the path of the fixture
plugin library. Plugin discovery is off (`MQB_PLUGIN_DISCOVERY=0`), so only plugins named
with `--plugin` load.

What `cli_copy_test.rs` and the other CLI tests already cover is not repeated here.
