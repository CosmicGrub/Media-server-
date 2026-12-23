//! Playback session: launch mpv on a playlist, follow it, and record what happened to each file.
//!
//! This is the part that turns a player into a test. Playing a library tells you nothing unless
//! something is watching; what makes the run evidence is the per-file record of whether the file
//! opened, which codecs came out, whether hardware decoding actually engaged, and — when it failed —
//! mpv's own reason for it.
//!
//! **One broken file must never end the run.** `--keep-open=no` plus `--idle=yes` means mpv advances
//! past a file it cannot open and waits at the end rather than exiting, so a thousand-file scan
//! finishes even if the first fifty are corrupt. That is the "no refusal" guarantee (`docs/11` §G2)
//! applied to the playlist as a whole.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::ipc::{self, Mpv};
use crate::json::Value;
use crate::scan::{Scan, ScannedFile};

/// How often [`run`] polls `time-pos` for the currently-playing file when [`PlayOptions::
/// track_resume`] is on. A cooldown, not a per-tick cost: gated behind `track_resume` itself, so
/// `lumen test`'s fast walkthrough mode and a plain `play` with no index to persist into (the
/// default) never pay even one extra IPC round trip for a feature that has nowhere to write its
/// answer. Five seconds is frequent enough that quitting mid-file rarely loses more than a few
/// seconds of real progress, without turning the main loop's otherwise-idle 250 ms tick into a
/// steady stream of property reads competing with actual playback control.
const RESUME_POLL_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Default)]
pub struct PlayOptions {
    /// Play only this many seconds of each file, then advance. The library-test mode: it walks a
    /// whole collection in minutes and reports which files failed.
    pub seconds_each: Option<u64>,
    /// Start paused, so the operator can position the window before anything is measured.
    pub start_paused: bool,
    /// Video output to request. `None` uses the built-in preference order.
    pub vo: Option<String>,
    /// Hardware decoding mode passed to mpv.
    pub hwdec: String,
    pub fullscreen: bool,
    /// Play the files in a shuffled order.
    pub shuffle: bool,
    /// Extra arguments passed through verbatim.
    pub extra_args: Vec<String>,
    /// Build the playlist and print it, launching nothing.
    pub dry_run: bool,
    /// Ask mpv to bitstream HD audio (TrueHD, DTS-HD, E-AC-3, AC-3) via S/PDIF rather than decoding
    /// it, so `calibration`'s predicted-vs-observed comparison has something real to check. Off by
    /// default: unlike hardware decode, this changes what actually comes out of the audio device, and
    /// a sink that cannot accept a bitstream would get silence rather than the PCM fallback mpv
    /// otherwise provides.
    pub audio_passthrough: bool,
    /// Resume each file at the saved position it maps to here (`docs/15` §A's watch-state slice),
    /// and track where playback actually leaves off so the caller can persist an updated position
    /// afterward (see [`SessionReport::resume_updates`]). Keyed by each file's own path exactly as
    /// the caller's `Scan` carries it -- not the possibly-remuxed cache path `preflight` may actually
    /// hand mpv -- since that is the identity a persisted index knows the file by.
    ///
    /// Off by default (an empty map plus `track_resume: false` costs nothing): `lumen test`'s fast
    /// per-file walkthrough has no business recording "watch state" for files it only opened for a
    /// few seconds as a health check, and a plain, non-indexed `play` has nowhere to persist a
    /// position to begin with.
    pub resume_from: BTreeMap<PathBuf, f64>,
    /// Whether this session should track and report resume positions at all -- see `resume_from`'s
    /// own doc comment for why this is a separate flag rather than inferred from the map being
    /// non-empty: a library with nothing yet to resume still wants tracking armed from file one.
    pub track_resume: bool,
}

impl PlayOptions {
    pub fn new() -> Self {
        Self { hwdec: "auto-safe".into(), fullscreen: true, ..Default::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Opened and produced frames.
    Played,
    /// mpv reported an error for this file.
    Failed(String),
    /// The run ended before reaching it.
    NotReached,
}

impl Outcome {
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed(_))
    }
}

/// What playing one file revealed about it.
#[derive(Debug, Clone)]
pub struct FileResult {
    pub path: PathBuf,
    pub label: String,
    pub outcome: Outcome,
    pub seconds_played: f64,
    pub file_format: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub duration: Option<f64>,
    /// The decoder actually in use. `no` means software — worth knowing, since a library that plays
    /// only because the CPU is carrying it will not play on a weaker device.
    pub hwdec: Option<String>,
    /// Pixel format, e.g. `yuv420p10`. Ten-bit is the giveaway for an HDR master.
    pub pixel_format: Option<String>,
    /// Colour primaries, e.g. `bt.2020`.
    pub primaries: Option<String>,
    /// Transfer function. `pq` is HDR10/Dolby Vision, `hlg` is broadcast HDR, anything else is SDR.
    pub gamma: Option<String>,
    /// YUV-to-RGB matrix coefficients, e.g. `bt.2020-ncl`.
    pub colormatrix: Option<String>,
    /// Whether mpv can seek in this file. A long video that reports `false` has lost its index —
    /// Matroska Cues or an MP4 `moov` — which plays start-to-finish but cannot be navigated. It is
    /// the defect a play-through test would never notice, because playing forward still works.
    pub seekable: Option<bool>,
    pub audio_channels: Option<String>,
    pub track_counts: TrackCounts,
    /// Every track the demuxer exposed, not only the selected one. The per-file properties above
    /// describe what played; this describes what was *there*, which is what a fidelity decision
    /// needs — a file whose second audio track is TrueHD is a different proposition from one that
    /// only carries AAC, even when mpv chose the AAC either way.
    pub tracks: Vec<TrackInfo>,
    /// Fidelity tiers this file reaches, modelled from what the demuxer reported.
    pub fidelity: Option<crate::fidelity::Fidelity>,
    /// Frames the video output presented late, over this file.
    pub delayed_frames: Option<u64>,
    pub dropped_frames: Option<u64>,
    /// Whether this session asked mpv to bitstream HD audio (`PlayOptions::audio_passthrough`).
    /// Carried per-result, not just per-session, so `calibration::observe` knows whether
    /// [`Self::audio_out_format`]'s absence means "not bitstreamed" or "never asked" -- claiming a
    /// passthrough miss on a session that never requested passthrough would blame the model for a
    /// gap in what this codebase asks mpv to do, not for a wrong prediction.
    pub audio_spdif_requested: bool,
    /// mpv's `audio-out-params/format` after playback -- `"spdif-ac3"`/`"spdif-dts-hd"`/... when a
    /// bitstream reached the sink, a PCM sample format (`"s16"`, `"floatp"`, ...) when mpv decoded it
    /// instead. Only meaningful when [`Self::audio_spdif_requested`] is true.
    pub audio_out_format: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrackCounts {
    pub video: usize,
    pub audio: usize,
    pub subtitle: usize,
}

/// One entry of mpv's `track-list`.
///
/// Deliberately stringly-typed at this layer: this is a transcription of what mpv said, and the
/// translation into the workspace's codec enums happens in `fidelity`, where it can be tested
/// against known names without a running mpv.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrackInfo {
    /// `video`, `audio` or `sub`.
    pub kind: String,
    pub id: u32,
    /// FFmpeg's short codec name — `h264`, `dts`, `hdmv_pgs_subtitle`.
    pub codec: Option<String>,
    /// Codec profile where the build reports one. This is what separates DTS-HD MA from its DTS
    /// core, and Main 10 from Main — distinctions the tier depends on.
    pub codec_profile: Option<String>,
    pub lang: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub external: bool,
    pub selected: bool,
    pub hearing_impaired: bool,
    pub visual_impaired: bool,
    pub channels: Option<u8>,
    pub sample_rate: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub bitrate_bps: Option<u64>,
}

impl FileResult {
    fn new(f: &ScannedFile, opts: &PlayOptions) -> Self {
        Self {
            path: f.path.clone(),
            label: f.label(),
            outcome: Outcome::NotReached,
            seconds_played: 0.0,
            file_format: None,
            video_codec: None,
            audio_codec: None,
            width: None,
            height: None,
            fps: None,
            duration: None,
            hwdec: None,
            pixel_format: None,
            primaries: None,
            gamma: None,
            colormatrix: None,
            seekable: None,
            audio_channels: None,
            track_counts: TrackCounts::default(),
            tracks: Vec::new(),
            fidelity: None,
            delayed_frames: None,
            dropped_frames: None,
            audio_spdif_requested: opts.audio_passthrough,
            audio_out_format: None,
        }
    }

    /// True when the file played but only because the CPU decoded it.
    pub fn software_decoded(&self) -> bool {
        self.outcome == Outcome::Played
            && self.hwdec.as_deref().is_some_and(|h| h == "no" || h.is_empty())
    }

    /// True when the transfer function says this is an HDR master.
    ///
    /// The transfer function decides it, not the primaries: BT.2020 primaries with a conventional
    /// gamma curve is a wide-gamut SDR file, and calling that HDR would misreport a real distinction
    /// this product has to get right.
    pub fn is_hdr(&self) -> bool {
        self.gamma.as_deref().is_some_and(|g| g == "pq" || g == "hlg")
    }

    /// Played, but cannot be seeked — the index is missing or unusable.
    ///
    /// Only meaningful for something long enough to want to navigate; a thirty-second clip that
    /// cannot seek is not a library problem worth reporting.
    pub fn unseekable(&self) -> bool {
        self.outcome == Outcome::Played
            && self.seekable == Some(false)
            && self.duration.is_some_and(|d| d > 60.0)
    }

    pub fn resolution(&self) -> Option<String> {
        Some(format!("{}x{}", self.width?, self.height?))
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionReport {
    pub results: Vec<FileResult>,
    pub mpv_version: Option<String>,
    pub vo_used: Option<String>,
    pub elapsed_s: f64,
    /// mpv exited before the playlist finished -- either the viewer quit it deliberately (`q`), or
    /// it crashed. See `crashed` for which.
    pub ended_early: bool,
    /// `ended_early` was due to mpv's own process exiting abnormally (crashed, or killed by a
    /// signal) rather than a clean, deliberate quit. Tracked separately from `ended_early` because
    /// an interactive viewer pressing `q` partway through a `play` session also ends the playlist
    /// early, via the exact same "the child process is gone" code path -- that is success, not a
    /// crash, and must not flip the run's exit code the way an actual crash must.
    pub crashed: bool,
    /// What this session learned about where to resume each file it actually played, for the caller
    /// to persist (`docs/15` §A). `Some(seconds)` to save a new position; `None` to clear whatever
    /// was saved before -- a file watched to completion, or barely started, has nothing worth
    /// resuming (see `resume_value`'s own doc comment). Only ever populated when `PlayOptions::
    /// track_resume` was on; empty otherwise, same as every other opt-in cost in this session.
    pub resume_updates: Vec<(PathBuf, Option<f64>)>,
}

impl SessionReport {
    pub fn played(&self) -> usize {
        self.results.iter().filter(|r| r.outcome == Outcome::Played).count()
    }
    pub fn failed(&self) -> impl Iterator<Item = &FileResult> {
        self.results.iter().filter(|r| r.outcome.is_failure())
    }
    pub fn not_reached(&self) -> usize {
        self.results.iter().filter(|r| r.outcome == Outcome::NotReached).count()
    }
    pub fn software_decoded(&self) -> impl Iterator<Item = &FileResult> {
        self.results.iter().filter(|r| r.software_decoded())
    }
    pub fn unseekable(&self) -> impl Iterator<Item = &FileResult> {
        self.results.iter().filter(|r| r.unseekable())
    }
}

/// The mpv arguments a session runs with.
///
/// Split out so the argument list is inspectable without launching anything — `--dry-run` prints
/// exactly this, which is the difference between "the player did something odd" and a diagnosis.
pub fn mpv_args(ipc_path: &str, opts: &PlayOptions) -> Vec<String> {
    let mut args = vec![
        format!("--input-ipc-server={ipc_path}"),
        // No `--playlist` here on purpose. mpv given a playlist on the command line starts playing
        // before this process can connect, and the first `start-file` event is gone before anyone is
        // listening — which silently shifts every result onto the wrong file. The playlist is sent
        // over IPC once the connection exists, so no event can be missed.
        format!("--hwdec={}", opts.hwdec),
        // gpu-next is the libplacebo renderer this product is built on.
        format!("--vo={}", opts.vo.as_deref().unwrap_or("gpu-next")),
        // A file that cannot be opened must not stop the run: advance past it, and idle at the end
        // rather than exiting, so the session can collect its results before quitting.
        "--keep-open=no".into(),
        "--idle=yes".into(),
        // Show a window even for a file with no video, so an audio-only or broken file is visibly
        // being attempted rather than appearing to hang.
        "--force-window=yes".into(),
        // Subtitles and external audio sitting beside the file are part of the library.
        "--sub-auto=fuzzy".into(),
        "--audio-file-auto=fuzzy".into(),
        // Never stop for a missing codec or a bad stream — try, and report.
        "--audio-fallback-to-null=yes".into(),
        // Quiet the terminal without going silent. mpv's status line repaints several times a
        // second and buries this tool's own per-file output — on a ten-file run it produced roughly
        // eight hundred lines of `V: 00:00:03 / 00:00:05 (61%)` around nine lines that mattered.
        // Error messages are kept, because they name the codec or container that failed.
        "--term-status-msg=".into(),
        "--msg-level=all=error".into(),
        // mpv must not read the terminal this process is sharing, or it competes for keystrokes.
        // The playback window still takes its own input.
        "--no-input-terminal".into(),
    ];
    if opts.fullscreen {
        args.push("--fullscreen=yes".into());
    }
    if opts.start_paused {
        args.push("--pause=yes".into());
    }
    if opts.audio_passthrough {
        // mpv's own accepted codec list for this option, per its manual: ac3, dts, dts-hd, eac3,
        // truehd. Without this flag mpv decodes every one of them to PCM regardless of what the
        // sink could actually take, which is exactly the "never asked" gap that made this
        // uncheckable before.
        args.push("--audio-spdif=ac3,dts,dts-hd,eac3,truehd".into());
    }
    args.extend(opts.extra_args.iter().cloned());
    args
}

/// Write the playlist mpv will read.
///
/// A file per line, in the order chosen. Passing thousands of paths as arguments would exceed the
/// command-line limit on every platform, and the file is also a record of what the run covered.
///
/// Takes the paths mpv should actually open, not `ScannedFile`s directly: `run()`'s local
/// container-remux preflight (`preflight::resolve_playable`) may resolve a `ScannedFile`'s own path
/// to a different, remuxed cache file, and this is the one place that distinction must not be lost.
pub fn write_playlist(dir: &Path, paths: &[PathBuf]) -> std::io::Result<PathBuf> {
    let path = dir.join(format!("lumen-playlist-{}.txt", std::process::id()));
    let mut text = String::new();
    for p in paths {
        // mpv reads this as UTF-8, one path per line. A path containing a newline cannot be
        // represented and is skipped rather than corrupting every following entry.
        let p = p.to_string_lossy();
        if p.contains('\n') || p.contains('\r') {
            continue;
        }
        text.push_str(&p);
        text.push('\n');
    }
    std::fs::write(&path, text)?;
    Ok(path)
}

fn spawn_mpv(args: &[String]) -> std::io::Result<Child> {
    // Resolved rather than assumed, so a bundled mpv sitting next to this binary is used in
    // preference to whatever happens to be installed.
    let exe = crate::mpvbin::find().unwrap_or_else(|| PathBuf::from("mpv"));
    Command::new(exe)
        .args(args)
        .stdout(Stdio::null())
        // mpv's own errors go to the terminal, where they belong: when a file fails, its message is
        // the most useful thing on screen.
        .stderr(Stdio::inherit())
        .spawn()
}

/// Launch mpv with nothing queued: a real, idle window the viewer can drop a file onto, or open one
/// from inside, the same "just open the program" experience VLC gives when started with no file.
///
/// Reuses `mpv_args` completely unmodified -- it already builds an idle, real-window, no-playlist
/// command line for every other caller too, since the playlist is always sent over IPC rather than
/// on the command line (see its own comment). The only difference from `run()` is that no
/// `loadlist`/`loadfile` command ever follows: mpv's own `--idle=yes` keeps it open and waiting, and
/// its own `--drag-and-drop` default (left untouched here, as everywhere else in this crate) is what
/// actually plays a file dropped onto that window.
pub fn run_idle(opts: &PlayOptions) -> Result<(), String> {
    let ipc_path = ipc::default_ipc_path("idle");
    let _ = std::fs::remove_file(&ipc_path);
    let args = mpv_args(&ipc_path, opts);

    if opts.dry_run {
        println!("mpv \\\n  {}", args.join(" \\\n  "));
        println!(
            "\n(no playlist -- mpv opens idle, with a real window, ready for a file to be opened \
             or dropped onto it)"
        );
        return Ok(());
    }

    let mut child = spawn_mpv(&args)
        .map_err(|e| format!("cannot launch mpv: {e}\n\n{}", crate::mpvbin::install_hint()))?;

    if let Err(e) = Mpv::connect(&ipc_path, Duration::from_secs(20)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "mpv started but its IPC socket never appeared ({e}). The build may not support \
             --input-ipc-server; check `mpv --version`."
        ));
    }

    println!("mpv is open and idle -- drop a file onto its window to play it.");
    let _ = child.wait();
    // Matches `run()`'s own cleanup at the end of a session (`std::fs::remove_file(&ipc_path)` once
    // mpv has quit): without this, every idle launch that ends normally -- which, unlike `run()`'s own
    // playlist sessions, is every single one of them, since there is no file list to finish either --
    // leaves a PID-named socket file behind in `$XDG_RUNTIME_DIR` (or the temp dir) for the rest of the
    // login session. Harmless on its own (the name is PID-qualified, so nothing ever collides with a
    // leftover), but there is no reason to leave it. Best-effort, and only on this success path, not
    // the connect-failure one above -- `run()` itself leaves that one unswept too.
    let _ = std::fs::remove_file(&ipc_path);
    Ok(())
}

/// Run a playback session over the scanned files.
pub fn run(
    scan: &Scan,
    order: &[usize],
    opts: &PlayOptions,
    mut progress: impl FnMut(&FileResult, usize, usize),
) -> Result<SessionReport, String> {
    let files: Vec<&ScannedFile> = order.iter().map(|&i| &scan.files[i]).collect();
    if files.is_empty() {
        return Err("nothing to play: the scan found no media files".into());
    }

    let tmp = std::env::temp_dir();

    // The path mpv is actually told to open for each file: the original `ScannedFile` path, unless
    // the local container-remux preflight produced a cache file that Direct Plays against the
    // native reference profile instead (`preflight::resolve_playable`). Never run during
    // `--dry-run`, which must stay exactly as side-effect-free as its own doc comment promises: no
    // `ffprobe`/`ffmpeg` process is ever spawned, no cache-dir file is ever written, and the
    // playlist printed below still names the ORIGINAL file paths.
    let playable_paths: Vec<PathBuf> = if opts.dry_run {
        files.iter().map(|f| f.path.clone()).collect()
    } else {
        let cache_dir = crate::preflight::default_cache_dir();
        let _ = std::fs::create_dir_all(&cache_dir);
        // Once per invocation, before any file is resolved -- never once per file, which would
        // repeat the same directory scan for no benefit on a large library. See its own doc comment
        // for what this cleans up and why it can never touch a real remux still in progress.
        crate::preflight::sweep_stale_temp_files(&cache_dir);
        files.iter().map(|f| crate::preflight::resolve_playable(f, &cache_dir)).collect()
    };

    let playlist = write_playlist(&tmp, &playable_paths).map_err(|e| format!("playlist: {e}"))?;
    let ipc_path = ipc::default_ipc_path("play");
    let _ = std::fs::remove_file(&ipc_path);
    let args = mpv_args(&ipc_path, opts);

    if opts.dry_run {
        println!("mpv \\\n  {}", args.join(" \\\n  "));
        println!("  (then over IPC: loadlist {} replace)", playlist.display());
        println!("\nplaylist ({} files): {}", files.len(), playlist.display());
        return Ok(SessionReport {
            results: files.iter().map(|f| FileResult::new(f, opts)).collect(),
            ..Default::default()
        });
    }

    let mut child = spawn_mpv(&args)
        .map_err(|e| format!("cannot launch mpv: {e}\n\n{}", crate::mpvbin::install_hint()))?;

    let mut mpv = match Mpv::connect(&ipc_path, Duration::from_secs(20)) {
        Ok(m) => m,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "mpv started but its IPC socket never appeared ({e}). The build may not support \
                 --input-ipc-server; check `mpv --version`."
            ));
        }
    };

    // Now that events cannot be missed, hand mpv the playlist.
    let list_arg = playlist.to_string_lossy().into_owned();
    if mpv.command(&["loadlist", &list_arg, "replace"]).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("mpv would not accept the playlist".into());
    }
    if opts.shuffle {
        let _ = mpv.command(&["playlist-shuffle"]);
    }

    // Set by LUMEN_DEBUG_EVENTS=1. Dumps every event mpv sends, which is the only way to tell a
    // protocol misunderstanding from a logic bug when the results look plausible but are wrong.
    let debug_events = std::env::var_os("LUMEN_DEBUG_EVENTS").is_some();

    let start = Instant::now();
    let mut report = SessionReport {
        results: files.iter().map(|f| FileResult::new(f, opts)).collect(),
        mpv_version: mpv.get_string("mpv-version"),
        vo_used: mpv.get_string("current-vo"),
        ..Default::default()
    };

    let total = files.len();
    // Path -> our index, for the one case where an entry id is unavailable. Keyed by the path mpv
    // was actually handed (`playable_paths`), not each file's original `ScannedFile` path: mpv's own
    // `path` property and the `playlist` property's `filename` both report the path it opened, which
    // is the resolved (possibly remuxed) one, and keying this by the original path instead would put
    // every file after the first remux in this run under the wrong index.
    let by_path: std::collections::HashMap<String, usize> = playable_paths
        .iter()
        .enumerate()
        .map(|(i, p)| (p.to_string_lossy().into_owned(), i))
        .collect();

    // Entry id -> our index. This is the authoritative mapping: `playlist_entry_id` rides on the
    // `start-file` and `end-file` events themselves, so it cannot race the way a property read can.
    //
    // Reading the `path` property on `start-file` looks equivalent and is not — at that moment mpv
    // still reports the *previous* file, so every result lands one position early. That bug produced
    // a report where a corrupt 18-byte file was credited with 320x240 MPEG-4 video.
    let ids = mpv.get("playlist").map(|pl| entry_id_map(&pl, &by_path)).unwrap_or_default();
    if debug_events {
        eprintln!("[playlist] {} entries mapped by id", ids.len());
    }

    let mut current: Option<usize> = None;
    let mut reached = 0usize;
    let mut file_started = Instant::now();
    // Counter baselines, so per-file late-frame counts are deltas rather than the run's total.
    let mut base_delayed = 0u64;
    let mut base_dropped = 0u64;
    // The most recent `time-pos` this session has observed for each file index currently or
    // previously playing -- fed by the periodic poll below, drained by `finalize_resume` the moment
    // a file is left behind (either a later `start-file`, or the session ending). Never grows beyond
    // one or two live entries at a time regardless of playlist size, since every entry is removed
    // the moment its file is finalized.
    let mut last_known_pos: HashMap<usize, f64> = HashMap::new();
    let mut last_resume_poll = Instant::now();
    // Guards the poll below against the exact staleness window this file's own `path`-property
    // comment (below, on `start-file`) already documents as real: immediately after `start-file`
    // sets `current` to the file about to load, mpv can still report the *previous* file's
    // properties -- including `time-pos` -- until `file-loaded` actually arrives for the new one.
    // Without this guard, a poll landing in that window would record the file being LEFT's position
    // under the NEW file's index, and if the new file is short enough to be left behind again before
    // a later, correct poll overwrites it, `finalize_resume` would save that borrowed, wrong position
    // as if it were the new file's own. `false` whenever `current` just changed and no `file-loaded`
    // has confirmed it yet; `true` from the moment it has.
    let mut current_loaded = false;

    loop {
        if let Ok(Some(status)) = child.try_wait() {
            report.ended_early = reached < total;
            // A deliberate `q` quit exits mpv cleanly (status 0) -- that is success, the same as
            // idling after the last file. Anything else (crash, signal, a fatal VO/GPU init error)
            // exits non-zero or is killed by a signal, and must not be reported as if the run had
            // simply finished.
            report.crashed = !status.success();
            break;
        }

        // Advance when the per-file budget is spent. This is what makes a whole library testable in
        // minutes instead of days.
        if let (Some(limit), Some(_)) = (opts.seconds_each, current)
            && file_started.elapsed() >= Duration::from_secs(limit)
        {
            let _ = mpv.command(&["playlist-next", "force"]);
            file_started = Instant::now();
        }

        if opts.track_resume
            && current_loaded
            && let Some(i) = current
            && last_resume_poll.elapsed() >= RESUME_POLL_INTERVAL
        {
            // See `reported_path_still_matches`'s own doc comment for the race this re-confirmation
            // closes. Reading `path` immediately before `time-pos`, rather than trusting `current`
            // alone, shrinks that race from "up to a whole poll interval" down to "between two
            // back-to-back synchronous IPC round trips"; on a mismatch this poll is simply skipped
            // rather than risking crediting `i` with a different file's position -- the next poll,
            // a few seconds later, tries again.
            let still_current =
                reported_path_still_matches(mpv.get_string("path").as_deref(), &by_path, i);
            if still_current && let Some(pos) = mpv.get_f64("time-pos") {
                last_known_pos.insert(i, pos);
            }
            last_resume_poll = Instant::now();
        }

        let Some(event) = mpv.next_event(Duration::from_millis(250)) else {
            // (no event this tick)
            if mpv.is_closed() {
                // `is_closed` means mpv's socket -- and therefore mpv's process -- is gone (see its
                // own doc comment), the exact same condition the `try_wait` check above exists to
                // notice. Classify it the same way rather than breaking with `ended_early`/`crashed`
                // left at their defaults: on a loaded enough system the IPC connection can observe
                // the process is gone before this loop's own `try_wait` gets another turn, and
                // without this, that race would silently report mpv dying abnormally as an ordinary
                // clean finish.
                report.ended_early = reached < total;
                report.crashed = match child.try_wait() {
                    Ok(Some(status)) => !status.success(),
                    // Not yet reaped, but definitely exiting (the socket it owns just closed) --
                    // safe to block briefly rather than guess either way.
                    _ => child.wait().is_ok_and(|status| !status.success()),
                };
                break;
            }
            continue;
        };

        if debug_events {
            eprintln!("[event] {event:?}");
        }

        match ipc::event_name(&event) {
            Some("start-file") => {
                let next = event_index(&event, &ids)
                    .or_else(|| current.map(|c| (c + 1).min(total - 1)).or(Some(0)));
                // The file this session is about to leave behind has nothing more to tell the
                // periodic poll above; finalize whatever position it last observed before `current`
                // moves on to the next one.
                if let Some(leaving) = current {
                    finalize_resume(&mut report, &mut last_known_pos, leaving, opts.track_resume);
                }
                current = next;
                // `current` now names the file about to load, but mpv itself has not caught up to
                // it yet -- block the resume poll above until `file-loaded` confirms it has, so a
                // poll landing in that gap cannot credit the new index with the outgoing file's
                // still-being-reported `time-pos`.
                current_loaded = false;
                reached += 1;
                file_started = Instant::now();
            }
            Some("file-loaded") => {
                // `file-loaded` carries no entry id, but by now the `path` property *is* the current
                // file, so it recovers the position if the start-file event was somehow missed.
                if current.is_none() {
                    current = mpv.get_string("path").and_then(|p| by_path.get(&p).copied());
                }
                if let Some(i) = current {
                    current_loaded = true;
                    collect_properties(&mut mpv, &mut report.results[i]);
                    base_delayed =
                        mpv.get_f64("vo-delayed-frame-count").unwrap_or(0.0).max(0.0) as u64;
                    base_dropped = mpv.get_f64("frame-drop-count").unwrap_or(0.0).max(0.0) as u64;
                    // A file that loaded has, at minimum, opened. If it later errors the reason
                    // overwrites this; if the run is cut short, "played" is still the honest answer.
                    report.results[i].outcome = Outcome::Played;
                    // Assessed after the outcome is set, because a file that has not played is
                    // deliberately given no tier — and here, where the scanned file is in hand: the
                    // ladder wants the sniffed container and the file size, neither of which mpv
                    // reports.
                    report.results[i].fidelity =
                        crate::fidelity::assess(&report.results[i], files[i]);
                    if opts.track_resume
                        && let Some(&pos) = opts.resume_from.get(&report.results[i].path)
                    {
                        let _ = mpv.command(&["seek", &pos.to_string(), "absolute"]);
                    }
                    progress(&report.results[i], i + 1, total);
                }
            }
            Some("end-file") => {
                // The entry id wins over `current`: a file that failed to open never emitted
                // `file-loaded`, and this is the only event that says which file it was.
                if let Some(i) = event_index(&event, &ids) {
                    current = Some(i);
                }
                if let Some(i) = current {
                    let r = &mut report.results[i];
                    r.seconds_played = file_started.elapsed().as_secs_f64();
                    let delayed =
                        mpv.get_f64("vo-delayed-frame-count").unwrap_or(0.0).max(0.0) as u64;
                    let dropped = mpv.get_f64("frame-drop-count").unwrap_or(0.0).max(0.0) as u64;
                    r.delayed_frames = Some(delayed.saturating_sub(base_delayed));
                    r.dropped_frames = Some(dropped.saturating_sub(base_dropped));

                    let reason = event.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                    if ipc::end_reason_is_failure(reason) {
                        let detail = event
                            .get("file_error")
                            .and_then(Value::as_str)
                            .unwrap_or("mpv reported an error opening this file");
                        r.outcome = Outcome::Failed(detail.to_string());
                        progress(&report.results[i], i + 1, total);
                    }
                }
            }
            // mpv idles at the end of the playlist rather than exiting, which is what lets the last
            // file's results be collected. Quitting here is what actually ends the run.
            Some("idle") => {
                mpv.quit();
                break;
            }
            _ => {}
        }
    }

    // Whatever was playing when the session ended (mpv quit from `idle`, or `ended_early`) has no
    // later `start-file` to trigger the same finalize the loop above does on every ordinary
    // transition -- this is that same step, once, for whichever file was last.
    if let Some(i) = current {
        finalize_resume(&mut report, &mut last_known_pos, i, opts.track_resume);
    }

    report.elapsed_s = start.elapsed().as_secs_f64();
    mpv.quit();
    std::thread::sleep(Duration::from_millis(200));
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_file(&ipc_path);
    let _ = std::fs::remove_file(&playlist);
    Ok(report)
}

/// Drain whatever position the periodic poll last observed for file `i` into [`SessionReport::
/// resume_updates`], trimmed by [`resume_value`]'s near-start/near-end rule. A no-op whenever
/// `track_resume` is off, or when nothing was ever actually polled for this file (it played for
/// less than one [`RESUME_POLL_INTERVAL`] before the session moved on, in which case leaving
/// whatever resume position already existed untouched is the safer answer than guessing from no
/// real observation at all).
fn finalize_resume(
    report: &mut SessionReport,
    last_known_pos: &mut HashMap<usize, f64>,
    i: usize,
    track_resume: bool,
) {
    if !track_resume {
        return;
    }
    if let Some(pos) = last_known_pos.remove(&i) {
        let duration = report.results[i].duration;
        let path = report.results[i].path.clone();
        report.resume_updates.push((path, resume_value(pos, duration)));
    }
}

/// Trim a tracked position down to what is actually worth resuming from, or `None` to clear any
/// existing resume record instead -- the same "mark as watched, start over next time" convention
/// mainstream players use for a file finished (or barely started) rather than genuinely left midway.
/// `None` on either edge is deliberate, not merely "nothing to report": a near-complete rewatch of a
/// file that already had a stale resume position must actually clear it, not leave the old one in
/// place for the next session to land on by surprise.
fn resume_value(pos: f64, duration: Option<f64>) -> Option<f64> {
    const MIN_WORTH_RESUMING: f64 = 30.0;
    const NEAR_END_MARGIN: f64 = 30.0;
    const NEAR_END_FRACTION: f64 = 0.95;
    if pos < MIN_WORTH_RESUMING {
        return None;
    }
    if let Some(d) = duration
        && d > 0.0
        && (pos > d - NEAR_END_MARGIN || pos > d * NEAR_END_FRACTION)
    {
        return None;
    }
    Some(pos)
}

fn collect_properties(mpv: &mut Mpv, r: &mut FileResult) {
    r.file_format = mpv.get_string("file-format");
    r.video_codec = mpv.get_string("video-codec");
    r.audio_codec = mpv.get_string("audio-codec");
    r.width = mpv.get_f64("width").map(|v| v as u32);
    r.height = mpv.get_f64("height").map(|v| v as u32);
    r.fps = mpv.get_f64("container-fps").or_else(|| mpv.get_f64("estimated-vf-fps"));
    r.duration = mpv.get_f64("duration");
    r.hwdec = mpv.get_string("hwdec-current");
    // mpv exposes nested parameters as flat `a/b` property names, so no tree walking is needed.
    r.pixel_format = mpv.get_string("video-params/pixelformat");
    r.primaries = mpv.get_string("video-params/primaries");
    r.gamma = mpv.get_string("video-params/gamma");
    r.colormatrix = mpv.get_string("video-params/colormatrix");
    // Only meaningful when this session actually requested passthrough (`--audio-spdif`); queried
    // unconditionally regardless, since a `None` here is exactly the honest "not requested" signal
    // `FileResult::audio_spdif_requested` needs a counterpart for.
    r.audio_out_format = mpv.get_string("audio-out-params/format");
    r.seekable = mpv.get("seekable").and_then(|v| v.as_bool());
    r.audio_channels = mpv.get_string("audio-params/channel-count");
    if let Some(list) = mpv.get("track-list") {
        r.track_counts = count_tracks(&list);
        r.tracks = parse_tracks(&list);
    }
}

/// Transcribe mpv's `track-list` into [`TrackInfo`].
///
/// Fields older mpv builds do not emit — `codec-profile` arrived in 0.38 — simply come back `None`
/// rather than failing the entry, because a missing profile string must not cost us the track.
pub fn parse_tracks(list: &Value) -> Vec<TrackInfo> {
    fn flag(t: &Value, key: &str) -> bool {
        t.get(key).and_then(Value::as_bool).unwrap_or(false)
    }
    fn text(t: &Value, key: &str) -> Option<String> {
        t.get(key).and_then(Value::as_str).map(str::to_owned)
    }
    fn num(t: &Value, key: &str) -> Option<f64> {
        t.get(key).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0)
    }

    list.as_array()
        .unwrap_or(&[])
        .iter()
        .filter_map(|t| {
            let kind = text(t, "type")?;
            Some(TrackInfo {
                kind,
                id: num(t, "id").unwrap_or(0.0) as u32,
                codec: text(t, "codec"),
                codec_profile: text(t, "codec-profile"),
                lang: text(t, "lang"),
                title: text(t, "title"),
                default: flag(t, "default"),
                forced: flag(t, "forced"),
                external: flag(t, "external"),
                selected: flag(t, "selected"),
                hearing_impaired: flag(t, "hearing-impaired"),
                visual_impaired: flag(t, "visual-impaired"),
                channels: num(t, "demux-channel-count").map(|v| v.min(255.0) as u8),
                sample_rate: num(t, "demux-samplerate").map(|v| v as u32),
                width: num(t, "demux-w").map(|v| v as u32),
                height: num(t, "demux-h").map(|v| v as u32),
                fps: num(t, "demux-fps"),
                bitrate_bps: num(t, "demux-bitrate").map(|v| v as u64),
            })
        })
        .collect()
}

/// Map mpv's playlist entry ids onto our own indices.
///
/// Built from the `playlist` property rather than assumed to be `id - 1`: mpv only documents entry
/// ids as unique and stable, not as consecutive from one, and `playlist-shuffle` reorders entries
/// while keeping their ids. Matching on filename is what makes both facts irrelevant.
pub fn entry_id_map(
    playlist: &Value,
    by_path: &std::collections::HashMap<String, usize>,
) -> std::collections::HashMap<u64, usize> {
    let mut out = std::collections::HashMap::new();
    for (pos, entry) in playlist.as_array().unwrap_or(&[]).iter().enumerate() {
        let Some(id) = entry.get("id").and_then(Value::as_f64) else { continue };
        let index = entry
            .get("filename")
            .and_then(Value::as_str)
            .and_then(|f| by_path.get(f).copied())
            // Positional fallback for a build that reports a filename we cannot match — better than
            // dropping the entry, which would lose that file's result entirely.
            .or_else(|| (pos < by_path.len()).then_some(pos));
        if let Some(i) = index {
            out.insert(id as u64, i);
        }
    }
    out
}

/// Our index for the file an event refers to, via its `playlist_entry_id`.
fn event_index(event: &Value, ids: &std::collections::HashMap<u64, usize>) -> Option<usize> {
    let id = event.get("playlist_entry_id")?.as_f64()?;
    ids.get(&(id as u64)).copied()
}

/// Whether a `path` property reply just read alongside a `time-pos` poll still names the file the
/// poll expected -- the evidence the periodic resume-position poll (in `run`) needs before trusting
/// that `time-pos` reply at all.
///
/// `current_loaded` already guards the race this process's own event handling knows about (the gap
/// between `start-file` setting `current` and `file-loaded` confirming mpv has caught up to it). It
/// cannot guard the opposite direction: mpv's real, live state can advance to the *next* file
/// between the poll deciding to run and its replies actually arriving, even though `current` still
/// names the file this process has not yet been told it left behind. Without this check, that race
/// would credit `expected`'s resume position with a different file's `time-pos` entirely.
fn reported_path_still_matches(
    reported_path: Option<&str>,
    by_path: &std::collections::HashMap<String, usize>,
    expected: usize,
) -> bool {
    reported_path.is_some_and(|p| by_path.get(p) == Some(&expected))
}

/// Count video, audio and subtitle tracks in mpv's `track-list`.
pub fn count_tracks(list: &Value) -> TrackCounts {
    let mut c = TrackCounts::default();
    for t in list.as_array().unwrap_or(&[]) {
        match t.get("type").and_then(Value::as_str) {
            Some("video") => c.video += 1,
            Some("audio") => c.audio += 1,
            Some("sub") => c.subtitle += 1,
            _ => {}
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    #[test]
    fn the_arguments_keep_a_broken_file_from_ending_the_run() {
        // The single most important property of a library test: fifty corrupt files at the front of
        // a thousand-file scan must not stop it at file one.
        let args = mpv_args("/tmp/s.sock", &PlayOptions::new());
        let joined = args.join(" ");
        assert!(joined.contains("--keep-open=no"), "must advance past a file it cannot open");
        assert!(joined.contains("--idle=yes"), "must not exit before results are collected");
        assert!(joined.contains("--force-window=yes"), "a failing file must be visibly attempted");
    }

    #[test]
    fn the_status_line_is_suppressed_without_silencing_errors() {
        // Found by running this against real media on Linux: mpv's status line repaints several
        // times a second, and a ten-file run buried nine lines of report under ~800 lines of
        // `V: 00:00:03 / 00:00:05 (61%)`. Errors must survive, because they name what failed.
        let args = mpv_args("/tmp/s.sock", &PlayOptions::new());
        let joined = args.join(" ");
        assert!(joined.contains("--term-status-msg="), "the status line must be off");
        assert!(joined.contains("--msg-level=all=error"), "errors must still be shown");
        assert!(
            !joined.contains("--no-terminal"),
            "--no-terminal would suppress the error text too, which is the useful part"
        );
        assert!(joined.contains("--no-input-terminal"), "mpv must not steal our keystrokes");
    }

    #[test]
    fn the_arguments_pick_up_sidecar_subtitles_and_audio() {
        let args = mpv_args("/tmp/s.sock", &PlayOptions::new());
        let joined = args.join(" ");
        assert!(joined.contains("--sub-auto=fuzzy"));
        assert!(joined.contains("--audio-file-auto=fuzzy"));
    }

    #[test]
    fn the_video_output_is_gpu_next_unless_overridden() {
        let default = mpv_args("/s", &PlayOptions::new());
        assert!(default.iter().any(|a| a == "--vo=gpu-next"));
        let overridden =
            mpv_args("/s", &PlayOptions { vo: Some("gpu".into()), ..PlayOptions::new() });
        assert!(overridden.iter().any(|a| a == "--vo=gpu"));
        assert!(!overridden.iter().any(|a| a == "--vo=gpu-next"));
    }

    #[test]
    fn extra_arguments_come_last_so_they_win() {
        // mpv takes the last occurrence of an option, so a pass-through override has to be able to
        // beat our defaults — otherwise `--vo=x11` on the command line would silently do nothing.
        let opts = PlayOptions { extra_args: vec!["--vo=x11".into()], ..PlayOptions::new() };
        let args = mpv_args("/s", &opts);
        let vo_positions: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| a.starts_with("--vo="))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(args[*vo_positions.last().unwrap()], "--vo=x11");
    }

    #[test]
    fn the_playlist_is_not_passed_on_the_command_line() {
        // mpv given a playlist as an argument starts playing before this process can connect, and
        // the first `start-file` event is gone before anyone is listening — which shifts every
        // result onto the wrong file. Observed for real: a corrupt 18-byte file was credited with
        // 320x240 MPEG-4 video that belonged to the next file in the list.
        let args = mpv_args("/tmp/s.sock", &PlayOptions::new());
        assert!(
            !args.iter().any(|a| a.starts_with("--playlist")),
            "the playlist must be sent over IPC after connecting: {args:?}"
        );
        assert!(args.iter().any(|a| a == "--idle=yes"), "mpv must wait for it");
    }

    #[test]
    fn entry_ids_map_to_our_indices_by_filename() {
        let by_path: std::collections::HashMap<String, usize> =
            [("/m/a.mkv".to_string(), 0), ("/m/b.mkv".to_string(), 1)].into_iter().collect();
        // Shuffled: mpv reordered the entries but kept their ids. Matching on filename is what makes
        // the order irrelevant — assuming `id - 1` would swap these two files' results.
        let pl =
            parse(r#"[{"id":2,"filename":"/m/b.mkv"},{"id":1,"filename":"/m/a.mkv"}]"#).unwrap();
        let ids = entry_id_map(&pl, &by_path);
        assert_eq!(ids.get(&1), Some(&0));
        assert_eq!(ids.get(&2), Some(&1));
    }

    #[test]
    fn entry_ids_are_not_assumed_to_start_at_one() {
        // mpv documents entry ids as unique and stable, not as consecutive from one. A playlist
        // edited during the run can leave gaps.
        let by_path: std::collections::HashMap<String, usize> =
            [("/m/a.mkv".to_string(), 0)].into_iter().collect();
        let pl = parse(r#"[{"id":97,"filename":"/m/a.mkv"}]"#).unwrap();
        assert_eq!(entry_id_map(&pl, &by_path).get(&97), Some(&0));
    }

    #[test]
    fn an_unmatched_filename_falls_back_to_position_rather_than_being_dropped() {
        // A build that normalises the path it reports would otherwise lose that file's result
        // entirely — a silent hole in the report, which is worse than an approximate answer.
        let by_path: std::collections::HashMap<String, usize> =
            [("/m/a.mkv".to_string(), 0), ("/m/b.mkv".to_string(), 1)].into_iter().collect();
        // A build that normalises the case of what it reports back, which Windows genuinely does.
        let pl =
            parse(r#"[{"id":1,"filename":"/M/A.MKV"},{"id":2,"filename":"/m/b.mkv"}]"#).unwrap();
        let ids = entry_id_map(&pl, &by_path);
        assert_eq!(ids.get(&1), Some(&0), "positional fallback");
        assert_eq!(ids.get(&2), Some(&1), "exact match still wins");
    }

    #[test]
    fn an_event_resolves_to_the_file_its_entry_id_names() {
        let ids: std::collections::HashMap<u64, usize> = [(1, 0), (2, 1)].into_iter().collect();
        let ev = parse(r#"{"event":"end-file","playlist_entry_id":2,"reason":"error"}"#).unwrap();
        assert_eq!(event_index(&ev, &ids), Some(1));
        // An event without an id must not resolve to a guess; the caller has a fallback for that.
        assert_eq!(event_index(&parse(r#"{"event":"file-loaded"}"#).unwrap(), &ids), None);
        // An unknown id is not a silent zero.
        let unknown = parse(r#"{"event":"end-file","playlist_entry_id":99}"#).unwrap();
        assert_eq!(event_index(&unknown, &ids), None);
    }

    #[test]
    fn a_time_pos_poll_is_trusted_only_while_the_path_property_still_agrees() {
        let by_path: std::collections::HashMap<String, usize> =
            [("/m/a.mkv".to_string(), 0), ("/m/b.mkv".to_string(), 1)].into_iter().collect();

        assert!(
            reported_path_still_matches(Some("/m/a.mkv"), &by_path, 0),
            "the property genuinely still names the file this poll expected"
        );
        assert!(
            !reported_path_still_matches(Some("/m/b.mkv"), &by_path, 0),
            "mpv has already moved on to a different file by the time this reply arrived -- the \
             exact race this check exists to close, since trusting it here would credit file 0's \
             resume position with file 1's actual time-pos"
        );
        assert!(
            !reported_path_still_matches(None, &by_path, 0),
            "no property reply at all is not evidence either way"
        );
        assert!(
            !reported_path_still_matches(Some("/m/unknown.mkv"), &by_path, 0),
            "a path this session never handed mpv is not evidence either way"
        );
    }

    #[test]
    fn track_lists_are_counted_by_type() {
        let list = parse(
            r#"[{"type":"video"},{"type":"audio"},{"type":"audio"},
                {"type":"sub"},{"type":"sub"},{"type":"sub"}]"#,
        )
        .unwrap();
        assert_eq!(count_tracks(&list), TrackCounts { video: 1, audio: 2, subtitle: 3 });
        assert_eq!(count_tracks(&parse("[]").unwrap()), TrackCounts::default());
    }

    #[test]
    fn software_decoding_is_only_flagged_for_files_that_actually_played() {
        // A failed file has no decoder at all, and reporting it as "software decoded" would put it
        // in two contradictory buckets of the same report.
        let base = FileResult {
            path: PathBuf::from("/a.mkv"),
            label: "a".into(),
            outcome: Outcome::Played,
            hwdec: Some("no".into()),
            ..FileResult::new(&dummy_file(), &PlayOptions::default())
        };
        assert!(base.software_decoded());

        let hw = FileResult { hwdec: Some("vaapi".into()), ..base.clone() };
        assert!(!hw.software_decoded());

        let failed = FileResult { outcome: Outcome::Failed("x".into()), ..base.clone() };
        assert!(!failed.software_decoded());
    }

    fn blank() -> FileResult {
        FileResult::new(&dummy_file(), &PlayOptions::default())
    }

    fn dummy_file() -> ScannedFile {
        ScannedFile {
            path: PathBuf::from("/a.mkv"),
            size: 1,
            extension: Some("mkv".into()),
            kind: crate::scan::MediaKind::Video,
            container: None,
            confidence: None,
            evidence: None,
            extension_mismatch: false,
            unidentified: false,
            identity: None,
            parsed: lumen_match::parse("a.mkv"),
        }
    }

    #[test]
    fn a_playlist_is_written_one_path_per_line_in_order() {
        let dir = std::env::temp_dir().join(format!("lumen-pl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = PathBuf::from("/m/b.mkv");
        let b = PathBuf::from("/m/a.mkv");
        let p = write_playlist(&dir, &[a, b]).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            vec!["/m/b.mkv", "/m/a.mkv"],
            "order is preserved"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_path_containing_a_newline_is_skipped_rather_than_corrupting_the_playlist() {
        // One path per line cannot represent an embedded newline, and writing it anyway would make
        // every following entry a nonexistent file.
        let dir = std::env::temp_dir().join(format!("lumen-pl-nl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bad = PathBuf::from("/m/we\nird.mkv");
        let good = PathBuf::from("/m/fine.mkv");
        let p = write_playlist(&dir, &[bad, good]).unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.lines().collect::<Vec<_>>(), vec!["/m/fine.mkv"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_empty_scan_is_an_error_naming_the_cause() {
        let err = run(&Scan::default(), &[], &PlayOptions::new(), |_, _, _| {}).unwrap_err();
        assert!(err.contains("no media files"), "{err}");
    }

    #[test]
    fn hdr_is_decided_by_the_transfer_function_not_the_primaries() {
        // BT.2020 primaries with a conventional gamma curve is wide-gamut SDR. Calling that HDR
        // would misreport a distinction this product exists to get right.
        let base = FileResult { outcome: Outcome::Played, ..blank() };
        assert!(FileResult { gamma: Some("pq".into()), ..base.clone() }.is_hdr());
        assert!(FileResult { gamma: Some("hlg".into()), ..base.clone() }.is_hdr());
        assert!(
            !FileResult {
                gamma: Some("bt.1886".into()),
                primaries: Some("bt.2020".into()),
                ..base.clone()
            }
            .is_hdr(),
            "wide-gamut SDR is not HDR"
        );
        assert!(!FileResult { gamma: None, ..base }.is_hdr(), "unknown is not HDR");
    }

    #[test]
    fn an_unseekable_file_is_only_flagged_when_it_is_long_enough_to_matter() {
        // Plays forward but cannot be navigated — a lost Matroska Cues element. A short clip that
        // cannot seek is not a library defect worth a line in the report.
        let long = FileResult {
            outcome: Outcome::Played,
            seekable: Some(false),
            duration: Some(7200.0),
            ..blank()
        };
        assert!(long.unseekable());
        assert!(!FileResult { duration: Some(20.0), ..long.clone() }.unseekable());
        assert!(!FileResult { seekable: Some(true), ..long.clone() }.unseekable());
        // A file that never opened has no index to complain about.
        assert!(!FileResult { outcome: Outcome::Failed("x".into()), ..long }.unseekable());
    }

    #[test]
    fn resume_value_clears_a_position_that_barely_started() {
        assert_eq!(resume_value(5.0, Some(3600.0)), None, "5 seconds is not worth resuming into");
        assert_eq!(resume_value(29.9, None), None);
    }

    #[test]
    fn resume_value_clears_a_position_near_the_end_by_the_flat_margin_alone() {
        // duration = 100s, under the 600s point where the two near-end rules' boundaries cross:
        // the flat 30s margin's boundary (70) sits *below* the 95%-fraction boundary (95) here, so
        // a position past the margin but short of the fraction (70 < 80 <= 95) clears on the
        // margin clause alone -- the fraction clause, checked on its own, would not have.
        assert_eq!(resume_value(80.0, Some(100.0)), None);
    }

    #[test]
    fn resume_value_clears_a_position_near_the_end_by_the_fraction_alone() {
        // duration = 1_000s, past the 600s crossover: the 95%-fraction boundary (950) now sits
        // *below* the flat margin's boundary (970), so a position past the fraction but short of
        // the margin (950 < 960 <= 970) clears on the fraction clause alone -- the margin clause,
        // checked on its own, would not have. The two tests together are why this function keeps
        // both rules rather than just one: whichever boundary is lower decides, and which one that
        // is flips at the 600s mark.
        assert_eq!(resume_value(960.0, Some(1_000.0)), None);
    }

    #[test]
    fn resume_value_keeps_a_genuine_midpoint_clear_of_either_near_end_rule() {
        assert_eq!(resume_value(1_800.0, Some(3_600.0)), Some(1_800.0));
    }

    #[test]
    fn resume_value_keeps_a_real_midpoint_even_with_no_known_duration() {
        // A file whose duration mpv never reported must still be resumable -- the near-end rule
        // simply cannot apply without one, which is the honest answer, not a reason to refuse.
        assert_eq!(resume_value(600.0, None), Some(600.0));
    }

    #[test]
    fn finalize_resume_is_a_no_op_when_resume_tracking_is_off() {
        let mut report = SessionReport {
            results: vec![FileResult::new(&dummy_file(), &PlayOptions::default())],
            ..Default::default()
        };
        let mut last_known_pos = std::collections::HashMap::from([(0usize, 600.0)]);
        finalize_resume(&mut report, &mut last_known_pos, 0, false);
        assert!(report.resume_updates.is_empty());
        assert!(last_known_pos.contains_key(&0), "nothing should even be drained when off");
    }

    #[test]
    fn finalize_resume_is_a_no_op_when_nothing_was_ever_polled_for_this_file() {
        // A file left behind before the first poll tick (e.g. `--seconds 3` in `lumen test`) must
        // not silently clear or guess at whatever resume position already existed for it.
        let mut report = SessionReport {
            results: vec![FileResult::new(&dummy_file(), &PlayOptions::default())],
            ..Default::default()
        };
        let mut last_known_pos = std::collections::HashMap::new();
        finalize_resume(&mut report, &mut last_known_pos, 0, true);
        assert!(report.resume_updates.is_empty());
    }

    #[test]
    fn finalize_resume_records_a_real_midpoint_keyed_by_the_files_own_path() {
        let mut report = SessionReport {
            results: vec![FileResult {
                duration: Some(3_600.0),
                ..FileResult::new(&dummy_file(), &PlayOptions::default())
            }],
            ..Default::default()
        };
        let mut last_known_pos = std::collections::HashMap::from([(0usize, 1_800.0)]);
        finalize_resume(&mut report, &mut last_known_pos, 0, true);
        assert_eq!(report.resume_updates, vec![(PathBuf::from("/a.mkv"), Some(1_800.0))]);
        assert!(!last_known_pos.contains_key(&0), "must be drained once finalized");
    }

    #[test]
    fn finalize_resume_clears_a_near_complete_rewatch() {
        let mut report = SessionReport {
            results: vec![FileResult {
                duration: Some(100.0),
                ..FileResult::new(&dummy_file(), &PlayOptions::default())
            }],
            ..Default::default()
        };
        let mut last_known_pos = std::collections::HashMap::from([(0usize, 99.0)]);
        finalize_resume(&mut report, &mut last_known_pos, 0, true);
        assert_eq!(report.resume_updates, vec![(PathBuf::from("/a.mkv"), None)]);
    }

    #[test]
    fn outcomes_distinguish_failure_from_never_getting_there() {
        // A run cut short leaves files unattempted, and counting those as failures would report a
        // library as broken when it was simply not finished.
        assert!(Outcome::Failed("x".into()).is_failure());
        assert!(!Outcome::NotReached.is_failure());
        assert!(!Outcome::Played.is_failure());
    }
}
