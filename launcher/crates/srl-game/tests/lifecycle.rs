//! A game's life from start to exit, with shell scripts standing in for Java and waywall, in
//! folders with spaces in their names. No Minecraft, no network, nothing outside a temp folder.
#![cfg(target_os = "linux")]

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use srl_core::Mode;
use srl_game::{Escalation, GameProcess, LaunchCommand, QuitRequest, launch};

const GRACE: Duration = Duration::from_secs(5);

/// Stands in for the game: on SIGTERM it takes about a second to save its world, as Minecraft
/// does. Every SIGTERM that reaches it is a line in `stops`. `--crash` makes it die at once, the
/// way a JVM that can't start does; `--helper <folder>` makes it start a [`HELPER`] first.
const JAVA: &str = r#"
while [ $# -gt 0 ]; do
  case "$1" in
    --gameDir) dir=$2; shift ;;
    --helper) helper=$2; shift ;;
    --crash) echo "Could not reserve enough space for object heap"; exit 1 ;;
  esac
  shift
done
rm -f "$dir/world" "$dir/stops"
[ -z "$helper" ] || sh "$0.helper" --gameDir "$helper" &
stopping=
trap 'stopping=1; echo SIGTERM >> "$dir/stops"' TERM
echo $$ > "$dir/java.pid"
echo "Sound engine started"
while [ -z "$stopping" ]; do sleep 0.05; done
for i in 1 2 3 4 5 6 7 8 9 10; do sleep 0.1; done
echo saved > "$dir/world"
exit 143
"#;

/// Something the game started that isn't the game, though it names a game folder too. It counts
/// the SIGTERMs that reach it and stays.
const HELPER: &str = r#"
trap 'echo SIGTERM >> "$2/helper.stops"' TERM
echo $$ > "$2/helper.pid"
while :; do sleep 0.05; done
"#;

/// Stands in for waywall as its `main.c` behaves: runs the command as a child and exits when it
/// exits; a SIGTERM isn't handled, so it ends waywall at once and leaves the child running.
const WAYWALL: &str = r#"
shift 2
"$@" &
wait $!
"#;

struct Fake {
    root: PathBuf,
}

impl Fake {
    /// The programs are links to `sh` that get their script as the first argument, so that their
    /// command lines are what was launched, as a real program's are (a `#!` puts `sh` before it).
    fn new(name: &str) -> Fake {
        let root = std::env::temp_dir().join(format!("srl game {name} {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["java 21/bin", "my tools", "my instances/mcsr", "other game"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for program in ["java 21/bin/java", "my tools/waywall"] {
            std::os::unix::fs::symlink("/bin/sh", root.join(program)).unwrap();
        }
        for (file, text) in [
            ("java 21/java.sh", JAVA),
            ("java 21/java.sh.helper", HELPER),
            ("my tools/waywall.sh", WAYWALL),
        ] {
            std::fs::write(root.join(file), text).unwrap();
        }
        Fake { root }
    }

    fn path(&self, file: &str) -> String {
        self.root.join(file).display().to_string()
    }

    fn game_dir(&self) -> PathBuf {
        self.root.join("my instances/mcsr")
    }

    fn log(&self) -> PathBuf {
        self.root.join("my logs/rsg-latest.log")
    }

    fn command(&self, extra: &[&str]) -> LaunchCommand {
        let mut args = vec![
            self.path("java 21/java.sh"),
            "-Xmx2048m".to_string(),
            "net.fabricmc.loader.impl.launch.knot.KnotClient".to_string(),
        ];
        args.extend(extra.iter().map(|a| a.to_string()));
        args.extend(["--gameDir".to_string(), self.path("my instances/mcsr")]);
        LaunchCommand {
            program: self.root.join("java 21/bin/java"),
            args,
            cwd: self.game_dir(),
            env: Vec::new(),
        }
    }

    /// `waywall wrap -- <java> <args>`, as srl-tools' `waywall::wrap` builds it.
    fn wrapped(&self, extra: &[&str]) -> LaunchCommand {
        let cmd = self.command(extra);
        let mut args = vec![
            self.path("my tools/waywall.sh"),
            "wrap".to_string(),
            "--".to_string(),
            cmd.program.display().to_string(),
        ];
        args.extend(cmd.args);
        LaunchCommand {
            program: self.root.join("my tools/waywall"),
            args,
            ..cmd
        }
    }

    async fn start(&self, cmd: &LaunchCommand) -> GameProcess {
        let _ = std::fs::remove_file(self.game_dir().join("java.pid"));
        let game = launch::spawn(cmd, Mode::Rsg, self.log()).await.unwrap();
        wait_until("the game's title screen", || {
            read(&self.log()).contains("Sound engine started")
        })
        .await;
        game
    }

    fn java_pid(&self) -> u32 {
        pid_in(&self.game_dir().join("java.pid")).unwrap()
    }

    fn saved(&self) -> bool {
        self.game_dir().join("world").is_file()
    }

    /// How many times the game was told to quit.
    fn stops(&self) -> usize {
        read(&self.game_dir().join("stops")).lines().count()
    }
}

impl Drop for Fake {
    /// Nothing a failed test started outlives it.
    fn drop(&mut self) {
        for file in [
            "my instances/mcsr/java.pid",
            "my instances/mcsr/helper.pid",
            "other game/helper.pid",
        ] {
            if let Some(pid) = pid_in(&self.root.join(file)).filter(|p| alive(*p)) {
                end(pid);
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn pid_in(file: &Path) -> Option<u32> {
    read(file).trim().parse().ok()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn alive(pid: u32) -> bool {
    read(Path::new(&format!("/proc/{pid}/stat")))
        .rsplit_once(") ")
        .is_some_and(|(_, rest)| !rest.starts_with('Z'))
}

/// SIGKILL to one process a test here started.
fn end(pid: u32) {
    // SAFETY: a plain signal to a positive pid.
    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
}

async fn wait_until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..400 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Every way a start can go, one right after the other in the same folder: each one leaves the
/// next start working.
#[tokio::test]
async fn a_new_start_works_after_an_error_a_crash_a_stop_and_a_kill() {
    let fake = Fake::new("retry");

    // Java can't be started at all.
    let mut missing = fake.command(&[]);
    missing.program = fake.root.join("java 21/bin/missing");
    let err = launch::spawn(&missing, Mode::Rsg, fake.log())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("missing"), "{err:#}");

    // It starts and dies before its title screen.
    let crash = launch::spawn(&fake.command(&["--crash"]), Mode::Rsg, fake.log())
        .await
        .unwrap();
    let exit = crash.wait().await;
    assert_eq!((exit.code, exit.success), (Some(1), false));
    assert!(read(&fake.log()).contains("Could not reserve"));

    // At once again: it runs, with its own log; the crash's log is kept.
    let game = fake.start(&fake.command(&[])).await;
    assert!(game.is_running());
    assert_eq!(game.pid(), fake.java_pid());
    // The command has the access token in it.
    assert!(!format!("{game:?}").contains("--gameDir"), "{game:?}");
    assert!(!read(&fake.log()).contains("Could not reserve"));
    assert!(read(&fake.log().with_file_name("rsg-previous.log")).contains("Could not reserve"));

    // Stopped: told once, and it saves first.
    let report = game.stop_detailed(GRACE).await;
    assert_eq!(report.request, Some(QuitRequest::Signal));
    assert_eq!(report.escalated, None);
    assert_eq!(fake.stops(), 1);
    assert!(fake.saved() && !alive(game.pid()));

    // Killed, and started once more.
    let game = fake.start(&fake.command(&[])).await;
    game.kill().await;
    assert!(!game.is_running() && !alive(game.pid()));
    let game = fake.start(&fake.command(&[])).await;
    assert!(game.is_running());
    game.kill().await;
}

/// Two `stop_detailed` calls are two requests to the game, and the second one neither cuts the
/// save short nor escalates.
#[tokio::test]
async fn a_second_stop_does_not_cut_the_save_short() {
    let fake = Fake::new("two stops");
    let game = fake.start(&fake.command(&[])).await;
    let (one, two) = tokio::join!(game.stop_detailed(GRACE), async {
        wait_until("the first stop", || fake.stops() == 1).await;
        assert!(game.is_running() && !fake.saved());
        game.stop_detailed(GRACE).await
    });
    assert_eq!(fake.stops(), 2);
    assert!(fake.saved() && !alive(game.pid()));
    assert_eq!((one.escalated, two.escalated), (None, None));
}

/// Under waywall the game is the wrapper's child, and the wrapper's command line has the game's
/// in it. Stop must reach only the game: waywall dies of the SIGTERM at once, and a launcher that
/// took that for the game's exit would let the next Play start in the folder of a game that is
/// still saving.
#[tokio::test]
async fn stop_under_waywall_waits_until_the_game_has_saved() {
    let fake = Fake::new("waywall");
    let game = fake.start(&fake.wrapped(&[])).await;
    let (wrapper, java) = (game.pid(), fake.java_pid());
    assert_ne!(wrapper, java, "the wrapper is the process we started");

    let (report, wrapper_waited) = tokio::join!(game.stop_detailed(GRACE), async {
        wait_until("the stop", || fake.stops() == 1).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        alive(wrapper) && !fake.saved()
    });
    assert!(!alive(java), "the game still runs after its exit was seen");
    assert!(fake.saved(), "the exit was seen before the game saved");
    assert!(wrapper_waited, "the wrapper went before the game");
    assert_eq!(fake.stops(), 1);
    assert_eq!(report.request, Some(QuitRequest::Signal));
    assert_eq!(report.escalated, None);

    // The next start has the folder to itself, and a kill takes the wrapper and the game.
    let game = fake.start(&fake.wrapped(&[])).await;
    let java = fake.java_pid();
    let report = game.stop_detailed(Duration::from_millis(100)).await;
    assert_eq!(report.escalated, Some(Escalation::Killed));
    assert!(!alive(game.pid()) && !alive(java));
}

/// The wrapper goes first (waywall crashed, or something ended it). The game it left behind is
/// still the running game: Stop reaches it, and only its end is the exit.
async fn outlives_its_wrapper(name: &str, adopted: bool) {
    let fake = Fake::new(name);
    let mut game = fake.start(&fake.wrapped(&[])).await;
    if adopted {
        game = GameProcess::adopt(game.pid(), Mode::Rsg, fake.log());
    }
    let java = fake.java_pid();
    end(game.pid());
    wait_until("the wrapper's end", || !alive(game.pid())).await;
    // Longer than an adopted game's poll.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(alive(java) && fake.stops() == 0);
    assert!(game.is_running(), "ended while the game still runs");

    let report = game.stop_detailed(GRACE).await;
    assert_eq!(report.escalated, None);
    assert_eq!(fake.stops(), 1);
    assert!(fake.saved() && !alive(java));

    // Again, ended with a kill; then the folder is free for the next start.
    let game = fake.start(&fake.wrapped(&[])).await;
    let java = fake.java_pid();
    end(game.pid());
    wait_until("the wrapper's end", || !alive(game.pid())).await;
    game.kill().await;
    assert!(!alive(java));
    let game = fake.start(&fake.command(&[])).await;
    assert!(game.is_running());
    game.kill().await;
}

#[tokio::test]
async fn a_game_that_outlives_its_wrapper_is_still_running() {
    outlives_its_wrapper("orphan", false).await;
}

/// The same for a game an earlier launcher session started.
#[tokio::test]
async fn an_adopted_game_that_outlives_its_wrapper_is_still_running() {
    outlives_its_wrapper("adopted orphan", true).await;
}

/// A process the game started that names a game folder too, another one's or the same: it is
/// neither the game nor a sign that the game still runs, with the wrapper there or gone. No stop
/// reaches it.
#[tokio::test]
async fn a_helper_with_a_game_folder_is_not_the_game() {
    for (folder, wrapper) in [
        ("other game", None),
        ("other game", Some("stays")),
        ("other game", Some("dies")),
        ("my instances/mcsr", None),
        ("my instances/mcsr", Some("dies")),
    ] {
        let case = format!("helper in {folder:?}, wrapper {wrapper:?}");
        let fake = Fake::new("helper");
        let extra = ["--helper", &fake.path(folder)];
        let cmd = match wrapper {
            Some(_) => fake.wrapped(&extra),
            None => fake.command(&extra),
        };
        let game = fake.start(&cmd).await;
        let folder = fake.root.join(folder);
        wait_until("the helper", || {
            pid_in(&folder.join("helper.pid")).is_some()
        })
        .await;
        let (java, helper) = (fake.java_pid(), pid_in(&folder.join("helper.pid")).unwrap());
        if wrapper == Some("dies") {
            end(game.pid());
            wait_until("the wrapper's end", || !alive(game.pid())).await;
        }

        let stop = tokio::time::timeout(GRACE, game.stop_detailed(GRACE * 2)).await;
        assert_eq!(fake.stops(), 1, "the game wasn't told to quit: {case}");
        let report = stop.unwrap_or_else(|_| panic!("the helper counts as the game: {case}"));
        assert_eq!(report.escalated, None, "{case}");
        assert!(fake.saved() && !alive(java), "{case}");
        assert_eq!(read(&folder.join("helper.stops")), "", "{case}");
        assert!(alive(helper), "{case}");
    }

    // A kill of a game whose wrapper is gone takes only the game.
    let fake = Fake::new("helper kill");
    let game = fake
        .start(&fake.wrapped(&["--helper", &fake.path("other game")]))
        .await;
    let helper_pid = fake.root.join("other game/helper.pid");
    wait_until("the helper", || pid_in(&helper_pid).is_some()).await;
    let (java, helper) = (fake.java_pid(), pid_in(&helper_pid).unwrap());
    end(game.pid());
    // Until the launcher has seen the wrapper's end, a kill takes everything it started.
    let wrapper = PathBuf::from(format!("/proc/{}", game.pid()));
    wait_until("the launcher to see it", || !wrapper.exists()).await;
    let killed = tokio::time::timeout(GRACE, game.kill()).await;
    assert!(killed.is_ok(), "the helper counts as the game");
    assert!(!alive(java) && alive(helper));
}
