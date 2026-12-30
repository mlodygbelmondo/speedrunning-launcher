//! Asking a process to quit the way a user would, so Minecraft saves before it exits.
//!
//! Minecraft saves the world and its options when its window closes: the main loop sees the close
//! request, logs `Stopping!` and shuts the integrated server down. A signal skips that, so the
//! launcher asks for a close first:
//!
//! - **Linux (X11, XWayland):** a `WM_DELETE_WINDOW` client message to every top-level window
//!   whose `_NET_WM_PID` is the process, the same message a window manager sends for the close
//!   button. GLFW (1.16.1) and SDL3 (26.x) both answer it. A game with no X11 window (a native
//!   Wayland one, e.g. under waywall) gets `SIGTERM` instead.
//! - **Windows:** `taskkill /PID <pid>` without `/F`, which posts `WM_CLOSE` to the process's
//!   top-level windows.
//! - **macOS and other Unix:** `SIGTERM`.
//!
//! [`crate::GameProcess::stop`] waits a grace period after the request, sends `SIGTERM` if the
//! window close didn't end the game, and kills it after that.

use serde::{Deserialize, Serialize};

/// One process, told from any other that gets its pid later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessId {
    pub pid: u32,
    /// When it started, in clock ticks since the boot (`/proc/<pid>/stat`).
    start_ticks: u64,
}

impl ProcessId {
    /// The process that has `pid` now. `None` when there is none, when it has exited (a zombie
    /// too) or when the platform has no `/proc`.
    pub fn of(pid: u32) -> Option<ProcessId> {
        let start_ticks = imp::start_ticks(pid)?;
        Some(ProcessId { pid, start_ticks })
    }

    pub fn is_running(self) -> bool {
        ProcessId::of(self.pid) == Some(self)
    }
}

/// How a quit request reached the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitRequest {
    /// This many windows were asked to close (`WM_DELETE_WINDOW` on X11, `WM_CLOSE` on Windows).
    Window(usize),
    /// No window to close: `SIGTERM` was sent.
    Signal,
}

/// Asks `pids` to quit: closes their windows where the platform allows it, else signals them.
/// Never blocks for long: one X11 round trip per window on Linux, a detached `taskkill` on
/// Windows.
pub fn request_quit(pids: &[u32]) -> QuitRequest {
    imp::request_quit(pids)
}

/// Retries only the window-close request without falling back to `SIGTERM` if no window is left
/// (e.g. GLFW already closed its X11 window while Minecraft is still saving the world).
pub fn close_windows(pids: &[u32]) -> usize {
    imp::close_windows(pids)
}

/// Sends `SIGTERM` to `pids` (Unix). On Windows it does what [`request_quit`] does.
pub fn terminate(pids: &[u32]) {
    imp::terminate(pids)
}

#[cfg(unix)]
fn valid_pid(pid: u32) -> Option<libc::pid_t> {
    if pid == 0 || pid > i32::MAX as u32 {
        None
    } else {
        Some(pid as libc::pid_t)
    }
}

/// The processes that are the game, when `launched` (a program and its arguments) was started as
/// `root`: `root` itself, or, when that is a wrapper (`waywall wrap -- java ...`), the Java it
/// runs. Never the wrapper too: waywall dies of a SIGTERM at once and leaves the game running
/// without it, and its exit would count as the game's while the game still saves. It exits by
/// itself after the game. Falls back to `[root]` when nothing matches or the platform has no
/// `/proc`.
pub fn game_pids(root: u32, launched: &[String]) -> Vec<u32> {
    let games = imp::games(root, launched);
    if games.is_empty() { vec![root] } else { games }
}

/// The one process of [`game_pids`] that is the game itself, to know it again without its command
/// line: while the game starts a process, that has the same command line for a moment, but started
/// later. `None` when nothing matches.
pub fn game_id(root: u32, launched: &[String]) -> Option<ProcessId> {
    imp::games(root, launched)
        .into_iter()
        .filter_map(ProcessId::of)
        .min_by_key(|p| p.start_ticks)
}

/// Whether the game a wrapper started still runs, for when the wrapper (`root`) has exited
/// (waywall crashed). Only Linux has wrappers; elsewhere always false.
pub fn outlives(root: u32, launched: &[String]) -> bool {
    !imp::games(root, launched).is_empty()
}

/// SIGKILL to the game a wrapper left behind (`outlives`), and to nothing else.
pub fn kill_left(root: u32, launched: &[String]) {
    #[cfg(unix)]
    for pid in imp::games(root, launched) {
        if let Some(pid) = valid_pid(pid) {
            // SAFETY: plain syscall on a validated positive pid that is the game's.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (root, launched);
}

/// The command line `pid` was started with; empty when it can't be read or there is no `/proc`.
pub fn command_line(pid: u32) -> Vec<String> {
    imp::command_line(pid)
}

/// Which of `running` are the game that `launched` starts. A wrapper passes the game's command on
/// as it got it, so a game's command line is exactly the end of `launched`, and the wrapper's is a
/// longer end. Anything else the game started isn't one, whatever folder it names. (The same
/// command line twice is a process the game is just starting, a fork before its exec.)
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn games_among(launched: &[String], mut running: Vec<(u32, Vec<String>)>) -> Vec<u32> {
    running.retain(|(_, args)| args.iter().any(|a| a == "--gameDir") && launched.ends_with(args));
    let shortest = running.iter().map(|(_, args)| args.len()).min();
    running.retain(|(_, args)| Some(args.len()) == shortest);
    running.into_iter().map(|(pid, _)| pid).collect()
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;

    use super::QuitRequest;

    pub fn request_quit(pids: &[u32]) -> QuitRequest {
        match x11::close_windows(pids) {
            Ok(n) if n > 0 => QuitRequest::Window(n),
            _ => {
                terminate(pids);
                QuitRequest::Signal
            }
        }
    }

    pub fn close_windows(pids: &[u32]) -> usize {
        x11::close_windows(pids).unwrap_or(0)
    }

    pub fn terminate(pids: &[u32]) {
        for &pid in pids {
            let Some(pid) = super::valid_pid(pid) else {
                continue;
            };
            // SAFETY: plain syscall on a validated positive pid the caller watches.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    pub fn games(root: u32, launched: &[String]) -> Vec<u32> {
        let running = started_as(root)
            .into_iter()
            .map(|pid| (pid, command_line(pid)))
            .collect();
        super::games_among(launched, running)
    }

    pub fn command_line(pid: u32) -> Vec<String> {
        let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        // Every argument ends in a NUL; an empty one (`--clientId ""`) counts.
        let Some(raw) = raw.strip_suffix(&[0]) else {
            return Vec::new();
        };
        raw.split(|b| *b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect()
    }

    pub fn start_ticks(pid: u32) -> Option<u64> {
        ticks_in(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    /// The 22nd field of `/proc/<pid>/stat`, unless the 3rd (the state) says it has exited.
    pub(super) fn ticks_in(stat: &str) -> Option<u64> {
        let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
        match fields.next()? {
            "Z" | "X" => None,
            _ => fields.nth(18)?.parse().ok(),
        }
    }

    /// `root`, every process below it and every one in the process group it leads (the launcher
    /// starts each game in its own), which finds them after `root` has exited. From
    /// `/proc/<pid>/stat`.
    fn started_as(root: u32) -> Vec<u32> {
        let mut out = vec![root];
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        if let Ok(dir) = std::fs::read_dir("/proc") {
            for entry in dir.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if let Some((parent, group)) = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| parent_and_group(&s))
                {
                    children.entry(parent).or_default().push(pid);
                    if group == root && pid != root {
                        out.push(pid);
                    }
                }
            }
        }
        let mut i = 0;
        while i < out.len() {
            if let Some(kids) = children.get(&out[i]) {
                for &k in kids {
                    if !out.contains(&k) {
                        out.push(k);
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// The 4th and 5th fields of `/proc/<pid>/stat`. The 2nd (the name) is in parentheses and may
    /// contain spaces, so parsing starts after the last `)`.
    pub(super) fn parent_and_group(stat: &str) -> Option<(u32, u32)> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut fields = rest.split_whitespace().skip(1);
        Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
    }

    mod x11 {
        use anyhow::Result;
        use x11rb::{
            CURRENT_TIME,
            connection::Connection,
            protocol::xproto::{
                AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, Window,
            },
        };

        /// Sends `WM_DELETE_WINDOW` to every window of `pids` that takes it. Returns how many.
        /// Fails when there is no X server (`DISPLAY` unset or unreachable).
        pub fn close_windows(pids: &[u32]) -> Result<usize> {
            if std::env::var_os("DISPLAY").is_none_or(|d| d.is_empty()) {
                return Ok(0);
            }
            let (conn, _) = x11rb::connect(None)?;
            let atom = |name: &str| -> Result<u32> {
                Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
            };
            let wm_protocols = atom("WM_PROTOCOLS")?;
            let wm_delete = atom("WM_DELETE_WINDOW")?;
            let net_wm_pid = atom("_NET_WM_PID")?;

            let mut found = 0;
            for screen in &conn.setup().roots {
                // Breadth first, so a window manager's frame windows don't hide the clients.
                let mut queue: Vec<Window> = vec![screen.root];
                let mut i = 0;
                while i < queue.len() {
                    let w = queue[i];
                    i += 1;
                    if let Ok(tree) = conn.query_tree(w)?.reply() {
                        queue.extend(tree.children);
                    }
                    if w == screen.root {
                        continue;
                    }
                    let pid = conn
                        .get_property(false, w, net_wm_pid, AtomEnum::CARDINAL, 0, 1)?
                        .reply()
                        .ok()
                        .and_then(|r| r.value32().and_then(|mut v| v.next()));
                    if !pid.is_some_and(|p| pids.contains(&p)) {
                        continue;
                    }
                    let takes_delete = conn
                        .get_property(false, w, wm_protocols, AtomEnum::ATOM, 0, 32)?
                        .reply()
                        .ok()
                        .and_then(|r| r.value32().map(|mut v| v.any(|a| a == wm_delete)))
                        .unwrap_or(false);
                    if !takes_delete {
                        continue;
                    }
                    let event = ClientMessageEvent::new(
                        32,
                        w,
                        wm_protocols,
                        [wm_delete, CURRENT_TIME, 0, 0, 0],
                    );
                    // No event mask: the X server delivers it to the client that owns the
                    // window, which is what a window manager does for the close button.
                    conn.send_event(false, w, EventMask::NO_EVENT, event)?;
                    found += 1;
                }
            }
            conn.flush()?;
            Ok(found)
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::{os::windows::process::CommandExt as _, process::Stdio};

    use super::QuitRequest;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    pub fn request_quit(pids: &[u32]) -> QuitRequest {
        terminate(pids);
        QuitRequest::Window(pids.len())
    }

    pub fn close_windows(pids: &[u32]) -> usize {
        terminate(pids);
        pids.len()
    }

    /// `taskkill` without `/F` posts `WM_CLOSE` to the process's windows. Fire and forget: the
    /// caller waits for the process, not for taskkill.
    pub fn terminate(pids: &[u32]) {
        for &pid in pids {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string()])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    pub fn games(_root: u32, _launched: &[String]) -> Vec<u32> {
        Vec::new()
    }

    pub fn command_line(_pid: u32) -> Vec<String> {
        Vec::new()
    }

    pub fn start_ticks(_pid: u32) -> Option<u64> {
        None
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
mod imp {
    use super::QuitRequest;

    pub fn request_quit(pids: &[u32]) -> QuitRequest {
        terminate(pids);
        QuitRequest::Signal
    }

    pub fn close_windows(_pids: &[u32]) -> usize {
        0
    }

    pub fn terminate(pids: &[u32]) {
        for &pid in pids {
            let Some(pid) = super::valid_pid(pid) else {
                continue;
            };
            // SAFETY: plain syscall on a validated positive pid the caller watches.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }

    pub fn games(_root: u32, _launched: &[String]) -> Vec<u32> {
        Vec::new()
    }

    pub fn command_line(_pid: u32) -> Vec<String> {
        Vec::new()
    }

    pub fn start_ticks(_pid: u32) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    const JAVA: [&str; 6] = ["/srl/java", "-Xmx2g", "Main", "--gameDir", "/rsg", "--demo"];

    #[test]
    fn the_game_is_the_end_of_the_launched_command() {
        let java = line(&JAVA);
        let waywall = [line(&["/usr/bin/waywall", "wrap", "--"]), java.clone()].concat();
        let sleep = line(&["sleep", "1"]);
        // Started directly, with a process it is just forking.
        assert_eq!(games_among(&java, vec![(1, java.clone())]), [1]);
        let forking = vec![(1, java.clone()), (2, java.clone()), (3, sleep.clone())];
        assert_eq!(games_among(&java, forking), [1, 2]);
        // In a wrapper, before it has started the game, while it runs it, and without it.
        assert_eq!(games_among(&waywall, vec![(1, waywall.clone())]), [1]);
        let wrapped = vec![(1, waywall.clone()), (2, java.clone()), (3, sleep.clone())];
        assert_eq!(games_among(&waywall, wrapped), [2]);
        assert_eq!(games_among(&waywall, vec![(2, java), (3, sleep)]), [2]);
    }

    #[test]
    fn a_process_the_game_started_is_not_the_game() {
        let java = line(&JAVA);
        let waywall = [line(&["/usr/bin/waywall", "wrap", "--"]), java.clone()].concat();
        for helper in [
            line(&["helper", "--gameDir", "/other"]),
            line(&["helper", "--gameDir", "/rsg", "--demo"]),
            line(&[
                "/srl/java",
                "-Xmx2g",
                "Main",
                "--gameDir",
                "/other",
                "--demo",
            ]),
        ] {
            for launched in [&java, &waywall] {
                let both = vec![(2, java.clone()), (3, helper.clone())];
                assert_eq!(games_among(launched, both), [2], "{helper:?}");
                assert!(
                    games_among(launched, vec![(3, helper.clone())]).is_empty(),
                    "{helper:?}"
                );
            }
        }
        // Nothing is known about how it was launched: nothing is taken for the game.
        assert!(games_among(&[], vec![(2, java)]).is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parent_and_group_from_stat() {
        assert_eq!(
            imp::parent_and_group("1234 (Render thread) S 99 1230 1200 0 -1"),
            Some((99, 1230))
        );
        assert_eq!(imp::parent_and_group("7 (a) b) R 3 6 5"), Some((3, 6)));
        assert_eq!(imp::parent_and_group("garbage"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_is_known_by_its_start() {
        let stat = |state: &str| {
            format!("7 (a) b) {state} 3 6 5 0 -1 4 10 0 0 0 1 2 0 0 20 0 9 0 81234 77 8 9")
        };
        assert_eq!(imp::ticks_in(&stat("S")), Some(81234));
        assert_eq!(imp::ticks_in(&stat("Z")), None);
        assert_eq!(imp::ticks_in("garbage"), None);

        let me = ProcessId::of(std::process::id()).unwrap();
        assert!(me.is_running());
        // The same pid, given to another process before or after.
        for start_ticks in [me.start_ticks - 1, me.start_ticks + 1] {
            assert!(!ProcessId { start_ticks, ..me }.is_running());
        }
        // Exited, and not reaped yet.
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let id = ProcessId::of(child.id()).unwrap();
        child.kill().unwrap();
        while id.is_running() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.wait().unwrap();
        assert_eq!(ProcessId::of(child.id()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_is_its_own_game_fallback() {
        let me = std::process::id();
        assert_eq!(game_pids(me, &command_line(me)), vec![me]);
        assert!(!outlives(me, &command_line(me)));
    }
}
