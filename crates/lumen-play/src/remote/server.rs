//! `lumen serve`: drive one persistent mpv session and let paired clients watch and steer it.
//!
//! **One thread owns the mpv connection.** `ipc::Mpv` is `Send` but not `Sync` — its socket reads
//! and writes are not safe to interleave from two threads at once, the same reason `session.rs`
//! never shares a live connection either. Every client-handling thread reaches mpv by sending a
//! [`Command`] down a channel and waiting on its own reply channel; the driver thread is the only
//! thing that ever calls a method on `Mpv` directly. That single thread also polls mpv's own state
//! on a short interval and publishes it to [`SharedState`], which every connected client's own
//! thread reads independently — no broadcast/fan-out machinery, because "did the version number
//! change since I last sent one" is enough to know whether to push.
//!
//! **One thread per connection**, over TLS (see `tls.rs`). A single `rustls::StreamOwned` cannot be
//! split into an independent reader half and writer half the way a raw `TcpStream` could with
//! `try_clone` — reading and writing both touch the same connection state, so both must happen on one
//! thread. That thread gives the underlying socket a short read timeout and loops: read whatever
//! arrived (or time out and read nothing), dispatch any complete lines, then check whether
//! `SharedState` has moved on and push a `State` line if so. The timeout is what stands in for the
//! old writer thread's independent polling tick.

mod dash;
mod hls;
mod http;
mod vr;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::ipc::{self, Mpv};
use crate::reindex::{self, INDEX_LOCK_WAIT};
use crate::remote::pairing::{self, AttemptLimiter, PairResult, PendingCode, TokenStore};
use crate::remote::protocol::{
    ClientMessage, HealthReport, LibraryEntry, NowPlaying, PlaybackState, ReplyBody, ServerMessage,
};
use crate::remote::tls::{self, ServerCert};
use crate::scan::{self, Scan, ScanOptions, ScannedFile};

/// Doubles as this connection's TCP read timeout and its "check for new state to push" tick. Short
/// enough that a seek feels immediate on the client, long enough that idle connections cost nothing
/// worth measuring.
const CONNECTION_POLL_INTERVAL: Duration = Duration::from_millis(300);

/// Bounds how long a write to a client socket may block before this thread gives up on it and ends
/// the connection -- the same reasoning as `CONNECTION_POLL_INTERVAL`'s read timeout, but applied to
/// the direction that previously had no deadline at all. Without it, a peer that stops draining its
/// receive buffer (asleep, off Wi-Fi, a NAT session dropped silently) blocks this thread's `write_all`
/// for as long as the OS's own retransmission/zero-window behaviour allows -- effectively forever --
/// which also permanently inflates `ServerContext::active_clients`, since `ActiveClientGuard`'s `Drop`
/// can never run for a thread stuck in a write that never returns. Generous enough that a slow but
/// live connection streaming an `http::CHUNK_SIZE`-sized chunk over a throttled link is never mistaken
/// for a dead one.
const CONNECTION_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// Caps how large an incoming JSON line's buffered-but-incomplete prefix may grow before this
/// connection is refused outright, matching `http.rs`'s own `MAX_HEADER_BYTES` rationale. This check
/// runs before pairing/auth is ever consulted (a line has to be parsed before
/// `ClientMessage::is_pre_auth` is checked), so without it an unauthenticated connection could grow
/// `pending` without bound while forcing every read to rescan all of it for a `\n` that may never
/// arrive -- pinning this thread's CPU core and growing its memory with nothing required but a
/// completed TLS handshake.
const MAX_PENDING_LINE_BYTES: usize = 16 * 1024;

/// Wall-clock budget an unauthenticated connection has to send a valid `Pair`/`Auth` line before
/// this thread gives up on it and closes it outright -- the same reasoning `dlna.rs`'s and
/// `http.rs`'s own header-read deadlines already apply to *their* pre-auth phase. `CONNECTION_POLL_
/// INTERVAL`'s read timeout alone does not bound this: a peer that sends one harmless byte (or
/// nothing at all, just enough to keep each individual `read` from timing out, or a steady trickle
/// just inside the timeout) never trips the per-read timeout and can otherwise sit here holding an
/// `ActiveClientGuard` slot and a TLS session forever without ever completing pairing. Generous
/// enough for the one real line a legitimate client sends the moment its user has a code or stored
/// token ready -- pairing is driven by whatever the user already typed before this connection ever
/// opened, not by typing speed over the wire.
const UNAUTHENTICATED_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// How often the driver thread re-reads mpv's own properties to build the next `PlaybackState`.
const MPV_POLL_INTERVAL: Duration = Duration::from_millis(400);

// [`INDEX_LOCK_WAIT`], imported above, is how long [`scan_library_indexed`] waits for the index's
// cross-process lock before giving up and falling back to a full scan for this one pass -- see
// `reindex::try_lock_index_within`'s own doc comment for why this one caller cannot use
// `reindex::lock_index`'s plain, unbounded wait. Defined in `reindex.rs`, not here: `scan_indexed`
// (the one-shot-CLI counterpart to this module's own indexed rescan) needs the identical bound for
// the identical reason, and two independently-chosen constants for the same wait would be free to
// silently drift apart from each other over time.

/// The per-property deadline `read_state` gives each of its own polls, deliberately far short of
/// `ipc::Mpv::command`'s own five-second default. `drive_mpv` is single-threaded: this poll and
/// every client's own commands (a `Play` a client is actively waiting on, most importantly) share
/// the same loop, so a slow reply to a routine background poll must never be allowed to block a
/// real command for anywhere near as long as that command's own generous budget. A stale poll
/// reading back as "unknown" for one 400ms cycle is a far smaller cost than a client's command
/// appearing to hang for seconds.
const STATE_POLL_PROPERTY_TIMEOUT: Duration = Duration::from_millis(500);

type TlsStream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

/// A request from a client thread to the mpv driver thread, with its own private reply channel —
/// this is what lets several client connections issue commands concurrently without stepping on
/// each other's replies, despite there being exactly one thread that can act on any of them.
struct Command {
    body: CommandBody,
    reply: Sender<Result<ReplyBody, String>>,
}

enum CommandBody {
    Play(String),
    Pause,
    Resume,
    Toggle,
    Seek(i64),
    SetVolume(u8),
    /// Everything the *connection* thread already knows (it has `ServerContext`, the driver thread
    /// does not) is gathered before this is sent; the one thing only the driver thread can answer --
    /// how fast mpv itself responds right now -- is filled in by `execute` alone. See `docs/15` §D.
    Health {
        tls_cert_expires_in_secs: Option<i64>,
        library_last_indexed_unix_secs: Option<u64>,
        free_disk_bytes: Option<u64>,
        paired_client_count: u32,
    },
}

impl CommandBody {
    /// For diagnostics only -- naming which command a slow `execute` call was, without a full
    /// `Debug` impl that would print a played file's whole path into the log.
    fn name(&self) -> &'static str {
        match self {
            Self::Play(_) => "play",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Toggle => "toggle",
            Self::Seek(_) => "seek",
            Self::SetVolume(_) => "set_volume",
            Self::Health { .. } => "health",
        }
    }
}

/// State every connected client can read without going through the driver thread at all.
struct SharedState {
    state: Mutex<PlaybackState>,
    /// Bumped on every write to `state`. A writer thread's "have I already sent this" check is
    /// comparing against this rather than diffing the state itself, which is cheaper and cannot miss
    /// a change that happened to round-trip back to an equal value.
    version: AtomicU64,
}

impl SharedState {
    fn new() -> Self {
        Self { state: Mutex::new(PlaybackState::default()), version: AtomicU64::new(0) }
    }

    fn snapshot(&self) -> (PlaybackState, u64) {
        (self.state.lock().unwrap().clone(), self.version.load(Ordering::Acquire))
    }

    fn publish(&self, new_state: PlaybackState) {
        let mut guard = self.state.lock().unwrap();
        if *guard == new_state {
            return;
        }
        *guard = new_state;
        drop(guard);
        self.version.fetch_add(1, Ordering::Release);
    }
}

/// Keeps `ServerContext::active_clients` accurate across every way a connection can end. Increments
/// at most once, the moment `mark_active` is first called (a socket that reconnects with a stored
/// token authenticates once, not repeatedly); decrements exactly once, on `Drop`, regardless of which
/// of `handle_connection`'s several early returns is the one that actually ends the connection — a
/// counter only manually decremented at every return site is one new return statement away from being
/// wrong.
///
/// Two known, accepted imprecisions, both self-correcting and neither worth the added machinery to
/// close for a value `docs/15` §D scopes as informational, not a hard invariant anything is gated on:
///
/// - **A brief window between the Pair/Auth reply landing on the wire and `mark_active` running.**
///   `handle_line` writes the success reply and returns before its caller checks whether `authed`
///   just became true; a concurrent `Health` request from a different, already-connected client
///   could in principle observe the count one low in that gap. No syscall happens in between, so the
///   window is a handful of instructions on the same thread wide -- and the very next `Health` poll
///   sees the corrected count regardless.
/// - **A peer that vanishes without a clean TCP close** (network loss, an OS killing the app, no
///   `SO_KEEPALIVE` or idle timeout) is never detected until *something* tries to write to that dead
///   socket -- a `State` push once playback changes, or simply the read loop's own timeout tolerating
///   the silence indefinitely if nothing does. Until then it still counts as connected. Real liveness
///   detection (keepalive, a ping/pong) is future work, not something this pass adds -- the same
///   "left open, not silently claimed" posture Engine A's missing filesystem watcher and Engine B's
///   playback-unaware rate limiting already document.
struct ActiveClientGuard<'a> {
    counter: &'a AtomicU32,
    active: bool,
}

impl<'a> ActiveClientGuard<'a> {
    fn new(counter: &'a AtomicU32) -> Self {
        Self { counter, active: false }
    }

    fn mark_active(&mut self) {
        if !self.active {
            self.active = true;
            self.counter.fetch_add(1, Ordering::AcqRel);
        }
    }
}

impl Drop for ActiveClientGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.counter.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Kills the mpv child process on drop — the backstop for every error path in [`run`] taken after
/// mpv has already been spawned (a `TcpListener::bind` failure, concretely, since everything else
/// between mpv connecting and the accept loop starting is not itself fallible). Wraps the exact same
/// `Arc<Mutex<Option<Child>>>` the SIGTERM handler `run` installs and `drive_mpv`'s own respawn logic
/// share, so whichever of the three actually needs to kill mpv finds whatever child is currently
/// there — the original one, or a respawned replacement — rather than a stale handle to a process
/// already gone. See [`kill_mpv_child`].
struct MpvChildGuard(Arc<Mutex<Option<std::process::Child>>>);

impl Drop for MpvChildGuard {
    fn drop(&mut self) {
        kill_mpv_child(&self.0);
    }
}

/// Kill and reap whatever mpv child is currently held, if any — shared by [`MpvChildGuard`]'s own
/// `Drop` and the SIGTERM handler `run` installs, so a process ending either way (an error path
/// unwinding through the guard, or a signal reaching the handler directly) leaves nothing running.
/// `take()`, not just a read: whichever caller gets here first is the one that actually kills it, and
/// the other's later call is a safe no-op against `None`. `wait()` after `kill()` so mpv does not
/// linger as a zombie on Unix once its parent (this process) is about to exit — not needed on
/// Windows, where `Child::kill` already reaps the handle, but harmless there either way.
fn kill_mpv_child(child: &Mutex<Option<std::process::Child>>) {
    if let Some(mut child) = child.lock().unwrap().take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Everything the accept loop hands each connection.
struct ServerContext {
    commands: Sender<Command>,
    shared: Arc<SharedState>,
    tokens: Arc<Mutex<TokenStore>>,
    token_path: PathBuf,
    pending_code: Arc<Mutex<Option<PendingCode>>>,
    /// Shared across every connection on purpose: a fresh TCP connection costs a guesser nothing, so
    /// the limit on wrong-code guesses has to be global, not per-socket. See `pairing::AttemptLimiter`.
    pair_attempts: Arc<Mutex<AttemptLimiter>>,
    library: Arc<Mutex<Scan>>,
    /// The canonicalized root `lumen serve` was pointed at. Every `Play` request is checked against
    /// this before being forwarded to mpv — see `resolve_playable_path` — so a paired client can only
    /// ever open a file the server itself already scanned, not an arbitrary path on the host.
    library_root: PathBuf,
    /// `docs/15` §D. `None` for a certificate persisted before expiry was tracked — see
    /// `tls::ServerCert::expires_at`.
    cert_expires_at: Option<SystemTime>,
    /// How many sockets are currently connected *and authenticated* — see `ActiveClientGuard`, the
    /// only thing that ever mutates this.
    active_clients: Arc<AtomicU32>,
    /// Where `hls::ensure_ready` builds and caches generated HLS output — see `hls::default_cache_root`.
    hls_cache_root: PathBuf,
    /// Per-cache-key generation locks, so concurrent requests for the same source coalesce onto one
    /// `ffmpeg` run rather than racing to build it twice. Created lazily, one entry per key ever
    /// requested this session — see `hls::ensure_ready`. Entries are never removed: a `lumen serve`
    /// session left running for weeks accumulates one small `Arc<Mutex<()>>` per distinct
    /// `(path, size, mtime)` key ever requested. Accepted rather than closed with an
    /// evict-on-last-reference scheme — a personal library's realistic key churn (bounded by how often
    /// files actually get replaced) keeps this in the tens-of-KB range even over a very long session,
    /// and the alternative is real added complexity in the same double-checked-locking path
    /// `ensure_ready` already has to get exactly right.
    hls_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// How many responses are currently streaming out of each cache key's directory — consulted by
    /// `hls::maybe_evict` so opportunistic cache eviction never removes a directory mid-read. See
    /// `hls::ReaderGuard`.
    active_readers: Mutex<HashMap<String, u32>>,
    /// Resolved once at startup via `crate::ffmpegbin::find`. `None` means HLS/DASH delivery both
    /// answer every request with a clear "ffmpeg not found" error rather than failing to start `lumen
    /// serve` itself — direct `/stream/` playback needs no ffmpeg at all. Shared between the two
    /// delivery paths: both need the same real `ffmpeg` binary, so there is no reason to resolve it
    /// twice.
    ffmpeg_bin: Option<PathBuf>,
    /// Where `dash::ensure_ready` builds and caches generated DASH output — see
    /// `dash::default_cache_root`. Deliberately separate from `hls_cache_root`, not a shared directory
    /// with a distinguishing key prefix — see `dash::default_cache_root`'s own doc comment.
    dash_cache_root: PathBuf,
    /// Per-cache-key generation locks for DASH, mirroring `hls_locks` exactly — see that field's own
    /// doc comment for why entries are never removed.
    dash_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// How many responses are currently streaming out of each DASH cache key's directory, mirroring
    /// `active_readers` exactly — see `dash::ReaderGuard`.
    dash_active_readers: Mutex<HashMap<String, u32>>,
    /// Backs `PlaybackState::library_version` — see that field's own doc comment and `docs/15` §A.
    /// Starts at 0, the same value every state push already carried before this existed; bumped once
    /// per completed rescan, never on the free-running `MPV_POLL_INTERVAL` poll that reads it.
    /// `drive_mpv` only ever loads this — `rescan_library` is the one function that ever writes it,
    /// called both from a client's own [`ClientMessage::Rescan`] and from the background filesystem
    /// watcher (see `spawn_library_watcher`), so there is exactly one place a client-visible version
    /// bump can come from regardless of which trigger caused it.
    library_version: Arc<AtomicU64>,
    /// Serializes [`rescan_library`]'s walk-and-apply end to end. A manual `ClientMessage::Rescan`
    /// and the background filesystem watcher (`spawn_library_watcher`) can legitimately call
    /// `rescan_library` at the same time, and the filesystem walk itself is slow and unlocked --
    /// without this, whichever call happens to reach the final compare-and-replace *last* wins and
    /// overwrites `library`, even if its own walk started earlier and so never saw a file the other
    /// call's walk did. Held for the whole function, not just the apply, so overlapping rescans run
    /// one at a time instead of racing: the second one to start always walks and applies strictly
    /// after the first has fully finished, never the other way around.
    rescan_lock: Mutex<()>,
    /// `lumen serve --index <path>`'s persisted library index, when the operator opted in --
    /// `docs/15` §A. `None` keeps today's behaviour exactly: every rescan re-walks and re-classifies
    /// the whole library from zero via a bare `scan::scan()`. `Some` is the path `rescan_library`
    /// hands to `lumen_index::Index::reindex` (through `crate::reindex`'s own lock/classify helpers,
    /// reused rather than duplicated) so a rescan re-classifies only what a cheap
    /// `(path, size, mtime)` check says has actually changed since the index was last saved.
    index_db: Option<PathBuf>,
    /// The full `ScannedFile` this process last computed for each currently-observed path, held only
    /// in memory and rebuilt from zero at every `lumen serve` startup -- the same one-time full-walk
    /// cost `scan::scan()` already paid before this field existed, not a new one. `lumen_index::Index`
    /// itself persists only the thin fields `lumen_index::ProbeResult` carries (title, year, content
    /// sketch) across a restart; it deliberately does not know about this crate's own richer
    /// `ScannedFile` shape (container, confidence, extension-mismatch, kind...), so this cache is
    /// what lets an index-backed rescan still serve everything `http.rs`/`dlna.rs`/search already
    /// rely on for a file the index says is unchanged, without re-reading its bytes to get it again.
    /// Always empty and unused when `index_db` is `None`.
    scan_cache: Mutex<HashMap<PathBuf, ScannedFile>>,
    /// Where `preflight::resolve_playable` builds and caches container-remuxes for `Play` — see
    /// `preflight::default_cache_dir`, which this is always set from. Shared with local `lumen
    /// play`/`lumen test`, not a `lumen serve`-only directory, so the same file is never remuxed
    /// twice just because it was played through two different entry points.
    remux_cache_dir: PathBuf,
    /// Per-file generation locks for the remux preflight, in the same double-checked-locking shape
    /// as `hls_locks`/`dash_locks` (same entry-never-removed growth argument too — see either
    /// field's own doc comment) but not an exact mirror of either, in two respects:
    ///
    /// - **Keyed on the file's own canonicalized path alone** (the same string
    ///   `resolve_remux_if_needed` already has in hand), not on a content fingerprint the way
    ///   `hls_locks`/`dash_locks` are keyed on a hash of path *plus size and mtime*. A coarser,
    ///   path-only key is still safe here — it can only ever make two genuinely different remux
    ///   attempts share a lock unnecessarily, never let two different files share a cache entry —
    ///   and a content fingerprint is not available to key on up front anyway: unlike HLS/DASH's
    ///   own key (a cheap hash of metadata this code already has), the remux's actual cache key is
    ///   `preflight::resolve_playable`'s own `cache_output_path`, which is not knowable until after
    ///   the ladder has decided a container — which itself needs a real `ffprobe` call. There is no
    ///   free pre-lock computation of the real key the way HLS/DASH have.
    /// - **No pre-lock "already built" fast path.** `hls::ensure_ready`/`dash`'s equivalent check
    ///   `cache_dir.is_dir()` before ever touching the lock map, so a replay of an already-cached
    ///   file costs no lock at all. `resolve_remux_if_needed` cannot do the same, for the same
    ///   reason as above — whether this file is already cached is itself something only
    ///   `preflight::resolve_playable`'s own internal `output.is_file()` check can answer, and that
    ///   check needs the ladder's decision too. Every `Play` request for this file therefore takes
    ///   this lock, even one replaying an already-cached result — a small, acceptable cost (one
    ///   uncontended mutex acquisition), not a correctness concern.
    ///
    /// What *is* preserved, and is the actual point of this field: two paired clients independently
    /// choosing to play the same not-yet-remuxed file at the same moment coalesce onto one `ffmpeg`
    /// run rather than each paying the full remux cost — and, more than a mere optimization, this is
    /// what keeps two connection threads in this same process from ever both being inside
    /// `preflight::resolve_playable` for the same file at once, which matters because `preflight`'s
    /// own per-attempt temp filename is unique only across *processes* (`std::process::id()`), not
    /// across threads within one.
    remux_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Run the server. Blocks until the process is killed — this is meant to run in the foreground of a
/// terminal left open, the same way a person leaves a media server running.
pub fn run(
    library_path: &Path,
    bind: &str,
    port: u16,
    extra_mpv_args: &[String],
    index_db: Option<PathBuf>,
    log: impl Fn(&str) + Send + Sync + 'static,
) -> Result<(), String> {
    // `Arc`-wrapped so `drive_mpv`'s own thread below can log its own timing independently, without
    // this function needing to be generic over the closure type at every call site that logs.
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(log);

    // Canonicalized once, up front: every `Play` request is checked against this root later, and
    // resolving symlinks/`..` here rather than per-request is both cheaper and means a single
    // definition of "inside the library" is shared by the scan and the containment check.
    let library_root = library_path
        .canonicalize()
        .map_err(|e| format!("cannot resolve library path {}: {e}", library_path.display()))?;

    tls::install_crypto_provider();
    let server_cert = ServerCert::load_or_generate(&ServerCert::default_dir())
        .map_err(|e| format!("cannot set up TLS: {e}"))?;
    let tls_config = server_cert.server_config().map_err(|e| format!("cannot set up TLS: {e}"))?;

    // Scanned from `library_root`, the canonicalized path, not the original `library_path` --
    // `contain_within_library` canonicalizes every requested path before comparing it against a
    // `ScannedFile.path`, so if the scan itself walked from an uncanonicalized root the two would
    // silently disagree whenever the root sits behind a symlink (e.g. macOS's default temp
    // directory, `/var/folders/...`, is itself a symlink to `/private/var/folders/...`). That
    // mismatch does not fail the request outright -- it just makes `http.rs`'s container lookup
    // find nothing, so every response falls back to a bare `application/octet-stream` regardless
    // of the file's real container.
    //
    // `scan_cache` is created here, ahead of `ctx` below, purely so this first scan and every later
    // `rescan_library` call share the exact same cache rather than this one starting cold a second
    // time -- see `ServerContext::scan_cache`'s own doc comment for what it holds and why.
    let scan_cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());
    let scan = scan_library(&library_root, index_db.as_deref(), &scan_cache);
    log(&format!(
        "library: {} playable files under {}{}",
        scan.playable().count(),
        library_path.display(),
        index_db
            .as_deref()
            .map(|db| format!(" (incremental index: {})", db.display()))
            .unwrap_or_default()
    ));

    let ipc_path = ipc::default_ipc_path("serve");
    let _ = std::fs::remove_file(&ipc_path);
    let child = spawn_idle_mpv(&ipc_path, extra_mpv_args)
        .map_err(|e| format!("cannot launch mpv: {e}\n\n{}", crate::mpvbin::install_hint()))?;

    // From here on, a real mpv process is running and this function owns it. Held behind one
    // `Arc<Mutex<Option<Child>>>` -- and stored here, the instant the child exists, rather than only
    // once `Mpv::connect` below returns `Ok` -- so three independent things that can each need to end
    // it -- `drive_mpv`'s own respawn logic replacing a dead instance, the SIGTERM handler installed
    // just below, and `MpvChildGuard`'s `Drop` covering every error path in this function taken from
    // here on (a `TcpListener::bind` failure, or `Mpv::connect` itself timing out, both a few lines
    // down) -- all reach whichever child is currently there, the original one or a respawned
    // replacement, and kill it exactly once regardless of which of the three gets there first.
    // Storing the child only after a successful `connect`, as an earlier version of this code did,
    // left the entire connect handshake -- up to the full 20-second retry timeout on a slow or loaded
    // host -- as a window where a SIGTERM fell through to the OS's default disposition instead of the
    // handler below, orphaning an mpv process that had already been spawned.
    let mpv_child = Arc::new(Mutex::new(Some(child)));
    let _mpv_child_guard = MpvChildGuard(Arc::clone(&mpv_child));

    // Set by the SIGTERM handler below *before* it kills mpv, and consulted by `drive_mpv` so mpv's
    // IPC socket closing as a direct result of that kill is never mistaken for an unexpected crash
    // worth respawning. Without this, the handler's `kill_mpv_child` + `std::process::exit` races
    // `drive_mpv`'s own "the socket closed, respawn it" path on a different thread: a respawn that
    // finishes forking a new mpv child before `process::exit` runs leaves that child coordinated with
    // nothing, an instant orphan the instant this process actually exits.
    let shutting_down = Arc::new(AtomicBool::new(false));

    // SIGTERM is what the deployment model `DEVICE.md` documents actually sends: a Windows Scheduled
    // Task configured to restart the service stops the old process before starting a fresh one, and
    // the systemd/Docker deployment `docs/05` describes stops the same way. Without a handler, mpv --
    // already spawned above -- outlives `lumen serve` itself, since nothing else left running ever
    // reaps it. Only a warning, not a fatal error, if a handler cannot be installed (this process
    // already has one, most likely, from an earlier call in the same test binary): a `lumen serve`
    // that cannot catch its own termination signal should still run, the same "left open, not
    // silently broken" posture `spawn_library_watcher`'s own doc already takes for a watcher that
    // fails to start. Installed here, before `Mpv::connect` below, for the same reason `mpv_child` is
    // stored above before connecting: a SIGTERM arriving during the connect retry loop must already
    // find a live handler.
    {
        let mpv_child_for_signal = Arc::clone(&mpv_child);
        let shutting_down_for_signal = Arc::clone(&shutting_down);
        let signal_log = Arc::clone(&log);
        if let Err(e) = ctrlc::set_handler(move || {
            signal_log("received a termination signal; stopping mpv before exiting");
            // Set *before* the kill below: `drive_mpv` only ever observes mpv's socket closing after
            // this kill actually lands, so setting the flag first guarantees it is already visible by
            // the time that happens, closing the respawn race rather than merely narrowing it.
            shutting_down_for_signal.store(true, Ordering::Release);
            kill_mpv_child(&mpv_child_for_signal);
            std::process::exit(143); // 128 + SIGTERM(15), the conventional shell-visible exit code
        }) {
            log(&format!("warning: could not install a termination signal handler: {e}"));
        }
    }

    let connect_start = std::time::Instant::now();
    let mpv = Mpv::connect(&ipc_path, Duration::from_secs(20)).map_err(|e| {
        kill_mpv_child(&mpv_child);
        format!("mpv started but its IPC socket never appeared ({e})")
    })?;
    log(&format!("mpv IPC connected after {:?}", connect_start.elapsed()));

    let (tx, rx) = mpsc::channel::<Command>();
    let shared = Arc::new(SharedState::new());
    let library_version = Arc::new(AtomicU64::new(0));
    let driver_shared = Arc::clone(&shared);
    let driver_library_version = Arc::clone(&library_version);
    let driver_log = Arc::clone(&log);
    let driver_mpv_child = Arc::clone(&mpv_child);
    let driver_ipc_path = ipc_path.clone();
    let driver_extra_mpv_args = extra_mpv_args.to_vec();
    let driver_shutting_down = Arc::clone(&shutting_down);
    // `None` when `--index` was not given -- `lumen verify` has no agreed index path to derive a
    // marker location from in that case either, so there is nothing for `drive_mpv` to touch, and
    // no writer thread worth spawning for it.
    let driver_playing_marker_tx =
        index_db.as_deref().map(|db| spawn_marker_writer(playing_marker_path(db)));
    std::thread::spawn(move || {
        let respawn = MpvRespawnConfig {
            ipc_path: &driver_ipc_path,
            extra_mpv_args: &driver_extra_mpv_args,
            child: &driver_mpv_child,
            shutting_down: &driver_shutting_down,
        };
        drive_mpv(
            mpv,
            rx,
            &driver_shared,
            &driver_library_version,
            &*driver_log,
            &respawn,
            driver_playing_marker_tx.as_ref(),
        )
    });

    let token_path = TokenStore::default_path();
    let tokens = Arc::new(Mutex::new(TokenStore::load(&token_path)));

    // `hls-cache` is created eagerly, whether or not ffmpeg is even found below, so `maybe_evict`'s
    // own `fs::read_dir` never has to distinguish "not created yet" from "created and empty". Any
    // failure here is only ever a permissions problem this same directory would hit again on the
    // first real request, so it is surfaced then, not by failing the whole server to start.
    let hls_cache_root = hls::default_cache_root();
    if let Err(e) = std::fs::create_dir_all(&hls_cache_root) {
        log(&format!(
            "warning: could not create HLS cache directory {}: {e}",
            hls_cache_root.display()
        ));
    } else {
        hls::sweep_stale_at_startup(&hls_cache_root);
    }
    // Same reasoning as `hls_cache_root` above, applied to DASH's own, separate cache directory --
    // created eagerly so `dash::maybe_evict`'s own `fs::read_dir` never has to distinguish "not
    // created yet" from "created and empty" either.
    let dash_cache_root = dash::default_cache_root();
    if let Err(e) = std::fs::create_dir_all(&dash_cache_root) {
        log(&format!(
            "warning: could not create DASH cache directory {}: {e}",
            dash_cache_root.display()
        ));
    } else {
        dash::sweep_stale_at_startup(&dash_cache_root);
    }

    let ffmpeg_bin = crate::ffmpegbin::find();
    if ffmpeg_bin.is_none() {
        log(&format!("note: {}", crate::ffmpegbin::install_hint()));
    }

    // `preflight`'s own cache, shared with local `lumen play`/`lumen test` — see
    // `preflight::default_cache_dir`'s doc comment. Created eagerly and swept once here, at startup,
    // not once per `Play` request: the same reasoning `hls_cache_root`/`dash_cache_root` just above
    // already apply to their own caches. A `lumen serve` process can run for weeks, so this is the
    // adaptation of local play's own "once per invocation" sweep (`session::run`) to "once per
    // startup" for a process that has no later moment that plays the same role.
    let remux_cache_dir = crate::preflight::default_cache_dir();
    if let Err(e) = std::fs::create_dir_all(&remux_cache_dir) {
        log(&format!(
            "warning: could not create the local playback remux cache directory {}: {e}",
            remux_cache_dir.display()
        ));
    } else {
        crate::preflight::sweep_stale_temp_files(&remux_cache_dir);
    }

    let code = pairing::generate_code(random_u32());
    log(&format!(
        "pairing code: {code}  (valid {} minutes; enter it once in a client, which then stores a \
         token and does not need it again)",
        pairing::CODE_LIFETIME.as_secs() / 60
    ));
    log(&format!(
        "tls fingerprint: {}  (a client should pin this the moment it pairs, and refuse to \
         reconnect if a later connection ever presents a different one)",
        server_cert.fingerprint()
    ));
    let pending_code = Arc::new(Mutex::new(Some(PendingCode {
        code,
        expires_at: SystemTime::now() + pairing::CODE_LIFETIME,
    })));

    let ctx = Arc::new(ServerContext {
        commands: tx,
        shared,
        tokens,
        token_path,
        pending_code,
        pair_attempts: Arc::new(Mutex::new(AttemptLimiter::default_policy())),
        library: Arc::new(Mutex::new(scan)),
        library_root,
        cert_expires_at: server_cert.expires_at(),
        active_clients: Arc::new(AtomicU32::new(0)),
        hls_cache_root,
        hls_locks: Mutex::new(HashMap::new()),
        active_readers: Mutex::new(HashMap::new()),
        ffmpeg_bin,
        dash_cache_root,
        dash_locks: Mutex::new(HashMap::new()),
        dash_active_readers: Mutex::new(HashMap::new()),
        library_version,
        rescan_lock: Mutex::new(()),
        index_db: index_db.clone(),
        scan_cache,
        remux_cache_dir,
        remux_locks: Mutex::new(HashMap::new()),
    });

    // `docs/15` §A's automatic-rescan phase-2 item, on top of the manual `ClientMessage::Rescan`
    // trigger built above. Spawned after `ctx` exists so it can share the exact same `Arc` the TCP
    // accept loop below hands each connection — never fatal to `run()` itself: see
    // `spawn_library_watcher`'s own doc comment for why.
    spawn_library_watcher(Arc::clone(&ctx), Arc::clone(&log));

    let listener = TcpListener::bind((bind, port))
        .map_err(|e| format!("cannot listen on {bind}:{port}: {e}"))?;
    log(&format!("listening on {bind}:{port}"));

    for incoming in listener.incoming() {
        let Ok(stream) = incoming else { continue };
        let ctx = Arc::clone(&ctx);
        let tls_config = Arc::clone(&tls_config);
        std::thread::spawn(move || handle_connection(stream, &ctx, &tls_config));
    }
    Ok(())
}

/// mpv with nothing loaded, waiting for the first `Play` command. `--idle=yes` is what lets it stay
/// up with no file open instead of exiting the instant it has nothing to do — the same flag
/// `session.rs` relies on to survive a broken file, used here to survive having *no* file yet.
///
/// `extra_args` come last so they win, the same convention `session.rs`'s `--` passthrough follows —
/// this is what lets an operator override the video output (`--vo=null` on a headless box) or
/// hardware decode mode without this function needing to know either exists.
fn spawn_idle_mpv(ipc_path: &str, extra_args: &[String]) -> std::io::Result<std::process::Child> {
    let mut args = vec![
        format!("--input-ipc-server={ipc_path}"),
        "--idle=yes".into(),
        "--force-window=yes".into(),
        "--keep-open=yes".into(),
        "--term-status-msg=".into(),
        "--msg-level=all=error".into(),
        "--no-input-terminal".into(),
    ];
    args.extend(extra_args.iter().cloned());
    std::process::Command::new(
        crate::mpvbin::find()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "mpv not found"))?,
    )
    .args(args)
    .stdin(std::process::Stdio::null())
    .spawn()
}

/// How many times [`respawn_mpv`] will try to relaunch a dead mpv before giving up and letting
/// `drive_mpv` exit for good. A crash-loop -- mpv dying again the instant it is relaunched, a broken
/// driver on the host, say -- has to have a floor, or a `lumen serve` process left running for weeks
/// could spin here forever, burning CPU on nothing but repeated process spawns while never actually
/// serving anything.
const MAX_MPV_RESPAWN_ATTEMPTS: u32 = 5;

/// Backoff between respawn attempts, doubled after every failure up to this cap. A crash-loop must
/// not spin tight, but the very first retry after a one-off mpv crash should not make a paired
/// client wait long for playback to come back.
const MPV_RESPAWN_BACKOFF_BASE: Duration = Duration::from_millis(500);
const MPV_RESPAWN_BACKOFF_CAP: Duration = Duration::from_secs(8);

/// Everything [`drive_mpv`] needs on hand only to relaunch a dead mpv via [`respawn_mpv`] — bundled
/// into one borrow rather than three separate parameters so `drive_mpv` itself does not grow an
/// argument per thing a respawn happens to need.
struct MpvRespawnConfig<'a> {
    ipc_path: &'a str,
    extra_mpv_args: &'a [String],
    child: &'a Mutex<Option<std::process::Child>>,
    /// Set by `run`'s SIGTERM handler before it kills mpv -- consulted so a socket close that is the
    /// direct result of an intentional shutdown is never treated as an unexpected crash worth
    /// respawning. See that flag's own doc comment in `run`.
    shutting_down: &'a AtomicBool,
}

/// The one thread that ever touches the mpv connection: executes queued commands, then polls mpv's
/// properties into `shared`. Interleaved in a loop rather than two threads for the same reason
/// `session.rs`'s run loop interleaves control and events — a command and a property read can never
/// race each other if the same loop iteration is the only place either happens.
///
/// `respawn` exists only for [`respawn_mpv`]: everything else about this loop is unchanged from
/// before mpv could die mid-session.
fn drive_mpv(
    mut mpv: Mpv,
    commands: Receiver<Command>,
    shared: &SharedState,
    library_version: &AtomicU64,
    log: &(dyn Fn(&str) + Send + Sync),
    respawn: &MpvRespawnConfig<'_>,
    playing_marker_tx: Option<&mpsc::SyncSender<()>>,
) {
    log("driver: command loop starting");
    let mut last_poll = std::time::Instant::now() - MPV_POLL_INTERVAL;
    loop {
        if mpv.is_closed() {
            // A shutdown already underway killed mpv itself -- this is not a crash, and the SIGTERM
            // handler is already on its way to `process::exit`. Respawning here would race it: a
            // fresh child could finish forking before that exit call runs, and once it does, nobody
            // is left to ever kill that replacement again. Returning instead leaves the command loop
            // exiting for good, exactly as whatever already called `kill_mpv_child` intended.
            if respawn.shutting_down.load(Ordering::Acquire) {
                log("driver: mpv's socket closed during shutdown; not respawning");
                return;
            }
            // Without a respawn, this used to be where the command loop returned for good: the
            // thread simply exited, and every command sent afterward answered "the player is not
            // responding" until a human noticed and restarted the whole `lumen serve` process by
            // hand. Relaunching here is what makes mpv dying mid-session a brief interruption
            // instead of the end of the session.
            log(
                "driver: mpv's socket closed; attempting to respawn it rather than exiting the command loop",
            );
            match respawn_mpv(respawn.ipc_path, respawn.extra_mpv_args, respawn.child, log) {
                Some(fresh) => {
                    mpv = fresh;
                    // The old instance's last poll has nothing to do with the new one's readiness --
                    // reset the clock so the fresh mpv gets its first `State` publish promptly rather
                    // than waiting out whatever was left of the dead instance's interval.
                    last_poll = std::time::Instant::now() - MPV_POLL_INTERVAL;
                    continue;
                }
                None => return,
            }
        }
        // Drain whatever commands arrived since the last pass without blocking the poll behind them.
        while let Ok(cmd) = commands.try_recv() {
            let name = cmd.body.name();
            // Logged before execute() runs, not just after: if execute() itself were ever to hang
            // outright (rather than the bounded wait its own `Mpv::command` call already enforces),
            // this line -- not the one after it -- is what would still show up, and prove the
            // command was at least dequeued and attempted rather than never reaching this loop at
            // all.
            log(&format!("driver: executing {name}"));
            let start = std::time::Instant::now();
            let result = execute(&mut mpv, cmd.body);
            // Every command, not just slow ones: at the volume real clients send these, one line per
            // command is not noise, and it is exactly what turns "a command appeared to hang" into
            // "here is precisely how long mpv took to answer, and with what".
            log(&format!(
                "driver: {name} -> {} in {:?}",
                if result.is_ok() { "ok" } else { "err" },
                start.elapsed()
            ));
            let _ = cmd.reply.send(result);
        }
        if last_poll.elapsed() >= MPV_POLL_INTERVAL {
            let start = std::time::Instant::now();
            let state = read_state(&mut mpv, library_version.load(Ordering::Acquire));
            let elapsed = start.elapsed();
            // Only when it is unexpectedly slow -- every 400ms would be pure noise, since a healthy
            // poll finishes in well under a millisecond.
            if elapsed > Duration::from_millis(50) {
                log(&format!("driver: read_state took {elapsed:?} (expected well under 50ms)"));
            }
            // Read before `publish` moves `state` away: `docs/15` §B's rate-limiting signal for
            // `lumen verify`. The actual disk write happens on `spawn_marker_writer`'s own thread,
            // never here -- this is only ever a non-blocking `try_send`, so a slow or hung
            // filesystem under the marker can delay how soon it goes fresh again, but can never
            // stall this loop's command-draining or state-polling on the way to finding that out.
            let is_playing = state.now_playing.as_ref().is_some_and(|n| !n.paused);
            shared.publish(state);
            if is_playing && let Some(tx) = playing_marker_tx {
                let _ = tx.try_send(());
            }
            last_poll = std::time::Instant::now();
        }
        // A short blocking wait on mpv's own event socket doubles as the loop's tick rate, so this
        // is not a busy spin between polls.
        mpv.next_event(Duration::from_millis(100));
    }
}

/// Relaunch a fresh idle mpv and reconnect over its IPC socket after `drive_mpv` notices the previous
/// instance's socket has closed. Retries with a short, doubling backoff up to
/// [`MPV_RESPAWN_BACKOFF_CAP`], bounded at [`MAX_MPV_RESPAWN_ATTEMPTS`] attempts -- a crash-loop must
/// have a floor, not spin this thread forever. `None` once that bound is hit, which is `drive_mpv`'s
/// own signal to give up and let the command loop actually exit, the same terminal outcome it always
/// had for a dead mpv, just no longer the *first* thing tried.
fn respawn_mpv(
    ipc_path: &str,
    extra_mpv_args: &[String],
    mpv_child: &Mutex<Option<std::process::Child>>,
    log: &(dyn Fn(&str) + Send + Sync),
) -> Option<Mpv> {
    // Reap whatever the dead instance left behind before launching its replacement -- on Unix an
    // exited child stays a zombie until something calls `wait` on it, and the crash that got us here
    // is exactly the case nothing else was ever going to.
    kill_mpv_child(mpv_child);

    let mut backoff = MPV_RESPAWN_BACKOFF_BASE;
    for attempt in 1..=MAX_MPV_RESPAWN_ATTEMPTS {
        log(&format!("driver: mpv died; respawn attempt {attempt}/{MAX_MPV_RESPAWN_ATTEMPTS}"));
        let _ = std::fs::remove_file(ipc_path); // a stale socket/pipe left by the dead instance
        // The mutex is taken *before* spawning, not after, and held across the spawn call itself:
        // `spawn_idle_mpv` returning `Ok` means a real OS child already exists, and anything landing
        // between that return and the store below (a SIGTERM reaching the handler installed in
        // `run`, concretely) would otherwise find `None` in `mpv_child`, kill nothing, and exit the
        // whole process -- orphaning the process just spawned. Holding the lock across the spawn
        // closes that window entirely: a concurrent `kill_mpv_child` call either runs before this
        // one starts (nothing to kill yet, correct) or blocks until the store below has happened
        // (something to kill, and it finds it), never in between.
        let mut guard = mpv_child.lock().unwrap();
        match spawn_idle_mpv(ipc_path, extra_mpv_args) {
            Ok(child) => {
                *guard = Some(child);
                drop(guard);
                match Mpv::connect(ipc_path, Duration::from_secs(20)) {
                    Ok(mpv) => {
                        log("driver: respawned mpv is back up; resuming the command loop");
                        return Some(mpv);
                    }
                    Err(e) => {
                        log(&format!("driver: respawned mpv's IPC socket never appeared ({e})"));
                        kill_mpv_child(mpv_child);
                    }
                }
            }
            Err(e) => {
                drop(guard);
                log(&format!("driver: could not relaunch mpv ({e})"));
            }
        }
        if attempt < MAX_MPV_RESPAWN_ATTEMPTS {
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(MPV_RESPAWN_BACKOFF_CAP);
        }
    }
    log(&format!(
        "driver: mpv would not stay up after {MAX_MPV_RESPAWN_ATTEMPTS} respawn attempts; command \
         loop exiting for good"
    ));
    None
}

fn execute(mpv: &mut Mpv, body: CommandBody) -> Result<ReplyBody, String> {
    // `command_succeeded` (unlike plain `command`) tells an explicit mpv-side rejection or a timed-out
    // reply apart from a genuine success that simply has nothing to return -- which is what most of
    // these commands (`set_property`, `seek`, `cycle`, ...) do even when they work. Collapsing that
    // distinction, as a bare `.map(|_| ReplyBody::Ok)` over `command`'s result would, is what let a
    // real mpv-side rejection (an out-of-range seek while idle, say) get reported to the client as
    // success.
    let ok = |r: std::io::Result<bool>| match r {
        Ok(true) => Ok(ReplyBody::Ok),
        Ok(false) => Err("mpv rejected the command".to_string()),
        Err(e) => Err(e.to_string()),
    };
    match body {
        CommandBody::Play(path) => {
            let reply = ok(mpv.command_succeeded(&["loadfile", &path, "replace"]))?;
            // mpv is spawned with `--keep-open=yes`, so a file that already reached EOF parks mpv
            // paused on the last frame -- `pause` is player-wide and survives `loadfile`, so without
            // this a fresh `Play` would load the new file into an already-paused player and never
            // actually start it. Mirrors the unpause `Resume` already does below.
            ok(mpv.command_succeeded(&["set_property", "pause", "no"]))?;
            Ok(reply)
        }
        CommandBody::Pause => ok(mpv.command_succeeded(&["set_property", "pause", "yes"])),
        CommandBody::Resume => ok(mpv.command_succeeded(&["set_property", "pause", "no"])),
        CommandBody::Toggle => ok(mpv.command_succeeded(&["cycle", "pause"])),
        CommandBody::Seek(ms) => {
            ok(mpv.command_succeeded(&["seek", &(ms as f64 / 1000.0).to_string(), "absolute"]))
        }
        CommandBody::SetVolume(level) => {
            ok(mpv.command_succeeded(&["set_property", "volume", &level.to_string()]))
        }
        CommandBody::Health {
            tls_cert_expires_in_secs,
            library_last_indexed_unix_secs,
            free_disk_bytes,
            paired_client_count,
        } => {
            let start = std::time::Instant::now();
            // `idle-active` is always answerable, whether or not a file is loaded -- exactly "is the
            // driver loop still alive and responsive", nothing else needed as a probe. A truly wedged
            // mpv never gets here at all: `get` shares `command`'s own 5-second internal deadline,
            // the same bound `run_command`'s reply channel waits on, so a player that never answers
            // surfaces as the ordinary "timed out waiting for the player" `Error` every other command
            // already produces, not a silently degraded field in an otherwise-`Ok` reply.
            if mpv.get("idle-active").is_none() {
                return Err("mpv did not respond to a basic property query".into());
            }
            Ok(ReplyBody::Health(HealthReport {
                mpv_roundtrip_ms: start.elapsed().as_millis() as u64,
                tls_cert_expires_in_secs,
                library_last_indexed_unix_secs,
                free_disk_bytes,
                paired_client_count,
            }))
        }
    }
}

fn read_state(mpv: &mut Mpv, library_version: u64) -> PlaybackState {
    let path = mpv.get_string_timeout("path", STATE_POLL_PROPERTY_TIMEOUT);
    let Some(path) = path else {
        return PlaybackState { now_playing: None, library_version };
    };
    let title = mpv
        .get_string_timeout("media-title", STATE_POLL_PROPERTY_TIMEOUT)
        .unwrap_or_else(|| path.clone());
    let duration_ms = (mpv.get_f64_timeout("duration", STATE_POLL_PROPERTY_TIMEOUT).unwrap_or(0.0)
        * 1000.0) as i64;
    let position_ms = (mpv.get_f64_timeout("time-pos", STATE_POLL_PROPERTY_TIMEOUT).unwrap_or(0.0)
        * 1000.0) as i64;
    let paused = mpv
        .get_timeout("pause", STATE_POLL_PROPERTY_TIMEOUT)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let volume = mpv
        .get_f64_timeout("volume", STATE_POLL_PROPERTY_TIMEOUT)
        .unwrap_or(100.0)
        .clamp(0.0, 100.0) as u8;
    PlaybackState {
        now_playing: Some(NowPlaying { path, title, duration_ms, position_ms, paused, volume }),
        library_version,
    }
}

/// Drive one client connection, start to finish, on this one thread: TLS handshake, then a loop that
/// reads whatever has arrived (tolerating the read timing out with nothing new), dispatches any
/// complete lines, and pushes a fresh `State` line whenever `SharedState` has moved on since the last
/// one — but only once this connection has authenticated, so an unauthenticated socket gets nothing
/// but the ability to pair, including no free look at what is currently playing.
fn handle_connection(tcp: TcpStream, ctx: &ServerContext, tls_config: &Arc<rustls::ServerConfig>) {
    if tcp.set_read_timeout(Some(CONNECTION_POLL_INTERVAL)).is_err() {
        return;
    }
    if tcp.set_write_timeout(Some(CONNECTION_WRITE_TIMEOUT)).is_err() {
        return;
    }
    let conn = match rustls::ServerConnection::new(Arc::clone(tls_config)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("warning: TLS setup failed for a client connection: {e}");
            return;
        }
    };
    let mut tls: TlsStream = rustls::StreamOwned::new(conn, tcp);

    let mut authed = false;
    let mut last_sent_version = u64::MAX; // Never equal to a real version until one is observed.
    let mut pending = Vec::new(); // Bytes read but not yet forming a complete line.
    let mut chunk = [0u8; 4096];
    // How much of `pending`, from the front, has already been scanned for a `\n` and found none --
    // carried across reads so appending one more chunk only scans the bytes that chunk just added,
    // never the whole, possibly-growing buffer from byte 0 again. Reset to 0 whenever `pending` is
    // drained, since draining shifts every remaining byte's offset.
    let mut scanned = 0usize;

    // Peek at whatever this connection sends first to decide which protocol it speaks: an HTTP
    // `GET`/`HEAD` for media streaming (`http::handle_connection`), or the JSON-line control protocol
    // this function otherwise drives. A single read at the connection's own poll cadence is enough in
    // the overwhelming common case — a real request line arrives as one write, not trickled in — and
    // when nothing has arrived yet (an idle JSON client that just connected), `pending` stays empty
    // and the loop below behaves exactly as it always has.
    match tls.read(&mut chunk) {
        Ok(0) => return,
        Ok(n) => pending.extend_from_slice(&chunk[..n]),
        Err(e) if is_timeout(&e) => {}
        Err(_) => return,
    }
    if http::looks_like_http_request(&pending) {
        http::handle_connection(&mut tls, pending, ctx);
        return;
    }
    // Counted the moment this socket authenticates, uncounted the moment this function returns by
    // any path -- an early `return` on a dropped or errored connection must decrement exactly as
    // reliably as a clean disconnect does, which is what makes this a `Drop` guard rather than a
    // decrement call threaded through every return site below.
    let mut active = ActiveClientGuard::new(&ctx.active_clients);
    let connected_at = Instant::now();

    loop {
        if !authed && connected_at.elapsed() >= UNAUTHENTICATED_CONNECTION_TIMEOUT {
            // `send`'s own result is ignored, same as the line-too-long close below: whether or not
            // this reaches the peer, an unauthenticated connection this old is ending either way.
            let _ = send(
                &mut tls,
                &ServerMessage::Error { id: "?".into(), message: "pairing timed out".into() },
            );
            return;
        }

        match tls.read(&mut chunk) {
            Ok(0) => return, // Clean EOF: the peer closed the connection.
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
            Err(e) if is_timeout(&e) => {} // Nothing new; fall through to the state-push check below.
            Err(_) => return, // Any other I/O error (including a failed handshake) ends the connection.
        }

        while let Some(rel_pos) = pending[scanned..].iter().position(|&b| b == b'\n') {
            let pos = scanned + rel_pos;
            let line: Vec<u8> = pending.drain(..=pos).collect();
            scanned = 0; // `pending` just shifted; nothing in what remains has been scanned yet.
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                continue;
            }
            let was_authed = authed;
            if !handle_line(line, ctx, &mut authed, &mut tls) {
                return; // The write side failed -- the peer is gone, stop driving this connection.
            }
            if !was_authed && authed {
                active.mark_active();
            }
        }
        // No `\n` anywhere in what's left: remember that the whole thing has been scanned already,
        // so the next read only looks at the bytes it actually adds.
        scanned = pending.len();

        if pending.len() > MAX_PENDING_LINE_BYTES {
            // Runs before pairing/auth is ever checked, on purpose -- an unbounded, ever-rescanned
            // `pending` is exactly as much a problem for an unauthenticated connection as for one
            // that is already paired. `send`'s own result is ignored: whether or not this reaches the
            // peer, the connection is ending either way.
            let _ = send(
                &mut tls,
                &ServerMessage::Error { id: "?".into(), message: "line too long".into() },
            );
            return;
        }

        if authed {
            let (state, version) = ctx.shared.snapshot();
            if version != last_sent_version {
                if tls.write_all(ServerMessage::State(state).to_line().as_bytes()).is_err() {
                    return;
                }
                last_sent_version = version;
            }
        }
    }
}

/// A read timing out is not a disconnect — it is this connection's poll tick finding nothing new.
/// `WouldBlock` is what Unix reports for a timed-out socket read; `TimedOut` is what Windows reports
/// for the same condition, hence checking both rather than relying on one platform's spelling.
fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Parse and dispatch one line, writing its reply. Returns whether the connection is still usable —
/// `false` means the write failed and the caller should stop driving this connection, the same signal
/// the old writer thread gave by returning early.
fn handle_line(line: &str, ctx: &ServerContext, authed: &mut bool, tls: &mut TlsStream) -> bool {
    let Some(msg) = ClientMessage::parse(line) else {
        return send(
            tls,
            &ServerMessage::Error { id: "?".into(), message: "malformed message".into() },
        );
    };

    if !*authed && !msg.is_pre_auth() {
        return send(
            tls,
            &ServerMessage::Error {
                id: msg.id().to_string(),
                message: "pair or authenticate first".into(),
            },
        );
    }

    let reply = dispatch(msg, ctx, authed);
    send(tls, &reply)
}

fn dispatch(msg: ClientMessage, ctx: &ServerContext, authed: &mut bool) -> ServerMessage {
    let id = msg.id().to_string();
    match msg {
        ClientMessage::Pair { code, .. } => {
            if !ctx.pair_attempts.lock().unwrap().record(SystemTime::now()) {
                return ServerMessage::Error {
                    id,
                    message: "too many wrong pairing attempts; wait a minute and try again".into(),
                };
            }
            let mut pending = ctx.pending_code.lock().unwrap();
            let Some(p) = pending.as_ref() else {
                return ServerMessage::Error { id, message: "no pairing code is active".into() };
            };
            match pairing::judge(p, &code, SystemTime::now()) {
                PairResult::Accepted => {
                    let token = pairing::generate_token(random_bytes_16());
                    ctx.tokens.lock().unwrap().add(token.clone());
                    // A code is single-use: consumed the moment it works, so the same six digits
                    // cannot be replayed by whoever glimpsed them.
                    *pending = None;
                    if let Err(e) = ctx.tokens.lock().unwrap().persist_new(&ctx.token_path, &token) {
                        // The pairing still succeeds for this session — losing persistence should
                        // not fail the thing the user is looking at right now — but it means a
                        // restart will require pairing again, which is worth knowing.
                        eprintln!("warning: could not persist pairing token: {e}");
                    }
                    *authed = true;
                    ServerMessage::Paired { id, token }
                }
                PairResult::WrongCode => {
                    ServerMessage::Error { id, message: "wrong pairing code".into() }
                }
                PairResult::Expired => ServerMessage::Error {
                    id,
                    message: "pairing code expired; restart the server or check its terminal for a new one".into(),
                },
            }
        }
        ClientMessage::Auth { token, .. } => {
            if ctx.tokens.lock().unwrap().is_valid(&token) {
                *authed = true;
                ServerMessage::Reply { id, result: ReplyBody::Ok }
            } else {
                ServerMessage::Error { id, message: "unknown token; pair again".into() }
            }
        }
        ClientMessage::Library { .. } => {
            let scan = ctx.library.lock().unwrap();
            let entries = scan.playable().map(to_library_entry).collect();
            ServerMessage::Reply { id, result: ReplyBody::Library(entries) }
        }
        ClientMessage::Play { path, .. } => match resolve_playable_path(ctx, &path) {
            Ok(real_path) => {
                let playable = resolve_remux_if_needed(ctx, &real_path);
                run_command(ctx, id, CommandBody::Play(playable))
            }
            Err(message) => ServerMessage::Error { id, message },
        },
        ClientMessage::Pause { .. } => run_command(ctx, id, CommandBody::Pause),
        ClientMessage::Resume { .. } => run_command(ctx, id, CommandBody::Resume),
        ClientMessage::TogglePlayPause { .. } => run_command(ctx, id, CommandBody::Toggle),
        ClientMessage::Seek { position_ms, .. } => {
            run_command(ctx, id, CommandBody::Seek(position_ms))
        }
        ClientMessage::SetVolume { level, .. } => {
            run_command(ctx, id, CommandBody::SetVolume(level))
        }
        // No queue exists yet — see the module doc. Refused honestly rather than silently doing
        // nothing, which would look to a client like the button simply did not work.
        ClientMessage::Next { .. } | ClientMessage::Previous { .. } => ServerMessage::Error {
            id,
            message: "no queue yet; play a specific file instead".into(),
        },
        ClientMessage::Health { .. } => {
            // Everything not behind mpv's own IPC is gathered here, on the connection thread, which
            // is the one place that actually holds `ctx` — the driver thread only fills in the one
            // field it alone can answer. See `CommandBody::Health`'s own doc comment.
            let body = CommandBody::Health {
                tls_cert_expires_in_secs: ctx.cert_expires_at.map(seconds_until),
                library_last_indexed_unix_secs: library_last_indexed(&ctx.library_root),
                free_disk_bytes: fs4::available_space(&ctx.library_root).ok(),
                paired_client_count: ctx.active_clients.load(Ordering::Acquire),
            };
            run_command(ctx, id, body)
        }
        // `docs/15` §A's manual-trigger MVP: re-walk the library root right now, replace the
        // in-memory `Scan` `Library`/`Play` already read from, and bump the counter every subsequent
        // `PlaybackState` push carries. Run on this connection's own thread, not sent through
        // `ctx.commands` to the mpv driver thread — a filesystem walk has nothing to do with mpv, and
        // routing it through that channel would block every other client's commands behind it for as
        // long as the walk takes.
        ClientMessage::Rescan { .. } => {
            let (file_count, library_version) = rescan_library(ctx);
            ServerMessage::Reply { id, result: ReplyBody::Rescan { file_count, library_version } }
        }
        // `docs/15` §A's own sketch of this exact message: a substring search over the library as it
        // currently stands. See `scan::matches_query`'s own doc for what "matched" means -- the same
        // predicate `--search` on `scan`/`items`/`play`/`test` uses, so a paired client and a CLI
        // invocation agree on what counts as a match.
        ClientMessage::Search { query, .. } => {
            let scan = ctx.library.lock().unwrap();
            let entries = scan
                .playable()
                .filter(|f| scan::matches_query(&f.label(), &f.path.to_string_lossy(), &query))
                .map(to_library_entry)
                .collect();
            ServerMessage::Reply { id, result: ReplyBody::SearchResults(entries) }
        }
    }
}

/// Build the [`LibraryEntry`] a paired client sees for one scanned file — shared by `Library`'s and
/// `Search`'s dispatch arms above so a listing entry and a search result are built exactly the same
/// way, never two independently-drifting shapes of the same thing.
fn to_library_entry(f: &ScannedFile) -> LibraryEntry {
    LibraryEntry {
        path: f.path.to_string_lossy().into_owned(),
        title: f.label(),
        // Not probed here: a library listing has to stay as cheap as `lumen scan` is today, and
        // opening every file to learn its length would make listing a large collection minutes
        // slower than playing anything in it. 0 means "not yet known"; the real duration arrives the
        // moment the file is actually played, in the next `State` push.
        duration_ms: 0,
    }
}

/// Build a fresh `Scan` of `root` -- `scan::scan`'s own full walk-and-classify when `index_db` is
/// `None`, or the incremental, `lumen-index`-backed path (`docs/15` §A) when it is `Some`.
///
/// Used identically for the very first scan a `lumen serve` process ever does and for every rescan
/// after it: an empty `lumen_index::Index` (nothing persisted yet, or a fresh `cache`) already makes
/// every observed path read as new to `Index::reindex`, so "this is the first scan" needs no special
/// case of its own -- it is just a rescan against nothing.
fn scan_library(
    root: &Path,
    index_db: Option<&Path>,
    cache: &Mutex<HashMap<PathBuf, ScannedFile>>,
) -> Scan {
    match index_db {
        None => scan::scan(std::slice::from_ref(&root.to_path_buf()), &ScanOptions::default()),
        Some(db) => scan_library_indexed(root, db, cache),
    }
}

/// The incremental half of [`scan_library`]. Falls back to a plain `scan::scan()` -- never a hard
/// error, and never a stale or incomplete `Scan` -- if the index can't be locked, loaded, or
/// reconciled for any reason: an operator who opted into `--index` for a speed-up must never have
/// that opt-in be the reason `lumen serve`'s library goes missing or wrong, only ever slower on this
/// one pass than it otherwise would have been.
///
/// **Known, pre-existing limitation that matters more here than it used to**: the "unchanged"
/// fast-path this inherits from `lumen_index::Index::reindex` compares only `(size, mtime_ns)`, on
/// every platform, not `device_id`/`inode` too (`lumen-identity`'s own classify does the same). A
/// same-second rename-over that preserves both size and mtime would read as unchanged and keep
/// serving the stale classification. Not introduced by this function -- the standalone `lumen
/// reindex`/`lumen verify` already carried the same risk -- but this is what puts the consequence
/// directly in front of a connected, playing client instead of only in an offline report a human
/// reads later.
fn scan_library_indexed(
    root: &Path,
    db: &Path,
    cache: &Mutex<HashMap<PathBuf, ScannedFile>>,
) -> Scan {
    let fallback =
        || scan::scan(std::slice::from_ref(&root.to_path_buf()), &ScanOptions::default());

    // Bounded, not `reindex::lock_index`'s own plain blocking wait: this runs on a thread a
    // connected client's `Rescan` command or the background filesystem watcher is itself blocked
    // on, and an external `lumen reindex`/`lumen verify` holding the same lock for its own
    // load-verify-save cycle must never be able to stall it indefinitely -- see
    // `try_lock_index_within`'s own doc comment.
    let Some(_lock) = reindex::try_lock_index_within(db, INDEX_LOCK_WAIT) else {
        return fallback();
    };
    // A real `Err` here is a genuine I/O fault (a read error, or corruption severe enough to not
    // even be valid UTF-8) -- `load` already treats a missing, empty, or garbage-header file as
    // `Ok(Index::default())`, so there is no "start fresh" case hiding inside `Err` to default past.
    // Treating it as one anyway would mean this function's own reindex-then-save at the end
    // silently overwrites a corrupted-but-still-recoverable-looking index file with a from-scratch
    // rebuild, discarding every record's `last_verified`/`mismatch_pending` history with no log
    // line -- exactly the "stale or incomplete" outcome this function's own doc comment promises
    // never to produce, just moved from the `Scan` to the persisted index underneath it.
    let Ok(mut index) = lumen_index::load(db) else {
        return fallback();
    };
    let observed = scan::candidate_paths(std::slice::from_ref(&root.to_path_buf()));

    let mut cache_guard = cache.lock().unwrap();
    // Called by `Index::reindex` only for a path it has already decided is new or changed -- an
    // unchanged path keeps whatever this same cache already holds for it from the last pass,
    // without `classify_and_probe` ever running for it again.
    let reindexed = index.reindex(&observed, |path, _fingerprint| {
        let (scanned, probe) = reindex::classify_and_probe(path)?;
        cache_guard.insert(path.to_path_buf(), scanned);
        Some(probe)
    });
    if reindexed.is_err() {
        drop(cache_guard);
        return fallback();
    }

    // A path the index just reported "unchanged" for never ran the callback above -- that is the
    // whole point for a *warm* cache, which already holds a real `ScannedFile` for it from an
    // earlier pass in this same process. But a *cold* cache (this process just started, even though
    // `db` already knows about the path from an earlier process's run) has no entry for it either,
    // and would otherwise silently lose the file from this `Scan` -- not stale data, missing data.
    // Classifying it once here, exactly as if it had been new, is what the cold-start case actually
    // costs: the same one-time full-walk price `scan::scan()` already paid before this existed, now
    // paid per-file on whichever pass first needs it rather than all at once up front, and never
    // paid again for a path once this process's own cache holds it.
    for path in &observed {
        if !cache_guard.contains_key(path)
            && let Some((scanned, _)) = reindex::classify_and_probe(path)
        {
            cache_guard.insert(path.clone(), scanned);
        }
    }

    // Drop anything the walk no longer observes (deleted, or moved to a path `Index::reindex` has
    // already re-keyed under its own entry) -- `lumen_index::Index` itself keeps a tombstoned record
    // for exactly this case, but this cache has no use for data about a path `lumen serve` would
    // never serve again.
    let observed_set: std::collections::HashSet<&Path> =
        observed.iter().map(PathBuf::as_path).collect();
    cache_guard.retain(|p, _| observed_set.contains(p.as_path()));
    let mut files: Vec<ScannedFile> = cache_guard.values().cloned().collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    drop(cache_guard);

    // Applied fresh on every pass, not baked into `cache` at classify time: a `.nfo` sidecar can be
    // added or edited while this process keeps running, and only re-checking it on every rescan (the
    // same cost `reindex::scan_indexed`'s own reconstruction loop already pays unconditionally) lets
    // a later `Rescan` or the filesystem watcher actually pick that edit up, rather than a sidecar
    // written after a file was first cached being invisible for the rest of this process's lifetime.
    for f in &mut files {
        if let Some(record) = index.get(&f.path) {
            reindex::overlay_sidecar_metadata(f, record);
        }
    }

    // Best-effort: losing this one pass's save just means the next pass re-probes a little more
    // than it strictly needed to, never wrong or missing data -- the same posture `fallback` above
    // takes for a lock/load failure, applied to the save at the other end of the cycle.
    let _ = lumen_index::save(db, &index);

    Scan { files, unreadable: Vec::new(), skipped_samples: 0, truncated: false }
}

/// Where [`drive_mpv`] records "something is actively playing right now", for `lumen verify` to
/// check before competing with `lumen serve` for the same disk -- `docs/15` §B's "the honest
/// phase-2 item this leaves open". A sidecar next to the index, the same naming convention
/// `reindex::lock_index`'s own `.lock` file already uses, so the two processes agree on its location
/// without either needing a flag naming it directly: anything that already knows the index path
/// knows the marker's too.
fn playing_marker_path(db: &Path) -> PathBuf {
    let mut p = db.as_os_str().to_os_string();
    p.push(".playing");
    PathBuf::from(p)
}

/// A dedicated thread for the one piece of disk I/O [`drive_mpv`]'s own poll loop must never be
/// blocked by: touching `marker`. `drive_mpv` owns the only mpv IPC connection and drains every
/// paired client's queued command on the same loop iteration that would otherwise do this write --
/// `std::fs::write` has no timeout of its own, so doing it right there would let a slow or hung
/// filesystem (a degraded network mount under the library, since the marker sits right next to the
/// `--index` db) stall every connected client's Play/Pause/Seek for however long that write takes,
/// for a reason that has nothing to do with mpv's own responsiveness.
///
/// The returned sender is a signal, not a queue: `drive_mpv` only ever `try_send`s into it, never
/// blocks on it, and a full channel (this thread is already mid-write) just means this tick's touch
/// is skipped -- another signal is already coming as soon as the current write finishes, so the
/// marker still catches up to "fresh" within at most one write's duration, never silently stops
/// being touched at all.
fn spawn_marker_writer(marker: PathBuf) -> mpsc::SyncSender<()> {
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            let _ = std::fs::write(&marker, b"");
        }
    });
    tx
}

/// Re-walk `ctx.library_root`, replace the in-memory `Scan` every `Library`/`Play` request reads
/// from, and bump `ctx.library_version` -- but only when the fresh walk actually found something
/// different. Both [`ClientMessage::Rescan`]'s dispatch arm above and the background filesystem
/// watcher (`spawn_library_watcher`) call this rather than each doing their own walk-and-bump, so a
/// manual rescan and an automatic one can never drift into two different definitions of what a
/// rescan does. Returns `(file_count, library_version)` — the same pair `ReplyBody::Rescan` already
/// carries back to a client that asked directly, and what a watcher-triggered rescan logs for an
/// operator watching the terminal.
///
/// The `changed` check compares the fresh `Scan` against the one it is about to replace by content
/// (`Scan` and `ScannedFile` both derive `PartialEq` for exactly this), the same "compare, then only
/// bump the version if it actually differs" shape `SharedState::publish` already uses for
/// `PlaybackState`. Without it, every rescan — a client hitting the button out of habit, or the
/// watcher settling after an edit that touched a file's mtime but not its content — bumped
/// `library_version` regardless, which told every paired client's cached library listing it was
/// stale even when a fresh fetch would have shown the exact same list.
///
/// `ctx.rescan_lock` is held for the entire call, walk included, not just the final apply — see its
/// own doc comment. Two overlapping callers (a manual `Rescan` racing the watcher, or two clients
/// both asking at once) therefore run strictly one after the other rather than racing to apply
/// whichever walk happens to finish last: the second call's walk only ever starts once the first
/// has already replaced `library`, so it can never clobber fresher data with a stale snapshot.
fn rescan_library(ctx: &ServerContext) -> (u64, u64) {
    let _serialize = ctx.rescan_lock.lock().unwrap();
    let fresh = scan_library(&ctx.library_root, ctx.index_db.as_deref(), &ctx.scan_cache);
    let file_count = fresh.playable().count() as u64;
    let mut library = ctx.library.lock().unwrap();
    let changed = *library != fresh;
    *library = fresh;
    drop(library);
    let library_version = if changed {
        ctx.library_version.fetch_add(1, Ordering::AcqRel) + 1
    } else {
        ctx.library_version.load(Ordering::Acquire)
    };
    (file_count, library_version)
}

/// Starts the paired control channel's own background filesystem watcher over `ctx.library_root`,
/// which triggers [`rescan_library`] automatically once a burst of events has gone quiet — `docs/15`
/// §A names this "the honest phase-2 item" on top of the manual `ClientMessage::Rescan` trigger. The
/// watching itself (recursive `notify`, the debounce, the `Access` filter, the post-rescan quiet
/// period, and the never-fatal-on-init-failure posture) lives in `crate::library_watch`, shared as
/// code — not as state — with `dlna::run`'s own separate instance; see that module's doc for why the
/// two are deliberately not one watcher. What stays here is only what is specific to this channel:
/// that a change means `rescan_library` (the same function the manual `rescan` command calls, so the
/// two triggers can never drift into different definitions of a rescan) and the log line an operator
/// watching the terminal sees for it.
fn spawn_library_watcher(ctx: Arc<ServerContext>, log: Arc<dyn Fn(&str) + Send + Sync>) {
    let root = ctx.library_root.clone();
    let on_change_log = Arc::clone(&log);
    crate::library_watch::spawn(
        &root,
        "library watcher",
        move || {
            let (file_count, library_version) = rescan_library(&ctx);
            on_change_log(&format!(
                "library watcher: filesystem change detected -> rescanned, {file_count} playable \
                 files, library_version now {library_version}"
            ));
        },
        log,
    );
}

/// Seconds from now until `target`. Negative, not clamped to zero, when `target` has already passed —
/// a client needs to tell "expires in 3 days" and "expired 3 days ago" apart, not see the same "soon"
/// value for both.
fn seconds_until(target: SystemTime) -> i64 {
    match target.duration_since(SystemTime::now()) {
        Ok(remaining) => remaining.as_secs() as i64,
        Err(already_past) => -(already_past.duration().as_secs() as i64),
    }
}

/// Unix seconds of this library's persisted index's last successful save, if it has ever been
/// reindexed — the index file's own mtime *is* that timestamp, since `lumen_index::save` rewrites the
/// whole file fresh every time, so this needs no dependency on `lumen-index` beyond the path
/// convention `reindex::default_index_path` already establishes. `None` — not 0, not "just now" — for
/// a library `lumen serve` has only ever scanned in memory and never actually reindexed.
fn library_last_indexed(library_root: &Path) -> Option<u64> {
    let meta = std::fs::metadata(crate::reindex::default_index_path(library_root)).ok()?;
    let modified = meta.modified().ok()?;
    modified.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}

/// Refuse to hand mpv a path outside the directory `lumen serve` was pointed at.
///
/// Without this, a paired client's `Play{path}` is forwarded to mpv's `loadfile` verbatim — pairing
/// gates *that you can send commands at all*, but said nothing about *which files* a command could
/// name, so a legitimately paired client (or a token stolen off disk) could open any file readable by
/// the mpv process, not just something in the library it was shown. Canonicalizing and checking
/// ancestry closes that: the requested file must resolve to somewhere under the scanned root.
fn resolve_playable_path(ctx: &ServerContext, requested: &str) -> Result<String, String> {
    contain_within_library(&ctx.library_root, requested)
}

/// The pure check behind [`resolve_playable_path`], split out so it can be tested without spinning
/// up a whole `ServerContext` — the containment logic is what matters here, not the plumbing around
/// it.
///
/// Both ways this can fail — the path does not exist at all, or it exists but sits outside
/// `library_root` — collapse into the same generic client-facing message. `dispatch`'s `Play` arm
/// forwards this `Err` to the client verbatim, unlike `http.rs`/`hls.rs`/`dash.rs`, which already
/// discard it in favour of a bare 404; two textually distinct messages here would let any paired
/// client (or a token stolen off disk) use `Play` as an existence oracle over the *entire* host
/// filesystem — "outside the library" meaning the path exists, "does not exist" meaning it does not
/// — well beyond the library root this check exists to confine them to. The distinction is simply
/// not something a client needs to tell a server-side log it, if that is ever wanted, from the two
/// `canonicalize`/`starts_with` branches directly.
fn contain_within_library(library_root: &Path, requested: &str) -> Result<String, String> {
    const REFUSED: &str = "that file is not playable";
    let real = Path::new(requested).canonicalize().map_err(|_| REFUSED.to_string())?;
    if !real.starts_with(library_root) {
        return Err(REFUSED.into());
    }
    Ok(real.to_string_lossy().into_owned())
}

/// Resolve `real_path` — already confirmed by [`resolve_playable_path`] to sit inside the library —
/// to the path mpv should actually be told to open: the original file, unless `lumen_playback`'s
/// ladder would remux this exact file into a container a native client Direct Plays, in which case
/// the stream-copy remux `preflight::resolve_playable` produces (or already produced, and reuses from
/// `ctx.remux_cache_dir`) — see that module's own doc comment and `docs/15` §E, which documents this
/// same preflight already wired into local `lumen play`/`lumen test`. A client paired to `lumen serve`
/// is, as far as this preflight is concerned, just another way of driving the server's own local mpv
/// instance, so the exact same native reference profile (`fidelity::native_profile`) applies — this
/// is local playback steered remotely, not a separate capability-matching problem.
///
/// Called from `dispatch`'s `Play` arm, on this connection's own thread, strictly before
/// `run_command` ever sends anything to the single mpv driver thread — the same reasoning
/// `Rescan`'s own dispatch arm already gives for running there instead of through `ctx.commands`: an
/// `ffprobe`/`ffmpeg` remux has nothing to do with mpv, and routing it through that channel would
/// block every other paired client's own commands behind it for as long as the remux takes.
///
/// Falls back to `real_path` unchanged — never blocking or corrupting playback of the original file —
/// when no [`ScannedFile`] for this exact path exists in the current scan: a file that sits inside the
/// library root but was never classified as playable, or was added to disk after the last scan or
/// rescan. This matches every other fallback `preflight::resolve_playable` itself already takes.
fn resolve_remux_if_needed(ctx: &ServerContext, real_path: &str) -> String {
    let scanned = {
        let scan = ctx.library.lock().unwrap();
        scan.files.iter().find(|f| f.path.to_string_lossy() == real_path).cloned()
    };
    let Some(scanned) = scanned else {
        return real_path.to_string();
    };

    // Coalesce concurrent resolves of the same file onto one `ffmpeg` run, and — just as
    // importantly — ensure no two connection threads are ever inside `preflight::resolve_playable`
    // for the same file at the same time. See `remux_locks`'s own doc comment for why the second
    // part matters. Double-checked locking, the same shape `hls::ensure_ready`/`dash::ensure_ready`
    // already use for their own per-key locks: look up (or create) this key's lock and immediately
    // drop the map lock, so an unrelated file's `Play` request is never blocked behind this one.
    let key_lock = {
        let mut locks = ctx.remux_locks.lock().unwrap();
        Arc::clone(locks.entry(real_path.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))))
    };
    let _guard = key_lock.lock().unwrap();
    crate::preflight::resolve_playable(&scanned, &ctx.remux_cache_dir)
        .to_string_lossy()
        .into_owned()
}

fn run_command(ctx: &ServerContext, id: String, body: CommandBody) -> ServerMessage {
    let (reply_tx, reply_rx) = mpsc::channel();
    if ctx.commands.send(Command { body, reply: reply_tx }).is_err() {
        return ServerMessage::Error { id, message: "the player is not responding".into() };
    }
    match reply_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(result)) => ServerMessage::Reply { id, result },
        Ok(Err(e)) => ServerMessage::Error { id, message: e },
        Err(_) => ServerMessage::Error { id, message: "timed out waiting for the player".into() },
    }
}

/// Write one reply. Returns whether it succeeded, so the caller can stop driving a connection whose
/// peer is gone rather than looping forever writing into a dead socket.
fn send(tls: &mut TlsStream, msg: &ServerMessage) -> bool {
    tls.write_all(msg.to_line().as_bytes()).is_ok()
}

/// A `u32` worth of entropy for the pairing code. Not security-critical on its own — the code is
/// six decimal digits either way — but it should not be predictable, and `std` has no random source
/// to reach for without either `unsafe` (denied workspace-wide) or a dependency.
fn random_u32() -> u32 {
    let mut buf = [0u8; 4];
    getrandom::fill(&mut buf).expect("the OS random source must be available");
    u32::from_le_bytes(buf)
}

fn random_bytes_16() -> [u8; 16] {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).expect("the OS random source must be available");
    buf
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumen_model::Container;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lumen-server-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn a_file_inside_the_library_root_is_allowed() {
        let root = temp_dir("inside");
        let file = root.join("Movie.mkv");
        std::fs::write(&file, b"not a real container, just needs to exist").unwrap();

        let resolved = contain_within_library(&root, file.to_str().unwrap())
            .expect("a file under the served root must be playable");
        assert_eq!(Path::new(&resolved), file);
    }

    #[test]
    fn a_file_outside_the_library_root_is_refused() {
        let root = temp_dir("outside-root");
        let outsider_dir = temp_dir("outside-victim");
        let outsider = outsider_dir.join("not-in-the-library.mkv");
        std::fs::write(&outsider, b"secret").unwrap();

        let err = contain_within_library(&root, outsider.to_str().unwrap())
            .expect_err("a path outside the served root must be refused");
        assert_eq!(
            err, "that file is not playable",
            "a refusal must not reveal whether the path exists outside the library"
        );
    }

    #[test]
    fn a_path_traversal_attempt_out_of_the_library_root_is_refused() {
        let root = temp_dir("traversal-root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let victim_dir = temp_dir("traversal-victim");
        let victim = victim_dir.join("secret.mkv");
        std::fs::write(&victim, b"secret").unwrap();

        // `../` out of the scanned root and into a sibling directory the server was never pointed at.
        let traversal = root
            .join("sub")
            .join("..")
            .join("..")
            .join(victim_dir.file_name().unwrap())
            .join(victim.file_name().unwrap());
        let err = contain_within_library(&root, traversal.to_str().unwrap())
            .expect_err("a `..`-traversal out of the served root must be refused");
        assert_eq!(
            err, "that file is not playable",
            "a refusal must not reveal whether the path exists outside the library"
        );
    }

    #[test]
    fn a_path_that_does_not_exist_is_refused_rather_than_leaking_whether_it_would_be_in_scope() {
        let root = temp_dir("nonexistent-root");
        let missing = root.join("nope.mkv");
        assert!(contain_within_library(&root, missing.to_str().unwrap()).is_err());
    }

    #[test]
    fn a_missing_file_and_an_out_of_library_file_get_the_identical_refusal_message() {
        // The two failure cases must be indistinguishable to a caller -- otherwise a paired client
        // could use `Play`'s error message as an oracle for whether an arbitrary absolute path
        // exists anywhere on the host, far beyond the served library root.
        let root = temp_dir("oracle-root");
        let missing = root.join("nope.mkv");
        let outsider_dir = temp_dir("oracle-victim");
        let outsider = outsider_dir.join("secret.mkv");
        std::fs::write(&outsider, b"secret").unwrap();

        let missing_err = contain_within_library(&root, missing.to_str().unwrap()).unwrap_err();
        let outside_err = contain_within_library(&root, outsider.to_str().unwrap()).unwrap_err();
        assert_eq!(missing_err, outside_err);
    }

    fn mkv_bytes() -> Vec<u8> {
        let mut v = vec![0x1A, 0x45, 0xDF, 0xA3]; // EBML magic -- sniffs as Matroska.
        v.extend(std::iter::repeat_n(0u8, 64));
        v
    }

    fn mp4_bytes() -> Vec<u8> {
        // `ftyp` at offset 4 -- sniffs as Mp4, a different `Container` than `mkv_bytes` above, and
        // deliberately padded to the exact same length so a test can prove a fingerprint match on
        // `(size, mtime)` alone without the size itself giving the swap away.
        let mut v = vec![0, 0, 0, 0x14];
        v.extend(b"ftyp");
        v.extend(b"isom");
        v.extend(std::iter::repeat_n(0u8, 56));
        v
    }

    #[test]
    fn an_indexed_rescan_never_reclassifies_a_file_whose_fingerprint_has_not_moved() {
        // Proves the actual point of `scan_library_indexed`: a second pass over a path the index
        // still sees as `(size, mtime)`-unchanged must not call `classify_and_probe` again at all --
        // not just "happens to agree with the first pass's result". Swapping the real bytes under
        // an unchanged fingerprint (same size, mtime pinned back to what it was) is what makes that
        // observable: if the second pass actually re-read the file, it would see the swapped bytes
        // and report a different container than the first pass did.
        let root = temp_dir("indexed-skip");
        let path = root.join("Movie.mkv");
        std::fs::write(&path, mkv_bytes()).unwrap();
        let recorded_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let first = scan_library_indexed(&root, &db, &cache);
        assert_eq!(first.files.len(), 1);
        assert_eq!(first.files[0].container, Some(Container::Matroska));

        // Same size (both helpers above are padded to agree), bytes now sniff as a different
        // container entirely, mtime pinned back to its recorded value -- `fs_fingerprint` (and
        // therefore `Index::reindex`'s own change detection) must see this path as unchanged.
        let swapped = mp4_bytes();
        assert_eq!(
            swapped.len(),
            mkv_bytes().len(),
            "the swap must not change the fingerprinted size"
        );
        std::fs::write(&path, &swapped).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(recorded_mtime)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            recorded_mtime,
            "the test's own mtime pin must actually have taken effect before asserting on it"
        );

        let second = scan_library_indexed(&root, &db, &cache);
        assert_eq!(second.files.len(), 1);
        assert_eq!(
            second.files[0].container,
            Some(Container::Matroska),
            "an unchanged fingerprint must keep the first pass's cached classification, not \
             silently pick up the swapped bytes underneath it"
        );
    }

    #[test]
    fn an_indexed_rescan_does_classify_a_genuinely_new_file_alongside_an_unchanged_one() {
        // The companion case to the test above: `scan_library_indexed` must not become so eager to
        // reuse the cache that it stops noticing a real addition sitting right next to an unchanged
        // file in the very same pass.
        let root = temp_dir("indexed-mixed");
        let existing = root.join("Existing.mkv");
        std::fs::write(&existing, mkv_bytes()).unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        scan_library_indexed(&root, &db, &cache);

        let fresh = root.join("Fresh.mkv");
        std::fs::write(&fresh, mkv_bytes()).unwrap();
        let second = scan_library_indexed(&root, &db, &cache);

        let mut names: Vec<_> =
            second.files.iter().filter_map(|f| f.path.file_name()).map(|n| n.to_owned()).collect();
        names.sort();
        assert_eq!(names, vec![std::ffi::OsString::from("Existing.mkv"), "Fresh.mkv".into()]);
    }

    #[test]
    fn an_indexed_rescan_drops_a_cache_entry_for_a_file_that_is_gone() {
        let root = temp_dir("indexed-tombstone");
        let path = root.join("Temporary.mkv");
        std::fs::write(&path, mkv_bytes()).unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let first = scan_library_indexed(&root, &db, &cache);
        assert_eq!(first.files.len(), 1);

        std::fs::remove_file(&path).unwrap();
        let second = scan_library_indexed(&root, &db, &cache);
        assert!(
            second.files.is_empty(),
            "a deleted file must not linger in the served library just because the index keeps a \
             tombstone for it internally"
        );
        assert!(
            cache.lock().unwrap().is_empty(),
            "the in-memory cache must drop it too, not just the returned Scan"
        );
    }

    #[test]
    fn an_indexed_rescan_persists_identity_across_a_simulated_process_restart() {
        // The cross-restart half of this engine: the in-memory `scan_cache` is deliberately not
        // persisted (see its own doc comment), but `lumen_index::Index` is -- a fresh, empty cache
        // standing in for a brand-new `lumen serve` process must still recognise an untouched file
        // as already-indexed via the persisted index, not treat it as new again.
        let root = temp_dir("indexed-restart");
        let path = root.join("Movie.mkv");
        std::fs::write(&path, mkv_bytes()).unwrap();
        let db = root.join(".lumen-index");

        let first_process_cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());
        scan_library_indexed(&root, &db, &first_process_cache);

        // A fresh cache, nothing carried over in memory -- simulates a new `lumen serve` process
        // that only ever sees `db` on disk, never the first process's own `scan_cache`.
        let second_process_cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());
        let index = lumen_index::load(&db).unwrap();
        assert_eq!(index.len(), 1, "the persisted index must survive the simulated restart");

        let rescanned = scan_library_indexed(&root, &db, &second_process_cache);
        assert_eq!(rescanned.files.len(), 1);
        assert_eq!(rescanned.files[0].container, Some(Container::Matroska));
    }

    #[test]
    fn scan_library_falls_back_to_the_bare_scan_when_no_index_is_configured() {
        let root = temp_dir("no-index");
        std::fs::write(root.join("Movie.mkv"), mkv_bytes()).unwrap();
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let scan = scan_library(&root, None, &cache);
        assert_eq!(scan.files.len(), 1);
        assert!(
            cache.lock().unwrap().is_empty(),
            "the index-backed cache must stay untouched when the feature is not opted into"
        );
    }

    #[test]
    fn the_playing_marker_path_is_a_sidecar_next_to_the_index() {
        let db = PathBuf::from("/library/.lumen-index");
        assert_eq!(playing_marker_path(&db), PathBuf::from("/library/.lumen-index.playing"));
    }

    #[test]
    fn an_indexed_rescan_still_recognises_a_disc_structure_as_one_item_not_a_pile_of_fragments() {
        // The sibling of `scan.rs`'s own `a_video_ts_folder_is_one_item_not_a_pile_of_vobs`: a DVD
        // rip must come out of the `--index`-backed path as the same single `DiscStructure` item
        // the non-indexed `scan::scan` path produces, never as one bogus, garbage-titled entry per
        // `.vob`/`.ifo` fragment inside `VIDEO_TS`.
        let root = temp_dir("indexed-disc");
        let disc_dir = root.join("Interstellar (2014)").join("VIDEO_TS");
        std::fs::create_dir_all(&disc_dir).unwrap();
        std::fs::write(disc_dir.join("VTS_01_1.VOB"), [0u8; 1_000_000]).unwrap();
        std::fs::write(disc_dir.join("VTS_01_2.VOB"), [0u8; 1_000_000]).unwrap();
        std::fs::write(disc_dir.join("VIDEO_TS.IFO"), [0u8; 1_000]).unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let scan = scan_library_indexed(&root, &db, &cache);

        assert_eq!(
            scan.files.len(),
            1,
            "{:?}",
            scan.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        assert!(scan.files[0].path.ends_with("Interstellar (2014)"), "{:?}", scan.files[0].path);
        assert_eq!(scan.files[0].container, Some(Container::DiscStructure));

        // A second, warm pass must keep seeing exactly the same one item -- not re-fragment it once
        // the disc structure's own fingerprint is already known.
        let second = scan_library_indexed(&root, &db, &cache);
        assert_eq!(second.files.len(), 1);
        assert_eq!(second.files[0].container, Some(Container::DiscStructure));
    }

    #[test]
    fn scan_library_indexed_overlays_an_nfo_sidecars_title_just_like_the_cli_index_path_does() {
        // The CLI's `reindex::scan_indexed` and this function are two independent reconstructions of
        // the same index, and before this test existed the sidecar overlay only reached the former --
        // a paired client would see a different title than `lumen scan --index` for the same file.
        let root = temp_dir("indexed-nfo");
        std::fs::write(root.join("Movie.mkv"), mkv_bytes()).unwrap();
        std::fs::write(
            root.join("Movie.nfo"),
            b"<movie><title>The Real Title</title><year>1999</year></movie>",
        )
        .unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let scan = scan_library_indexed(&root, &db, &cache);
        assert_eq!(scan.files.len(), 1, "{:?}", scan.files);
        assert_eq!(scan.files[0].parsed.title, "The Real Title");
        assert_eq!(scan.files[0].parsed.year, Some(1999));

        // And a second, warm pass (cache already holds this file) must keep re-applying the overlay,
        // not just the first, cold-start classification.
        let second = scan_library_indexed(&root, &db, &cache);
        assert_eq!(second.files[0].parsed.title, "The Real Title");
    }

    #[test]
    fn scan_library_indexed_falls_back_rather_than_overwrite_a_corrupted_index_it_could_not_load() {
        // A real `load` I/O error (not the missing/empty/garbage-header case `lumen_index::load`
        // already treats as "start fresh") must never be read as "start a brand-new empty index" --
        // that would reindex the whole library from scratch and then unconditionally overwrite the
        // corrupted-but-possibly-recoverable file on disk, silently erasing every record's
        // `last_verified`/`mismatch_pending` history.
        let root = temp_dir("indexed-corrupt-load");
        std::fs::write(root.join("Movie.mkv"), mkv_bytes()).unwrap();
        let db = root.join(".lumen-index");
        // Invalid UTF-8 -- `std::fs::read_to_string` (what `lumen_index::load` reads the file with)
        // fails on this with a real `io::Error`, the same class of fault the review reproduced via a
        // single flipped byte in an otherwise-real index file.
        std::fs::write(&db, [0xFFu8, 0xFE, 0xFD]).unwrap();
        let before = std::fs::read(&db).unwrap();
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        let scan = scan_library_indexed(&root, &db, &cache);

        assert_eq!(
            scan.files.len(),
            1,
            "a real load error must fall back to a full scan, not an empty/missing one"
        );
        let after = std::fs::read(&db).unwrap();
        assert_eq!(
            before, after,
            "a real load error must never overwrite the file it could not even read"
        );
    }

    #[test]
    fn scan_library_indexed_falls_back_rather_than_hang_when_the_index_lock_is_held_elsewhere() {
        // Reproduces the finding's own scenario: an external `lumen reindex`/`lumen verify`
        // invocation holding the index's cross-process lock for its own load-verify-save cycle
        // must never be able to stall a `Rescan` command or the filesystem watcher indefinitely.
        let root = temp_dir("indexed-lock-contention");
        std::fs::write(root.join("Movie.mkv"), mkv_bytes()).unwrap();
        let db = root.join(".lumen-index");
        let cache: Mutex<HashMap<PathBuf, ScannedFile>> = Mutex::new(HashMap::new());

        // The same lock a real external process holds for the whole of its own cycle.
        let _held = reindex::lock_index(&db).unwrap();

        let started = std::time::Instant::now();
        let scan = scan_library_indexed(&root, &db, &cache);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "must give up on the lock within a bounded wait, not hang indefinitely: took {:?}",
            started.elapsed()
        );
        assert_eq!(scan.files.len(), 1, "falls back to a full scan rather than an empty one");
    }
}
