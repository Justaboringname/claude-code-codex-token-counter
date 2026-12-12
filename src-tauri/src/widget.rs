// Feed for the macOS desktop widget (the WidgetKit extension in mac-widget/).
//
// The extension is sandboxed and has no network. It draws what the app leaves
// in `<app-data>/widget/snapshot.json`: the snapshot sync uploads (schema 1),
// as plain JSON. sync.rs's publisher thread hands every snapshot it builds to
// `feed`, and builds one a minute for the widget alone when nothing is being
// uploaded.
//
// The file is rewritten on every feed, so its `generatedAt` says the app is
// alive (the widget marks numbers as old from it). WidgetKit is only asked to
// redraw when the content hash moved: reloads are budgeted by the system, and
// a redraw of the same numbers would spend one.
//
// WidgetKit's API is Swift-only, so the two calls needed (reload the
// timelines, count the placed widgets) live in a small dylib that
// scripts/build-mac-widget.sh puts in the bundle next to the extension. It is
// loaded at run time: without it (a plain `tauri build`, `tauri dev`, other
// platforms) nothing here writes or calls anything.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// A snapshot larger than this is not handed to the widget (a real one is
/// well under 1 MB; the extension has a small memory allowance).
pub(crate) const MAX_SNAPSHOT_BYTES: usize = 8 << 20;

/// This long between two writes (the Mac slept, a scan hung): the widget may
/// have marked the numbers as old meanwhile (it does after 15 min), so it is
/// redrawn even if they did not change.
const REDRAW_AFTER_GAP: Duration = Duration::from_secs(10 * 60);

struct Feed {
    /// The content hash the widget was last asked to draw.
    drawn: Option<[u8; 32]>,
    /// The last write, by the wall clock (the monotonic one stops in sleep).
    written_at: Option<SystemTime>,
    /// The last feed, whether or not the file could be written: a failing
    /// write must not make the caller build a second snapshot each minute.
    tried_at: Option<Instant>,
    /// The placed-widget count last logged.
    placed: Option<Option<u32>>,
}

static FEED: Mutex<Feed> = Mutex::new(Feed {
    drawn: None,
    written_at: None,
    tried_at: None,
    placed: None,
});

fn feed_state() -> std::sync::MutexGuard<'static, Feed> {
    FEED.lock().unwrap_or_else(|e| e.into_inner())
}

fn snapshot_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| {
        d.join("claude-code-token-counter")
            .join("widget")
            .join("snapshot.json")
    })
}

/// One feed with the file and the reload passed in (tests drive it).
/// Returns whether the widget was asked to redraw.
fn feed_step(
    state: &mut Feed,
    path: &Path,
    json: &[u8],
    hash: [u8; 32],
    now: Instant,
    wall: SystemTime,
    reload: impl FnOnce(),
) -> std::io::Result<bool> {
    state.tried_at = Some(now);
    if json.len() > MAX_SNAPSHOT_BYTES {
        return Err(std::io::Error::other("snapshot too large for the widget"));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::write_atomic(path, json)?;
    let after_gap = state.written_at.replace(wall).is_some_and(|last| {
        wall.duration_since(last)
            .is_ok_and(|gap| gap >= REDRAW_AFTER_GAP)
    });
    if state.drawn == Some(hash) && !after_gap {
        return Ok(false);
    }
    state.drawn = Some(hash);
    reload();
    Ok(true)
}

/// Hands the widget a snapshot (schema-1 JSON) and its content hash; false
/// when the file could not be written. Does nothing in a build without the
/// widget.
pub(crate) fn feed(json: &[u8], hash: [u8; 32]) -> bool {
    if !bridge::present() {
        return false;
    }
    let Some(path) = snapshot_path() else {
        return false;
    };
    let mut state = feed_state();
    match feed_step(
        &mut state,
        &path,
        json,
        hash,
        Instant::now(),
        SystemTime::now(),
        bridge::reload,
    ) {
        Ok(_) => true,
        Err(e) => {
            eprintln!("widget feed failed: {e}");
            false
        }
    }
}

/// Whether a snapshot should be built just for the widget: the build has one
/// and the user has placed at least one (or the system didn't say).
pub(crate) fn wanted() -> bool {
    if !bridge::present() {
        return false;
    }
    let placed = bridge::placed();
    let mut state = feed_state();
    if state.placed != Some(placed) {
        state.placed = Some(placed);
        match placed {
            Some(n) => eprintln!("desktop widgets placed: {n}"),
            None => eprintln!("desktop widgets placed: the system did not say"),
        }
    }
    placed != Some(0)
}

/// Whether `feed` was called at or after `since`.
pub(crate) fn fed_since(since: Instant) -> bool {
    feed_state().tried_at.is_some_and(|at| at >= since)
}

/// Whether nothing has written the widget's file for `age` (or there is no
/// file): the process that normally feeds it is gone or has no widget.
pub(crate) fn file_older_than(age: Duration) -> bool {
    snapshot_path()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|at| at.elapsed().ok())
        .is_none_or(|old| old >= age)
}

#[cfg(target_os = "macos")]
mod bridge {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::OnceLock;

    /// Built from mac-widget/Bridge/WidgetBridge.swift.
    const DYLIB: &str = "libTokenCounterWidgetBridge.dylib";
    const RTLD_NOW: c_int = 2;

    extern "C" {
        fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    struct Bridge {
        reload: unsafe extern "C" fn(),
        count: unsafe extern "C" fn() -> i32,
    }

    static BRIDGE: OnceLock<Option<Bridge>> = OnceLock::new();

    /// `<App>.app/Contents/Frameworks/<DYLIB>`, from the running executable
    /// in `Contents/MacOS`. None outside a bundle that carries it.
    fn load() -> Option<Bridge> {
        let exe = std::env::current_exe().ok()?;
        let lib = exe.parent()?.parent()?.join("Frameworks").join(DYLIB);
        if !lib.is_file() {
            return None;
        }
        let path = CString::new(lib.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is a NUL-terminated string that outlives the call;
        // the two symbols are `@_cdecl` functions with exactly these C
        // signatures (WidgetBridge.swift), and the library is never unloaded.
        unsafe {
            let handle = dlopen(path.as_ptr(), RTLD_NOW);
            if handle.is_null() {
                eprintln!("widget bridge found but could not be loaded");
                return None;
            }
            let reload = dlsym(handle, c"tc_widget_reload".as_ptr());
            let count = dlsym(handle, c"tc_widget_count".as_ptr());
            if reload.is_null() || count.is_null() {
                eprintln!("widget bridge is missing a symbol");
                return None;
            }
            Some(Bridge {
                reload: std::mem::transmute::<*mut c_void, unsafe extern "C" fn()>(reload),
                count: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(count),
            })
        }
    }

    fn bridge() -> Option<&'static Bridge> {
        BRIDGE.get_or_init(load).as_ref()
    }

    pub(super) fn present() -> bool {
        bridge().is_some()
    }

    pub(super) fn reload() {
        if let Some(b) = bridge() {
            // SAFETY: see `load`.
            unsafe { (b.reload)() }
        }
    }

    /// How many widgets are placed; None when the system didn't answer.
    pub(super) fn placed() -> Option<u32> {
        // SAFETY: see `load`. Blocks for at most 3 s (the bridge's timeout).
        let n = unsafe { (bridge()?.count)() };
        u32::try_from(n).ok()
    }
}

#[cfg(not(target_os = "macos"))]
mod bridge {
    pub(super) fn present() -> bool {
        false
    }
    pub(super) fn reload() {}
    pub(super) fn placed() -> Option<u32> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cctc_widget_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("widget").join("snapshot.json")
    }

    fn new_feed() -> Feed {
        Feed {
            drawn: None,
            written_at: None,
            tried_at: None,
            placed: None,
        }
    }

    /// A feed `minute` minutes after the epoch; whether it asked for a redraw.
    fn step_at(state: &mut Feed, path: &Path, json: &[u8], hash: u8, minute: u64) -> bool {
        let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(minute * 60);
        let mut reloaded = false;
        let asked = feed_step(state, path, json, [hash; 32], Instant::now(), wall, || {
            reloaded = true;
        })
        .unwrap();
        assert_eq!(asked, reloaded);
        reloaded
    }

    fn step(state: &mut Feed, path: &Path, json: &[u8], hash: u8) -> bool {
        step_at(state, path, json, hash, 0)
    }

    #[test]
    fn the_same_numbers_are_redrawn_after_a_gap_in_the_feed() {
        let path = temp_file("gap");
        let mut state = new_feed();
        assert!(step_at(&mut state, &path, b"{}", 1, 0));
        // Minute by minute: nothing to redraw.
        assert!(!step_at(&mut state, &path, b"{}", 1, 1));
        assert!(!step_at(&mut state, &path, b"{}", 1, 2));
        // The Mac slept for an hour; the widget may say "as of" by now.
        assert!(step_at(&mut state, &path, b"{}", 1, 62));
        assert!(!step_at(&mut state, &path, b"{}", 1, 63));
        // A clock set back is not a gap.
        assert!(!step_at(&mut state, &path, b"{}", 1, 5));
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn every_feed_rewrites_the_file_but_only_new_content_reloads() {
        let path = temp_file("reload");
        let mut state = new_feed();
        // First feed: the folder is created, the widget is asked to draw.
        assert!(step(&mut state, &path, b"{\"generatedAt\":\"1\"}", 1));
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"generatedAt\":\"1\"}");
        // Same content a minute later: a newer file (its generatedAt moved),
        // no reload spent.
        assert!(!step(&mut state, &path, b"{\"generatedAt\":\"2\"}", 1));
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"generatedAt\":\"2\"}");
        assert!(state.tried_at.is_some());
        // The numbers moved, then moved back: a reload each time.
        assert!(step(&mut state, &path, b"{}", 2));
        assert!(step(&mut state, &path, b"{}", 1));
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn an_oversized_snapshot_is_refused_and_leaves_the_file_alone() {
        let path = temp_file("big");
        let mut state = new_feed();
        assert!(step(&mut state, &path, b"{}", 1));
        let before = Instant::now();
        let big = vec![b' '; MAX_SNAPSHOT_BYTES + 1];
        let err = feed_step(
            &mut state,
            &path,
            &big,
            [2; 32],
            Instant::now(),
            SystemTime::now(),
            || panic!("no reload for a refused snapshot"),
        );
        assert!(err.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        assert_eq!(state.drawn, Some([1; 32]));
        // The attempt still counts: no second snapshot is built for it.
        assert!(state.tried_at.is_some_and(|at| at >= before));
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_build_without_the_widget_never_asks_for_a_snapshot() {
        // The test binary is not inside an app bundle that carries the bridge.
        let before = Instant::now();
        assert!(!wanted());
        assert!(!feed(b"{}", [0; 32]));
        assert!(!fed_since(before));
    }
}
