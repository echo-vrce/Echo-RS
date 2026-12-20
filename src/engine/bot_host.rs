//! Which brain the bots play with: the one built into the server, or a
//! `bot_brain` DLL (`--bot-brain <path>`) that the server watches and swaps
//! in when it is rebuilt, mid-match: each bot's new brain takes it on from
//! where it was. Brains swapped out stay loaded (their bots' states are
//! freed by their own code); a DLL that fails to load or is of another
//! API version is logged and the current brain plays on.

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;
use tracing::{info, warn};

use super::bot_brain::{self, API_VERSION, Api, Init, Out, WorldC};

/// How often the DLL's file is looked at.
const CHECK_EVERY: Duration = Duration::from_millis(500);
/// A DLL written less than this ago may still be being linked.
const SETTLE: Duration = Duration::from_millis(700);

struct Host {
    /// The brain playing now, and how many brains came before it.
    api: Api,
    generation: u32,
    path: Option<PathBuf>,
    seen: Option<SystemTime>,
    checked: Option<Instant>,
    /// Loaded DLLs, kept for their code.
    libs: Vec<libloading::Library>,
}

static HOST: Mutex<Option<Host>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    let mut h = HOST.lock();
    let h = h.get_or_insert_with(|| Host { api: bot_brain::api(), generation: 0, path: None, seen: None, checked: None, libs: Vec::new() });
    f(h)
}

/// Seconds on one clock for every brain.
pub fn clock(now: Instant) -> f64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let e = *EPOCH.get_or_init(|| Instant::now().checked_sub(Duration::from_secs(3600)).unwrap_or_else(Instant::now));
    now.saturating_duration_since(e).as_secs_f64()
}

/// Plays bots with the brain at `path`, now and each time it is rebuilt.
pub fn watch(path: PathBuf) {
    info!(path = %path.display(), "bot brain: watching for rebuilds");
    with(|h| {
        h.path = Some(path);
        h.seen = None;
        h.checked = None;
        reload(h);
    });
}

/// A brain DLL's file changed (and is done being written): load a copy of
/// it (the build may then overwrite the file again).
fn reload(h: &mut Host) {
    let Some(path) = h.path.clone() else { return };
    h.checked = Some(Instant::now());
    let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return };
    if h.seen == Some(modified) || modified.elapsed().is_ok_and(|e| e < SETTLE) {
        return;
    }
    h.seen = Some(modified);
    let copy = path.with_extension(format!("live{}.{}", h.libs.len() + 1, path.extension().and_then(|e| e.to_str()).unwrap_or("dll")));
    if let Err(e) = std::fs::copy(&path, &copy) {
        warn!(error = %e, "bot brain: could not copy the DLL");
        return;
    }
    // SAFETY: a bot_brain DLL; its one export is checked by version.
    let loaded = unsafe {
        libloading::Library::new(&copy).and_then(|lib| {
            let api = lib.get::<unsafe extern "C" fn() -> Api>(b"ers_bot_brain\0").map(|f| f())?;
            Ok((lib, api))
        })
    };
    match loaded {
        Ok((_, api)) if api.version != API_VERSION => warn!(version = api.version, want = API_VERSION, "bot brain: another API version, not swapped in"),
        Ok((lib, api)) => {
            h.libs.push(lib);
            h.api = api;
            h.generation += 1;
            info!(generation = h.generation, dll = %copy.display(), "bot brain: swapped in; bots carry on with it");
        }
        Err(e) => warn!(error = %e, "bot brain: the DLL did not load"),
    }
}

fn current() -> (u32, Api) {
    with(|h| {
        if h.path.is_some() && h.checked.is_none_or(|c| c.elapsed() >= CHECK_EVERY) {
            reload(h);
        }
        (h.generation, h.api)
    })
}

/// A bot's brain state, made by (and freed by) one brain's code.
pub struct Mind {
    generation: u32,
    api: Api,
    state: *mut c_void,
}

// SAFETY: a brain state is only touched by its bot, one thread at a time.
unsafe impl Send for Mind {}

impl Drop for Mind {
    fn drop(&mut self) {
        // SAFETY: made by this api's `new`; its DLL is never unloaded.
        unsafe { (self.api.free)(self.state) };
    }
}

/// One frame of a bot's brain; a new brain (after a swap, or the first)
/// takes the bot on from `init`.
pub fn step(mind: &mut Option<Mind>, init: &Init, w: &WorldC) -> Out {
    let (generation, api) = current();
    if mind.as_ref().is_none_or(|m| m.generation != generation) {
        *mind = None;
        // SAFETY: a valid Init; the state is freed by the same api.
        let state = unsafe { (api.new)(init) };
        *mind = Some(Mind { generation, api, state });
    }
    let m = mind.as_ref().expect("made above");
    let mut out = Out::default();
    // SAFETY: the state is this api's; the world's player pointer lives for the call.
    unsafe { (m.api.step)(m.state, w, &mut out) };
    out
}
