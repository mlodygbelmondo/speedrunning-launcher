//! Where a launcher keeps the files it is still downloading, so that the next one can remove what
//! a killed one left and nothing else.
//!
//! Every launcher process has a directory of its own, `<root>/<id>/`, under an id no other uses.
//! Next to it is `<id>.lock`, which the process keeps locked for as long as it lives; the system
//! lets go of it however the process ends. The lock file gets its name only once it is locked, so
//! whoever can lock one knows that its launcher is gone, and with it everyone who could still
//! write the files of `<id>/` or move them into place. Files anywhere else are never looked at.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// What a lock file says, so a file of someone else's isn't taken for one.
fn header(id: &str) -> String {
    format!("Speedrunning Launcher downloads {id}\n")
}

/// This process's directory. Dropping it removes the directory.
#[derive(Debug)]
pub(crate) struct Parts {
    dir: PathBuf,
    lock_path: PathBuf,
    seq: AtomicU64,
    /// Locked until the process ends. Declared last and closed last.
    _lock: File,
}

impl Parts {
    /// Removes what launchers that are gone left in `root`, then makes this one's directory. An
    /// error (no locks on this file system, say) means going without. Blocks on the disk.
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        static SESSION: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(root)?;
        remove_abandoned(root)?;

        let since_epoch = SystemTime::now().duration_since(UNIX_EPOCH);
        let id = format!(
            "{}-{}-{}",
            std::process::id(),
            since_epoch.map_or(0, |d| d.as_nanos()),
            SESSION.fetch_add(1, Ordering::Relaxed)
        );
        let (dir, lock_path) = (root.join(&id), root.join(format!("{id}.lock")));
        let new = root.join(format!("{id}.new"));
        let mut lock = File::options().write(true).create_new(true).open(&new)?;
        let locked = lock
            .try_lock()
            .map_err(io::Error::from)
            .and_then(|()| lock.write_all(header(&id).as_bytes()))
            .and_then(|()| fs::rename(&new, &lock_path));
        if let Err(e) = locked {
            let _ = fs::remove_file(&new);
            return Err(e);
        }
        if let Err(e) = fs::create_dir(&dir) {
            let _ = fs::remove_file(&lock_path);
            return Err(e);
        }
        Ok(Self {
            dir,
            lock_path,
            seq: AtomicU64::new(0),
            _lock: lock,
        })
    }

    /// A new file name in this process's directory.
    pub(crate) fn next(&self) -> PathBuf {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.dir.join(format!("{seq}.part"))
    }
}

impl Drop for Parts {
    fn drop(&mut self) {
        // Still locked. Whatever can't be removed now, the next launcher removes.
        let _ = remove_parts(&self.dir).and_then(|()| fs::remove_file(&self.lock_path));
    }
}

fn remove_abandoned(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)?.flatten() {
        let path = entry.path();
        let is_file = entry.file_type().is_ok_and(|t| t.is_file());
        if is_file && path.extension().is_some_and(|e| e == "lock") {
            // One that can't be removed doesn't keep the others, or this launcher, from going on.
            let _ = remove_if_abandoned(&path);
        }
    }
    Ok(())
}

fn remove_if_abandoned(lock_path: &Path) -> io::Result<()> {
    // Locked until this returns, so until everything is removed.
    let lock = File::options().read(true).write(true).open(lock_path)?;
    lock.try_lock()?;
    let dir = lock_path.with_extension("");
    let id = dir.file_name().unwrap_or_default().to_string_lossy();
    let mut text = Vec::new();
    (&lock).take(256).read_to_end(&mut text)?;
    if text != header(&id).as_bytes() {
        return Ok(());
    }
    remove_parts(&dir)?;
    fs::remove_file(lock_path)
}

/// Removes the directory of a launcher with its `<number>.part` files. If anything else is in
/// there, that stays, and so does the directory.
fn remove_parts(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|n| n.strip_suffix(".part"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if ours && entry.file_type()?.is_file() {
            fs::remove_file(entry.path())?;
        }
    }
    fs::remove_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("srl-core-parts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Every name under `dir`, sorted, with `/` on all systems.
    fn tree(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if entry.file_type().unwrap().is_dir() {
                out.extend(tree(&entry.path()).iter().map(|n| format!("{name}/{n}")));
            }
            out.push(name);
        }
        out.sort();
        out
    }

    /// What a killed launcher leaves: its files, and a lock file no one has locked.
    fn abandoned(root: &Path, id: &str) -> PathBuf {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("0.part"), "half").unwrap();
        fs::write(root.join(format!("{id}.lock")), header(id)).unwrap();
        dir
    }

    /// Another launcher cleans up at every point between making a file and publishing it.
    #[test]
    fn a_live_launchers_file_survives_a_clean_up_at_any_point() {
        let root = temp("live");
        let parts = Parts::open(&root).unwrap();
        let clean_up = || drop(Parts::open(&root).unwrap());

        clean_up();
        let part = parts.next();
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .open(&part)
            .unwrap();
        clean_up();
        file.write_all(b"whole").unwrap();
        clean_up();
        file.flush().unwrap();
        drop(file);
        clean_up();
        let dest = root.join("client.jar");
        fs::rename(&part, &dest).unwrap();
        clean_up();
        assert_eq!(fs::read(&dest).unwrap(), b"whole");

        drop(parts);
        assert_eq!(tree(&root), ["client.jar"], "nothing is left behind");
        fs::remove_dir_all(&root).unwrap();
    }

    /// Two launchers have two directories, even within one process.
    #[test]
    fn launchers_never_share_a_file() {
        let root = temp("two");
        let (a, b) = (Parts::open(&root).unwrap(), Parts::open(&root).unwrap());
        assert_ne!(a.dir, b.dir);
        let names = [a.next(), a.next(), b.next(), b.next()];
        for (i, name) in names.iter().enumerate() {
            assert!(!names[..i].contains(name));
        }
        drop((a, b));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_what_a_gone_launcher_left_is_removed() {
        let root = temp("gone");
        abandoned(&root, "1-1-0");
        // Nothing says that these are a launcher's.
        fs::create_dir(root.join("2-2-0")).unwrap();
        fs::write(root.join("2-2-0/0.part"), "no lock file").unwrap();
        abandoned(&root, "notes");
        fs::write(root.join("notes.lock"), "something else").unwrap();
        abandoned(&root, "3-3-0");
        fs::write(root.join("3-3-0.lock"), header("1-1-0")).unwrap();
        fs::write(root.join("4-4-0.lock"), "").unwrap();
        for name in [
            "client.jar.part",
            "client.jar.0.0.part",
            "0.part",
            "5-5-0.new",
        ] {
            fs::write(root.join(name), name).unwrap();
        }
        // In a launcher's directory, but not its files.
        let mixed = abandoned(&root, "6-6-0");
        fs::write(mixed.join("client.jar.part"), "foreign").unwrap();
        fs::write(mixed.join("notes.txt"), "foreign").unwrap();
        fs::create_dir(mixed.join("7.part")).unwrap();

        drop(Parts::open(&root).unwrap());
        let left = [
            "0.part",
            "2-2-0",
            "2-2-0/0.part",
            "3-3-0",
            "3-3-0.lock",
            "3-3-0/0.part",
            "4-4-0.lock",
            "5-5-0.new",
            "6-6-0",
            "6-6-0.lock",
            "6-6-0/7.part",
            "6-6-0/client.jar.part",
            "6-6-0/notes.txt",
            "client.jar.0.0.part",
            "client.jar.part",
            "notes",
            "notes.lock",
            "notes/0.part",
        ];
        assert_eq!(tree(&root), left);
        fs::remove_dir_all(&root).unwrap();
    }

    /// A link put in place of a launcher's directory or file leads nowhere.
    #[cfg(unix)]
    #[test]
    fn links_are_not_followed() {
        use std::os::unix::fs::symlink;
        let root = temp("links");
        let other = root.join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("0.part"), "foreign").unwrap();
        symlink(&other, root.join("1-1-0")).unwrap();
        fs::write(root.join("1-1-0.lock"), header("1-1-0")).unwrap();
        let dir = abandoned(&root, "2-2-0");
        symlink(other.join("0.part"), dir.join("1.part")).unwrap();
        fs::write(root.join("target"), header("3-3-0")).unwrap();
        symlink(root.join("target"), root.join("3-3-0.lock")).unwrap();

        drop(Parts::open(&root).unwrap());
        assert_eq!(fs::read(other.join("0.part")).unwrap(), b"foreign");
        assert!(root.join("target").exists() && root.join("3-3-0.lock").exists());
        assert!(!dir.join("0.part").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Many launchers starting, downloading and ending at once: none loses a file to another.
    #[test]
    fn launchers_starting_at_once_leave_each_other_alone() {
        let root = temp("many");
        for n in 0..20 {
            abandoned(&root, &format!("1-{n}-0"));
        }
        std::thread::scope(|s| {
            for thread in 0..8 {
                let root = &root;
                s.spawn(move || {
                    for round in 0..15 {
                        let parts = Parts::open(root).unwrap();
                        let part = parts.next();
                        fs::write(&part, "whole").unwrap();
                        let dest = root.join(format!("{thread}-{round}.jar"));
                        fs::rename(&part, &dest).unwrap();
                    }
                });
            }
        });
        let left = tree(&root);
        assert_eq!(left.len(), 8 * 15, "{left:?}");
        assert!(left.iter().all(|n| n.ends_with(".jar")), "{left:?}");
        fs::remove_dir_all(&root).unwrap();
    }
}
