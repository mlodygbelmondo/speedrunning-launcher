//! Verified downloads. Every file the game runs (jars, natives, Java, mods) is checked against a
//! hash from its manifest before it is moved into place, and an existing file whose hash matches
//! is never downloaded again.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use futures::{StreamExt, TryStreamExt, stream};
use serde::de::DeserializeOwned;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use tokio::{io::AsyncWriteExt, sync::OnceCell};

use crate::{Progress, ProgressFn, Stage, USER_AGENT, Unit, parts::Parts};

/// Expected hash of a file, lower-case hex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hash {
    Sha1(String),
    /// GitHub release assets publish a sha256 `digest`; tools pin it.
    Sha256(String),
    Sha512(String),
    /// Only for files no manifest hashes. Avoid: such a file is re-downloaded every time.
    None,
}

#[derive(Clone, Debug)]
pub struct Download {
    pub url: String,
    pub dest: PathBuf,
    pub hash: Hash,
    /// From the manifest, for progress in bytes. `None` counts the file as 1.
    pub size: Option<u64>,
}

/// A downloaded file whose hash isn't the expected one. In the error chain of `Downloader::download`,
/// so a caller can tell a bad file from a network or disk error.
#[derive(Debug)]
pub struct HashMismatch {
    pub expected: String,
    pub got: String,
}

impl std::fmt::Display for HashMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hash mismatch: expected {}, got {}",
            self.expected, self.got
        )
    }
}

impl std::error::Error for HashMismatch {}

/// How long `Downloader::refresh_bytes` may take in all, connect included. The biggest list it
/// fetches (mcsr-meta's `mods.json`, about 360 KB) needs under a second on a working connection.
pub const REFRESH_DEADLINE: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub struct Downloader {
    client: reqwest::Client,
    /// Files fetched at the same time by `download_all`.
    concurrency: usize,
    parts: Option<Arc<PartsIn>>,
}

/// The directory for unfinished files, opened by the first download that needs it. `None` in the
/// cell: it can't be used, so the files go next to their destination.
struct PartsIn {
    root: PathBuf,
    parts: OnceCell<Option<Parts>>,
}

impl Downloader {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            client,
            concurrency: 16,
            parts: None,
        })
    }

    /// Like [`Downloader::new`], but unfinished files go into a directory of this process's own
    /// under `root` ([`crate::Paths::downloads`]). What a launcher that was killed left there is
    /// removed by the first download of the next one; next to their destination no one could tell
    /// such files from those of a launcher that still runs.
    pub fn with_parts_in(root: PathBuf) -> Result<Self> {
        let parts = OnceCell::new();
        Ok(Self {
            parts: Some(Arc::new(PartsIn { root, parts })),
            ..Self::new()?
        })
    }

    /// A new path for an unfinished file of `dest`. While `self` lives, no other launcher removes
    /// a file there.
    async fn part_path(&self, dest: &Path) -> PathBuf {
        let Some(own) = &self.parts else {
            return part_path(dest);
        };
        let open = || async {
            let root = own.root.clone();
            let opened = tokio::task::spawn_blocking(move || Parts::open(&root)).await;
            opened.ok().and_then(std::io::Result::ok)
        };
        if let Some(parts) = own.parts.get_or_init(open).await {
            let part = parts.next();
            // Gone if the player emptied the data directory meanwhile.
            if let Some(dir) = part.parent()
                && tokio::fs::try_exists(dir).await.unwrap_or(false)
            {
                return part;
            }
        }
        part_path(dest)
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn fetch_bytes(&self, url: &str) -> Result<bytes::Bytes> {
        retry(|| async {
            let resp = self.client.get(url).send().await?.error_for_status()?;
            Ok(resp.bytes().await?)
        })
        .await
        .with_context(|| format!("GET {url}"))
    }

    /// One try with a short total deadline (`REFRESH_DEADLINE`), for refreshing a metadata list
    /// that has a cached copy to fall back to. When the network drops packets instead of refusing
    /// them, `fetch_bytes` waits out three 15 s connect timeouts (about 48 s per list, and Play
    /// asks for two sets of lists), while the cached copy would have done.
    pub async fn refresh_bytes(&self, url: &str) -> Result<bytes::Bytes> {
        async {
            let resp = self
                .client
                .get(url)
                .timeout(REFRESH_DEADLINE)
                .send()
                .await?
                .error_for_status()?;
            anyhow::Ok(resp.bytes().await?)
        }
        .await
        .with_context(|| format!("GET {url}"))
    }

    pub async fn fetch_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let bytes = self.fetch_bytes(url).await?;
        serde_json::from_slice(&bytes).with_context(|| format!("parsing JSON from {url}"))
    }

    /// Downloads one file unless `dest` already has the expected hash. Writes to a unique
    /// temporary file, verifies size and hash, then moves it into place, so concurrent or
    /// cancelled downloads never collide or leave a broken file behind.
    pub async fn download(&self, d: &Download) -> Result<()> {
        if matches_hash(&d.dest, &d.hash).await? {
            return Ok(());
        }
        if let Some(dir) = d.dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        retry(|| async {
            let part = self.part_path(&d.dest).await;
            let mut guard = PartGuard(Some(part.clone()));
            let result: Result<()> = async {
                let resp = self.client.get(&d.url).send().await?.error_for_status()?;
                let mut file = tokio::fs::File::create(&part).await?;
                let mut body = resp.bytes_stream();
                let mut sha1 = Sha1::new();
                let mut sha256 = Sha256::new();
                let mut sha512 = Sha512::new();
                let mut written: u64 = 0;
                while let Some(chunk) = body.next().await {
                    let chunk = chunk?;
                    written = written.saturating_add(chunk.len() as u64);
                    if let Some(expected) = d.size
                        && written > expected
                    {
                        anyhow::bail!("download exceeded expected size ({expected} bytes)");
                    }
                    match d.hash {
                        Hash::Sha1(_) => sha1.update(&chunk),
                        Hash::Sha256(_) => sha256.update(&chunk),
                        Hash::Sha512(_) => sha512.update(&chunk),
                        Hash::None => {}
                    }
                    file.write_all(&chunk).await?;
                }
                if let Some(expected) = d.size
                    && written != expected
                {
                    anyhow::bail!("size mismatch: expected {expected} bytes, got {written}");
                }
                file.flush().await?;
                drop(file);
                let got = match d.hash {
                    Hash::Sha1(_) => Some(hex::encode(sha1.finalize())),
                    Hash::Sha256(_) => Some(hex::encode(sha256.finalize())),
                    Hash::Sha512(_) => Some(hex::encode(sha512.finalize())),
                    Hash::None => None,
                };
                if let (Hash::Sha1(want) | Hash::Sha256(want) | Hash::Sha512(want), Some(got)) =
                    (&d.hash, got)
                    && !want.eq_ignore_ascii_case(&got)
                {
                    return Err(HashMismatch {
                        expected: want.to_ascii_lowercase(),
                        got,
                    }
                    .into());
                }
                publish(&part, &d.dest).await?;
                Ok(())
            }
            .await;
            if result.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
            }
            guard.disarm();
            result
        })
        .await
        .with_context(|| format!("downloading {} to {}", d.url, d.dest.display()))
    }

    /// Downloads many files concurrently and reports progress for `stage`: bytes if every item
    /// has a size, else files.
    pub async fn download_all(
        &self,
        items: Vec<Download>,
        stage: Stage,
        progress: Option<ProgressFn>,
    ) -> Result<()> {
        let by_bytes = items.iter().all(|d| d.size.is_some());
        let unit = if by_bytes { Unit::Bytes } else { Unit::Files };
        let weight = move |d: &Download| if by_bytes { d.size.unwrap_or(1) } else { 1 };
        let total: u64 = items.iter().map(weight).sum();
        let done = Arc::new(AtomicU64::new(0));
        let report = |done: u64| {
            if let Some(p) = &progress {
                p(Progress {
                    stage,
                    done,
                    total,
                    unit,
                });
            }
        };
        report(0);
        stream::iter(items)
            .map(|d| {
                let done = done.clone();
                let report = &report;
                async move {
                    self.download(&d).await?;
                    report(done.fetch_add(weight(&d), Ordering::Relaxed) + weight(&d));
                    anyhow::Ok(())
                }
            })
            .buffer_unordered(self.concurrency)
            .try_collect::<Vec<()>>()
            .await?;
        Ok(())
    }
}

/// True if `path` exists and has the expected hash. Never true for `Hash::None`.
pub async fn matches_hash(path: &Path, hash: &Hash) -> Result<bool> {
    let want = match hash {
        Hash::Sha1(h) | Hash::Sha256(h) | Hash::Sha512(h) => h.clone(),
        Hash::None => return Ok(false),
    };
    if !tokio::fs::try_exists(path).await? {
        return Ok(false);
    }
    let path = path.to_path_buf();
    let hash = hash.clone();
    let got = tokio::task::spawn_blocking(move || match hash {
        Hash::Sha1(_) => file_sha1(&path),
        Hash::Sha256(_) => file_sha256(&path),
        _ => file_sha512(&path),
    })
    .await??;
    Ok(got.eq_ignore_ascii_case(&want))
}

pub fn file_sha1(path: &Path) -> Result<String> {
    hash_file::<Sha1>(path)
}

pub fn file_sha256(path: &Path) -> Result<String> {
    hash_file::<Sha256>(path)
}

pub fn file_sha512(path: &Path) -> Result<String> {
    hash_file::<Sha512>(path)
}

fn hash_file<D: Digest + std::io::Write>(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = D::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// Removes a temporary `.part` file if the download attempt is cancelled or fails before rename.
struct PartGuard(Option<PathBuf>);

impl PartGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for PartGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Moves a finished file into place in one step. If the player keeps the destination on another
/// drive (a linked directory), it is copied next to it first.
async fn publish(part: &Path, dest: &Path) -> std::io::Result<()> {
    match tokio::fs::rename(part, dest).await {
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            let near = part_path(dest);
            let mut guard = PartGuard(Some(near.clone()));
            tokio::fs::copy(part, &near).await?;
            tokio::fs::rename(&near, dest).await?;
            guard.disarm();
            let _ = tokio::fs::remove_file(part).await;
            Ok(())
        }
        done => done,
    }
}

/// A unique file next to `dest`.
fn part_path(dest: &Path) -> PathBuf {
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{seq}.part", std::process::id()));
    dest.with_file_name(name)
}

/// 3 attempts, 0.5 s then 2 s apart. Hash mismatches are retried too: a CDN can serve a truncated
/// body with a 200.
async fn retry<T, F, Fut>(mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut last = None;
    for delay in [0, 500, 2000] {
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hash_of_existing_file() {
        let dir = std::env::temp_dir().join(format!("srl-core-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, b"abc").unwrap();
        let sha1 = "a9993e364706816aba3e25717850c26c9cd0d89d".to_string();
        assert!(matches_hash(&f, &Hash::Sha1(sha1)).await.unwrap());
        assert!(!matches_hash(&f, &Hash::Sha1("00".into())).await.unwrap());
        let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string();
        assert!(matches_hash(&f, &Hash::Sha256(sha256)).await.unwrap());
        assert!(
            !matches_hash(&dir.join("missing"), &Hash::Sha512("00".into()))
                .await
                .unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn part_paths_are_unique_in_dest_dir() {
        let dest = Path::new("/tmp/srl-test/foo.jar");
        let a = part_path(dest);
        let b = part_path(dest);
        assert_ne!(a, b);
        assert_eq!(a.parent(), dest.parent());
        assert_eq!(b.parent(), dest.parent());
    }

    /// `/dev/shm` is a file system of its own on Linux.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_destination_on_another_drive_gets_a_copy() {
        use std::os::unix::fs::MetadataExt;
        let name = format!("srl-core-drive-{}", std::process::id());
        let (here, there) = (std::env::temp_dir(), Path::new("/dev/shm"));
        let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
        if dev(there).is_none() || dev(there) == dev(&here) {
            eprintln!("skipped: no second file system");
            return;
        }
        let (here, there) = (here.join(&name), there.join(&name));
        for dir in [&here, &there] {
            let _ = std::fs::remove_dir_all(dir);
            std::fs::create_dir_all(dir).unwrap();
        }
        let (part, dest) = (here.join("0.part"), there.join("client.jar"));
        std::fs::write(&part, "new").unwrap();
        std::fs::write(&dest, "old").unwrap();
        publish(&part, &dest).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        for (dir, left) in [(&here, 0), (&there, 1)] {
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), left);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// Without a usable directory of its own, a launcher downloads as `Downloader::new` does.
    #[tokio::test]
    async fn parts_go_next_to_the_destination_without_a_directory() {
        let dir = std::env::temp_dir().join(format!("srl-core-no-parts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (root, dest) = (dir.join("downloads"), dir.join("client.jar"));

        std::fs::write(&root, "a file").unwrap();
        let dl = Downloader::with_parts_in(root.clone()).unwrap();
        assert_eq!(dl.part_path(&dest).await.parent(), Some(dir.as_path()));
        std::fs::remove_file(&root).unwrap();

        let dl = Downloader::with_parts_in(root.clone()).unwrap();
        let part = dl.part_path(&dest).await;
        assert!(part.starts_with(&root));
        std::fs::remove_dir(part.parent().unwrap()).unwrap();
        assert_eq!(dl.part_path(&dest).await.parent(), Some(dir.as_path()));
        drop(dl);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn download_enforces_expected_size_and_cleans_up() {
        use std::io::{Read, Write};
        let dir = std::env::temp_dir().join(format!("srl-core-size-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let resp =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789";
                let _ = stream.write_all(resp);
            }
        });

        let dl = Downloader::new().unwrap();
        let dest = dir.join("file.bin");
        let err = dl
            .download(&Download {
                url: format!("http://{addr}/file.bin"),
                dest: dest.clone(),
                hash: Hash::None,
                size: Some(5),
            })
            .await
            .unwrap_err();
        server.join().unwrap();
        assert!(
            format!("{err:#}").contains("exceeded expected size"),
            "{err:#}"
        );
        assert!(!dest.exists());
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
