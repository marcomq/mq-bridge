//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

//! Finding an installed plugin from the endpoint name a route asked for.
//!
//! Discovery is off until the host opts in with [`enable_plugin_discovery`] or
//! [`DISCOVERY_VAR`]`=1`: a library loads no code it was not told about. The
//! `mq-bridge-app` CLI and desktop app opt in at startup.
//!
//! A `custom` endpoint whose name no factory is registered under is the trigger:
//! the searched directories are consulted for `libmq_bridge_<name>` first. Only a
//! name no library file is named for falls back to scanning every installed library,
//! since one library may provide several names. A host that lists what is installed
//! before any route asks calls [`discover_all_endpoint_plugins`].
//!
//! Loading a library runs its code, so a discovered one must pass
//! `check_trusted` first. A library loaded by explicit path is the caller's choice
//! and is not checked.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};

use super::{PluginInfo, load_discovered_plugins};

/// Set to `1`, `true`, `on` or `yes` to switch discovery on, or to `0`, `false`,
/// `off` or `no` to switch it off even where [`enable_plugin_discovery`] was called.
pub const DISCOVERY_VAR: &str = "MQB_PLUGIN_DISCOVERY";

/// Platform-separated list of directories searched ahead of the default ones.
pub const SEARCH_PATH_VAR: &str = "MQB_PLUGIN_DIR";

static DISCOVERY_REQUESTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Lets a `custom` endpoint or middleware name no factory provides be resolved
/// from the installed plugins on [`plugin_search_path`]. Off by default.
pub fn enable_plugin_discovery() {
    DISCOVERY_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a name may be resolved against the search path. Always `false` once
/// [`disable_plugin_loading`](super::disable_plugin_loading) was called.
pub fn discovery_enabled() -> bool {
    !super::plugin_loading_disabled()
        && discovery_enabled_from(
            std::env::var(DISCOVERY_VAR).ok().as_deref(),
            DISCOVERY_REQUESTED.load(std::sync::atomic::Ordering::SeqCst),
        )
}

fn discovery_enabled_from(value: Option<&str>, requested: bool) -> bool {
    match value
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("0" | "false" | "off" | "no") => false,
        Some("1" | "true" | "on" | "yes") => true,
        _ => requested,
    }
}

#[cfg(target_os = "windows")]
const LIBRARY_AFFIXES: (&str, &str) = ("mq_bridge_", ".dll");
#[cfg(target_os = "macos")]
const LIBRARY_AFFIXES: (&str, &str) = ("libmq_bridge_", ".dylib");
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const LIBRARY_AFFIXES: (&str, &str) = ("libmq_bridge_", ".so");

/// The file name a plugin providing `name` is expected to have.
pub fn library_file_name(name: &str) -> String {
    let (prefix, suffix) = LIBRARY_AFFIXES;
    format!("{prefix}{}{suffix}", name.replace('-', "_"))
}

/// Install prefixes searched when the environment does not name one, so a
/// Homebrew plugin is found by a binary installed somewhere else.
///
/// Homebrew's own prefix differs by architecture on macOS — `/opt/homebrew` on
/// Apple Silicon, `/usr/local` on Intel — and both are listed rather than gated
/// on `target_arch`, because an x86_64 build under Rosetta reports x86_64 while
/// the host's brew is in `/opt/homebrew`. Each costs one `stat`.
#[cfg(target_os = "macos")]
const DEFAULT_PREFIXES: &[&str] = &["/opt/homebrew", "/usr/local"];
#[cfg(target_os = "windows")]
const DEFAULT_PREFIXES: &[&str] = &[];
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const DEFAULT_PREFIXES: &[&str] = &["/home/linuxbrew/.linuxbrew", "/usr/local"];

/// Directories searched for a plugin library, nearest first.
pub fn plugin_search_path() -> Vec<PathBuf> {
    search_path_from(
        std::env::var_os(SEARCH_PATH_VAR).as_deref(),
        std::env::current_exe().ok().as_deref(),
        &environment_prefixes(),
        user_data_dir().as_deref(),
    )
}

/// Install prefixes to search besides the running binary's own: an activated
/// conda environment, Homebrew, and Homebrew's usual locations when its
/// `brew shellenv` is not in the environment (a service, a container).
fn environment_prefixes() -> Vec<PathBuf> {
    let mut prefixes: Vec<PathBuf> = ["CONDA_PREFIX", "HOMEBREW_PREFIX"]
        .iter()
        .filter_map(|var| non_empty_var(var))
        .map(PathBuf::from)
        .collect();
    prefixes.extend(DEFAULT_PREFIXES.iter().map(PathBuf::from));
    prefixes
}

/// Where an install prefix keeps a plugin library. `lib/mq-bridge` is the
/// convention; plain `lib` is where a brew formula or conda package puts a
/// library by default, and one exact file name is cheap to probe either way.
fn prefix_dirs(prefix: &Path) -> Vec<PathBuf> {
    let lib = prefix.join("lib");
    let mut dirs = vec![lib.join("mq-bridge"), lib];
    if cfg!(target_os = "windows") {
        dirs.push(prefix.join("Library").join("bin"));
    }
    dirs
}

fn search_path_from(
    configured: Option<&OsStr>,
    current_exe: Option<&Path>,
    prefixes: &[PathBuf],
    data_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(configured) = configured {
        dirs.extend(std::env::split_paths(configured).filter(|dir| !dir.as_os_str().is_empty()));
    }
    if let Some(bin) = current_exe.and_then(Path::parent) {
        dirs.push(bin.to_path_buf());
        // An installed layout splits `<prefix>/bin` from `<prefix>/lib`;
        // a build tree keeps the binary and the cdylib in one directory.
        if let Some(prefix) = bin.parent() {
            dirs.extend(prefix_dirs(prefix));
        }
    }
    dirs.extend(prefixes.iter().flat_map(|prefix| prefix_dirs(prefix)));
    if let Some(data) = data_dir {
        dirs.push(plugin_dir_in(data));
    }
    let mut seen = HashSet::new();
    dirs.retain(|dir| seen.insert(dir.clone()));
    dirs
}

/// This user's own plugin directory, the last one on [`plugin_search_path`]. It may not
/// exist yet; `None` if the environment names no home directory.
pub fn user_plugin_dir() -> Option<PathBuf> {
    user_data_dir().as_deref().map(plugin_dir_in)
}

fn plugin_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("mq-bridge").join("plugins")
}

fn user_data_dir() -> Option<PathBuf> {
    if let Some(xdg) = non_empty_var("XDG_DATA_HOME") {
        return Some(PathBuf::from(xdg));
    }
    if cfg!(target_os = "windows") {
        return non_empty_var("APPDATA").map(PathBuf::from);
    }
    non_empty_var("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
}

fn non_empty_var(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// Loads the plugin providing `name` from the search path.
///
/// `Ok(None)` means no installed library provides it, which is not an error on its own —
/// the caller reports the unresolved name, with [`search_path_hint`].
pub fn discover_endpoint_plugin(name: &str) -> anyhow::Result<Option<PluginInfo>> {
    if !discovery_enabled() {
        return Ok(None);
    }
    discover_endpoint_plugin_in(&plugin_search_path(), name)
}

/// [`discover_endpoint_plugin`] against an explicit list of directories.
///
/// An explicit call is not subject to [`DISCOVERY_VAR`], which switches off only
/// the search a route triggers by itself. Useful to a host that keeps plugins
/// somewhere it already knows, and to tests, which then need no process env.
pub fn discover_endpoint_plugin_in(
    dirs: &[PathBuf],
    name: &str,
) -> anyhow::Result<Option<PluginInfo>> {
    discover_plugin_in(dirs, name, PluginKind::Endpoint)
}

/// Loads the plugin providing the middleware `name` from the search path.
///
/// The middleware counterpart of [`discover_endpoint_plugin`], with the same
/// `Ok(None)` contract.
pub fn discover_middleware_plugin(name: &str) -> anyhow::Result<Option<PluginInfo>> {
    if !discovery_enabled() {
        return Ok(None);
    }
    discover_middleware_plugin_in(&plugin_search_path(), name)
}

/// [`discover_middleware_plugin`] against an explicit list of directories.
pub fn discover_middleware_plugin_in(
    dirs: &[PathBuf],
    name: &str,
) -> anyhow::Result<Option<PluginInfo>> {
    discover_plugin_in(dirs, name, PluginKind::Middleware)
}

/// [`discover_endpoint_plugin`], falling back to a scan of the whole search path:
/// one library may provide several names, such as `connect_mapping`.
pub(crate) fn discover_endpoint_plugin_or_scan(name: &str) -> anyhow::Result<()> {
    if discover_endpoint_plugin(name)?.is_none() {
        discover_all_endpoint_plugins();
    }
    Ok(())
}

/// The middleware counterpart of [`discover_endpoint_plugin_or_scan`].
pub(crate) fn discover_middleware_plugin_or_scan(name: &str) -> anyhow::Result<()> {
    if discover_middleware_plugin(name)?.is_none() {
        discover_all_endpoint_plugins();
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum PluginKind {
    Endpoint,
    Middleware,
}

impl PluginKind {
    fn as_str(self) -> &'static str {
        match self {
            PluginKind::Endpoint => "endpoint",
            PluginKind::Middleware => "middleware",
        }
    }

    fn provided_by(self, info: &PluginInfo) -> bool {
        match self {
            PluginKind::Endpoint => info.supports_consumer || info.supports_publisher,
            PluginKind::Middleware => info.supports_middleware,
        }
    }
}

fn discover_plugin_in(
    dirs: &[PathBuf],
    name: &str,
    kind: PluginKind,
) -> anyhow::Result<Option<PluginInfo>> {
    let kind_name = kind.as_str();
    let file_name = library_file_name(name);
    for dir in dirs {
        let candidate = dir.join(&file_name);
        if !candidate.is_file() {
            continue;
        }
        let infos = load_discovered(&candidate)
            .with_context(|| format!("{kind_name} `{name}` resolved to {}", candidate.display()))?;
        // The file name is a convention the library itself never sees, so a
        // mismatch is possible. It stays loaded, because unloading is not safe.
        let Some(info) = infos.iter().find(|info| info.name == name).cloned() else {
            // Every name it exports was taken already.
            let Some(first) = infos.first().map(|info| &info.name) else {
                return Ok(None);
            };
            return Err(anyhow!(
                "{} is named for {kind_name} `{name}` but provides `{first}`; it stays loaded for \
                 the life of the process. Rename the file to {} or ask for `{first}`.",
                candidate.display(),
                library_file_name(first),
            ));
        };
        // The loader refuses a library that provides neither, so it has the other.
        if !kind.provided_by(&info) {
            let other = match kind {
                PluginKind::Endpoint => PluginKind::Middleware,
                PluginKind::Middleware => PluginKind::Endpoint,
            };
            return Err(anyhow!(
                "{} provides the `{name}` {} but no `{name}` {kind_name}",
                candidate.display(),
                other.as_str(),
            ));
        }
        return Ok(Some(info));
    }
    Ok(None)
}

/// Loads the one installed library named for `name` (`libmq_bridge_<name>`) from
/// [`plugin_search_path`] and registers what it exports. Nothing else is loaded, and
/// it works whether or not discovery is on. Fails if no such library is installed.
pub fn load_installed_plugin(name: &str) -> anyhow::Result<Vec<PluginInfo>> {
    let file_name = library_file_name(name);
    let dirs = plugin_search_path();
    let Some(path) = dirs
        .iter()
        .map(|dir| dir.join(&file_name))
        .find(|path| path.is_file())
    else {
        let searched: Vec<String> = dirs.iter().map(|dir| dir.display().to_string()).collect();
        return Err(anyhow!(
            "plugin `{name}` is not installed: no {file_name} in {} ({SEARCH_PATH_VAR} adds a \
             directory)",
            searched.join(", ")
        ));
    };
    load_discovered(&path).with_context(|| format!("plugin `{name}` from {}", path.display()))
}

/// Loads every plugin library installed on the search path, so a host can list
/// them before any route asks. Off when [`DISCOVERY_VAR`] says so.
pub fn discover_all_endpoint_plugins() -> Vec<PluginInfo> {
    if !discovery_enabled() {
        return Vec::new();
    }
    discover_all_endpoint_plugins_in(&plugin_search_path())
}

/// [`discover_all_endpoint_plugins`] against an explicit list of directories.
///
/// The first directory wins for a file name. A name already registered — compiled in, or
/// loaded before — is skipped, but the library's other names still load. A file that does not
/// export the plugin entry point, such as a plugin's own helper library, is never
/// opened. One that fails `check_trusted` or fails to load is logged and skipped.
pub fn discover_all_endpoint_plugins_in(dirs: &[PathBuf]) -> Vec<PluginInfo> {
    let (prefix, suffix) = LIBRARY_AFFIXES;
    let mut seen = HashSet::new();
    let mut infos = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        files.sort();
        for path in files {
            let Some(stem) = path
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|name| name.strip_prefix(prefix)?.strip_suffix(suffix))
            else {
                continue;
            };
            if !seen.insert(stem.to_owned())
                || !path.is_file()
                || super::loaded_from(&path).is_some()
            {
                continue;
            }
            match exports_plugin_entry(&path) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(error) => {
                    tracing::warn!(path = %path.display(), "skipping plugin library: {error:#}");
                    continue;
                }
            }
            match load_discovered(&path) {
                Ok(loaded) => infos.extend(loaded),
                Err(error) => {
                    tracing::warn!(path = %path.display(), "skipping plugin library: {error:#}")
                }
            }
        }
    }
    infos
}

/// Loads a library found on the search path, after [`check_trusted`], and logs
/// its path and SHA-256 so every library loaded without being named is on record.
fn load_discovered(path: &Path) -> anyhow::Result<Vec<PluginInfo>> {
    if let Some(infos) = super::loaded_from(path) {
        return Ok(infos);
    }
    check_trusted(path)?;
    let sha256 = sha256_hex(path).with_context(|| format!("failed to read {}", path.display()))?;
    let infos = load_discovered_plugins(path)?;
    let names: Vec<&str> = infos.iter().map(|info| info.name.as_str()).collect();
    tracing::info!(path = %path.display(), %sha256, endpoints = ?names, "loaded discovered plugin library");
    Ok(infos)
}

fn sha256_hex(path: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Refuses a library another user could have planted. The file and every directory
/// above it, symlinks resolved, must belong to this user or root, and none may be
/// world-writable unless it is a sticky directory like `/tmp`. Group write is allowed:
/// Homebrew's `lib` is `775`. Running as root, only root-owned files pass.
#[cfg(unix)]
fn check_trusted(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    let real = std::fs::canonicalize(path)
        .with_context(|| format!("failed to resolve {}", path.display()))?;
    for component in real.ancestors() {
        let metadata = std::fs::metadata(component)
            .with_context(|| format!("failed to stat {}", component.display()))?;
        let owner = metadata.uid();
        let problem = if owner != euid && owner != 0 {
            Some(format!(
                "is owned by uid {owner}, not by this user (uid {euid}) or root"
            ))
        } else if metadata.mode() & 0o002 != 0
            && !(metadata.is_dir() && metadata.mode() & 0o1000 != 0)
        {
            Some("is world-writable".to_string())
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(anyhow!(
                "refusing to load discovered plugin {}: {} {problem}. Fix its ownership or \
                 permissions, or load it by path to trust it explicitly",
                path.display(),
                component.display(),
            ));
        }
    }
    Ok(())
}

/// Windows has no uid and mode to check; see docs/PLUGINS.md.
#[cfg(not(unix))]
fn check_trusted(_path: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Reads the export table only, so a library that is not a plugin runs no code.
fn exports_plugin_entry(path: &Path) -> anyhow::Result<bool> {
    use object::{Object, ReadCache};
    let entry = &crate::support::plugin_abi::MQB_PLUGIN_ENTRY_SYMBOL
        [..crate::support::plugin_abi::MQB_PLUGIN_ENTRY_SYMBOL.len() - 1];
    let cache = ReadCache::new(std::fs::File::open(path)?);
    let file = object::File::parse(&cache).context("not a readable shared library")?;
    for export in file.exports()? {
        let export = export?;
        let name = export.name();
        let Some(name) = name.name() else {
            continue;
        };
        // Mach-O prefixes C symbols with an underscore.
        if name == entry || name.strip_prefix(b"_") == Some(entry) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where an unresolved endpoint name was looked for, to append to that error.
pub fn search_path_hint(name: &str) -> String {
    if super::plugin_loading_disabled() {
        return "plugin loading is disabled in this process".to_string();
    }
    if !discovery_enabled() {
        return format!(
            "load its plugin with load_installed_plugin(\"{name}\") or by path, or turn \
             plugin discovery on with enable_plugin_discovery() or {DISCOVERY_VAR}=1"
        );
    }
    searched_hint(name)
}

fn searched_hint(name: &str) -> String {
    let file_name = library_file_name(name);
    // The path spans several install prefixes, most of which exist on no one
    // machine; a directory that is not there tells the reader nothing.
    let dirs = plugin_search_path()
        .iter()
        .filter(|dir| dir.is_dir())
        .map(|dir| dir.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if dirs.is_empty() {
        return format!("no {file_name} on the plugin search path ({SEARCH_PATH_VAR} adds to it)");
    }
    format!("no {file_name} in {dirs}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_name_is_the_endpoint_name_with_the_platform_decoration() {
        let name = library_file_name("connect");
        assert!(name.contains("mq_bridge_connect"), "{name}");
        if cfg!(target_os = "windows") {
            assert_eq!(name, "mq_bridge_connect.dll");
        } else if cfg!(target_os = "macos") {
            assert_eq!(name, "libmq_bridge_connect.dylib");
        } else {
            assert_eq!(name, "libmq_bridge_connect.so");
        }
    }

    /// An endpoint name is free to contain `-`; a library name is not.
    #[test]
    fn a_hyphenated_endpoint_name_becomes_an_underscored_library_name() {
        assert!(library_file_name("ibm-mq").contains("mq_bridge_ibm_mq"));
    }

    #[test]
    fn the_configured_directory_comes_before_the_default_ones() {
        let dirs = search_path_from(
            Some(OsStr::new("/opt/first")),
            Some(Path::new("/usr/local/bin/mqb")),
            &[],
            Some(Path::new("/home/u/.local/share")),
        );

        assert_eq!(dirs.first(), Some(&PathBuf::from("/opt/first")));
        assert_eq!(
            dirs.last(),
            Some(&PathBuf::from("/home/u/.local/share/mq-bridge/plugins"))
        );
    }

    /// The installed layout is the reason the binary's own directory is not enough.
    #[test]
    fn the_search_path_covers_the_sibling_lib_directory_of_an_installed_binary() {
        let dirs = search_path_from(None, Some(Path::new("/opt/homebrew/bin/mqb")), &[], None);

        assert!(
            dirs.contains(&PathBuf::from("/opt/homebrew/lib/mq-bridge")),
            "{dirs:?}"
        );
        assert!(
            dirs.contains(&PathBuf::from("/opt/homebrew/lib")),
            "{dirs:?}"
        );
    }

    /// A conda environment or a Homebrew prefix reaches a plugin the running
    /// binary is not installed beside — `python` in a venv, `cargo run`, a container.
    #[test]
    fn a_prefix_from_the_environment_is_searched_besides_the_binary_s_own() {
        let dirs = search_path_from(
            None,
            Some(Path::new("/home/u/.venv/bin/python")),
            &[PathBuf::from("/opt/conda/envs/etl")],
            None,
        );

        assert!(
            dirs.contains(&PathBuf::from("/opt/conda/envs/etl/lib/mq-bridge")),
            "{dirs:?}"
        );
        assert!(
            dirs.contains(&PathBuf::from("/opt/conda/envs/etl/lib")),
            "{dirs:?}"
        );
        let binary_lib = dirs
            .iter()
            .position(|d| d == Path::new("/home/u/.venv/lib"));
        let prefix_lib = dirs
            .iter()
            .position(|d| d == Path::new("/opt/conda/envs/etl/lib"));
        assert!(binary_lib < prefix_lib, "{dirs:?}");
    }

    /// Homebrew exports `HOMEBREW_PREFIX` from a shell profile, so a service or a
    /// container has to fall back to where it actually installs.
    #[test]
    fn homebrew_is_searched_without_its_shellenv() {
        let prefixes = environment_prefixes();

        // Both macOS prefixes, whatever this build's architecture: the host's
        // brew is not necessarily the one a `target_arch` cfg would pick.
        if cfg!(target_os = "macos") {
            assert!(
                prefixes.contains(&PathBuf::from("/opt/homebrew")),
                "{prefixes:?}"
            );
        }
        if !cfg!(target_os = "windows") {
            assert!(
                prefixes.contains(&PathBuf::from("/usr/local")),
                "{prefixes:?}"
            );
        }
    }

    #[test]
    fn a_directory_named_twice_is_searched_once() {
        let dirs = search_path_from(
            Some(OsStr::new("/usr/local/bin")),
            Some(Path::new("/usr/local/bin/mqb")),
            &[PathBuf::from("/usr/local")],
            None,
        );

        for once in [
            "/usr/local/bin",
            "/usr/local/lib",
            "/usr/local/lib/mq-bridge",
        ] {
            // `Path`, not the raw string: a joined directory spells its
            // separator the platform's way.
            let once = Path::new(once);
            assert_eq!(
                dirs.iter().filter(|d| d.as_path() == once).count(),
                1,
                "{} in {dirs:?}",
                once.display()
            );
        }
    }

    #[test]
    fn an_empty_search_path_entry_is_not_the_current_directory() {
        let dirs = search_path_from(Some(OsStr::new("")), None, &[], None);

        assert!(dirs.is_empty(), "{dirs:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_library_anyone_could_have_written_is_not_trusted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join(library_file_name("trusted"));
        std::fs::write(&library, b"").unwrap();
        let set_mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };

        check_trusted(&library).expect("a private file of this user's");

        set_mode(&library, 0o666);
        let error = check_trusted(&library).expect_err("world-writable file");
        assert!(format!("{error:#}").contains("world-writable"), "{error:#}");

        set_mode(&library, 0o644);
        set_mode(dir.path(), 0o777);
        let error = check_trusted(&library).expect_err("world-writable directory");
        assert!(format!("{error:#}").contains("world-writable"), "{error:#}");

        // Like /tmp: others may add files, but not replace this user's.
        set_mode(dir.path(), 0o1777);
        check_trusted(&library).expect("a sticky directory");
        set_mode(dir.path(), 0o700);
    }

    #[test]
    fn discovery_is_off_until_the_host_or_the_environment_asks() {
        assert!(!discovery_enabled_from(None, false));
        assert!(discovery_enabled_from(None, true));
        for on in ["1", "true", "on", "yes", " ON "] {
            assert!(discovery_enabled_from(Some(on), false), "{on}");
        }
        for off in ["0", "false", "off", "no", " OFF "] {
            assert!(!discovery_enabled_from(Some(off), true), "{off}");
        }
    }

    #[test]
    fn with_discovery_off_the_hint_names_both_ways_to_load() {
        let hint = search_path_hint("connect");

        assert!(
            hint.contains("load_installed_plugin(\"connect\")"),
            "{hint}"
        );
        assert!(hint.contains("enable_plugin_discovery()"), "{hint}");
    }

    #[test]
    fn nothing_is_discovered_for_a_name_with_no_library() {
        let found = discover_endpoint_plugin("a-name-no-library-is-installed-for").unwrap();

        assert!(found.is_none());
    }

    /// The path spans install prefixes that exist on no one machine, so the hint
    /// names only the directories the reader can actually go and look in.
    #[test]
    fn the_hint_lists_only_directories_that_exist() {
        let name = "a-name-no-library-is-installed-for";
        let hint = searched_hint(name);

        assert!(hint.contains(&library_file_name(name)), "{hint}");
        for dir in plugin_search_path() {
            let listed = hint.contains(&dir.display().to_string());
            assert_eq!(listed, dir.is_dir(), "{} in: {hint}", dir.display());
        }
    }
}
