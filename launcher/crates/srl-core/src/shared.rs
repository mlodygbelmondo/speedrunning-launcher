//! The shared 1.16.1 game directory, `instances/mcsr`.
//!
//! Ranked, RSG, FSG and SSG play in one directory, the way a player keeps one MultiMC instance
//! and turns mods on and off: the same options, keys, configs, resource packs and worlds. A mode
//! is the set of mods Play puts into `mods/` (srl-mods) plus the few files that must differ per
//! mode, kept here:
//!
//! - **Atum's settings** (`PER_MODE_FILES`): an SSG seed typed into Atum must never carry over
//!   into an RSG run. On a switch the outgoing mode's copy goes to `.srl-modes/<mode>/` and the
//!   incoming mode's comes back (or none: Atum starts from its defaults).
//! - **Which mode played when**: Stats count a world for the mode that created it. Worlds from
//!   before the shared directory are listed by name; newer ones go to the mode whose game was
//!   started last before the world was created.
//!
//! Everything lives in `instances/mcsr/.srl-modes/` (`state.json` and one folder per mode), which
//! the game ignores.
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{Mode, Paths};

/// The shared directory's name under `instances/`.
pub const DIR: &str = "mcsr";

/// The launcher's own folder in the shared directory.
pub const STATE_DIR: &str = ".srl-modes";

/// Files each mode keeps for itself, relative to the game directory: Atum's settings, which hold
/// the seed and the world type (SpeedrunAPI versions, global toggle, then the older Atum
/// properties).
pub const PER_MODE_FILES: [&str; 3] = [
    "config/mcsr/atum.json",
    "config/mcsr/atum.global",
    "config/atum/atum.properties",
];

/// Sessions kept for Stats; older ones only matter for worlds that are long deleted.
const MAX_SESSIONS: usize = 5000;

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    /// The mode whose per-mode files are in place now.
    #[serde(default)]
    current: Option<Mode>,
    /// Set mid-switch once the outgoing mode's files are safely stashed aside and the incoming
    /// mode's files are being moved into the shared directory, so retrying after a partial I/O
    /// failure never loses or cross-contaminates per-mode files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switching_to: Option<Mode>,
    /// Game starts, oldest first.
    #[serde(default)]
    sessions: Vec<Session>,
    /// Worlds moved in from a mode's own directory, by folder name.
    #[serde(default)]
    worlds: BTreeMap<String, Mode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Session {
    mode: Mode,
    /// Milliseconds since the Unix epoch.
    started_ms: i64,
}

fn shared_dir(paths: &Paths) -> PathBuf {
    paths.instances().join(DIR)
}

fn state_file(paths: &Paths) -> PathBuf {
    shared_dir(paths).join(STATE_DIR).join("state.json")
}

fn mode_files(paths: &Paths, mode: Mode) -> PathBuf {
    shared_dir(paths).join(STATE_DIR).join(mode.id())
}

fn load_strict(paths: &Paths) -> Result<State> {
    let path = state_file(paths);
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn load(paths: &Paths) -> State {
    load_strict(paths).unwrap_or_default()
}

fn save(paths: &Paths, state: &State) -> Result<()> {
    let file = state_file(paths);
    let dir = file.parent().expect("state file has a parent");
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = file.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(state)?;
    if let Err(e) = fs::write(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, &file) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", file.display()));
    }
    Ok(())
}

/// The mode whose per-mode files are in place, if the launcher knows.
pub fn current(paths: &Paths) -> Option<Mode> {
    let state = load(paths);
    state.current.or(state.switching_to)
}

/// Puts `mode`'s per-mode files into the shared directory, the previous mode's aside. Call it
/// before the mode's game starts (never while a game of the directory runs).
pub fn switch_to(paths: &Paths, mode: Mode) -> Result<()> {
    if !mode.is_shared() {
        bail!("{} does not use the shared directory", mode.id());
    }
    let mut state = load_strict(paths)?;
    let game = shared_dir(paths);
    if state.current == Some(mode) && state.switching_to.is_none() {
        // A switch away from `mode` that failed (or died) partway left the files it had already
        // moved aside. They come back now: else the game starts from Atum's defaults, and the
        // next switch puts those over the player's settings.
        return bring_back(&mode_files(paths, mode), &game);
    }
    // With no known previous mode (and no interrupted switch), the files in place are the ones
    // the player has always used: they become this mode's.
    let active = state.current.or(state.switching_to);
    if let Some(prev) = active {
        if prev != mode {
            let aside = mode_files(paths, prev);
            for rel in PER_MODE_FILES {
                stash_file(&game.join(rel), &aside.join(rel))?;
            }
            // All of `prev`'s files are now safely stashed; record the in-progress switch so a
            // retry or switch to another mode knows any file placed into `game` belongs to `mode`.
            state.current = None;
            state.switching_to = Some(mode);
            save(paths, &state)?;
        }
        bring_back(&mode_files(paths, mode), &game)?;
    }
    state.current = Some(mode);
    state.switching_to = None;
    save(paths, &state)
}

/// Where `mode`'s own copy of the per-mode file `rel` (one of `PER_MODE_FILES`) is now: in the
/// shared directory while `mode` is the current mode (or no mode is known yet), else aside in
/// `.srl-modes/<mode>/`. It may not exist (the mode starts from Atum's defaults). For copies of
/// the shared directory that must carry one mode's settings, not whichever mode played last.
pub fn per_mode_file(paths: &Paths, mode: Mode, rel: &str) -> PathBuf {
    match current(paths) {
        Some(m) if m != mode => mode_files(paths, mode).join(rel),
        _ => shared_dir(paths).join(rel),
    }
}

/// Moves a mode's own files from `aside` into the game directory. A file that is there by now was
/// written after the mode's copy went aside, so it is the newer one and stays; the older copy
/// makes way ([`retire`]), so it can't come back later.
fn bring_back(aside: &Path, game: &Path) -> Result<()> {
    for rel in PER_MODE_FILES {
        let (from, to) = (aside.join(rel), game.join(rel));
        if !from.is_file() {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
        match place(&from, &to) {
            Ok(()) => {
                fs::remove_file(&from).with_context(|| format!("removing {}", from.display()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !to.is_dir() => {
                retire(&from, &to)?;
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("moving {} to {}", from.display(), to.display()));
            }
        }
    }
    Ok(())
}

/// Removes `old`, a mode's copy that the later `newer` takes the place of. What it says is kept as
/// `<file>.replaced`, where no switch looks: it may be the only copy of the player's settings. A
/// name that is taken is passed over (`-2`, `-3`, … as for the import's backups), so neither an
/// earlier copy nor a file of the player's is ever lost to a later one.
fn retire(old: &Path, newer: &Path) -> Result<()> {
    // The same: an earlier try ended between placing the file and removing it.
    if !same_file(old, newer) {
        let mut base = old.as_os_str().to_os_string();
        base.push(".replaced");
        let mut kept = PathBuf::from(&base);
        let mut n = 2;
        while let Err(e) = place(old, &kept) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(e).with_context(|| format!("keeping {}", old.display()));
            }
            // Kept already, by a try that ended before removing it.
            if same_file(old, &kept) {
                break;
            }
            let mut name = base.clone();
            name.push(format!("-{n}"));
            kept = name.into();
            n += 1;
        }
    }
    fs::remove_file(old).with_context(|| format!("removing {}", old.display()))
}

/// Whether both are files (not links) with the same content. False if one can't be read.
fn same_file(a: &Path, b: &Path) -> bool {
    let read = |p: &Path| {
        let is_file = fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
        is_file.then(|| fs::read(p).ok()).flatten()
    };
    read(a).is_some_and(|a| Some(a) == read(b))
}

/// Gives the file `from` the name `to` as well, or fails with `AlreadyExists`. The system decides
/// in one step, so a file written to `to` at any moment is never replaced (`fs::rename` would).
fn place(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    tests::before_place();
    match fs::hard_link(from, to) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => copy_new(from, to),
        done => done,
    }
}

/// [`place`] on a file system without hard links (FAT, some network drives).
fn copy_new(from: &Path, to: &Path) -> std::io::Result<()> {
    let bytes = fs::read(from)?;
    let mut file = fs::File::options().write(true).create_new(true).open(to)?;
    file.write_all(&bytes).inspect_err(|_| {
        // Ours, and only a part of the settings: the next try starts over.
        let _ = fs::remove_file(to);
    })
}

/// Moves `from` to `to` (replacing `to`) if `from` exists; leaves `to` untouched when `from` is
/// absent so retrying after a partial failure never deletes a file that was already moved. A copy
/// at `to` is one that a failed switch left there: `from` is newer, and the copy is kept
/// ([`retire`]).
fn stash_file(from: &Path, to: &Path) -> Result<()> {
    if !from.is_file() {
        return Ok(());
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    if to.is_file() {
        retire(to, from)?;
    }
    match fs::remove_file(to) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", to.display())),
    }
    fs::rename(from, to).with_context(|| format!("moving {} to {}", from.display(), to.display()))
}

/// Notes that a game of `mode` started now, for [`WorldModes`].
pub fn record_session(paths: &Paths, mode: Mode) -> Result<()> {
    record_session_at(paths, mode, now_ms())
}

fn record_session_at(paths: &Paths, mode: Mode, started_ms: i64) -> Result<()> {
    if !mode.is_shared() {
        bail!("{} does not use the shared directory", mode.id());
    }
    let mut state = load_strict(paths)?;
    state.sessions.push(Session { mode, started_ms });
    if state.sessions.len() > MAX_SESSIONS {
        let cut = state.sessions.len() - MAX_SESSIONS;
        state.sessions.drain(..cut);
    }
    save(paths, &state)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Which mode a world of the shared directory belongs to. Loaded once per Stats scan.
#[derive(Clone, Debug, Default)]
pub struct WorldModes {
    state: State,
}

impl WorldModes {
    pub fn load(paths: &Paths) -> Self {
        Self { state: load(paths) }
    }

    /// The mode of the world in `world_dir` (a folder in `instances/mcsr/saves`), created at
    /// `created_ms` if known (else the folder's own time is read).
    pub fn mode_of(&self, world_dir: &Path, created_ms: Option<i64>) -> Mode {
        let name = world_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(mode) = self.state.worlds.get(&name) {
            return *mode;
        }
        let created = created_ms.or_else(|| folder_time_ms(world_dir));
        created
            .and_then(|at| {
                self.state
                    .sessions
                    .iter()
                    .rev()
                    .find(|s| s.started_ms <= at)
                    .map(|s| s.mode)
            })
            .or(self.state.current)
            .unwrap_or(Mode::Rsg)
    }
}

/// When the folder was created (or, where the file system can't say, last changed).
pub fn folder_time_ms(dir: &Path) -> Option<i64> {
    let meta = fs::metadata(dir).ok()?;
    let at = meta.created().or_else(|_| meta.modified()).ok()?;
    Some(at.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// What [`migrate`] did, for the launcher log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Migration {
    /// The mode whose directory became `instances/mcsr`.
    pub base: Option<Mode>,
    /// Worlds moved into the shared `saves/`, per mode.
    pub moved_worlds: Vec<(Mode, usize)>,
    /// Old directories kept as `instances/old-<mode>`.
    pub kept: Vec<PathBuf>,
}

impl Migration {
    pub fn is_empty(&self) -> bool {
        self.base.is_none() && self.moved_worlds.is_empty() && self.kept.is_empty()
    }
}

/// Moves the per-mode directories of earlier versions (`instances/ranked`, `rsg`, `fsg`, `ssg`)
/// into the shared one. The most recently played becomes `instances/mcsr` as it is (its options,
/// configs and resource packs are the player's newest); the others give their worlds (renamed on
/// a clash) and Atum settings, and the rest of each stays as `instances/old-<mode>`, nothing
/// deleted. Safe to call on every start: a step that failed (a file held open on Windows) is
/// tried again next time. Call it before anything else touches the instances.
pub fn migrate(paths: &Paths) -> Result<Migration> {
    let instances = paths.instances();
    let shared = shared_dir(paths);
    let olds: Vec<Mode> = Mode::SHARED
        .into_iter()
        .filter(|m| instances.join(m.id()).is_dir())
        .collect();
    let mut done = Migration::default();
    if olds.is_empty() {
        return Ok(done);
    }
    let mut state = load_strict(paths)?;
    let mut rest = olds.clone();
    if !shared.exists() {
        let base = *olds
            .iter()
            .max_by_key(|m| last_played(&instances.join(m.id())))
            .expect("not empty");
        fs::rename(instances.join(base.id()), &shared)
            .with_context(|| format!("moving instances/{} to instances/{DIR}", base.id()))?;
        for name in world_names(&shared.join("saves")) {
            state.worlds.insert(name, base);
        }
        state.current = Some(base);
        save(paths, &state)?;
        done.base = Some(base);
        rest.retain(|m| *m != base);
    }
    for mode in rest {
        let old = instances.join(mode.id());
        let saves = shared.join("saves");
        let mut moved = 0;
        for name in world_names(&old.join("saves")) {
            fs::create_dir_all(&saves).with_context(|| format!("creating {}", saves.display()))?;
            let to = free_name(&saves, &name, mode);
            let to_name = to.file_name().unwrap().to_string_lossy().into_owned();
            fs::rename(old.join("saves").join(&name), &to)
                .with_context(|| format!("moving {name} into {}", saves.display()))?;
            state.worlds.insert(to_name, mode);
            // Persist after each moved world so an error mid-loop never loses earlier mappings.
            save(paths, &state)?;
            moved += 1;
        }
        let own = mode_files(paths, mode);
        for rel in PER_MODE_FILES {
            let (from, to) = (old.join(rel), own.join(rel));
            if from.is_file() && !to.exists() {
                fs::create_dir_all(to.parent().unwrap())?;
                fs::copy(&from, &to)
                    .with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
            }
        }
        save(paths, &state)?;
        let keep = free_dir(&instances, &format!("old-{}", mode.id()));
        fs::rename(&old, &keep)
            .with_context(|| format!("moving instances/{} to {}", mode.id(), keep.display()))?;
        if moved > 0 {
            done.moved_worlds.push((mode, moved));
        }
        done.kept.push(keep);
    }
    Ok(done)
}

/// The newest of the times a mode's directory was played in: its options.txt (the game writes it
/// on every start) and its saves folder.
fn last_played(dir: &Path) -> std::time::SystemTime {
    ["options.txt", "saves"]
        .iter()
        .filter_map(|f| fs::metadata(dir.join(f)).and_then(|m| m.modified()).ok())
        .max()
        .unwrap_or(UNIX_EPOCH)
}

/// The world folders in `saves` (no symlinks, no files).
fn world_names(saves: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(saves) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// `saves/<name>`, or `<name> (<MODE>)`, `<name> (<MODE> 2)`… if that is taken.
fn free_name(saves: &Path, name: &str, mode: Mode) -> PathBuf {
    let plain = saves.join(name);
    if !taken(&plain) {
        return plain;
    }
    let tag = mode.id().to_uppercase();
    (1..)
        .map(|n| match n {
            1 => saves.join(format!("{name} ({tag})")),
            n => saves.join(format!("{name} ({tag} {n})")),
        })
        .find(|p| !taken(p))
        .expect("an unused name")
}

fn free_dir(parent: &Path, name: &str) -> PathBuf {
    (1..)
        .map(|n| match n {
            1 => parent.join(name),
            n => parent.join(format!("{name}-{n}")),
        })
        .find(|p| !taken(p))
        .expect("an unused name")
}

/// Whether something (even a dangling link) has that name. Windows file names are
/// case-insensitive, so there a name differing only in case counts as taken too.
fn taken(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("srl-shared-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn atum_settings_stay_with_their_mode() {
        let root = temp("switch");
        let paths = Paths::new(&root);
        let game = paths.instance(Mode::Rsg);
        let atum = game.join(PER_MODE_FILES[0]);
        write(&atum, r#"{"seed":""}"#);
        // The first mode keeps what is there.
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), r#"{"seed":""}"#);
        // SSG starts from Atum's defaults, and its seed never reaches RSG.
        switch_to(&paths, Mode::Ssg).unwrap();
        assert!(!atum.exists());
        write(&atum, r#"{"seed":"2483313382402348964"}"#);
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), r#"{"seed":""}"#);
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(
            fs::read_to_string(&atum).unwrap(),
            r#"{"seed":"2483313382402348964"}"#
        );
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(current(&paths), Some(Mode::Ssg));
        // Each mode's copy, wherever it is now.
        assert_eq!(per_mode_file(&paths, Mode::Ssg, PER_MODE_FILES[0]), atum);
        assert_eq!(
            fs::read_to_string(per_mode_file(&paths, Mode::Rsg, PER_MODE_FILES[0])).unwrap(),
            r#"{"seed":""}"#
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// What the per-mode files in `dir` say, in the order of `PER_MODE_FILES`.
    fn contents(dir: &Path) -> [Option<String>; 3] {
        PER_MODE_FILES.map(|rel| fs::read_to_string(dir.join(rel)).ok())
    }

    /// `<mode> <file>` in every per-mode file of a mode.
    fn settings_of(mode: Mode) -> [Option<String>; 3] {
        PER_MODE_FILES.map(|rel| Some(format!("{} {rel}", mode.id())))
    }

    /// The mode's game starts and quits: Atum writes a file that is missing, with its defaults.
    fn play(game: &Path) {
        for rel in PER_MODE_FILES {
            if !game.join(rel).exists() {
                write(&game.join(rel), "defaults");
            }
        }
    }

    /// RSG to SSG fails at one of the files, and the player goes back to RSG: it has all three
    /// of its files, then and after the next two switches.
    #[test]
    fn a_failed_switch_loses_nothing_of_the_mode() {
        for (broken, file) in PER_MODE_FILES.iter().enumerate() {
            let root = temp(&format!("failed-switch-{broken}"));
            let paths = Paths::new(&root);
            let game = paths.instance(Mode::Rsg);
            for (rel, text) in PER_MODE_FILES.iter().zip(settings_of(Mode::Rsg)) {
                write(&game.join(rel), &text.unwrap());
            }
            switch_to(&paths, Mode::Rsg).unwrap();

            // A folder in the way: this file can't be put aside, the ones before it can.
            let in_the_way = mode_files(&paths, Mode::Rsg).join(file);
            write(&in_the_way.join("x"), "");
            assert!(switch_to(&paths, Mode::Ssg).is_err());
            let moved = contents(&game).iter().filter(|c| c.is_none()).count();
            assert_eq!(moved, broken, "the switch stopped at file {broken}");

            switch_to(&paths, Mode::Rsg).unwrap();
            let back = contents(&game);
            play(&game);

            fs::remove_dir_all(&in_the_way).unwrap();
            switch_to(&paths, Mode::Ssg).unwrap();
            assert_eq!(contents(&game), [None, None, None], "RSG's are aside");
            for (rel, text) in PER_MODE_FILES.iter().zip(settings_of(Mode::Ssg)) {
                write(&game.join(rel), &text.unwrap());
            }
            switch_to(&paths, Mode::Rsg).unwrap();
            let later = contents(&game);
            eprintln!("file {broken} failed; back in RSG: {back:?}; two switches later: {later:?}");
            assert_eq!(back, settings_of(Mode::Rsg), "file {broken}");
            assert_eq!(later, settings_of(Mode::Rsg), "file {broken}");
            switch_to(&paths, Mode::Ssg).unwrap();
            assert_eq!(contents(&game), settings_of(Mode::Ssg), "file {broken}");
            fs::remove_dir_all(&root).unwrap();
        }
    }

    /// RSG with `old` in atum.json, after a switch to SSG that failed at the second file: `old` is
    /// aside. Returns atum.json's two places, in the game directory and aside.
    fn cut_off_switch(paths: &Paths) -> (PathBuf, PathBuf) {
        let game = paths.instance(Mode::Rsg);
        write(&game.join(PER_MODE_FILES[0]), "old");
        write(&game.join(PER_MODE_FILES[1]), "global");
        switch_to(paths, Mode::Rsg).unwrap();
        let (atum, kept) = fail_to_leave_rsg(paths);
        assert_eq!(fs::read_to_string(&kept).unwrap(), "old");
        (atum, kept)
    }

    /// A switch from RSG to SSG that fails at the second file, with atum.json aside by then.
    fn fail_to_leave_rsg(paths: &Paths) -> (PathBuf, PathBuf) {
        let game = paths.instance(Mode::Rsg);
        let aside = mode_files(paths, Mode::Rsg);
        let in_the_way = aside.join(PER_MODE_FILES[1]);
        fs::create_dir_all(&in_the_way).unwrap();
        assert!(switch_to(paths, Mode::Ssg).is_err());
        fs::remove_dir(&in_the_way).unwrap();
        let (atum, kept) = (game.join(PER_MODE_FILES[0]), aside.join(PER_MODE_FILES[0]));
        assert!(!atum.exists() && kept.exists());
        (atum, kept)
    }

    /// What the copies next to `kept` say that no switch reads, by name.
    fn replaced(kept: &Path) -> Vec<(String, String)> {
        let mut out: Vec<_> = fs::read_dir(kept.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().unwrap().is_file())
            .map(|e| (e.file_name().into_string().unwrap(), e.path()))
            .filter(|(name, _)| name.starts_with("atum.json.replaced"))
            .map(|(name, path)| (name, fs::read_to_string(path).unwrap()))
            .collect();
        out.sort();
        out
    }

    fn named(copies: &[(&str, &str)]) -> Vec<(String, String)> {
        let own = |(name, text): &(&str, &str)| (name.to_string(), text.to_string());
        copies.iter().map(own).collect()
    }

    /// Two failed switches, with settings saved after each: both older versions stay, and the
    /// newest is the one in use.
    #[test]
    fn a_second_conflict_keeps_the_first_ones_copy() {
        let root = temp("two-conflicts");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        write(&atum, "newer");
        switch_to(&paths, Mode::Rsg).unwrap();
        fail_to_leave_rsg(&paths);
        write(&atum, "newest");
        switch_to(&paths, Mode::Rsg).unwrap();

        assert_eq!(fs::read_to_string(&atum).unwrap(), "newest");
        assert!(!kept.exists());
        let both = named(&[
            ("atum.json.replaced", "old"),
            ("atum.json.replaced-2", "newer"),
        ]);
        assert_eq!(replaced(&kept), both);
        // Ordinary switches neither bring them back nor add to them.
        for mode in [Mode::Ssg, Mode::Rsg, Mode::Fsg, Mode::Rsg] {
            switch_to(&paths, mode).unwrap();
        }
        assert_eq!(fs::read_to_string(&atum).unwrap(), "newest");
        assert_eq!(replaced(&kept), both);
        fs::remove_dir_all(&root).unwrap();
    }

    /// The player goes on to the other mode instead of back: the same conflict, met while the
    /// newer settings go aside.
    #[test]
    fn leaving_the_mode_keeps_the_older_copy_too() {
        let root = temp("leaving");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        write(&atum, "new");
        switch_to(&paths, Mode::Ssg).unwrap();
        assert!(!atum.exists(), "RSG's settings in SSG");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "new");
        assert_eq!(replaced(&kept), named(&[("atum.json.replaced", "old")]));
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        fs::remove_dir_all(&root).unwrap();
    }

    /// Names that are taken, by whatever, are passed over.
    #[test]
    fn a_replaced_copy_takes_no_ones_name() {
        let root = temp("taken-names");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        let name = |n: &str| kept.with_file_name(format!("atum.json.replaced{n}"));
        write(&name(""), "the player's own");
        write(&name("-2/notes.txt"), "in a folder");
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("nowhere"), name("-3")).unwrap();
        #[cfg(not(unix))]
        write(&name("-3"), "one more");
        write(&atum, "new");
        switch_to(&paths, Mode::Rsg).unwrap();

        assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        assert!(!kept.exists() && !root.join("nowhere").exists());
        assert_eq!(fs::read_to_string(name("")).unwrap(), "the player's own");
        let notes = fs::read_to_string(name("-2").join("notes.txt"));
        assert_eq!(notes.unwrap(), "in a folder");
        assert!(fs::symlink_metadata(name("-3")).is_ok());
        assert_eq!(fs::read_to_string(name("-4")).unwrap(), "old");
        fs::remove_dir_all(&root).unwrap();
    }

    /// The launcher dies between the two steps of a move, which leaves a file under both names.
    /// The next switch finishes it, with every earlier copy still there and none made twice.
    #[test]
    fn a_move_cut_off_halfway_is_finished_later() {
        let root = temp("halfway");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        let copy = kept.with_file_name("atum.json.replaced");
        write(&copy, "from before");

        // Coming back: in place already, not yet gone from the mode's folder.
        place(&kept, &atum).unwrap();
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "old");
        assert!(!kept.exists());
        let before = ("atum.json.replaced", "from before");
        assert_eq!(replaced(&kept), named(&[before]));

        // Making way for newer settings: kept already, and then the next file fails as well.
        fail_to_leave_rsg(&paths);
        write(&atum, "new");
        place(&kept, &kept.with_file_name("atum.json.replaced-2")).unwrap();
        let global = paths.instance(Mode::Rsg).join(PER_MODE_FILES[1]);
        let text = fs::read_to_string(&global).unwrap();
        fs::remove_file(&global).unwrap();
        write(
            &mode_files(&paths, Mode::Rsg).join(PER_MODE_FILES[1]),
            &text,
        );
        fs::create_dir(&global).unwrap();
        for _ in 0..3 {
            assert!(switch_to(&paths, Mode::Rsg).is_err());
            assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        }
        fs::remove_dir(&global).unwrap();
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        assert_eq!(fs::read_to_string(&global).unwrap(), text);
        assert!(!kept.exists());
        assert_eq!(
            replaced(&kept),
            named(&[before, ("atum.json.replaced-2", "old")])
        );
        fs::remove_dir_all(&root).unwrap();
    }

    /// Settings written after a failed switch are the newer ones: they stay, and the older copy
    /// doesn't come back, not even once the player deletes them.
    #[test]
    fn a_replaced_copy_never_comes_back() {
        let root = temp("replaced");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        write(&atum, "new");
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        assert!(!kept.exists());
        // Still there for the player, under a name no switch uses.
        let replaced = kept.with_file_name("atum.json.replaced");
        assert_eq!(fs::read_to_string(&replaced).unwrap(), "old");

        fs::remove_file(&atum).unwrap();
        for mode in [Mode::Rsg, Mode::Ssg, Mode::Rsg, Mode::Fsg, Mode::Rsg] {
            switch_to(&paths, mode).unwrap();
            assert!(!atum.exists(), "the old copy is back in {}", mode.id());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    /// The same when the switch died after RSG's files went aside, while SSG's came in.
    #[test]
    fn a_retry_keeps_what_was_written_since() {
        let root = temp("retry");
        let paths = Paths::new(&root);
        let atum = paths.instance(Mode::Rsg).join(PER_MODE_FILES[0]);
        write(&atum, "rsg");
        switch_to(&paths, Mode::Rsg).unwrap();
        write(
            &mode_files(&paths, Mode::Ssg).join(PER_MODE_FILES[0]),
            "ssg old",
        );
        stash_file(
            &atum,
            &mode_files(&paths, Mode::Rsg).join(PER_MODE_FILES[0]),
        )
        .unwrap();
        let mut state = load(&paths);
        (state.current, state.switching_to) = (None, Some(Mode::Ssg));
        save(&paths, &state).unwrap();

        write(&atum, "ssg new");
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "ssg new");
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "rsg");
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(fs::read_to_string(&atum).unwrap(), "ssg new");
        fs::remove_dir_all(&root).unwrap();
    }

    thread_local! {
        /// Runs once on this thread, right before a file is put in place.
        static BEFORE_PLACE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_place() {
        if let Some(run) = BEFORE_PLACE.take() {
            run();
        }
    }

    /// Settings saved after every check, right before the older copy would come back, still win.
    #[test]
    fn a_save_during_the_switch_is_never_replaced() {
        let root = temp("save-race");
        let paths = Paths::new(&root);
        let (atum, kept) = cut_off_switch(&paths);
        let to = atum.clone();
        BEFORE_PLACE.set(Some(Box::new(move || {
            assert!(!to.exists());
            write(&to, "new");
        })));
        switch_to(&paths, Mode::Rsg).unwrap();
        assert!(BEFORE_PLACE.take().is_none(), "the save didn't run");
        assert_eq!(fs::read_to_string(&atum).unwrap(), "new");
        assert!(!kept.exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Both ways to put a file in place leave one that is there alone.
    #[test]
    fn placing_never_replaces() {
        let root = temp("place");
        let (from, to) = (root.join("from"), root.join("to"));
        write(&from, "old");
        for put in [place, copy_new] {
            put(&from, &to).unwrap();
            assert_eq!(fs::read_to_string(&to).unwrap(), "old");
            fs::remove_file(&to).unwrap();
            write(&to, "new");
            let err = put(&from, &to).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read_to_string(&to).unwrap(), "new");
            fs::remove_file(&to).unwrap();
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worlds_go_to_the_mode_that_made_them() {
        let root = temp("worlds");
        let paths = Paths::new(&root);
        record_session_at(&paths, Mode::Rsg, 1_000).unwrap();
        record_session_at(&paths, Mode::Ssg, 5_000).unwrap();
        let w = WorldModes::load(&paths);
        let saves = paths.instance(Mode::Rsg).join("saves");
        assert_eq!(w.mode_of(&saves.join("a"), Some(2_000)), Mode::Rsg);
        assert_eq!(w.mode_of(&saves.join("b"), Some(5_001)), Mode::Ssg);
        // Older than every session: the fallback.
        assert_eq!(w.mode_of(&saves.join("c"), Some(10)), Mode::Rsg);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn old_mode_directories_become_one() {
        let root = temp("migrate");
        let paths = Paths::new(&root);
        let inst = paths.instances();
        write(&inst.join("rsg/options.txt"), "fov:0.0\n");
        write(&inst.join("rsg/saves/Random Speedrun #1/level.dat"), "r");
        write(&inst.join("ssg/saves/Random Speedrun #1/level.dat"), "s");
        write(&inst.join("ssg/saves/Set Speedrun #4/level.dat"), "s");
        write(&inst.join("ssg/config/mcsr/atum.json"), r#"{"seed":"1"}"#);
        write(&inst.join("ranked/options.txt"), "fov:1.0\n");
        // RSG was played last (files only: Windows opens no directory to set its time).
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(inst.join("rsg/options.txt"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        let m = migrate(&paths).unwrap();
        assert_eq!(m.base, Some(Mode::Rsg));
        assert_eq!(m.moved_worlds, vec![(Mode::Ssg, 2)]);
        let shared = inst.join("mcsr");
        assert_eq!(
            fs::read_to_string(shared.join("options.txt")).unwrap(),
            "fov:0.0\n"
        );
        assert!(
            shared
                .join("saves/Random Speedrun #1 (SSG)/level.dat")
                .is_file()
        );
        assert!(inst.join("old-ranked/options.txt").is_file());
        assert!(inst.join("old-ssg").is_dir());
        assert!(!inst.join("rsg").exists() && !inst.join("ssg").exists());
        let w = WorldModes::load(&paths);
        let saves = shared.join("saves");
        assert_eq!(
            w.mode_of(&saves.join("Random Speedrun #1"), None),
            Mode::Rsg
        );
        assert_eq!(w.mode_of(&saves.join("Set Speedrun #4"), None), Mode::Ssg);
        assert_eq!(current(&paths), Some(Mode::Rsg));
        // SSG's seed comes back when SSG plays.
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(
            fs::read_to_string(shared.join(PER_MODE_FILES[0])).unwrap(),
            r#"{"seed":"1"}"#
        );
        // Nothing left to do.
        assert!(migrate(&paths).unwrap().is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn rejects_non_shared_corrupt_state_and_preserves_retry_aside() {
        let root = temp("safety");
        let paths = Paths::new(&root);
        assert!(switch_to(&paths, Mode::Draftout).is_err());
        assert!(record_session(&paths, Mode::Draftout).is_err());

        // atum.global is isolated per mode too.
        let game = paths.instance(Mode::Rsg);
        let global = game.join("config/mcsr/atum.global");
        write(&global, "true");
        switch_to(&paths, Mode::Rsg).unwrap();
        switch_to(&paths, Mode::Ssg).unwrap();
        assert!(!global.exists());
        switch_to(&paths, Mode::Rsg).unwrap();
        assert_eq!(fs::read_to_string(&global).unwrap(), "true");

        // Simulated retry after partial failure: `prev`'s atum.json was already moved to `aside`,
        // `game/atum.json` is missing, and `state.current` is still `Some(Rsg)`. Retrying
        // `switch_to(Ssg)` must not delete `aside/atum.json`.
        let rsg_aside = mode_files(&paths, Mode::Rsg).join(PER_MODE_FILES[0]);
        write(&rsg_aside, r#"{"seed":"saved-before-failure"}"#);
        let _ = fs::remove_file(game.join(PER_MODE_FILES[0]));
        switch_to(&paths, Mode::Ssg).unwrap();
        assert_eq!(
            fs::read_to_string(&rsg_aside).unwrap(),
            r#"{"seed":"saved-before-failure"}"#
        );

        // Corrupt state.json is rejected rather than overwritten.
        fs::write(state_file(&paths), b"{not json").unwrap();
        assert!(switch_to(&paths, Mode::Rsg).is_err());
        assert!(record_session(&paths, Mode::Rsg).is_err());
        assert_eq!(fs::read(state_file(&paths)).unwrap(), b"{not json");
        fs::remove_dir_all(&root).unwrap();
    }
}
