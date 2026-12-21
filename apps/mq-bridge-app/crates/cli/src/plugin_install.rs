//  mq-bridge-app
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! `mqb plugin install`: fetches a plugin library from a GitHub release.
//!
//! `plugin-registry.json`, built into the binary, maps short names to repositories. Any
//! other plugin is named by its `owner/repo`.
//!
//! A release asset is `mq-bridge-<name>-<version>-<target>.tar.gz`, holding
//! `libmq_bridge_<name>` and any helper `libmq_bridge_<name>_*` next to it. The SHA-256
//! comes from the GitHub API, so it proves an intact download, not who built the archive.

use anyhow::{Context, Result, bail, ensure};
use mq_bridge_app::mq_bridge::plugin::{library_file_name, plugin_search_path, user_plugin_dir};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

/// Plugin name to `owner/repo` on GitHub.
const REGISTRY: &str = include_str!("../plugin-registry.json");
const ASSET_PREFIX: &str = "mq-bridge-";
/// Stays in the plugin directory: deleting it would let two installs lock different files.
const LOCK_FILE: &str = ".install.lock";
const RECORD_SUFFIX: &str = ".files";

/// Which plugin to install, from `name[@version]` or `owner/repo[@version]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSpec {
    name: String,
    repo: String,
    version: Option<String>,
}

fn registry() -> BTreeMap<String, String> {
    serde_json::from_str(REGISTRY).expect("a test parses the built-in registry")
}

impl FromStr for PluginSpec {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, String> {
        let (name, version) = match spec.split_once('@') {
            Some((name, version)) => (name, Some(version.trim_start_matches('v'))),
            None => (spec, None),
        };
        if !version.is_none_or(is_plain) {
            return Err("expected `name[@version]` or `owner/repo[@version]`".to_string());
        }
        let (name, repo) = match name.split_once('/') {
            Some((owner, repo)) if is_plain(owner) && is_plain(repo) => {
                // A registered repository need not be named after its plugin.
                let registered = registry()
                    .into_iter()
                    .find(|(_, known)| known.eq_ignore_ascii_case(name));
                let plugin = match registered {
                    Some((plugin, _)) => plugin,
                    None => repo.strip_prefix(ASSET_PREFIX).unwrap_or(repo).to_string(),
                };
                (plugin, name.to_string())
            }
            Some(_) => return Err("expected `owner/repo` on GitHub".to_string()),
            None => {
                let mut registry = registry();
                let Some(repo) = registry.remove(name) else {
                    let known: Vec<String> = registry.into_keys().collect();
                    return Err(format!(
                        "unknown plugin; use `owner/repo` or one of: {}",
                        known.join(", ")
                    ));
                };
                (name.to_string(), repo)
            }
        };
        Ok(Self {
            name,
            repo,
            version: version.map(str::to_string),
        })
    }
}

/// Whether `part` is safe as one segment of a URL or file name.
fn is_plain(part: &str) -> bool {
    !part.is_empty()
        && !part.starts_with('.')
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    /// `sha256:<hex>`; missing for assets uploaded before GitHub computed it.
    digest: Option<String>,
}

pub async fn install(spec: &PluginSpec) -> Result<()> {
    let dir = user_plugin_dir().context("found no home directory to install into")?;
    let client = reqwest::Client::builder()
        .user_agent("mqb")
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .build()?;

    let release = find_release(&client, spec).await?;
    let asset = pick_asset(&release, spec, &target()?)?;
    eprintln!(
        "downloading {} from {} {}",
        asset.name, spec.repo, release.tag_name
    );
    let archive = client
        .get(&asset.browser_download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await
        .with_context(|| format!("failed to download {}", asset.browser_download_url))?;
    let sha256 = verify_sha256(&archive, asset)?;

    let library = unpack(&archive, &spec.name, &dir)
        .with_context(|| format!("failed to install {}", asset.name))?;
    println!("installed {} (archive sha256 {sha256})", library.display());

    let file_name = library_file_name(&spec.name);
    let found = plugin_search_path()
        .into_iter()
        .map(|dir| dir.join(&file_name))
        .find(|path| path.is_file());
    if let Some(found) = found.filter(|found| *found != library) {
        eprintln!(
            "warning: {} is found first and will be used instead; remove it to use this one",
            found.display()
        );
    }
    Ok(())
}

async fn find_release(client: &reqwest::Client, spec: &PluginSpec) -> Result<Release> {
    // Repositories differ in whether a tag starts with `v`.
    let paths = match &spec.version {
        None => vec!["latest".to_string()],
        Some(version) => vec![format!("tags/{version}"), format!("tags/v{version}")],
    };
    for path in paths {
        let url = format!("https://api.github.com/repos/{}/releases/{path}", spec.repo);
        let mut request = client
            .get(&url)
            .header("accept", "application/vnd.github+json");
        if let Some(token) = std::env::var("GITHUB_TOKEN").ok().filter(|t| !t.is_empty()) {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            continue;
        }
        let body = response
            .error_for_status()
            .context("GitHub refused the request; GITHUB_TOKEN raises its rate limit")?
            .bytes()
            .await?;
        return serde_json::from_slice(&body).with_context(|| format!("unexpected reply: {url}"));
    }
    match &spec.version {
        Some(version) => bail!("{} has no release {version}", spec.repo),
        None => bail!("https://github.com/{} has no release", spec.repo),
    }
}

/// The target triple the release assets are named for.
fn target() -> Result<String> {
    let system = match std::env::consts::OS {
        "macos" => "apple-darwin",
        "linux" if cfg!(target_env = "musl") => "unknown-linux-musl",
        "linux" => "unknown-linux-gnu",
        "windows" => "pc-windows-msvc",
        other => bail!("no plugins are published for {other}"),
    };
    Ok(format!("{}-{system}", std::env::consts::ARCH))
}

fn pick_asset<'a>(release: &'a Release, spec: &PluginSpec, target: &str) -> Result<&'a Asset> {
    let prefix = format!("{ASSET_PREFIX}{}-", spec.name);
    let suffix = format!("-{target}.tar.gz");
    release
        .assets
        .iter()
        .find(|asset| asset.name.starts_with(&prefix) && asset.name.ends_with(&suffix))
        .with_context(|| {
            format!(
                "{} {} has no {prefix}<version>{suffix}",
                spec.repo, release.tag_name
            )
        })
}

fn verify_sha256(archive: &[u8], asset: &Asset) -> Result<String> {
    let expected = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .with_context(|| format!("GitHub lists no SHA-256 for {}", asset.name))?;
    let actual: String = Sha256::digest(archive)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    ensure!(
        actual.eq_ignore_ascii_case(expected),
        "{} has SHA-256 {actual}, but GitHub lists {expected}; nothing was installed",
        asset.name
    );
    Ok(actual)
}

/// Whether `file_name` is a shared library, given the platform's `suffix`. On Linux it may carry
/// a version, e.g. `libdemo.so.1.2`.
fn is_library(file_name: &str, suffix: &str) -> bool {
    let versioned = || {
        file_name.rsplit_once(".so.").is_some_and(|(_, version)| {
            version
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
    };
    file_name.ends_with(suffix) || (suffix == ".so" && versioned())
}

/// Puts the archive's shared libraries into `dir` and returns the plugin's own path.
/// They replace existing files only once all of them are unpacked.
fn unpack(archive: &[u8], name: &str, dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let staging = dir.join(format!(".install-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&staging)?;
    let result = unpack_via(&staging, archive, name, dir);
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn unpack_via(staging: &Path, archive: &[u8], name: &str, dir: &Path) -> Result<PathBuf> {
    let library = library_file_name(name);
    let stem = &library[..library.len() - std::env::consts::DLL_SUFFIX.len()];
    let mut files = Vec::new();
    let mut aliases = Vec::new();
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        // Only the file name is used, so no entry can point outside `staging`.
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_symlink())
            || !is_library(file_name, std::env::consts::DLL_SUFFIX)
        {
            continue;
        }
        ensure!(
            is_own(file_name, stem),
            "{file_name} is not named after the plugin, so it could replace another plugin's \
             library; a helper library must be named {stem}_<something>"
        );
        // Asks the file system, as it may ignore case.
        let staged = staging.join(file_name);
        ensure!(
            staged.symlink_metadata().is_err(),
            "the archive contains {file_name} more than once"
        );
        if kind.is_symlink() {
            let target = entry.link_name()?.unwrap_or_default();
            let target = target
                .to_str()
                .filter(|target| is_library(target, std::env::consts::DLL_SUFFIX))
                .filter(|target| {
                    Path::new(target).file_name() == Some(std::ffi::OsStr::new(target))
                })
                .with_context(|| format!("{file_name} links outside the archive"))?;
            symlink(target, &staged)?;
            aliases.push(file_name.to_string());
        } else {
            let mut file = std::fs::File::create(staged)?;
            std::io::copy(&mut entry.by_ref(), &mut file)?;
        }
        files.push(file_name.to_string());
    }
    for alias in &aliases {
        ensure!(
            staging.join(alias).is_file(),
            "{alias} links to a library the archive does not contain"
        );
    }
    ensure!(
        files.contains(&library),
        "the archive does not contain {library}"
    );
    // Held until return, so parallel installs cannot mix the files of two releases.
    let lock_path = dir.join(LOCK_FILE);
    let lock = std::fs::File::create(&lock_path)
        .with_context(|| format!("cannot create {}", lock_path.display()))?;
    lock.lock()
        .with_context(|| format!("cannot lock {}", lock_path.display()))?;
    let record = format!(".{stem}{RECORD_SUFFIX}");
    let owners = read_records(dir)?;
    let mut owned: Vec<String> = owners
        .iter()
        .filter(|(_, owner)| **owner == record)
        .map(|(file, _)| file.clone())
        .collect();
    for file in &files {
        let key = file.to_ascii_lowercase();
        let free = match owners.get(&key) {
            Some(owner) => *owner == record,
            None => *file == library || dir.join(file).symlink_metadata().is_err(),
        };
        ensure!(
            free,
            "{} was not installed by plugin {name}, so it is left alone; nothing was installed",
            dir.join(file).display()
        );
        if !owned.contains(&key) {
            owned.push(key);
        }
    }
    let staged_record = staging.join(&record);
    std::fs::write(&staged_record, owned.join("\n"))?;
    std::fs::rename(&staged_record, dir.join(&record))
        .with_context(|| format!("cannot write {}", dir.join(&record).display()))?;
    for file in &files {
        let target = dir.join(file);
        std::fs::rename(staging.join(file), &target).with_context(|| {
            format!(
                "cannot replace {}; the plugin may be partly updated, so stop every program \
                 that uses it and install it again",
                target.display()
            )
        })?;
    }
    Ok(dir.join(library))
}

/// Maps each file a plugin installed, in lower case, to the name of that plugin's record,
/// `.<stem>.files`. Helper `<stem>_x` and plugin `x`'s library may share a name, so a file is
/// replaced only by the plugin that recorded it.
fn read_records(dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut owners = BTreeMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let Some(record) = entry
            .file_name()
            .to_str()
            .filter(|name| name.starts_with('.') && name.ends_with(RECORD_SUFFIX))
            .map(str::to_string)
        else {
            continue;
        };
        let files = std::fs::read_to_string(entry.path())
            .with_context(|| format!("cannot read {}", entry.path().display()))?;
        for file in files.lines().filter(|file| !file.is_empty()) {
            owners.insert(file.to_ascii_lowercase(), record.clone());
        }
    }
    Ok(owners)
}

/// Whether `file_name` is the plugin's own library or one of its helpers, `<stem>_*`. Ignores
/// case, as the file system may.
fn is_own(file_name: &str, stem: &str) -> bool {
    file_name
        .get(..stem.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(stem))
        && file_name[stem.len()..].starts_with(['_', '.'])
}

#[cfg(unix)]
fn symlink(target: &str, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &str, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "a plugin archive for this platform must hold regular files, not symlinks",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(text: &str) -> PluginSpec {
        text.parse().expect("a valid plugin spec")
    }

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gzip);
        for (path, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, path, *content).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap()
    }

    fn temp_dir(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mqb-{test}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_spec_resolves_through_the_registry() {
        assert_eq!(spec("full").repo, "marcomq/mq-bridge");
        assert_eq!(spec("pulsar").version, None);
        assert_eq!(spec("pulsar@v0.3.0"), spec("pulsar@0.3.0"));
        let acme = spec("acme/mq-bridge-broker@1.0");
        assert_eq!(
            (&*acme.name, &*acme.repo),
            ("broker", "acme/mq-bridge-broker")
        );
        // A registered repository keeps its plugin name.
        assert_eq!(spec("marcomq/mq-bridge"), spec("full"));
        assert_eq!(spec("MarcoMQ/mq-bridge@2.0.0").name, "full");
        for bad in [
            "",
            "a/b/c",
            "../x",
            "a/..",
            "a/",
            "pulsar@",
            "pulsar@../y",
            "pulsar@1?y",
        ] {
            assert!(bad.parse::<PluginSpec>().is_err(), "{bad}");
        }
        let error = "nope".parse::<PluginSpec>().unwrap_err();
        assert!(error.contains("pulsar"), "{error}");
        assert!(registry().values().all(|repo| repo.split('/').count() == 2));
    }

    #[test]
    fn the_asset_must_match_name_and_target() {
        let names = [
            "mq-bridge-c-x86_64-unknown-linux-gnu.tar.gz",
            "mq-bridge-full-2.0.0-x86_64-unknown-linux-gnu.tar.gz.sha256",
            "mq-bridge-full-2.0.0-x86_64-unknown-linux-gnu.tar.gz",
        ];
        let release = Release {
            tag_name: "v2.0.0".into(),
            assets: names.map(|name| asset(name, None)).into(),
        };
        let target = "x86_64-unknown-linux-gnu";
        let found = pick_asset(&release, &spec("full"), target).unwrap();
        assert_eq!(found.name, names[2]);
        assert!(pick_asset(&release, &spec("full"), "aarch64-apple-darwin").is_err());
        assert!(pick_asset(&release, &spec("pulsar"), target).is_err());
    }

    fn asset(name: &str, digest: Option<&str>) -> Asset {
        Asset {
            name: name.into(),
            browser_download_url: String::new(),
            digest: digest.map(str::to_string),
        }
    }

    #[test]
    fn a_wrong_or_missing_checksum_is_refused() {
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let good = asset("a", Some(&format!("sha256:{sha256}")));
        assert_eq!(verify_sha256(b"abc", &good).unwrap(), sha256);
        assert!(verify_sha256(b"abd", &good).is_err());
        assert!(verify_sha256(b"abc", &asset("a", None)).is_err());
    }

    #[test]
    fn unpack_replaces_the_libraries_and_leaves_the_rest() {
        let dir = temp_dir("unpack");
        let library = library_file_name("demo");
        let helper = library_file_name("demo_go");
        std::fs::write(dir.join(&library), "old").unwrap();
        let data = archive(&[
            ("pkg/LICENSE-MIT", b"text"),
            (&format!("pkg/{library}"), b"new"),
            (&format!("pkg/{helper}"), b"helper"),
        ]);

        let installed = unpack(&data, "demo", &dir).unwrap();
        assert_eq!(std::fs::read(installed).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join(&helper)).unwrap(), b"helper");
        // Both libraries, the plugin's record and the lock file.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);

        // An archive without the plugin, or a broken one, must not touch what is there.
        let other = archive(&[(&library_file_name("other"), b"x")]);
        assert!(unpack(&other, "demo", &dir).is_err());
        assert!(unpack(&data[..data.len() / 2], "demo", &dir).is_err());
        let twice = archive(&[
            (&library, b"x"),
            (&format!("a/{helper}"), b"x"),
            (&format!("b/{helper}"), b"y"),
        ]);
        let error = unpack(&twice, "demo", &dir).unwrap_err().to_string();
        assert!(error.contains("more than once"), "{error}");
        assert_eq!(std::fs::read(dir.join(helper)).unwrap(), b"helper");
        assert_eq!(std::fs::read(dir.join(library)).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unpack_waits_for_another_install() {
        let dir = temp_dir("lock");
        let library = library_file_name("demo");
        let data = archive(&[(&library, b"new")]);
        let lock = std::fs::File::create(dir.join(LOCK_FILE)).unwrap();
        lock.lock().unwrap();
        std::thread::scope(|scope| {
            let install = scope.spawn(|| unpack(&data, "demo", &dir).unwrap());
            std::thread::sleep(Duration::from_millis(200));
            let published = dir.join(&library).exists();
            lock.unlock().unwrap();
            assert!(!published, "published while another install held the lock");
            assert!(install.join().unwrap().is_file());
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_libraries_named_after_the_plugin_are_installed() {
        let dir = temp_dir("own");
        let foreign = library_file_name("full");
        std::fs::write(dir.join(&foreign), "full").unwrap();
        for file in [
            foreign.clone(),
            foreign.replace("full", "FULL"),
            library_file_name("demox"),
        ] {
            let data = archive(&[(&library_file_name("demo"), b"x"), (&file, b"y")]);
            let error = unpack(&data, "demo", &dir).unwrap_err().to_string();
            assert!(
                error.contains("not named after the plugin"),
                "{file}: {error}"
            );
        }
        assert_eq!(std::fs::read(dir.join(&foreign)).unwrap(), b"full");
        assert!(!dir.join(library_file_name("demo")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_helper_never_replaces_another_plugins_library() {
        let dir = temp_dir("owner");
        let demo = library_file_name("demo");
        let shared = library_file_name("demo_go");
        let with_helper = |helper: &[u8]| archive(&[(&demo, b"demo"), (&shared, helper)]);
        unpack(&with_helper(b"v1"), "demo", &dir).unwrap();
        unpack(&with_helper(b"v2"), "demo", &dir).unwrap();
        assert_eq!(std::fs::read(dir.join(&shared)).unwrap(), b"v2");
        let plugin = archive(&[(&shared, b"plugin")]);
        let error = unpack(&plugin, "demo_go", &dir).unwrap_err().to_string();
        assert!(error.contains("not installed by plugin"), "{error}");
        assert_eq!(std::fs::read(dir.join(&shared)).unwrap(), b"v2");

        let dir2 = temp_dir("owner2");
        unpack(&plugin, "demo_go", &dir2).unwrap();
        let error = unpack(&with_helper(b"v1"), "demo", &dir2)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not installed by plugin"), "{error}");
        assert_eq!(std::fs::read(dir2.join(&shared)).unwrap(), b"plugin");
        assert!(!dir2.join(&demo).exists());
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(dir2).unwrap();
    }

    #[cfg(unix)]
    fn archive_with_link(library: &str, link: &str, target: &str) -> Vec<u8> {
        let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut tar = tar::Builder::new(gzip);
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        tar.append_data(&mut header, library, &b"new"[..]).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        tar.append_link(&mut header, link, target).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_library_in_the_archive_is_kept() {
        let dir = temp_dir("alias");
        let suffix = std::env::consts::DLL_SUFFIX;
        let versioned = format!("libmq_bridge_demo.1{suffix}");
        let library = library_file_name("demo");
        let data = archive_with_link(&versioned, &library, &versioned);
        let installed = unpack(&data, "demo", &dir).unwrap();
        assert!(installed.is_symlink());
        assert_eq!(std::fs::read(installed).unwrap(), b"new");

        let outside = format!("../{versioned}");
        let absolute = format!("/tmp/{versioned}");
        for target in [
            outside.as_str(),
            &absolute,
            "libmq_bridge_demo_missing.so",
            "LICENSE",
        ] {
            let data = archive_with_link(&versioned, &library, target);
            let error = unpack(&data, "demo", &dir).unwrap_err().to_string();
            assert!(
                error.contains("links outside") || error.contains("does not contain"),
                "{target}: {error}"
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn versioned_linux_libraries_are_libraries() {
        for name in ["libdemo.so", "libdemo_helper.so.1", "libdemo.so.1.2.3"] {
            assert!(is_library(name, ".so"), "{name}");
        }
        for name in [
            "libdemo.so.sha256",
            "libdemo.so.",
            "libdemo.so.1.debug",
            "so.1",
        ] {
            assert!(!is_library(name, ".so"), "{name}");
        }
        assert!(is_library("libdemo.1.dylib", ".dylib"));
        assert!(!is_library("libdemo.so.1", ".dylib"));
    }
}
