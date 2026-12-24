//! Layout storage under `$XDG_STATE_HOME/encore/layouts/<name>.json`.
//!
//! The file name is authoritative: `list()` and `load()` report the name the
//! file is stored under, whatever `name` the JSON carries. Every function has
//! an `_in` variant that takes the layouts directory, so tests (and callers
//! with their own store) never touch the process environment.

use crate::model::{Layout, SCHEMA};
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Name of the layout the watcher keeps current. Login restore uses it.
pub const AUTO: &str = "last";

/// Rollback snapshot saved automatically right before `encore switch`.
pub const PREVIOUS: &str = "previous";

/// Prefix for automatic per-monitor-topology layouts (e.g. `profile-DP-1_eDP-1`).
pub const PROFILE_PREFIX: &str = "profile-";

/// Build the layout name for a monitor profile key (e.g. `eDP-1` -> `profile-eDP-1`).
pub fn profile_layout_name(key: &str) -> Option<String> {
    let name = format!("{PROFILE_PREFIX}{key}");
    validate(&name).ok().map(|()| name)
}

/// Whether `name` is an automatically maintained monitor-profile layout.
pub fn is_profile_layout(name: &str) -> bool {
    name.starts_with(PROFILE_PREFIX) && name.len() > PROFILE_PREFIX.len()
}

/// Number of rotated generations of `last` kept as `last-1` .. `last-3`.
pub const BACKUPS: usize = 3;

/// Generation `last-N` is replaced at most once per `BACKUP_SPACING[N-1]`,
/// and only by a copy that has itself sat in `last-(N-1)` for that
/// generation's spacing. A bad `last` therefore needs at least 15 min to
/// reach `last-2` and 4 h 15 min to reach `last-3`: once the generations
/// are filled, a burst of bad writes cannot push every good copy out for
/// at least 4 hours.
pub const BACKUP_SPACING: [Duration; BACKUPS] = [
    Duration::from_secs(15 * 60),
    Duration::from_secs(4 * 60 * 60),
    Duration::from_secs(24 * 60 * 60),
];

/// Name of backup generation `n` (1-based) of the auto-saved layout.
pub fn backup_name(n: usize) -> String {
    format!("{AUTO}-{n}")
}

/// `$XDG_STATE_HOME/encore`, falling back to `~/.local/state/encore`.
pub fn state_dir() -> PathBuf {
    state_dir_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
}

/// `state_dir` with the environment passed in.
pub fn state_dir_from(xdg_state_home: Option<OsString>, home: Option<OsString>) -> PathBuf {
    // The XDG spec says relative values are invalid and must be ignored.
    let base = xdg_state_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home.map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("encore")
}

pub fn layouts_dir() -> PathBuf {
    state_dir().join("layouts")
}

/// File in the state dir that names the layout restored last, written by
/// every restore that is not a dry run. `encore restored` prints it for the
/// bar widget.
pub const RESTORED: &str = "restored";

/// Record `name` as the layout restored last.
pub fn record_restored(name: &str) -> Result<()> {
    record_restored_in(&state_dir(), name)
}

/// `record_restored` with the state dir passed in.
pub fn record_restored_in(state: &Path, name: &str) -> Result<()> {
    validate(name)?;
    ensure_dir(state)?;
    write_atomic(&state.join(RESTORED), format!("{name}\n").as_bytes())
}

/// The layout restored last, if one was recorded and it is still saved.
pub fn restored() -> Option<String> {
    restored_in(&state_dir())
}

/// `restored` with the state dir passed in (layouts live in its `layouts`).
pub fn restored_in(state: &Path) -> Option<String> {
    let text = fs::read_to_string(state.join(RESTORED)).ok()?;
    let name = text.trim();
    // A hand-edited or foreign file must not name a path outside the store,
    // and a layout deleted since is no longer one to show.
    let path = path_in(&state.join("layouts"), name).ok()?;
    path.is_file().then(|| name.to_string())
}

/// Create `dir` (and parents) private to the user if it does not exist.
pub fn ensure_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

pub fn validate(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(anyhow!(
            "layout name `{name}` must be 1-64 characters of [A-Za-z0-9_-]"
        ));
    }
    Ok(())
}

pub fn path_for(name: &str) -> Result<PathBuf> {
    path_in(&layouts_dir(), name)
}

pub fn path_in(dir: &Path, name: &str) -> Result<PathBuf> {
    validate(name)?;
    Ok(dir.join(format!("{name}.json")))
}

pub fn save(layout: &Layout) -> Result<PathBuf> {
    save_in(&layouts_dir(), layout)
}

pub fn save_in(dir: &Path, layout: &Layout) -> Result<PathBuf> {
    save_at(dir, layout, SystemTime::now())
}

/// `save_in` with the wall clock injected (backup rotation compares ages).
pub fn save_at(dir: &Path, layout: &Layout, now: SystemTime) -> Result<PathBuf> {
    let path = path_in(dir, &layout.name)?;
    ensure_dir(dir)?;
    let bytes = serde_json::to_vec_pretty(layout)?;
    if layout.name == AUTO {
        // A failed rotation must not stop the save itself.
        if let Err(e) = rotate_backups(dir, now) {
            eprintln!("encore: rotating backups of `{AUTO}` failed: {e:#}");
        }
    }
    write_atomic(&path, &bytes)?;
    Ok(path)
}

/// Write `bytes` to `path` through a private temp file and a rename, so a
/// reader (or a crash) sees either the old file or the new one, never a mix.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_via_temp(path, bytes, true, None)
}

fn write_atomic_at(path: &Path, bytes: &[u8], mtime: SystemTime) -> Result<()> {
    write_via_temp(path, bytes, true, Some(mtime))
}

/// Write `bytes` to `path` with a private temp file. With `replace`, the
/// temp file is renamed over `path`; without, it is hard-linked to `path`,
/// which fails if `path` exists (also when it appears concurrently), and
/// the temp file is removed either way.
fn write_via_temp(
    path: &Path,
    bytes: &[u8],
    replace: bool,
    mtime: Option<SystemTime>,
) -> Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or(Path::new("."));
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    // Unique per process and per call, so concurrent writers never share a
    // temp file. The leading dot and `.tmp` keep it out of `list()`.
    let tmp = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    // Launch commands can carry anything that was on an app's command line,
    // so the file is created 0600 rather than chmod-ed after the write.
    let result = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Some(t) = mtime {
            file.set_modified(t)?;
        }
        if replace {
            fs::rename(&tmp, path)
        } else {
            let linked = fs::hard_link(&tmp, path);
            let _ = fs::remove_file(&tmp);
            linked
        }
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", path.display()));
    }
    // Make the rename itself durable; best effort.
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Shift `last` into the backup generations before it is overwritten.
/// Oldest first, so each copy moves at most one step per call. Generation N
/// is replaced only when it is missing or older than its spacing, and (for
/// N > 1) only when generation N-1 is older than its own spacing, so a
/// fresh copy never cascades straight through. File mtimes record when each
/// generation was last replaced.
pub fn rotate_backups(dir: &Path, now: SystemTime) -> Result<()> {
    for n in (1..=BACKUPS).rev() {
        let dst = path_in(dir, &backup_name(n))?;
        let src = if n == 1 {
            path_in(dir, AUTO)?
        } else {
            path_in(dir, &backup_name(n - 1))?
        };
        if !src.exists() || !older_than(&dst, now, BACKUP_SPACING[n - 1]) {
            continue;
        }
        if n > 1 && !older_than(&src, now, BACKUP_SPACING[n - 2]) {
            continue;
        }
        // Copy, not rename: the source keeps its own promotion time, and if
        // the write that follows fails, `last` is still there. Validate the
        // layout first so a corrupt or truncated file never overwrites a good
        // backup generation.
        let bytes = fs::read(&src).with_context(|| format!("reading {}", src.display()))?;
        if decode(&bytes).is_err() {
            continue;
        }
        write_atomic_at(&dst, &bytes, now)?;
    }
    Ok(())
}

/// True when `path` is missing or its mtime is at least `age` before `now`
/// (or in the future after a backwards clock step, so rotation never stalls).
fn older_than(path: &Path, now: SystemTime, age: Duration) -> bool {
    match fs::metadata(path).and_then(|m| m.modified()) {
        Ok(t) => now.duration_since(t).map(|d| d >= age).unwrap_or(true),
        Err(_) => true,
    }
}

pub fn load(name: &str) -> Result<Layout> {
    load_in(&layouts_dir(), name)
}

pub fn load_in(dir: &Path, name: &str) -> Result<Layout> {
    let path = path_in(dir, name)?;
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut layout = decode(&bytes).with_context(|| format!("decoding {}", path.display()))?;
    layout.name = name.to_string();
    Ok(layout)
}

/// Parse a layout, refusing schema versions this build does not understand.
fn decode(bytes: &[u8]) -> Result<Layout> {
    let value: serde_json::Value = serde_json::from_slice(bytes)?;
    match value.get("schema").and_then(|s| s.as_u64()) {
        Some(s) if s == u64::from(SCHEMA) => {}
        Some(s) => bail!("layout schema {s} is not supported (this encore reads schema {SCHEMA})"),
        None => bail!("not a layout: no `schema` field"),
    }
    Ok(serde_json::from_value(value)?)
}

pub fn delete(name: &str) -> Result<()> {
    delete_in(&layouts_dir(), name)
}

pub fn delete_in(dir: &Path, name: &str) -> Result<()> {
    let path = path_in(dir, name)?;
    fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

/// Rename layout `from` to `to`: the file, and the `name` stored inside it.
/// Never replaces an existing layout.
pub fn rename(from: &str, to: &str) -> Result<PathBuf> {
    rename_in(&layouts_dir(), from, to)
}

pub fn rename_in(dir: &Path, from: &str, to: &str) -> Result<PathBuf> {
    let src = path_in(dir, from)?;
    let dst = path_in(dir, to)?;
    if from == to {
        bail!("`{from}` already has that name");
    }
    let mut layout = load_in(dir, from)?;
    layout.name = to.to_string();
    let bytes = serde_json::to_vec_pretty(&layout)?;
    if dst.exists() {
        bail!("a layout named `{to}` already exists");
    }
    // Written as a new file (refused if `to` appeared in the meantime),
    // then the old one removed: a failure leaves at least one of them.
    write_via_temp(&dst, &bytes, false, None).map_err(|e| {
        if dst.exists() {
            anyhow!("a layout named `{to}` already exists")
        } else {
            e
        }
    })?;
    if let Err(e) = fs::remove_file(&src) {
        // Do not leave the layout under both names.
        let _ = fs::remove_file(&dst);
        return Err(e).with_context(|| format!("removing {}", src.display()));
    }
    Ok(dst)
}

/// All saved layouts, newest first.
pub fn list() -> Result<Vec<Layout>> {
    list_in(&layouts_dir())
}

pub fn list_in(dir: &Path) -> Result<Vec<Layout>> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(out);
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        // Only files `load` can open by name are listed, under that name.
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if validate(name).is_err() {
            continue;
        }
        match fs::read(&path)
            .map_err(anyhow::Error::from)
            .and_then(|b| decode(&b))
        {
            Ok(mut layout) => {
                layout.name = name.to_string();
                out.push(layout)
            }
            Err(e) => eprintln!("encore: skipping {}: {e:#}", path.display()),
        }
    }
    out.sort_by_key(|l| std::cmp::Reverse(l.saved_at));
    Ok(out)
}

/// Test helpers shared by the storage, guard and watch tests.
#[cfg(test)]
pub(crate) mod testutil {
    use crate::model::{Launch, Layout, WindowEntry, SCHEMA};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A fresh directory removed on drop. Unique per process and call, so
    /// parallel tests never share one.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new() -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let p = std::env::temp_dir().join(format!(
                "encore-test-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn window(class: &str, pid: i32) -> WindowEntry {
        WindowEntry {
            class: class.into(),
            initial_class: class.into(),
            title: format!("{class} window"),
            workspace_id: 1,
            workspace_name: "1".into(),
            monitor: "DP-1".into(),
            floating: false,
            pinned: false,
            fullscreen: 0,
            at: [0, 0],
            size: [800, 600],
            pid,
            launch: Launch {
                argv: vec![class.into()],
                ..Default::default()
            },
            secondary: false,
            disabled: false,
            tiled_layout: None,
            group: None,
            group_index: None,
            window_order: None,
        }
    }

    /// A layout with one launchable window per class.
    pub fn layout(name: &str, classes: &[&str]) -> Layout {
        Layout {
            schema: SCHEMA,
            name: name.into(),
            saved_at: chrono::Utc::now(),
            monitors: Vec::new(),
            windows: classes
                .iter()
                .enumerate()
                .map(|(i, c)| window(c, 100 + i as i32))
                .collect(),
            on_enter: None,
            on_leave: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::{layout, TempDir};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path) -> u32 {
        fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn state_dir_prefers_absolute_xdg_state_home() {
        assert_eq!(
            state_dir_from(Some("/x/state".into()), Some("/home/u".into())),
            PathBuf::from("/x/state/encore")
        );
        assert_eq!(
            state_dir_from(Some("relative".into()), Some("/home/u".into())),
            PathBuf::from("/home/u/.local/state/encore")
        );
        assert_eq!(
            state_dir_from(None, Some("/home/u".into())),
            PathBuf::from("/home/u/.local/state/encore")
        );
    }

    #[test]
    fn save_load_roundtrip_is_private_and_leaves_no_temp_files() {
        let tmp = TempDir::new();
        let dir = tmp.path().join("layouts");
        let path = save_in(&dir, &layout("work", &["kitty", "firefox"])).unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
        assert!(tmp_files(&dir).is_empty());
        let back = load_in(&dir, "work").unwrap();
        assert_eq!(back.name, "work");
        assert_eq!(back.windows.len(), 2);
    }

    #[test]
    fn restored_names_the_last_recorded_layout_while_it_is_saved() {
        let tmp = TempDir::new();
        let state = tmp.path();
        let layouts = state.join("layouts");
        // Nothing recorded yet, and no state dir at all.
        assert_eq!(restored_in(state), None);
        save_in(&layouts, &layout("work", &["kitty"])).unwrap();
        save_in(&layouts, &layout("play", &["kitty"])).unwrap();
        record_restored_in(state, "work").unwrap();
        assert_eq!(restored_in(state).as_deref(), Some("work"));
        assert_eq!(mode(&state.join(RESTORED)), 0o600);
        assert!(tmp_files(state).is_empty());
        // The newest record wins.
        record_restored_in(state, "play").unwrap();
        assert_eq!(restored_in(state).as_deref(), Some("play"));
        // A layout deleted since is not shown.
        delete_in(&layouts, "play").unwrap();
        assert_eq!(restored_in(state), None);
    }

    #[test]
    fn restored_refuses_bad_names() {
        let tmp = TempDir::new();
        let state = tmp.path();
        assert!(record_restored_in(state, "../x").is_err());
        assert!(!state.join(RESTORED).exists());
        // A foreign file naming a path outside the store is ignored.
        save_in(&state.join("layouts"), &layout("work", &["kitty"])).unwrap();
        fs::write(state.join(RESTORED), "../layouts/work\n").unwrap();
        assert_eq!(restored_in(state), None);
        fs::write(state.join(RESTORED), "").unwrap();
        assert_eq!(restored_in(state), None);
    }

    #[test]
    fn concurrent_saves_of_one_name_do_not_collide() {
        let tmp = TempDir::new();
        let dir = tmp.path().to_path_buf();
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let classes = vec!["kitty"; i + 1];
                        save_in(&dir, &layout("same", &classes)).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(load_in(&dir, "same").is_ok());
        assert!(tmp_files(&dir).is_empty());
    }

    #[test]
    fn list_uses_the_file_name_and_skips_unloadable_names() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        save_in(dir, &layout("orig", &["kitty"])).unwrap();
        fs::copy(dir.join("orig.json"), dir.join("copy.json")).unwrap();
        fs::copy(dir.join("orig.json"), dir.join("bad name.json")).unwrap();
        fs::copy(dir.join("orig.json"), dir.join(".orig.json.1.2.tmp")).unwrap();
        fs::write(dir.join("junk.json"), b"{not json").unwrap();
        let mut names: Vec<_> = list_in(dir).unwrap().into_iter().map(|l| l.name).collect();
        names.sort();
        assert_eq!(names, ["copy", "orig"]);
        // Every listed name loads, and reports the name it was loaded by.
        assert_eq!(load_in(dir, "copy").unwrap().name, "copy");
    }

    #[test]
    fn load_rejects_unknown_schema() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        let mut l = layout("future", &["kitty"]);
        l.schema = SCHEMA + 1;
        save_in(dir, &l).unwrap();
        let err = format!("{:#}", load_in(dir, "future").unwrap_err());
        assert!(err.contains("schema"), "{err}");
        assert!(list_in(dir).unwrap().is_empty());
        fs::write(dir.join("noschema.json"), br#"{"name":"x"}"#).unwrap();
        assert!(load_in(dir, "noschema").is_err());
    }

    #[test]
    fn invalid_names_are_rejected() {
        let tmp = TempDir::new();
        for bad in ["", "../x", "a/b", "a.b", "a b", &"x".repeat(65)] {
            assert!(path_in(tmp.path(), bad).is_err(), "{bad:?}");
        }
    }

    fn name_in_file(p: &Path) -> String {
        let v: serde_json::Value = serde_json::from_slice(&fs::read(p).unwrap()).unwrap();
        v["name"].as_str().unwrap().to_string()
    }

    #[test]
    fn rename_moves_the_file_and_the_name_inside_it() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        save_in(dir, &layout("work", &["kitty", "firefox"])).unwrap();
        let before = load_in(dir, "work").unwrap();
        let path = rename_in(dir, "work", "desk").unwrap();
        assert_eq!(path, dir.join("desk.json"));
        assert!(!dir.join("work.json").exists());
        assert_eq!(name_in_file(&path), "desk");
        assert_eq!(mode(&path), 0o600);
        assert!(tmp_files(dir).is_empty());
        let after = load_in(dir, "desk").unwrap();
        assert_eq!(after.windows.len(), 2);
        assert_eq!(after.saved_at, before.saved_at);
    }

    #[test]
    fn rename_never_replaces_a_layout() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        save_in(dir, &layout("a", &["kitty"])).unwrap();
        save_in(dir, &layout("b", &["firefox", "foot"])).unwrap();
        let err = format!("{:#}", rename_in(dir, "a", "b").unwrap_err());
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(load_in(dir, "a").unwrap().windows[0].class, "kitty");
        assert_eq!(load_in(dir, "b").unwrap().windows.len(), 2);
        assert!(tmp_files(dir).is_empty());
        // The no-replace write itself refuses an existing file, so a layout
        // that appears after the check is not replaced either.
        assert!(write_via_temp(&dir.join("b.json"), b"{}", false, None).is_err());
        assert_eq!(load_in(dir, "b").unwrap().windows.len(), 2);
        assert!(tmp_files(dir).is_empty());
    }

    #[test]
    fn rename_refuses_bad_names_a_missing_layout_and_the_same_name() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        save_in(dir, &layout("a", &["kitty"])).unwrap();
        assert!(rename_in(dir, "a", "../x").is_err());
        assert!(rename_in(dir, "a", "a b").is_err());
        assert!(rename_in(dir, "a", "a").is_err());
        assert!(rename_in(dir, "nope", "c").is_err());
        assert!(!dir.join("c.json").exists());
        assert!(load_in(dir, "a").is_ok());
    }

    #[test]
    fn only_auto_layout_is_rotated() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        save_in(dir, &layout("work", &["a"])).unwrap();
        save_in(dir, &layout("work", &["b"])).unwrap();
        save_in(dir, &layout(AUTO, &["a"])).unwrap();
        assert!(
            !dir.join("last-1.json").exists(),
            "nothing to rotate on the first save"
        );
        save_in(dir, &layout(AUTO, &["b"])).unwrap();
        let mut names: Vec<_> = list_in(dir).unwrap().into_iter().map(|l| l.name).collect();
        names.sort();
        assert_eq!(names, ["last", "last-1", "work"]);
        assert_eq!(load_in(dir, "last-1").unwrap().windows[0].class, "a");
        assert_eq!(mode(&dir.join("last-1.json")), 0o600);

        // A corrupt `last.json` must not overwrite a valid `last-1.json`.
        fs::write(dir.join("last.json"), b"{truncated").unwrap();
        let later = SystemTime::now() + Duration::from_secs(3600);
        rotate_backups(dir, later).unwrap();
        assert_eq!(load_in(dir, "last-1").unwrap().windows[0].class, "a");
    }

    #[test]
    fn rotation_is_spaced() {
        let tmp = TempDir::new();
        let dir = tmp.path();
        let t0 = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
        let at = |s: u64| t0 + Duration::from_secs(s);
        save_at(dir, &layout(AUTO, &["a"]), at(0)).unwrap();
        save_at(dir, &layout(AUTO, &["b"]), at(1)).unwrap(); // last-1 = a
        save_at(dir, &layout(AUTO, &["c"]), at(2)).unwrap(); // last-1 too young: still a
        assert_eq!(load_in(dir, "last-1").unwrap().windows[0].class, "a");
        assert!(!dir.join("last-2.json").exists());
        // last-1 is 15 min old now, last-2 missing: a moves down, c moves in.
        save_at(dir, &layout(AUTO, &["d"]), at(901)).unwrap();
        assert_eq!(load_in(dir, "last-1").unwrap().windows[0].class, "c");
        assert_eq!(load_in(dir, "last-2").unwrap().windows[0].class, "a");
        // last-1 was just replaced, so it cannot cascade into last-3 yet.
        save_at(dir, &layout(AUTO, &["e"]), at(902)).unwrap();
        assert!(!dir.join("last-3.json").exists());
    }

    /// Good writes for days, then bad writes every 30 s (a watcher gone
    /// wrong, say). Whatever the phase of the bad burst relative to the
    /// rotation schedule, a good generation survives at least 4 h 15 min.
    #[test]
    fn a_burst_of_bad_writes_keeps_a_good_generation() {
        let guaranteed = (BACKUP_SPACING[0] + BACKUP_SPACING[1]).as_secs();
        for phase in [0u64, 37, 290, 610, 899, 3_600, 14_000] {
            let tmp = TempDir::new();
            let dir = tmp.path();
            let t0 = SystemTime::now() - Duration::from_secs(30 * 24 * 3600);
            let mut t = 0u64;
            // Two days of good writes every 5 minutes, then the phase offset.
            while t < 2 * 24 * 3600 + phase {
                save_at(dir, &layout(AUTO, &["good"]), t0 + Duration::from_secs(t)).unwrap();
                t += 300;
            }
            let bad_start = t;
            while t < bad_start + guaranteed {
                save_at(dir, &layout(AUTO, &["bad"]), t0 + Duration::from_secs(t)).unwrap();
                let good = (1..=BACKUPS).any(|n| {
                    load_in(dir, &backup_name(n))
                        .map(|l| l.windows[0].class == "good")
                        .unwrap_or(false)
                });
                assert!(
                    good,
                    "phase {phase}: no good generation {}s into the burst",
                    t - bad_start
                );
                t += 30;
            }
        }
    }
}
