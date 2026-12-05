use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

fn replace_optional(content: &str, from: &str, to: &str, source_path: &Path) -> String {
    let count = content.matches(from).count();
    if count == 0 {
        println!("No patch target {from:?} in {source_path:?} (already API-compatible), skipping");
        return content.to_string();
    }
    println!("Patching {count} occurrence(s) of {from:?} in {source_path:?}");
    content.replacen(from, to, count)
}

/// Adapts Armature to the 2.0 `Metadata` type: `get` returns `&str` and iteration
/// yields `&str`, so `from_canonical` works on a `HashMap` copy instead.
fn patch_metadata_access(project_dir: &Path) {
    let source_path = project_dir.join("src/mq_bridge.rs");
    let content = fs::read_to_string(&source_path).expect("Failed to read mq_bridge.rs");
    let patches = [
        (
            "pub fn from_canonical(canonical: CanonicalMessage, default_topic: &str) -> Message {\n",
            "pub fn from_canonical(canonical: CanonicalMessage, default_topic: &str) -> Message {\n    \
             struct Legacy<P> { metadata: HashMap<String, String>, payload: P }\n    \
             let canonical = Legacy { metadata: canonical.metadata.into(), payload: canonical.payload };\n",
        ),
        ("Some(&\"test-topic\".to_string())", "Some(\"test-topic\")"),
        (
            "canonical.metadata.get(\"key\"), Some(&\"value\".to_string())",
            "canonical.metadata.get(\"key\"), Some(\"value\")",
        ),
        ("Some(&\"corr-123\".to_string())", "Some(\"corr-123\")"),
    ];
    let patched = patches.iter().fold(content, |text, (from, to)| {
        replace_optional(&text, from, to, &source_path)
    });
    fs::write(&source_path, patched).expect("Failed to write patched mq_bridge.rs");
}

#[test]
#[ignore = "Requires git, internet access, and takes time. Runs downstream integration tests."]
fn armature_messaging_test() {
    // External downstream compatibility check. This clones the Armature repo,
    // patches its mq-bridge usage, and runs its tests; keep it explicit opt-in.
    // Define paths: Use system temp dir to avoid locking/conflicts with local target dir
    let target_dir = env::temp_dir().join("mq_bridge_integration_test");
    let test_dir = target_dir.join("armature_test");

    // Clean up previous run
    if test_dir.exists() {
        fs::remove_dir_all(&test_dir).expect("Failed to clean up previous test run");
    }
    fs::create_dir_all(&test_dir).expect("Failed to create test directory");
    let test_dir = test_dir
        .canonicalize()
        .expect("Failed to canonicalize test dir");

    let repo_url = "https://github.com/pegasusheavy/armature.git";
    let branch = "develop";
    let subdirectory = "armature-messaging";

    println!("Cloning {} (branch: {})...", repo_url, branch);
    let status = Command::new("git")
        .args([
            "clone",
            "--depth",
            "1",
            "--filter=blob:none",
            "--no-checkout",
            "--branch",
            branch,
            repo_url,
            ".",
        ])
        .current_dir(&test_dir)
        .status()
        .expect("Failed to execute git clone");
    assert!(status.success(), "Failed to clone armature repo");

    let status = Command::new("git")
        .args(["sparse-checkout", "set", "--no-cone", "/*", "!/benchmarks"])
        .current_dir(&test_dir)
        .status()
        .expect("Failed to set sparse-checkout");
    assert!(status.success(), "Failed to set sparse-checkout");

    let status = Command::new("git")
        .args(["checkout"])
        .current_dir(&test_dir)
        .status()
        .expect("Failed to checkout");
    assert!(status.success(), "Failed to checkout armature repo");

    // Every workspace member is a submodule upstream, so a plain checkout leaves empty
    // gitlink directories and cargo cannot read the members listed in the root manifest.
    let status = Command::new("git")
        .args([
            "submodule",
            "update",
            "--init",
            "--depth",
            "1",
            "--filter=blob:none",
        ])
        .current_dir(&test_dir)
        .status()
        .expect("Failed to execute git submodule update");
    assert!(status.success(), "Failed to init armature submodules");

    let project_dir = test_dir.join(subdirectory);
    assert!(
        project_dir.exists(),
        "armature-messaging directory not found in cloned repo"
    );
    let project_dir = project_dir
        .canonicalize()
        .expect("Failed to canonicalize project dir");

    // Get absolute path to current mq-bridge
    let mq_bridge_path = env::current_dir()
        .expect("Failed to get current dir")
        .canonicalize()
        .expect("Failed to canonicalize path");

    // Patch dependency using cargo add to point to local version
    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    // Armature's lock pins versions below mq-bridge's floors (e.g. rdkafka-sys, uuid) and
    // `cargo add` keeps them, so resolve afresh as a downstream `cargo update` would.
    match fs::remove_file(test_dir.join("Cargo.lock")) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            panic!("Failed to remove armature's Cargo.lock: {error}")
        }
        _ => {}
    }
    println!(
        "Patching mq-bridge dependency to local path: {:?}",
        mq_bridge_path
    );
    let status = Command::new(&cargo_bin)
        .args([
            "add",
            "mq-bridge",
            "--path",
            mq_bridge_path.to_str().unwrap(),
        ])
        .current_dir(&project_dir)
        .status()
        .expect("Failed to execute cargo add");
    assert!(status.success(), "Failed to patch mq-bridge dependency");
    patch_metadata_access(&project_dir);

    println!(
        "Running armature-messaging tests in {:?} using {}...",
        project_dir, cargo_bin
    );
    assert!(project_dir.exists(), "Project directory missing");
    let status = Command::new(&cargo_bin)
        .arg("test")
        .arg("--features=mq-bridge")
        .arg("--")
        .arg("--ignored")
        .current_dir(&project_dir)
        .env("CARGO_TARGET_DIR", "target")
        .env_remove("RUSTC_WRAPPER")
        .status()
        .expect("Failed to execute cargo test");

    assert!(
        status.success(),
        "armature-messaging tests failed with local mq-bridge changes"
    );
}
