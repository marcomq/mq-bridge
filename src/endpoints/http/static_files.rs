//  mq-bridge
//  © Copyright 2026, by Marco Mengelkoch
//  Licensed under MIT OR Apache-2.0, see LICENSE file for more details
//  git clone https://github.com/marcomq/mq-bridge

use super::{HTTP_STATUS_CODE, guess_content_type};
use crate::CanonicalMessage;
use arc_swap::ArcSwap;
use bytes::Bytes;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_REVALIDATE_AFTER: Duration = Duration::from_secs(1);
const DEFAULT_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_FILES: usize = 1024;

/// Serves the files of a directory as HTTP replies from a handler, with an in-memory cache.
///
/// A cached file is compared with the one on disk at most once per
/// [`revalidate interval`](Self::with_revalidate_after) (default 1 s), so a replaced or deleted
/// file may still be served for that long.
///
/// ```no_run
/// use mq_bridge::CanonicalMessage;
/// use mq_bridge::endpoints::http::{HttpRequestExt, StaticFiles};
///
/// async fn handle(files: &StaticFiles, msg: CanonicalMessage) -> CanonicalMessage {
///     let path = msg.http_path().strip_prefix("/static/").unwrap_or("");
///     files.serve(path, msg.accepts_gzip()).await
/// }
/// ```
pub struct StaticFiles {
    root: PathBuf,
    revalidate_after: Duration,
    max_cache_bytes: usize,
    started: Instant,
    cache: ArcSwap<Cache>,
}

#[derive(Clone, Default)]
struct Cache {
    /// Files by requested path, for clients without (0) and with (1) gzip support.
    files: [HashMap<Box<str>, Arc<CachedFile>>; 2],
    bytes: usize,
}

struct CachedFile {
    body: Bytes,
    version: FileVersion,
    /// Milliseconds since `StaticFiles::started`.
    checked_at: AtomicU64,
}

/// Identifies the contents of a file without reading them.
#[derive(Clone, PartialEq, Eq)]
struct FileVersion {
    gzip: bool,
    len: u64,
    modified: Option<SystemTime>,
    /// Inode and change time: catches a replacement that keeps length and modification time.
    #[cfg(unix)]
    unix: (u64, i64, i64),
}

enum Lookup {
    Reply(CanonicalMessage),
    Check(DiskCheck),
}

/// A request that needs the disk: the file is not cached, or is due for a comparison.
struct DiskCheck {
    full_path: PathBuf,
    cached: Option<Arc<CachedFile>>,
    checked_at: u64,
}

impl DiskCheck {
    fn known_version(&self) -> Option<FileVersion> {
        self.cached.as_ref().map(|file| file.version.clone())
    }
}

enum Loaded {
    Unchanged,
    Changed(Bytes, FileVersion),
    Missing,
}

impl StaticFiles {
    /// Serves the files below `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            revalidate_after: DEFAULT_REVALIDATE_AFTER,
            max_cache_bytes: DEFAULT_MAX_CACHE_BYTES,
            started: Instant::now(),
            cache: ArcSwap::default(),
        }
    }

    /// How long a cached file is served before it is compared with the disk again.
    pub fn with_revalidate_after(mut self, interval: Duration) -> Self {
        self.revalidate_after = interval;
        self
    }

    /// Upper limit for the cached contents (default 64 MiB). `0` turns the cache off.
    pub fn with_max_cache_bytes(mut self, bytes: usize) -> Self {
        self.max_cache_bytes = bytes;
        self
    }

    /// Replies with the file at `path`, relative to the root, or with a 404.
    ///
    /// With `accepts_gzip`, an existing `<path>.gz` is sent instead. `path` is used as it is,
    /// without percent-decoding. Absolute paths and paths with `..` get a 404. Symbolic links
    /// are followed, also out of the root.
    pub async fn serve(&self, path: &str, accepts_gzip: bool) -> CanonicalMessage {
        let check = match self.lookup(path, accepts_gzip) {
            Lookup::Reply(reply) => return reply,
            Lookup::Check(check) => check,
        };
        let (full_path, known) = (check.full_path.clone(), check.known_version());
        let loaded =
            tokio::task::spawn_blocking(move || load(&full_path, accepts_gzip, known.as_ref()))
                .await
                .unwrap_or(Loaded::Missing);
        self.finish(path, accepts_gzip, check, loaded)
    }

    /// Like [`serve`](Self::serve), for synchronous code: reads the file on the calling thread.
    pub fn serve_blocking(&self, path: &str, accepts_gzip: bool) -> CanonicalMessage {
        match self.lookup(path, accepts_gzip) {
            Lookup::Reply(reply) => reply,
            Lookup::Check(check) => {
                let known = check.known_version();
                let loaded = load(&check.full_path, accepts_gzip, known.as_ref());
                self.finish(path, accepts_gzip, check, loaded)
            }
        }
    }

    fn lookup(&self, path: &str, accepts_gzip: bool) -> Lookup {
        let cached = self.cache.load().files[accepts_gzip as usize]
            .get(path)
            .cloned();
        if let Some(file) = &cached
            && !self.claim_check(file)
        {
            return Lookup::Reply(reply(path, file.body.clone(), file.version.gzip));
        }
        if !is_below_root(path) {
            return Lookup::Reply(not_found());
        }
        Lookup::Check(DiskCheck {
            full_path: self.root.join(path),
            cached,
            checked_at: self.now_ms(),
        })
    }

    fn finish(
        &self,
        path: &str,
        accepts_gzip: bool,
        check: DiskCheck,
        loaded: Loaded,
    ) -> CanonicalMessage {
        match (loaded, check.cached) {
            (Loaded::Unchanged, Some(file)) => reply(path, file.body.clone(), file.version.gzip),
            (Loaded::Changed(body, version), _) => {
                let gzip = version.gzip;
                let file = CachedFile {
                    body: body.clone(),
                    version,
                    checked_at: AtomicU64::new(check.checked_at),
                };
                self.store(path, accepts_gzip, Some(Arc::new(file)));
                reply(path, body, gzip)
            }
            (_, cached) => {
                if cached.is_some() {
                    self.store(path, accepts_gzip, None);
                }
                not_found()
            }
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Whether the caller has to compare `file` with the disk. Only one caller per interval does;
    /// the others keep serving the cached contents meanwhile.
    fn claim_check(&self, file: &CachedFile) -> bool {
        let checked_at = file.checked_at.load(Ordering::Relaxed);
        let now = self.now_ms();
        u128::from(now.saturating_sub(checked_at)) >= self.revalidate_after.as_millis()
            && file
                .checked_at
                .compare_exchange(checked_at, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    /// Replaces the cached file for `path`, or removes it with `None`. A full cache starts over.
    fn store(&self, path: &str, accepts_gzip: bool, file: Option<Arc<CachedFile>>) {
        self.cache.rcu(|current| {
            let mut cache = Cache::clone(current);
            if let Some(old) = cache.files[accepts_gzip as usize].remove(path) {
                cache.bytes -= old.body.len();
            }
            if let Some(file) = &file
                && file.body.len() <= self.max_cache_bytes
                && self.max_cache_bytes > 0
            {
                let count = cache.files[0].len() + cache.files[1].len();
                if cache.bytes + file.body.len() > self.max_cache_bytes || count >= MAX_CACHED_FILES
                {
                    cache = Cache::default();
                }
                cache.bytes += file.body.len();
                cache.files[accepts_gzip as usize].insert(path.into(), file.clone());
            }
            cache
        });
    }
}

fn is_below_root(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn load(path: &Path, accepts_gzip: bool, known: Option<&FileVersion>) -> Loaded {
    if accepts_gzip {
        let mut gzip_path = path.as_os_str().to_os_string();
        gzip_path.push(".gz");
        if let Ok(loaded) = load_file(Path::new(&gzip_path), true, known) {
            return loaded;
        }
    }
    load_file(path, false, known).unwrap_or(Loaded::Missing)
}

fn load_file(path: &Path, gzip: bool, known: Option<&FileVersion>) -> std::io::Result<Loaded> {
    // Checked before opening: opening a FIFO would block.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let mut file = File::open(path)?;
    // Taken before reading, so a write during the read shows up at the next check.
    let version = FileVersion::new(&file.metadata()?, gzip);
    if known == Some(&version) {
        return Ok(Loaded::Unchanged);
    }
    let mut body = Vec::with_capacity(version.len as usize);
    file.read_to_end(&mut body)?;
    Ok(Loaded::Changed(Bytes::from(body), version))
}

impl FileVersion {
    fn new(metadata: &std::fs::Metadata, gzip: bool) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            gzip,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            unix: (metadata.ino(), metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

fn reply(path: &str, body: Bytes, gzip: bool) -> CanonicalMessage {
    let message = CanonicalMessage::new_bytes(body, None)
        .with_metadata_kv("content-type", guess_content_type(path))
        .with_metadata_kv("vary", "accept-encoding");
    if gzip {
        message.with_metadata_kv("content-encoding", "gzip")
    } else {
        message
    }
}

fn not_found() -> CanonicalMessage {
    CanonicalMessage::new_bytes(Bytes::from_static(b"Not Found"), None)
        .with_metadata_kv("content-type", "text/plain")
        .with_metadata_kv(HTTP_STATUS_CODE, "404")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn is_404(reply: &CanonicalMessage) -> bool {
        reply.get_metadata(HTTP_STATUS_CODE) == Some("404")
    }

    #[tokio::test]
    async fn prefers_the_gzip_variant_only_if_accepted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.js"), "plain").unwrap();
        std::fs::write(dir.path().join("app.js.gz"), "zipped").unwrap();
        std::fs::write(dir.path().join("logo.webp"), "image").unwrap();
        let files = StaticFiles::new(dir.path());

        let gzip = files.serve("app.js", true).await;
        assert_eq!(&gzip.payload[..], b"zipped");
        assert_eq!(gzip.get_metadata("content-encoding"), Some("gzip"));
        assert_eq!(
            gzip.get_metadata("content-type"),
            Some(guess_content_type("app.js"))
        );

        let plain = files.serve("app.js", false).await;
        assert_eq!(&plain.payload[..], b"plain");
        assert_eq!(plain.get_metadata("content-encoding"), None);
        for reply in [&gzip, &plain] {
            assert_eq!(reply.get_metadata("vary"), Some("accept-encoding"));
        }

        let image = files.serve("logo.webp", true).await;
        assert_eq!(&image.payload[..], b"image");
        assert_eq!(image.get_metadata("content-encoding"), None);
    }

    #[tokio::test]
    async fn serves_from_memory_until_the_next_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "old").unwrap();
        let files = StaticFiles::new(dir.path()).with_revalidate_after(HOUR);

        assert_eq!(&files.serve("a.txt", false).await.payload[..], b"old");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(&files.serve("a.txt", false).await.payload[..], b"old");
    }

    #[tokio::test]
    async fn follows_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "first").unwrap();
        let files = StaticFiles::new(dir.path()).with_revalidate_after(Duration::ZERO);
        assert_eq!(&files.serve("a.txt", true).await.payload[..], b"first");
        assert_eq!(&files.serve("a.txt", true).await.payload[..], b"first");

        std::fs::write(&path, "replaced").unwrap();
        assert_eq!(&files.serve("a.txt", true).await.payload[..], b"replaced");

        std::fs::write(dir.path().join("a.txt.gz"), "zipped").unwrap();
        assert_eq!(&files.serve("a.txt", true).await.payload[..], b"zipped");

        std::fs::remove_file(dir.path().join("a.txt.gz")).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(is_404(&files.serve("a.txt", true).await));
        assert_eq!(files.cache.load().bytes, 0);
    }

    #[test]
    fn serve_blocking_follows_the_disk_without_a_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "first").unwrap();
        let files = StaticFiles::new(dir.path()).with_revalidate_after(Duration::ZERO);
        assert_eq!(&files.serve_blocking("a.txt", false).payload[..], b"first");

        std::fs::write(&path, "replaced").unwrap();
        assert_eq!(
            &files.serve_blocking("a.txt", false).payload[..],
            b"replaced"
        );
        assert!(is_404(&files.serve_blocking("../a.txt", false)));
    }

    #[tokio::test]
    async fn rejects_paths_outside_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("public");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(dir.path().join("secret"), "secret").unwrap();
        std::fs::write(root.join("sub/a.txt"), "nested").unwrap();
        let files = StaticFiles::new(&root);

        let absolute = dir.path().join("secret");
        for path in ["../secret", "sub/../../secret", "", "sub", "missing"] {
            assert!(is_404(&files.serve(path, false).await), "{path:?}");
        }
        assert!(is_404(
            &files.serve(absolute.to_str().unwrap(), false).await
        ));
        assert_eq!(&files.serve("sub/a.txt", false).await.payload[..], b"nested");
    }

    #[tokio::test]
    async fn keeps_the_cache_within_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [("a", "1234"), ("b", "5678"), ("big", "1234567")] {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        let files = StaticFiles::new(dir.path()).with_max_cache_bytes(6);

        files.serve("a", false).await;
        files.serve("b", false).await;
        assert_eq!(files.cache.load().bytes, 4);
        assert_eq!(&files.serve("big", false).await.payload[..], b"1234567");
        assert_eq!(files.cache.load().bytes, 4);
    }
}
