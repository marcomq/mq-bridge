//! The library reads no environment variables for config values: `${env:VAR}` in a config is the
//! app's job. Only process settings, plugin discovery and cloud credentials may read the
//! environment, and each such read is listed here, so a new one has to be added on purpose.

use std::path::Path;

/// `(file, argument of env::var/var_os/vars/vars_os)`, test code excluded.
const ALLOWED: &[(&str, &str)] = &[
    ("src/canonical_message.rs", "\"MQB_SOURCE_METADATA\""),
    ("src/canonical_message.rs", "\"MQB_ID_HASH\""),
    // The object_store credential chain (AWS_*, GOOGLE_*, AZURE_*), as its `from_env` does.
    ("src/checkpoint.rs", ""),
    ("src/endpoints/http.rs", "\"MQ_BRIDGE_HTTP_REUSEPORT\""),
    ("src/endpoints/ibm_mq.rs", "\"MQB_IBM_MQ_LIB\""),
    ("src/endpoints/ibm_mq.rs", "\"MQ_INSTALLATION_PATH\""),
    ("src/endpoints/ibm_mq.rs", "CHILD"),
    ("src/endpoints/kafka.rs", "\"MQ_BRIDGE_KAFKA_PREFETCH\""),
    (
        "src/endpoints/kafka.rs",
        "\"MQ_BRIDGE_KAFKA_PREFETCH_BYTES\"",
    ),
    (
        "src/endpoints/kafka.rs",
        "\"MQ_BRIDGE_DRAIN_JOIN_TIMEOUT_MS\"",
    ),
    ("src/endpoints/memory/transport.rs", "\"XDG_RUNTIME_DIR\""),
    ("src/endpoints/websocket.rs", "WEBSOCKET_REUSEPORT_ENV"),
    ("src/endpoints/websocket.rs", "WEBSOCKET_ACCEPT_WORKERS_ENV"),
    // A curve.secret_key written as `${env:VAR}`, as the encryption key does.
    ("src/endpoints/zeromq/omq.rs", "var"),
    ("src/plugin/crash.rs", "\"MQB_PLUGIN_CRASH_HANDLER\""),
    ("src/plugin/crash.rs", "\"MQB_PLUGIN_CRASH_REPORT\""),
    ("src/plugin/crash.rs", "CHILD"),
    ("src/plugin/discovery.rs", "DISCOVERY_VAR"),
    ("src/plugin/discovery.rs", "SEARCH_PATH_VAR"),
    // HOME / APPDATA for the default plugin folder.
    ("src/plugin/discovery.rs", "name"),
    ("src/plugin/sdk.rs", "\"MQB_PLUGIN_WORKER_THREADS\""),
    ("src/plugin/sdk.rs", "\"MQB_PLUGIN_CALL_TIMEOUT_SECS\""),
    ("src/support/config_schema.rs", "VALIDATE_VAR"),
    // An encryption key written as `${env:VAR}`: the config names the variable itself.
    ("src/support/crypto.rs", "var"),
    ("src/traits.rs", "\"MQ_BRIDGE_DRAIN_IDLE_TIMEOUT_MS\""),
];

const TEST_FILES: &[&str] = &[
    "tests.rs",
    "test_utils.rs",
    "test_support.rs",
    "random_tests.rs",
];

fn reads(dir: &Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.is_dir() {
            if name != "tests" {
                reads(&path, found);
            }
            continue;
        }
        if !name.ends_with(".rs") || TEST_FILES.contains(&name) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        let file = path.to_str().unwrap().replace('\\', "/");
        for call in ["env::var(", "env::var_os(", "env::vars(", "env::vars_os("] {
            for (at, _) in code.match_indices(call) {
                let rest = &code[at + call.len()..];
                let argument = &rest[..rest.find(')').unwrap()];
                found.push((file.clone(), argument.trim().to_owned()));
            }
        }
    }
}

#[test]
fn the_library_reads_only_the_listed_environment_variables() {
    let mut found = Vec::new();
    reads(Path::new("src"), &mut found);
    let unexpected: Vec<_> = found
        .iter()
        .filter(|(file, argument)| !ALLOWED.contains(&(file.as_str(), argument.as_str())))
        .collect();
    assert!(
        unexpected.is_empty(),
        "the library must not read environment variables for config values (the app expands \
         `${{env:VAR}}`); a new process setting goes into ALLOWED: {unexpected:?}"
    );
    let stale: Vec<_> = ALLOWED
        .iter()
        .filter(|(file, argument)| !found.iter().any(|(f, a)| f == file && a == argument))
        .collect();
    assert!(
        stale.is_empty(),
        "no longer read, remove from ALLOWED: {stale:?}"
    );
}
