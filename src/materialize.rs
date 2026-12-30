//! Putting a version on disk without ever showing half of it: the whole
//! version is built next to the project and swapped in with one
//! `renameat2(RENAME_EXCHANGE)`.

use crate::hash::{Hash, Hasher};
use crate::manifest::{Kind, Manifest};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// Fetch these objects in order, giving each to the callback.
pub type Fetch<'a> =
    dyn FnMut(&[Hash], &mut dyn FnMut(Hash, Vec<u8>) -> io::Result<()>) -> io::Result<()> + 'a;

/// Where versions are built: `ROOT/.niruvault/stage/`.
pub fn stage_root(root: &Path) -> PathBuf {
    root.join(".niruvault").join("stage")
}

/// Remove stages a killed run left behind (never live folders).
/// A stage that still holds not managed folders (a run killed between the
/// swap and moving them back) is never deleted: its `.keep` note names the
/// project, the folders go back there, or the stage is kept in
/// `.niruvault/kept/`.
pub fn clean_stages(root: &Path) {
    let sr = stage_root(root);
    let Ok(rd) = fs::read_dir(&sr) else { return };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.extension().is_some_and(|x| x == "keep") {
            continue;
        }
        let note = keep_note(&p);
        if let Ok(text) = fs::read_to_string(&note) {
            let mut lines = text.lines();
            let target = PathBuf::from(lines.next().unwrap_or(""));
            let keep: Vec<String> = lines.map(str::to_string).collect();
            if !target.as_os_str().is_empty() && !keep.is_empty() {
                let _ = settle_kept(&p, &target, &keep);
                let _ = fs::remove_file(&note);
                continue;
            }
        }
        let _ = fs::remove_dir_all(&p);
    }
    // Notes whose stage is gone.
    if let Ok(rd) = fs::read_dir(&sr) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "keep") && !p.with_extension("").exists() {
                let _ = fs::remove_file(p);
            }
        }
    }
}

fn keep_note(stage: &Path) -> PathBuf {
    let mut s = stage.as_os_str().to_owned();
    s.push(".keep");
    PathBuf::from(s)
}

/// Move what `from` holds at `rel` to `to` at `rel`: a rename when `to`
/// has nothing there, else entry by entry into a folder that appeared in
/// the meantime. Nothing is ever overwritten or deleted; what cannot move
/// stays in `from`.
fn move_back(from: &Path, to: &Path) -> io::Result<()> {
    let Ok(md) = fs::symlink_metadata(from) else {
        return Ok(());
    };
    if fs::symlink_metadata(to).is_err() {
        if let Some(p) = to.parent() {
            fs::create_dir_all(p)?;
        }
        return fs::rename(from, to);
    }
    let to_is_dir = fs::symlink_metadata(to)
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if md.is_dir() && to_is_dir {
        for e in fs::read_dir(from)?.flatten() {
            move_back(&e.path(), &to.join(e.file_name()))?;
        }
        // Empty now (everything moved): only then is the folder removed.
        let _ = fs::remove_dir(from);
    }
    Ok(())
}

/// After the swap: the not managed paths go from the old folder (now in
/// `stage`) back into `target`. Then the stage is deleted, unless any of
/// them is still in it: then it is kept in `.niruvault/kept/` and the
/// answer says where.
pub fn settle_kept(stage: &Path, target: &Path, keep: &[String]) -> io::Result<Option<PathBuf>> {
    for rel in keep {
        move_back(&stage.join(rel), &target.join(rel))?;
    }
    let left = keep
        .iter()
        .any(|rel| fs::symlink_metadata(stage.join(rel)).is_ok());
    if !left {
        fs::remove_dir_all(stage)?;
        return Ok(None);
    }
    let sr = stage
        .parent()
        .ok_or_else(|| io::Error::other("stage without a parent"))?;
    let kept = sr.parent().unwrap_or(sr).join("kept");
    fs::create_dir_all(&kept)?;
    let dst = kept.join(stage.file_name().unwrap_or_default());
    fs::rename(stage, &dst)?;
    Ok(Some(dst))
}

/// renameat2 through the raw system call (musl has no wrapper).
unsafe fn renameat2(a: &CString, b: &CString, flags: libc::c_uint) -> libc::c_long {
    libc::syscall(
        libc::SYS_renameat2,
        libc::AT_FDCWD,
        a.as_ptr(),
        libc::AT_FDCWD,
        b.as_ptr(),
        flags,
    )
}

fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::other("path with NUL"))
}

/// Swap two folders in one step.
pub fn exchange(a: &Path, b: &Path) -> io::Result<()> {
    let (ca, cb) = (cpath(a)?, cpath(b)?);
    // SAFETY: valid C strings; AT_FDCWD for both.
    let r = unsafe { renameat2(&ca, &cb, libc::RENAME_EXCHANGE) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Rename, but never over something that exists.
pub fn rename_new(a: &Path, b: &Path) -> io::Result<()> {
    let (ca, cb) = (cpath(a)?, cpath(b)?);
    // SAFETY: as above.
    let r = unsafe { renameat2(&ca, &cb, libc::RENAME_NOREPLACE) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_mtime(path: &Path, ns: i64) {
    if ns <= 0 {
        return;
    }
    let Ok(c) = cpath(path) else { return };
    let ts = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: ns.div_euclid(1_000_000_000) as libc::time_t,
            tv_nsec: ns.rem_euclid(1_000_000_000) as _,
        },
    ];
    // SAFETY: valid path and timespec array.
    unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            ts.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

/// Copy with a reflink when the file system can, else bytes; checks the
/// hash of what was copied.
fn copy_checked(from: &Path, to: &Path, want: &Hash) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let src = File::open(from)?;
    let dst = File::create(to)?;
    // FICLONE = _IOW(0x94, 9, int)
    const FICLONE: libc::c_ulong = 0x4004_9409;
    // SAFETY: two valid descriptors.
    let cloned = unsafe { libc::ioctl(dst.as_raw_fd(), FICLONE as _, src.as_raw_fd()) } == 0;
    drop(dst);
    if !cloned {
        let mut s = src;
        let mut d = File::create(to)?;
        io::copy(&mut s, &mut d)?;
        d.sync_all()?;
    }
    let (h, _, _) = crate::scan::hash_file(to)?;
    Ok(h == *want)
}

pub struct Plan<'a> {
    /// The folder the version ends up as (may not exist yet).
    pub target: PathBuf,
    pub version: &'a Manifest,
    /// The folder's current content as scanned, if it exists.
    pub current: Option<&'a Manifest>,
    /// Cache files in the current folder to carry over (relative paths).
    pub carry: &'a [String],
    /// Paths inside the folder NIRUVAULT does not manage: never written
    /// from the version, and moved (renamed, never copied) from the old
    /// folder into the new one right after the swap.
    pub keep: &'a [String],
    /// Any local file with this content (a whole-file hash), to copy
    /// instead of downloading.
    pub local_copy: &'a dyn Fn(&Hash) -> Option<PathBuf>,
}

pub struct Outcome {
    pub downloaded: u64,
    pub linked: u64,
    pub copied: u64,
}

/// Build `plan.version` in a stage, fetching what is missing with `fetch`
/// (hashes in order, each delivered to the callback), then, if
/// `still_same()` says the folder did not change meanwhile, swap it in.
pub fn materialize(
    plan: &Plan,
    fetch: &mut Fetch,
    still_same: &mut dyn FnMut() -> bool,
    progress: &mut dyn FnMut(u64),
) -> io::Result<Outcome> {
    let root = plan
        .target
        .parent()
        .ok_or_else(|| io::Error::other("project without a parent folder"))?;
    fs::create_dir_all(root)?;
    let sr = stage_root(root);
    fs::create_dir_all(&sr)?;
    let stage = sr.join(format!(
        "{}-{}",
        std::process::id(),
        crate::scan::now_nanos()
    ));
    let result = build(plan, &stage, fetch, progress);
    let out = match result {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_dir_all(&stage);
            return Err(e);
        }
    };
    if !still_same() {
        let _ = fs::remove_dir_all(&stage);
        return Err(io::Error::other(
            "the project changed while the new version was fetched; it was left as it is",
        ));
    }
    if plan.target.exists() {
        let note = keep_note(&stage);
        if !plan.keep.is_empty() {
            // Written before the swap: a run killed right after it still
            // knows where the not managed folders belong.
            let mut text = plan.target.to_string_lossy().into_owned();
            for k in plan.keep {
                text.push('\n');
                text.push_str(k);
            }
            fs::write(&note, text)?;
        }
        exchange(&stage, &plan.target)?;
        // The stage now holds the old folder.
        if plan.keep.is_empty() {
            fs::remove_dir_all(&stage)?;
        } else {
            let kept = settle_kept(&stage, &plan.target, plan.keep)?;
            let _ = fs::remove_file(&note);
            if let Some(k) = kept {
                return Err(io::Error::other(format!(
                    "a folder NIRUVAULT does not manage appeared during the swap; the old one is kept in {}",
                    k.display()
                )));
            }
        }
    } else {
        rename_new(&stage, &plan.target)?;
    }
    crate::util::fsync_dir(root)?;
    Ok(out)
}

fn build(
    plan: &Plan,
    stage: &Path,
    fetch: &mut Fetch,
    progress: &mut dyn FnMut(u64),
) -> io::Result<Outcome> {
    fs::create_dir(stage)?;
    let mut out = Outcome {
        downloaded: 0,
        linked: 0,
        copied: 0,
    };
    let cur_dir = plan.target.clone();
    let current: HashMap<&str, &crate::manifest::Entry> = plan
        .current
        .map(|m| m.files.iter().map(|e| (e.path.as_str(), e)).collect())
        .unwrap_or_default();
    // Room for what must be written (hard links cost nothing).
    let need: u64 = plan
        .version
        .files
        .iter()
        .filter(|e| e.kind == Kind::File)
        .filter(|e| {
            !current
                .get(e.path.as_str())
                .map(|c| c.same_content(e))
                .unwrap_or(false)
        })
        .map(|e| e.size)
        .sum();
    let (free, _) = crate::util::disk_space(stage);
    if free > 0 && need + (64 << 20) > free {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "not enough room: {} needed, {} free",
                crate::util::human_bytes(need),
                crate::util::human_bytes(free)
            ),
        ));
    }
    let mut later: Vec<(PathBuf, &crate::manifest::Entry)> = Vec::new();
    for e in &plan.version.files {
        // Not managed here: never written from the vault.
        if plan.keep.iter().any(|k| crate::ignore::under(&e.path, k)) {
            continue;
        }
        let dst = stage.join(&e.path);
        if let Some(p) = dst.parent() {
            fs::create_dir_all(p)?;
        }
        match e.kind {
            Kind::Dir => fs::create_dir_all(&dst)?,
            Kind::Link => std::os::unix::fs::symlink(e.target.as_deref().unwrap_or(""), &dst)?,
            Kind::File => {
                let hash = e.hash.unwrap_or(Hash([0; 32]));
                if e.size == 0 {
                    File::create(&dst)?;
                } else if current
                    .get(e.path.as_str())
                    .map(|c| c.same_content(e))
                    .unwrap_or(false)
                    && fs::hard_link(cur_dir.join(&e.path), &dst).is_ok()
                {
                    out.linked += 1;
                    progress(e.size);
                    continue;
                } else if let Some(src) = (plan.local_copy)(&hash) {
                    if copy_checked(&src, &dst, &hash).unwrap_or(false) {
                        out.copied += 1;
                        progress(e.size);
                    } else {
                        later.push((dst.clone(), e));
                        continue;
                    }
                } else {
                    later.push((dst.clone(), e));
                    continue;
                }
                finish_file(&dst, e)?;
            }
        }
    }
    for (dst, e) in later {
        let mut f = File::create(&dst)?;
        let mut h = Hasher::new();
        let chunks = e.content_chunks();
        fetch(&chunks, &mut |_, data| {
            h.update(&data);
            f.write_all(&data)?;
            progress(data.len() as u64);
            Ok(())
        })?;
        f.sync_all()?;
        drop(f);
        let (whole, _) = h.finish();
        if Some(whole) != e.hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} did not arrive whole", e.path),
            ));
        }
        out.downloaded += 1;
        finish_file(&dst, e)?;
    }
    // Cache files (peaks) come along so the DAW does not rebuild them.
    for rel in plan.carry {
        if plan.keep.iter().any(|k| crate::ignore::under(rel, k)) {
            continue;
        }
        let dst = stage.join(rel);
        if dst.exists() || fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        if let Some(p) = dst.parent() {
            let _ = fs::create_dir_all(p);
        }
        let _ = fs::hard_link(cur_dir.join(rel), &dst);
    }
    // Folder times last (writing inside a folder changes its time).
    crate::util::fsync_dir(stage)?;
    Ok(out)
}

fn finish_file(dst: &Path, e: &crate::manifest::Entry) -> io::Result<()> {
    let mode = if e.exec { 0o755 } else { 0o644 };
    let md = fs::metadata(dst)?;
    if md.permissions().mode() & 0o777 != mode {
        // A hard link shares its mode with the current file, which already
        // has the same content and bit; only fresh files get here.
        fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
    }
    set_mtime(dst, e.mtime);
    Ok(())
}

/// Remove a project folder that the server holds as a version: renamed
/// into the stage first (one step), then deleted.
pub fn remove_project(dir: &Path) -> io::Result<()> {
    let root = dir.parent().ok_or_else(|| io::Error::other("no parent"))?;
    let sr = stage_root(root);
    fs::create_dir_all(&sr)?;
    let gone = sr.join(format!("removed-{}", crate::scan::now_nanos()));
    fs::rename(dir, &gone)?;
    fs::remove_dir_all(&gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Entry;

    #[test]
    fn exchange_swaps_two_folders_in_one_step() {
        let d = crate::util::test_dir("xchg");
        fs::create_dir_all(d.join("a")).unwrap();
        fs::create_dir_all(d.join("b")).unwrap();
        fs::write(d.join("a/x"), b"a").unwrap();
        fs::write(d.join("b/x"), b"b").unwrap();
        exchange(&d.join("a"), &d.join("b")).unwrap();
        assert_eq!(fs::read(d.join("a/x")).unwrap(), b"b");
        assert!(rename_new(&d.join("a"), &d.join("b")).is_err());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_version_is_built_beside_and_swapped_in_with_peaks_kept() {
        let d = crate::util::test_dir("mat");
        let p = d.join("Song");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("Song.RPP"), b"v1").unwrap();
        fs::write(p.join("kick.wav"), b"kick").unwrap();
        fs::write(p.join("kick.wav.reapeaks"), b"pk").unwrap();
        let cur = Manifest::new(
            "reaper/Song",
            "h",
            0,
            vec![
                Entry::file("Song.RPP", 2, 0, false, Hash::of(b"v1"), vec![]),
                Entry::file("kick.wav", 4, 0, false, Hash::of(b"kick"), vec![]),
            ],
        );
        let new = Manifest::new(
            "reaper/Song",
            "h",
            0,
            vec![
                Entry::file(
                    "Song.RPP",
                    2,
                    1_700_000_000_000_000_000,
                    false,
                    Hash::of(b"v2"),
                    vec![],
                ),
                Entry::file("kick.wav", 4, 0, false, Hash::of(b"kick"), vec![]),
                Entry::file("snare.wav", 5, 0, false, Hash::of(b"snare"), vec![]),
                Entry::dir("Renders"),
            ],
        );
        let objects: HashMap<Hash, Vec<u8>> = [b"v2".to_vec(), b"snare".to_vec()]
            .into_iter()
            .map(|v| (Hash::of(&v), v))
            .collect();
        let carry = vec!["kick.wav.reapeaks".to_string()];
        let none = |_: &Hash| None;
        let plan = Plan {
            target: p.clone(),
            version: &new,
            current: Some(&cur),
            carry: &carry,
            keep: &[],
            local_copy: &none,
        };
        let mut fetched = 0;
        let out = materialize(
            &plan,
            &mut |hs, each| {
                for h in hs {
                    fetched += 1;
                    each(*h, objects[h].clone())?;
                }
                Ok(())
            },
            &mut || true,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((out.downloaded, out.linked), (2, 1));
        assert_eq!(fetched, 2);
        assert_eq!(fs::read(p.join("Song.RPP")).unwrap(), b"v2");
        assert_eq!(fs::read(p.join("kick.wav.reapeaks")).unwrap(), b"pk");
        assert!(p.join("Renders").is_dir());
        assert!(fs::read_dir(stage_root(&d)).unwrap().next().is_none());
        // A change during the fetch: nothing is swapped.
        let err = materialize(&plan, &mut |_, _| Ok(()), &mut || false, &mut |_| {});
        assert!(err.is_err());
        assert_eq!(fs::read(p.join("Song.RPP")).unwrap(), b"v2");
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_damaged_or_failed_download_leaves_the_project_untouched() {
        let d = crate::util::test_dir("matfail");
        let p = d.join("Song");
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("a"), b"old").unwrap();
        let new = Manifest::new(
            "reaper/Song",
            "h",
            0,
            vec![Entry::file("a", 3, 0, false, Hash::of(b"new"), vec![])],
        );
        let none = |_: &Hash| None;
        let plan = Plan {
            target: p.clone(),
            version: &new,
            current: None,
            carry: &[],
            keep: &[],
            local_copy: &none,
        };
        let r = materialize(
            &plan,
            &mut |_, each| each(Hash::of(b"bad"), b"bad".to_vec()),
            &mut || true,
            &mut |_| {},
        );
        assert!(r.is_err());
        let r = materialize(
            &plan,
            &mut |_, _| Err(io::Error::other("network gone")),
            &mut || true,
            &mut |_| {},
        );
        assert!(r.is_err());
        assert_eq!(fs::read(p.join("a")).unwrap(), b"old");
        assert!(fs::read_dir(stage_root(&d)).unwrap().next().is_none());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn not_managed_folders_move_back_and_are_never_deleted() {
        let d = crate::util::test_dir("keep");
        let target = d.join("lib");
        let stage = stage_root(&d).join("1-2");
        // After the swap: the old folder (in the stage) holds the samples.
        fs::create_dir_all(stage.join("NIRU/P")).unwrap();
        fs::write(stage.join("NIRU/P/k.wav"), b"k").unwrap();
        fs::write(stage.join("old.wav"), b"o").unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("new.wav"), b"n").unwrap();
        let keep = vec!["NIRU".to_string()];
        assert_eq!(settle_kept(&stage, &target, &keep).unwrap(), None);
        assert_eq!(fs::read(target.join("NIRU/P/k.wav")).unwrap(), b"k");
        assert!(!stage.exists());
        // A folder of that name appeared in between: merged in, nothing
        // overwritten, what cannot move is kept aside.
        fs::create_dir_all(stage.join("NIRU/P")).unwrap();
        fs::write(stage.join("NIRU/P/k.wav"), b"other").unwrap();
        fs::write(stage.join("NIRU/P/s.wav"), b"s").unwrap();
        let kept = settle_kept(&stage, &target, &keep).unwrap().unwrap();
        assert_eq!(fs::read(target.join("NIRU/P/k.wav")).unwrap(), b"k");
        assert_eq!(fs::read(target.join("NIRU/P/s.wav")).unwrap(), b"s");
        assert_eq!(fs::read(kept.join("NIRU/P/k.wav")).unwrap(), b"other");
        // A run killed between the swap and moving back: the next clean
        // finds the note and moves the folder home instead of deleting it.
        fs::remove_dir_all(target.join("NIRU")).unwrap();
        let stage = stage_root(&d).join("3-4");
        fs::create_dir_all(stage.join("NIRU/P")).unwrap();
        fs::write(stage.join("NIRU/P/k.wav"), b"k").unwrap();
        fs::write(keep_note(&stage), format!("{}\nNIRU", target.display())).unwrap();
        let junk = stage_root(&d).join("5-6");
        fs::create_dir_all(&junk).unwrap();
        clean_stages(&d);
        assert_eq!(fs::read(target.join("NIRU/P/k.wav")).unwrap(), b"k");
        assert!(!stage.exists() && !keep_note(&stage).exists() && !junk.exists());
    }
}
