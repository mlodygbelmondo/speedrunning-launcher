//! An install cut off halfway (the launcher closed, killed or crashed) and the next one, against a
//! local HTTP server. The interruption is real: the first download runs in a child process (this
//! test binary, `interrupted_child` below) that is killed while the body is still coming.
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use sha1::{Digest, Sha1};
use srl_core::{Download, Downloader, Hash};

const CHILD_URL: &str = "SRL_TEST_INTERRUPTED_URL";
const CHILD_DEST: &str = "SRL_TEST_INTERRUPTED_DEST";
/// Set: the directory for `Downloader::with_parts_in`.
const CHILD_PARTS: &str = "SRL_TEST_INTERRUPTED_PARTS";
const SIZE: usize = 1 << 20;
/// The most a request's head may take.
const HEAD_LIMIT: usize = 16 * 1024;

fn body() -> Vec<u8> {
    (0..SIZE).map(|i| (i % 251) as u8).collect()
}

fn download(url: String, dest: PathBuf) -> Download {
    Download {
        url,
        dest,
        hash: Hash::Sha1(hex::encode(Sha1::digest(body()))),
        size: Some(SIZE as u64),
    }
}

/// Serves `body()`. A request for `/slow` gets the first half, then the rest once `release` is
/// set. Its threads end when it is dropped.
struct Server {
    addr: SocketAddr,
    release: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    /// `<path> <Range header, or "whole">` of every request, in order.
    requests: Arc<Mutex<Vec<String>>>,
    accept: Option<JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let accept = std::thread::spawn({
            let (release, stop, requests) = (release.clone(), stop.clone(), requests.clone());
            move || {
                let mut connections = Vec::new();
                for stream in listener.incoming().flatten() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let (release, requests) = (release.clone(), requests.clone());
                    connections.push(std::thread::spawn(move || {
                        serve(stream, &release, &requests)
                    }));
                }
                for c in connections {
                    let _ = c.join();
                }
            }
        });
        Self {
            addr,
            release,
            stop,
            requests,
            accept: Some(accept),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}/{path}", self.addr)
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.release.store(true, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop.
        let _ = TcpStream::connect(self.addr);
        let ended = self.accept.take().unwrap().join();
        assert!(ended.is_ok() || std::thread::panicking());
    }
}

/// The head of a request, lower-case, up to the blank line that ends it. It may come in several
/// packets, so one read could miss a header. `None` when it ends early or is over `HEAD_LIMIT`.
fn read_head(stream: &mut TcpStream) -> Option<String> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut packet = [0u8; 1024];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut packet) {
            Ok(n) if n > 0 && head.len() + n <= HEAD_LIMIT => head.extend_from_slice(&packet[..n]),
            _ => return None,
        }
    }
    Some(String::from_utf8_lossy(&head).to_ascii_lowercase())
}

fn serve(mut stream: TcpStream, release: &AtomicBool, requests: &Mutex<Vec<String>>) {
    let Some(head) = read_head(&mut stream) else {
        requests.lock().unwrap().push("no whole head".into());
        return;
    };
    let path = head.split(' ').nth(1).unwrap_or_default().to_string();
    let range = head
        .lines()
        .find_map(|l| l.strip_prefix("range:"))
        .map_or("whole", str::trim);
    requests.lock().unwrap().push(format!("{path} {range}"));

    let body = body();
    let (first, rest) = body.split_at(SIZE / 2);
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {SIZE}\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(first);
    while path == "/slow" && !release.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = stream.write_all(rest);
}

/// A launcher's downloader: with a directory for unfinished files, as the app has, or without.
fn downloader(parts: Option<PathBuf>) -> Downloader {
    parts
        .map_or_else(Downloader::new, Downloader::with_parts_in)
        .unwrap()
}

/// Another launcher process, downloading `url` to `dest`. Killed when dropped.
struct Launcher(Child);

impl Launcher {
    fn start(url: &str, dest: &Path, parts: Option<&Path>) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "interrupted_child", "--nocapture"])
            .env(CHILD_URL, url)
            .env(CHILD_DEST, dest)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(parts) = parts {
            child.env(CHILD_PARTS, parts);
        }
        Self(child.spawn().unwrap())
    }

    /// Waits until this very process has written a part of `dest` next to it, and returns its
    /// file.
    fn part(&self, dest: &Path) -> PathBuf {
        let name = dest.file_name().unwrap().to_str().unwrap();
        let mine = format!("{name}.{}.", self.0.id());
        let dir = dest.parent().unwrap();
        self.wait_for(|| {
            let mut parts = names(dir).into_iter();
            Some(dir.join(parts.find(|n| n.starts_with(&mine) && n.ends_with(".part"))?))
        })
    }

    /// The same for a file in this process's own directory under `parts`.
    fn own_part(&self, parts: &Path) -> PathBuf {
        let mine = format!("{}-", self.0.id());
        self.wait_for(|| {
            let mut dirs = names(parts).into_iter();
            let dir = dirs.find(|n| n.starts_with(&mine) && parts.join(n).is_dir())?;
            Some(parts.join(dir).join("0.part"))
        })
    }

    fn wait_for(&self, file: impl Fn() -> Option<PathBuf>) -> PathBuf {
        let started = Instant::now();
        loop {
            if let Some(file) = file()
                && std::fs::metadata(&file).is_ok_and(|m| m.len() > 0)
            {
                return file;
            }
            let id = self.0.id();
            let waited = started.elapsed();
            assert!(waited.as_secs() < 20, "process {id} never wrote a file");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Launcher {
    fn drop(&mut self) {
        self.kill();
    }
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("srl-core-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Names a download of `client.jar` could have: 0.3.0's, a later version's, and files that only
/// look like one.
const FOREIGN: [&str; 5] = [
    "client.jar.0.0.part",
    "client.jar.4242.7.part",
    "client.jar.old.part",
    "client.jar.part",
    "other.jar.4242.0.part",
];

/// Puts the `FOREIGN` files into `dir` and keeps them open, as a launcher that writes them would.
fn foreign_files(dir: &Path) -> Vec<std::fs::File> {
    let open = |name| {
        let mut file = std::fs::File::create(dir.join(name)).unwrap();
        file.write_all(str::as_bytes(name)).unwrap();
        file
    };
    FOREIGN.into_iter().map(open).collect()
}

fn assert_foreign_files(dir: &Path) {
    for name in FOREIGN {
        let text = std::fs::read_to_string(dir.join(name));
        assert_eq!(text.ok().as_deref(), Some(name), "{name} was touched");
    }
}

/// File names in `dir`, sorted. None if it isn't there.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    out.sort();
    out
}

/// Not a test of its own: the process the tests below start. Does nothing in a normal run.
#[tokio::test]
async fn interrupted_child() {
    let (Ok(url), Some(dest)) = (std::env::var(CHILD_URL), std::env::var_os(CHILD_DEST)) else {
        return;
    };
    downloader(std::env::var_os(CHILD_PARTS).map(PathBuf::from))
        .download(&download(url, dest.into()))
        .await
        .unwrap();
}

/// What `Server::requests` says about a range must hold however the request is cut into packets.
#[test]
fn the_server_reads_the_whole_head() {
    let server = Server::start();
    let mut client = TcpStream::connect(server.addr).unwrap();
    client
        .write_all(b"GET /file HTTP/1.1\r\nHost: x\r\nRan")
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    client.write_all(b"ge: bytes=524288-\r\n\r\n").unwrap();
    client.read_to_end(&mut Vec::new()).unwrap();
    assert_eq!(server.requests(), ["/file bytes=524288-"]);

    let mut client = TcpStream::connect(server.addr).unwrap();
    let _ = client.write_all(&[b'x'; HEAD_LIMIT + 1]);
    let _ = client.read_to_end(&mut Vec::new());
    assert_eq!(server.requests()[1], "no whole head");
}

/// The launcher is killed mid-download three times, then an install gets through: the file is
/// right, downloaded again as a whole (an interrupted one isn't resumed). Files with names like a
/// download's that aren't this launcher's stay, open or not.
#[tokio::test]
async fn an_install_after_killed_ones_gets_the_whole_file() {
    let server = Server::start();
    let dir = temp("interrupted");
    let dest = dir.join("client.jar");
    let _open = foreign_files(&dir);

    for round in 1..=3 {
        let mut launcher = Launcher::start(&server.url("slow"), &dest, None);
        let part = launcher.part(&dest);
        assert_eq!(server.requests().len(), round, "a new request every round");
        launcher.kill();
        assert!(part.exists(), "round {round} was cut off halfway");
        assert!(!dest.exists(), "half a file is never put in place");
    }

    downloader(None)
        .download(&download(server.url("file"), dest.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    assert_eq!(
        server.requests(),
        ["/slow whole", "/slow whole", "/slow whole", "/file whole"]
    );
    assert_foreign_files(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A second launcher (a window and the command line, say) fetching the same file is not a
/// leftover: its half-written file stays, and it finishes on its first try.
#[tokio::test]
async fn a_download_that_still_runs_is_left_alone() {
    let server = Server::start();
    let dir = temp("concurrent");
    let dest = dir.join("client.jar");

    let mut other = Launcher::start(&server.url("slow"), &dest, None);
    let part = other.part(&dest);
    downloader(None)
        .download(&download(server.url("file"), dest.clone()))
        .await
        .unwrap();
    assert!(other.0.try_wait().unwrap().is_none(), "it still runs");
    assert!(part.exists(), "the running download lost its file");

    server.release.store(true, Ordering::SeqCst);
    assert!(other.0.wait().unwrap().success());
    // No third request: the other launcher didn't have to start over.
    assert_eq!(server.requests(), ["/slow whole", "/file whole"]);
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    assert_eq!(names(&dir), ["client.jar"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The app's downloader: each launcher removes what the killed one before it left, and only that.
#[tokio::test]
async fn the_next_launcher_removes_what_a_killed_one_left() {
    let server = Server::start();
    let dir = temp("abandoned");
    let (dest, parts) = (dir.join("client.jar"), dir.join("downloads"));
    std::fs::create_dir(&parts).unwrap();
    let _open = (foreign_files(&dir), foreign_files(&parts));

    let mut before: Option<PathBuf> = None;
    for round in 1..=3 {
        let mut launcher = Launcher::start(&server.url("slow"), &dest, Some(&parts));
        let part = launcher.own_part(&parts);
        assert_eq!(server.requests().len(), round, "a new request every round");
        if let Some(before) = before {
            assert!(!before.exists(), "round {round} left the one before");
        }
        launcher.kill();
        assert!(part.exists(), "round {round} was cut off halfway");
        assert!(!dest.exists(), "half a file is never put in place");
        before = Some(part);
    }

    let last = downloader(Some(parts.clone()));
    last.download(&download(server.url("file"), dest.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    assert!(!before.unwrap().exists());
    drop(last);
    assert_foreign_files(&dir);
    assert_foreign_files(&parts);
    assert_eq!(names(&parts), FOREIGN, "nothing else is left");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Launchers with one directory for unfinished files: a clean-up leaves the running one's alone.
#[tokio::test]
async fn a_launcher_that_still_runs_keeps_its_files() {
    let server = Server::start();
    let dir = temp("running");
    let (dest, parts) = (dir.join("client.jar"), dir.join("downloads"));

    let mut other = Launcher::start(&server.url("slow"), &dest, Some(&parts));
    let part = other.own_part(&parts);
    for name in ["a.jar", "b.jar"] {
        downloader(Some(parts.clone()))
            .download(&download(server.url("file"), dir.join(name)))
            .await
            .unwrap();
        assert!(part.exists(), "the running download lost its file");
    }
    assert!(other.0.try_wait().unwrap().is_none(), "it still runs");

    server.release.store(true, Ordering::SeqCst);
    assert!(other.0.wait().unwrap().success());
    assert_eq!(
        server.requests(),
        ["/slow whole", "/file whole", "/file whole"]
    );
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    assert_eq!(names(&parts), [""; 0]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Cancel in the app drops the download: its file goes at once, not with the next launcher.
#[tokio::test]
async fn a_cancelled_download_leaves_nothing() {
    let server = Server::start();
    let dir = temp("cancelled");
    let (dest, parts) = (dir.join("client.jar"), dir.join("downloads"));
    let dl = downloader(Some(parts.clone()));
    let slow = download(server.url("slow"), dest.clone());
    let written = async {
        loop {
            let dirs = names(&parts).into_iter().map(|n| parts.join(n));
            if dirs.flat_map(|d| names(&d)).any(|n| n == "0.part") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = dl.download(&slow) => panic!("it can't end: {done:?}"),
        () = written => {}
    }
    let dirs = names(&parts).into_iter().map(|n| parts.join(n));
    assert_eq!(dirs.flat_map(|d| names(&d)).count(), 0);
    assert!(!dest.exists());

    dl.download(&download(server.url("file"), dest.clone()))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), body());
    drop(dl);
    assert_eq!(names(&parts), [""; 0]);
    std::fs::remove_dir_all(&dir).unwrap();
}
