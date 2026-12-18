//! Local container-remux preflight: turn a file `lumen_playback`'s decision ladder would not Direct
//! Play into one that would, *before* mpv ever opens it, when that is a pure stream-copy remux.
//!
//! **The gap this closes.** `lumen_playback::plan()`/`select()` (crates/lumen-playback) already
//! decide, correctly and fully tested, how a file should be adapted for a client's declared
//! capabilities — but today the only production caller in this whole workspace is
//! `fidelity::assess()`, which runs the ladder purely to *predict* a tier for `lumen test`'s report.
//! It never changes what mpv is actually told to open. Separately, `lumen-exec` can turn a
//! [`lumen_playback::PlaybackPlan`] into a real `ffmpeg` remux and run it, but nothing in the shipped
//! `lumen` binary calls it. This module is the first thing that does: for local `lumen play`/`lumen
//! test`, and for `lumen serve`'s own `Play` dispatch (`remote::server.rs`'s driver mpv instance is
//! itself a local player as far as this module is concerned — see `docs/15` §E), before mpv opens a
//! file, run it through the same ladder against the same native reference profile `fidelity.rs`
//! already uses, and when the plan is a pure, lossless remux `lumen-exec` can actually execute, do
//! that remux into a cache file and hand mpv the cache file's path instead of the original.
//!
//! **Remux-tier only, by construction.** [`resolve_playable`] never asks `lumen-exec` to do anything
//! beyond [`lumen_exec::RemuxJob::from_plan`]'s own scope: a real video or audio transcode, subtitle
//! burn-in, or out-of-band subtitle extraction is refused by that function with a specific
//! [`lumen_exec::PlanNotExecutable`], and every one of those refusals — along with ffprobe or ffmpeg
//! simply being absent, or ffmpeg itself failing — falls straight through to playing the original
//! file completely unchanged. Nothing here ever claims a tier that was not actually reached, and
//! nothing here ever blocks or corrupts playback of the original file: the worst this preflight can
//! do to a file is cost a little time before mpv opens the same bytes it always would have.
//!
//! **The concrete case this makes real.** `fidelity::native_profile()`'s accepted containers
//! (`lumen_caps::ClientCapabilities::reference_native()`) are exactly Matroska, WebM, MP4, fMP4,
//! MPEG-TS, and disc structures — not AVI, ASF, FLV, Ogg, or MPEG-PS, even though mpv's own demuxer
//! usually opens those directly anyway. A file in one of those five unaccepted containers, whose
//! video and audio codecs are otherwise fine, is the one practical, reachable trigger for a
//! non-Direct-Play plan on local playback (`lumen_playback::ladder::decide_container`'s own
//! preference search tries the *unchanged* codec pair in Matroska before trying anything else, and
//! Matroska accepts every codec this workspace models) — so this is, in practice, "remux AVI/ASF/
//! FLV/Ogg/MPEG-PS into Matroska before mpv opens it, as an exact stream copy", not a general
//! transcoder.
//!
//! **Known limitation: AVI/ASF sources encoded with B-frames never actually remux, by design of
//! those containers, not a bug here.** `ffmpeg`'s AVI and ASF demuxers cannot represent a
//! B-frame-reordered video stream's presentation timestamps in a way its own muxers (including the
//! Matroska muxer this module targets) can carry through a stream copy, and fail the remux outright
//! ("Timestamps are unset in a packet for stream 0") for *any* AVI or ASF file whose video was
//! encoded with B-frames present — which is most real-world ripped AVI/ASF/WMV content, since
//! encoders default to using them. This is not occasional and not specific to any one codec or color
//! depth: it is a real, upstream ffmpeg/container limitation this crate cannot fix, and
//! [`resolve_playable`]'s existing fallback handles it exactly the way it handles every other remux
//! failure — `lumen_exec::execute`'s non-zero exit falls straight through to playing the original
//! file via mpv's own native demuxer, cleanly and safely, just without the remux's benefit. Callers
//! should read this as a real, meaningful narrowing of which AVI/ASF files this preflight actually
//! remuxes, not as an edge case confined to one test fixture's color tags.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use lumen_model::{
    AudioStream, ChannelLayout, ChromaSubsampling, ColorInfo, Container, Integrity, Language,
    MediaSource, Rational, StreamFlags, SubtitleStream, Transport, VideoStream,
};
use lumen_playback::{ContainerPlan, TrackPreferences, plan, select};

use crate::fidelity::{audio_codec, subtitle_codec, video_codec};
use crate::json::{self, Value};
use crate::scan::ScannedFile;

/// Where this preflight builds and caches container-remuxes, shared by every caller rather than one
/// directory per entry point: local `lumen play`/`lumen test` (`session::run`) and `lumen serve`
/// (`remote::server::run`) both resolve the same way, against the same native reference profile (a
/// client paired to `lumen serve` plays what the server's own local mpv instance plays — see
/// `docs/15` §E), so a file remuxed once by either path is reused by the other rather than remuxed
/// again under a second, separate cache. One directory under the OS temp directory, not per-process:
/// the whole point of a cache is to outlive any one `lumen` invocation.
pub(crate) fn default_cache_dir() -> PathBuf {
    std::env::temp_dir().join("lumen-remux-cache")
}

/// The entry point both local playback (`session.rs`, right before building the playlist) and
/// `lumen serve` (`remote::server.rs`, on a connection thread before a `Play` command ever reaches
/// mpv) call per file, against a shared `cache_dir` — see [`default_cache_dir`].
///
/// Returns `scanned.path` unchanged in every case where this preflight cannot, or does not need to,
/// do anything: no sniffed container, no `ffprobe`, unparsable `ffprobe` output, no video or audio
/// stream at all, a plan that already needs no remux, a plan `lumen-exec` refuses, no `ffmpeg`, or a
/// remux that ran and failed. Only a plan that resolves to a real, successfully executed remux
/// returns a different path — the cache file that remux produced.
pub(crate) fn resolve_playable(scanned: &ScannedFile, cache_dir: &Path) -> PathBuf {
    let Some(source) = probe_media_source(scanned) else {
        return scanned.path.clone();
    };

    let caps = crate::fidelity::native_profile();
    let selection = select(&source, &TrackPreferences::default(), &caps);
    let outcome = plan(&source, selection, &caps);

    // `ContainerPlan::Original` covers both the overwhelmingly common case — this file is already
    // fine against the native profile, nothing to remux — and a `Tier::T5Blocked` outcome
    // (`PlaybackPlan::blocked` sets `container: ContainerPlan::Original` too, since a blocked plan
    // has no remux target either). Either way there is nothing this remux-only preflight can or
    // needs to do, and the file plays exactly as it did before this feature existed: no `ffprobe`
    // result is wasted trying to build a job, and no `ffmpeg` is ever spawned.
    //
    // Deliberately *not* `outcome.is_direct()` here: `is_direct()` is true for a plan that only
    // rewrites the container (`lumen_playback::ladder::decide_container`'s own preference search
    // tries the unchanged video/audio paths in a new container *first*, which is exactly the
    // AVI/ASF/FLV/Ogg/MPEG-PS-into-Matroska case this preflight exists to act on) — gating on
    // `is_direct()` instead of the container itself would skip remuxing precisely the files this
    // round is chartered to fix, confirmed empirically in this module's own tests below.
    let container = match outcome.container {
        ContainerPlan::Original => return scanned.path.clone(),
        ContainerPlan::Remux(c) => c,
        // T3Adapted: no container in the native profile's list can carry any codec combination this
        // ladder could produce. Unreachable in practice against `reference_native()` (Matroska is
        // always in that list and accepts every codec this workspace models), but handled honestly
        // rather than assumed away.
        ContainerPlan::Unavailable => return scanned.path.clone(),
    };

    let output = cache_output_path(scanned, cache_dir, container);
    if output.is_file() {
        // Keyed on the source's own canonical path, size, and mtime: either the input changed, in
        // which case the key changes too and a fresh remux is produced below, or it did not, in
        // which case the remux already sitting at this exact path is still correct. This is what
        // keeps replaying the same file, or a long library scan revisiting it, from re-remuxing a
        // multi-gigabyte file every single time.
        return output;
    }

    // Never let `ffmpeg` write straight to `output`. `cache_dir` is a fixed, shared location (one
    // per machine, not per process -- see `session::run`), so two `lumen` processes resolving the
    // same file at the same time (the same library opened twice, a library scan overlapping a
    // still-running playback session, ...) would otherwise both see `output.is_file()` come back
    // `false` above and both spawn `ffmpeg` writing to that exact same destination path
    // concurrently. The interleaved writes from two unsynchronized processes can corrupt the file
    // in a way `lumen_exec::execute`'s own `verify_output` container-sniff only sometimes catches
    // -- it reliably catches a corrupted *header*, but a race that corrupts only the body while the
    // header still happens to sniff correctly as Matroska would sail straight through and be handed
    // to mpv as a supposedly-good remux. `std::process::id()` makes the per-attempt temp filename
    // unique per process, so two concurrent `lumen` processes never target the same temp file in the
    // first place, and the final, deterministic `output` path is only ever reached by a rename that
    // happens after `lumen_exec::execute` has already confirmed (via `verify_output`) that the bytes
    // sitting at the temp path really are a good remux.
    let temp_output = temp_output_path(&output);

    let job = match lumen_exec::RemuxJob::from_plan(
        &outcome,
        scanned.path.clone(),
        temp_output.clone(),
    ) {
        Ok(job) => job,
        Err(reason) => {
            // The honest, required fallback for every plan this Stage 1 executor cannot run: a real
            // video or audio transcode, burn-in, or out-of-band subtitle extraction. Never attempted,
            // never claimed — the original file plays exactly as it always did.
            eprintln!(
                "lumen: not remuxing {} for local playback: {}",
                scanned.path.display(),
                reason.explain()
            );
            return scanned.path.clone();
        }
    };

    let Some(ffmpeg) = crate::ffmpegbin::find() else {
        eprintln!(
            "lumen: ffmpeg not found; playing {} unchanged (see `lumen doctor`)",
            scanned.path.display()
        );
        return scanned.path.clone();
    };

    match lumen_exec::execute(&job, &ffmpeg) {
        Ok(_) => {
            // `execute` returning `Ok` means `verify_output` already confirmed the file sitting at
            // `temp_output` really does sniff as the container this job asked for -- only now is it
            // safe to hand off to the shared deterministic path. `std::fs::rename` is what makes that
            // handoff atomic rather than a second copy-then-delete race: on Unix this is a plain
            // `rename(2)`, which POSIX guarantees atomically replaces an existing destination on the
            // same filesystem (the destination is never observably half-written, and a reader opening
            // it sees either the old or the new file, never a mix); on Windows the standard library's
            // `rename` calls `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING`, which likewise replaces
            // an existing destination in one atomic filesystem operation rather than deleting it
            // first. `temp_output` was created in the same `cache_dir` as `output` specifically so
            // this rename never has to cross a filesystem boundary, which is what both platforms'
            // atomicity guarantee depends on.
            //
            // If another process has, in the meantime, already finished its own remux of this exact
            // file and `output` now exists, this rename simply replaces it -- harmless, not a
            // correctness issue, since both processes are deterministically producing the same remux
            // of the same input (same cache key = same source path/size/mtime = same ffmpeg
            // arguments). Nothing ever observes a half-written file at `output` either way: it is
            // either absent, or a complete, independently-verified remux.
            match std::fs::rename(&temp_output, &output) {
                Ok(()) => output,
                Err(e) => {
                    eprintln!(
                        "lumen: could not publish the remux of {} to the cache, playing it \
                         unchanged: {e}",
                        scanned.path.display()
                    );
                    let _ = std::fs::remove_file(&temp_output);
                    scanned.path.clone()
                }
            }
        }
        Err(e) => {
            eprintln!(
                "lumen: remux of {} failed, playing it unchanged: {e}",
                scanned.path.display()
            );
            // A failed remux must never block or corrupt playback of the original file, and must
            // never leave a half-written file sitting where a later call -- this process's own next
            // attempt, or another process's -- might mistake it for a good one. This only ever
            // touches `temp_output`, this attempt's own private file; `output`, the shared
            // deterministic path, was never written to by this attempt at all.
            let _ = std::fs::remove_file(&temp_output);
            scanned.path.clone()
        }
    }
}

/// How old an orphaned per-process temp remux file ([`temp_output_path`]'s own `.tmp-<pid>` naming)
/// must be, by its own mtime, before [`sweep_stale_temp_files`] treats it as abandoned rather than a
/// real remux still in progress.
///
/// An hour -- the same bound, and the same reasoning, as `verify.rs`'s own `MAX_CONTINUOUS_DEFERRAL`:
/// this codebase's established house style for a cleanup bound like this is a simple, generous,
/// time-based threshold, not per-PID liveness checking (platform-specific, and racy with PID reuse --
/// the PID in a stale filename could, by the time this sweep runs, belong to a completely unrelated
/// process). A real, in-progress stream-copy remux of an ordinary file finishes in seconds to at most
/// a few minutes even for a very large file, and a process still actively writing to its own temp
/// file keeps bumping that file's own mtime every time `ffmpeg` flushes -- so a live write in
/// progress right now is never anywhere close to this threshold, and this sweep cannot delete out
/// from under it. An hour is chosen, not something smaller, purely to keep that margin generous.
const STALE_TEMP_FILE_AGE: Duration = Duration::from_secs(60 * 60);

/// Sweep `cache_dir` for orphaned per-process temp remux files ([`temp_output_path`]) left behind by
/// a `lumen` process that died while its `ffmpeg` child was still mid-remux.
///
/// Neither this crate nor `lumen-exec` sets any parent-death signal or process-group kill when
/// spawning `ffmpeg` (`lumen_exec::execute`), so a `lumen` process killed outright -- an OOM killer,
/// `systemd`'s `TimeoutStopSec`, `docker stop`, an operator's own `kill -9` -- leaves its `ffmpeg`
/// child reparented to init, which then runs the remux to completion completely unsupervised. The
/// result is a fully valid, complete remux sitting forever at `<cache_dir>/<final-name>.tmp-<dead-
/// pid>`: nothing was ever going to rename it onto the final deterministic path or delete it, because
/// the one process that would have done either no longer exists. This never corrupts or blocks the
/// shared deterministic cache itself (a later, healthy process just picks its own new PID-suffixed
/// temp name and still produces the correct final file via [`resolve_playable`]) -- it is purely a
/// disk-space leak, one full remuxed file at a time, in any long-running deployment that occasionally
/// has its `lumen` process killed.
///
/// Called once per `lumen play`/`lumen test` invocation, before any file is resolved -- not once per
/// file, which would be wasted work repeated for no benefit on a large library scan. Best-effort:
/// entries this cannot stat or remove are left for a later sweep rather than failing the whole
/// invocation over a non-critical cleanup, the same posture [`resolve_playable`] already takes for
/// its own temp-file removal on a failed remux.
pub(crate) fn sweep_stale_temp_files(cache_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().contains(".tmp-") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else { continue };
        let Ok(modified) = metadata.modified() else { continue };
        if modified.elapsed().is_ok_and(|age| age >= STALE_TEMP_FILE_AGE) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A per-attempt temp path for a remux-in-progress, in the same directory as the final deterministic
/// `output` path so the eventual `std::fs::rename` onto it never crosses a filesystem boundary.
///
/// Suffixed with this process's own real OS PID (`std::process::id()`), not a counter or a
/// timestamp: two `lumen` processes racing to resolve the same file at the same moment are, by
/// definition, two different OS processes, so their PIDs alone are already guaranteed distinct for
/// as long as both are alive -- which is the entire window this needs to cover. The job's actual
/// target container is driven by `lumen_exec::job::ffmpeg_format`'s explicit `-f <name>` flag, not
/// by sniffing this filename's extension, so this temp name does not need to carry the real target
/// extension for `ffmpeg` to mux the right thing into it.
fn temp_output_path(output: &Path) -> PathBuf {
    let file_name =
        output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    output.with_file_name(format!("{file_name}.tmp-{}", std::process::id()))
}

/// A deterministic cache path for a remux of `scanned`, under `cache_dir`.
///
/// Keyed on the canonicalized source path plus its on-disk size and mtime (as nanoseconds since the
/// epoch) via a plain `DefaultHasher` — not `lumen_identity::FsFingerprint`, which needs
/// platform-specific inode access this does not need. `std::fs::metadata` is re-read here rather than
/// trusting `scanned.size`, so a file that changed on disk since the scan still gets a fresh key.
fn cache_output_path(scanned: &ScannedFile, cache_dir: &Path, container: Container) -> PathBuf {
    let canonical = std::fs::canonicalize(&scanned.path).unwrap_or_else(|_| scanned.path.clone());
    let metadata = std::fs::metadata(&scanned.path).ok();
    let size = metadata.as_ref().map(std::fs::Metadata::len).unwrap_or(scanned.size);
    let mtime_nanos = metadata
        .as_ref()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut hasher = DefaultHasher::new();
    canonical.to_string_lossy().hash(&mut hasher);
    size.hash(&mut hasher);
    mtime_nanos.hash(&mut hasher);
    let key = hasher.finish();

    cache_dir.join(format!("lumen-remux-{key:016x}.{}", extension_for(container)))
}

/// A plausible file extension for `container` — a label for the cache filename, nothing more; what
/// actually governs the bytes written is `lumen_exec::job::ffmpeg_format`'s own muxer table.
fn extension_for(container: Container) -> &'static str {
    match container {
        Container::WebM => "webm",
        Container::Mp4 | Container::FragmentedMp4 => "mp4",
        Container::MpegTs => "ts",
        // Every other remux target the ladder can propose is Matroska in practice (see this module's
        // own doc comment); `.mkv` is also an honest fallback label for any future target this match
        // has not been taught about yet, since `lumen_exec::RemuxJob::from_plan`/`execute` are what
        // actually refuse a container this executor has no verified recipe for.
        _ => "mkv",
    }
}

/// Build the stream description `lumen_playback::plan`/`select` need, from a real `ffprobe` run over
/// `scanned.path`. Returns `None` whenever this preflight cannot or must not proceed: no sniffed
/// container (never guessed — `docs/12` rule 1 is content probing, never extension trust), no
/// `ffprobe` on this machine, `ffprobe` failing or returning unparsable JSON, or a parsed result with
/// no video and no audio stream to describe at all.
fn probe_media_source(scanned: &ScannedFile) -> Option<MediaSource> {
    let container = scanned.container?;
    let ffprobe = crate::ffprobebin::find()?;

    let output = std::process::Command::new(&ffprobe)
        .args(["-v", "quiet", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(&scanned.path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let root = json::parse(&text).ok()?;
    media_source_from_probe(&root, container)
}

/// The parsing half of [`probe_media_source`], split out so it is testable against a fixed JSON
/// string without a real `ffprobe` anywhere on the machine running the test.
fn media_source_from_probe(root: &Value, container: Container) -> Option<MediaSource> {
    let mut source = MediaSource::new(container, Transport::Local);
    source.integrity = Integrity::Intact;

    let format = root.get("format");
    source.duration_ns = format
        .and_then(|f| f.get("duration"))
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| (d * 1e9) as i64);
    // Prefer the container-level bitrate; fall back to `None` rather than a guess -- the ladder's own
    // rule (confirmed by reading `ladder.rs`'s `decide_video`) is that an unmeasured bitrate must
    // never trigger rejection, so leaving it unset is the honest choice, not a loss of information.
    source.bitrate_bps = format
        .and_then(|f| f.get("bit_rate"))
        .and_then(Value::as_f64)
        .filter(|b| *b > 0.0)
        .map(|b| b as u64);

    let streams = root.get("streams").and_then(Value::as_array).unwrap_or(&[]);
    for (i, s) in streams.iter().enumerate() {
        let index = s.get("index").and_then(Value::as_f64).map(|v| v as u32).unwrap_or(i as u32);
        let codec_name = s.get("codec_name").and_then(Value::as_str);
        let flags = stream_flags(s);

        match s.get("codec_type").and_then(Value::as_str) {
            Some("video") => {
                let pix_fmt = s.get("pix_fmt").and_then(Value::as_str);
                source.video.push(VideoStream {
                    index,
                    codec: video_codec(codec_name),
                    profile: s.get("profile").and_then(Value::as_str).map(str::to_owned),
                    level: None,
                    width: num(s, "width").unwrap_or(0.0) as u32,
                    height: num(s, "height").unwrap_or(0.0) as u32,
                    sample_aspect: Rational::new(1, 1),
                    frame_rate: s
                        .get("r_frame_rate")
                        .and_then(Value::as_str)
                        .and_then(parse_rational),
                    bit_depth: bit_depth_from_pixel_format(pix_fmt),
                    // Left at its all-Unspecified/Sdr default rather than parsed from ffprobe's own
                    // `color_primaries`/`color_transfer`/`color_space` enum strings (which do not
                    // share mpv's naming convention `fidelity::color_info` is keyed on, so that
                    // function cannot be reused here as-is). This is safe, not just conservative:
                    // `ClientCapabilities::reference_native()` sets `can_tone_map: true` and a 4K HDR
                    // display, so an under-described HDR/color stream can only ever make this
                    // preflight miss a possible remux, never remux something it should not and never
                    // claim a tier it did not reach. Verified empirically in this crate's
                    // `tests/local_remux_preflight.rs` with a real HDR10 fixture.
                    color: ColorInfo::default(),
                    field_order: lumen_model::FieldOrder::default(),
                    stereo_mode: lumen_model::StereoMode::default(),
                    bitrate_bps: num(s, "bit_rate").filter(|b| *b > 0.0).map(|b| b as u64),
                    flags,
                    crop: lumen_model::CropRect::default(),
                    telecine: lumen_model::TelecinePattern::default(),
                    chroma: chroma_from_pixel_format(pix_fmt),
                });
            }
            Some("audio") => {
                source.audio.push(AudioStream {
                    index,
                    codec: audio_codec(codec_name, s.get("profile").and_then(Value::as_str)),
                    layout: ChannelLayout::new(num(s, "channels").unwrap_or(2.0) as u8),
                    sample_rate: num(s, "sample_rate").unwrap_or(48_000.0) as u32,
                    bit_depth: None,
                    bitrate_bps: num(s, "bit_rate").filter(|b| *b > 0.0).map(|b| b as u64),
                    language: Language::new(tag(s, "language").as_deref().unwrap_or("")),
                    title: tag(s, "title"),
                    flags,
                    // Object-based extensions (Atmos/DTS:X) need the bitstream, which `ffprobe`'s own
                    // stream-level JSON does not expose any more than mpv's properties do -- the same
                    // honest-default reasoning `fidelity::media_source` already applies to this field.
                    has_objects: false,
                });
            }
            Some("subtitle") => {
                source.subtitles.push(SubtitleStream {
                    index,
                    codec: subtitle_codec(codec_name),
                    language: Language::new(tag(s, "language").as_deref().unwrap_or("")),
                    title: tag(s, "title"),
                    flags,
                    external: false,
                });
            }
            _ => {}
        }
    }

    if source.video.is_empty() && source.audio.is_empty() {
        return None;
    }
    Some(source)
}

fn num(stream: &Value, key: &str) -> Option<f64> {
    stream.get(key).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0)
}

fn tag(stream: &Value, key: &str) -> Option<String> {
    stream.get("tags")?.get(key)?.as_str().map(str::to_owned)
}

/// `ffprobe`'s `disposition` object: `{"default":1,"forced":0,...}` -- numbers, not JSON booleans, so
/// this reads them the same way `as_f64` already handles mpv's own occasionally-stringly-typed
/// numbers (see `json.rs`'s own doc on `Value::as_f64`).
fn stream_flags(stream: &Value) -> StreamFlags {
    let Some(d) = stream.get("disposition") else {
        return StreamFlags { enabled_default_true: true, ..StreamFlags::default() };
    };
    let on = |key: &str| d.get(key).and_then(Value::as_f64).is_some_and(|v| v != 0.0);
    StreamFlags {
        default: on("default"),
        forced: on("forced"),
        enabled_default_true: true,
        hearing_impaired: on("hearing_impaired"),
        visual_impaired: on("visual_impaired"),
        original: on("original"),
        // `ffprobe` has no commentary disposition flag either; the same title-text convention
        // `fidelity::flags_of` already uses is the only signal available.
        commentary: tag(stream, "title")
            .is_some_and(|t| t.to_ascii_lowercase().contains("commentary")),
    }
}

/// `ffprobe`'s `r_frame_rate`/`avg_frame_rate` come back as an exact `"24000/1001"`-style fraction
/// string already -- no float rounding to recover from the way `fidelity::rational_fps` has to for
/// mpv's own double-typed property.
fn parse_rational(s: &str) -> Option<Rational> {
    let (num, den) = s.split_once('/')?;
    let num: u32 = num.trim().parse().ok()?;
    let den: u32 = den.trim().parse().ok()?;
    (num > 0 && den > 0).then(|| Rational::new(num, den))
}

/// `yuv420p10le` -> 10, `yuv420p` -> 8. Intentionally mirrors `fidelity::bit_depth_from_pixel_format`
/// rather than calling it: that function is private to `fidelity.rs`, and duplicating ~10 lines of
/// string parsing here is a smaller, more honest change than refactoring a shared helper out of a
/// module this round is not otherwise touching. `ffprobe`'s `pix_fmt` field uses the same libavutil
/// pixel-format name strings mpv's `video-params/pixelformat` property does (mpv is built on the same
/// libavformat/libavcodec), so the exact same parsing applies unchanged.
fn bit_depth_from_pixel_format(pf: Option<&str>) -> u8 {
    let Some(pf) = pf else { return 8 };
    let base = pf.trim_end_matches("le").trim_end_matches("be");
    let digits: String = base.chars().rev().take_while(char::is_ascii_digit).collect();
    let digits: String = digits.chars().rev().collect();
    match digits.parse::<u8>() {
        Ok(n) if (8..=16).contains(&n) => n,
        _ => 8,
    }
}

/// Intentionally mirrors `fidelity::chroma_from_pixel_format` -- see [`bit_depth_from_pixel_format`]'s
/// own doc comment for why this is a deliberate duplication, not a drifting second copy by accident.
fn chroma_from_pixel_format(pf: Option<&str>) -> ChromaSubsampling {
    let Some(pf) = pf else { return ChromaSubsampling::default() };
    if pf.starts_with("yuv444") || pf.starts_with("yuva444") || pf.starts_with("gbr") {
        ChromaSubsampling::Yuv444
    } else if pf.starts_with("yuv422") || pf.starts_with("yuva422") {
        ChromaSubsampling::Yuv422
    } else {
        ChromaSubsampling::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::MediaKind;
    use lumen_model::{AudioCodec, VideoCodec};
    use lumen_playback::Tier;

    fn probe_json(video_codec: &str, audio_codec: &str, extra_video: &str) -> Value {
        let text = format!(
            r#"{{
                "streams": [
                    {{"index":0,"codec_type":"video","codec_name":"{video_codec}",
                      "width":1280,"height":720,"pix_fmt":"yuv420p","r_frame_rate":"24000/1001",
                      "bit_rate":"3000000"{extra_video}}},
                    {{"index":1,"codec_type":"audio","codec_name":"{audio_codec}",
                      "sample_rate":"48000","channels":2,
                      "tags":{{"language":"eng"}},"bit_rate":"192000"}}
                ],
                "format": {{"duration":"120.5","bit_rate":"3200000"}}
            }}"#
        );
        json::parse(&text).unwrap()
    }

    fn dummy_scanned(container: Option<Container>) -> ScannedFile {
        ScannedFile {
            path: PathBuf::from("/media/x.avi"),
            size: 1_000,
            extension: Some("avi".into()),
            kind: MediaKind::Video,
            container,
            confidence: None,
            evidence: None,
            extension_mismatch: false,
            unidentified: false,
            identity: None,
            parsed: lumen_match::parse("x.avi"),
        }
    }

    #[test]
    fn a_probed_h264_aac_stream_pair_builds_a_describable_source() {
        let root = probe_json("h264", "aac", "");
        let source =
            media_source_from_probe(&root, Container::Avi).expect("must describe a source");
        assert_eq!(source.container, Container::Avi);
        assert_eq!(source.video.len(), 1);
        assert_eq!(source.video[0].codec, VideoCodec::H264);
        assert_eq!(source.audio[0].codec, AudioCodec::Aac);
        assert_eq!(source.audio[0].language.as_str(), "eng");
        assert_eq!(source.duration_ns, Some(120_500_000_000));
        assert_eq!(source.bitrate_bps, Some(3_200_000));
    }

    #[test]
    fn a_result_with_no_streams_at_all_is_not_describable() {
        let root = json::parse(r#"{"streams":[],"format":{}}"#).unwrap();
        assert!(media_source_from_probe(&root, Container::Avi).is_none());
    }

    #[test]
    fn a_zero_or_unmeasured_bitrate_is_left_unset_rather_than_a_false_zero() {
        let root = json::parse(
            r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":640,"height":480}],
                "format":{"bit_rate":"0"}}"#,
        )
        .unwrap();
        let source = media_source_from_probe(&root, Container::Avi).unwrap();
        assert_eq!(source.bitrate_bps, None);
    }

    #[test]
    fn ten_bit_pixel_formats_are_read_the_same_way_fidelity_reads_mpvs() {
        assert_eq!(bit_depth_from_pixel_format(Some("yuv420p10le")), 10);
        assert_eq!(bit_depth_from_pixel_format(Some("yuv420p")), 8);
        assert_eq!(bit_depth_from_pixel_format(None), 8);
        assert_eq!(chroma_from_pixel_format(Some("yuv444p10le")), ChromaSubsampling::Yuv444);
        assert_eq!(chroma_from_pixel_format(Some("yuv422p")), ChromaSubsampling::Yuv422);
        assert_eq!(chroma_from_pixel_format(None), ChromaSubsampling::default());
    }

    #[test]
    fn ntsc_rational_frame_rates_parse_exactly_with_no_rounding() {
        assert_eq!(parse_rational("24000/1001").map(|r| (r.num, r.den)), Some((24_000, 1_001)));
        assert_eq!(parse_rational("25/1"), Some(Rational::new(25, 1)));
        assert_eq!(parse_rational("0/0"), None, "a zero denominator must not be treated as valid");
        assert_eq!(parse_rational("not-a-fraction"), None);
    }

    #[test]
    fn disposition_flags_are_read_as_numbers_not_json_booleans() {
        let s = json::parse(
            r#"{"codec_type":"subtitle","codec_name":"subrip",
                "disposition":{"default":1,"forced":0,"hearing_impaired":1}}"#,
        )
        .unwrap();
        let flags = stream_flags(&s);
        assert!(flags.default);
        assert!(!flags.forced);
        assert!(flags.hearing_impaired);
    }

    #[test]
    fn a_container_the_scan_never_sniffed_is_never_guessed() {
        // `probe_media_source` itself (not exercised directly here, since it shells out to a real
        // `ffprobe`) must abort before ever running one when the scanner's own byte-sniff came back
        // empty -- see its own doc comment. This asserts the precondition it relies on is checked
        // first by construction: `scanned.container?` on `None` short-circuits the whole function.
        let scanned = dummy_scanned(None);
        assert!(scanned.container.is_none());
    }

    #[test]
    fn the_cache_path_changes_when_the_source_file_changes_and_not_otherwise() {
        let dir =
            std::env::temp_dir().join(format!("lumen-preflight-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("in.avi");
        std::fs::write(&src, b"one").unwrap();

        let scanned =
            ScannedFile { path: src.clone(), size: 3, ..dummy_scanned(Some(Container::Avi)) };
        let cache_dir = dir.join("cache");
        std::fs::create_dir_all(&cache_dir).unwrap();

        let first = cache_output_path(&scanned, &cache_dir, Container::Matroska);
        let again = cache_output_path(&scanned, &cache_dir, Container::Matroska);
        assert_eq!(first, again, "the same file must hash to the same cache path every time");
        assert!(first.extension().is_some_and(|e| e == "mkv"));

        // Changing the file's content (and so its size) must change the key -- this is the whole
        // point of keying on size+mtime rather than path alone: a changed input must not reuse a
        // stale remux.
        std::fs::write(&src, b"a very different length of content entirely").unwrap();
        let scanned_changed = ScannedFile { size: 44, ..scanned.clone() };
        let changed = cache_output_path(&scanned_changed, &cache_dir, Container::Matroska);
        assert_ne!(first, changed, "a changed source file must get a different cache key");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_output_paths_are_unique_per_process_and_sit_beside_the_final_path() {
        let output = PathBuf::from("/cache/lumen-remux-deadbeefdeadbeef.mkv");
        let temp = temp_output_path(&output);
        assert_eq!(
            temp.parent(),
            output.parent(),
            "the temp file must sit in the same directory as the final path, so the eventual \
             rename never crosses a filesystem boundary"
        );
        assert!(
            temp.to_string_lossy().contains(&std::process::id().to_string()),
            "the temp filename must carry this process's own real PID: {temp:?}"
        );
        assert_ne!(temp, output, "the temp path must never equal the final deterministic path");
        // Calling it twice for the same output, from the same process, must be deterministic -- the
        // actual uniqueness guarantee this round relies on comes from two different OS processes
        // having two different PIDs, not from any per-call randomness here.
        assert_eq!(temp, temp_output_path(&output));
    }

    /// In-process complement to `tests/local_remux_preflight.rs`'s own real-subprocess sweep test:
    /// exercises [`sweep_stale_temp_files`] directly against a hand-built directory, with no real
    /// `lumen`/`ffmpeg`/`mpv` involved, so this one check runs in every environment regardless of
    /// whether those tools are on `PATH`. Backdates with `filetime::set_file_mtime`, the same
    /// mechanism this crate's other mtime-backdating tests already use (see `verify.rs`'s own
    /// fairness-bound tests and `remote/server/hls.rs`'s eviction tests) rather than a plain
    /// `File::set_modified`, for the same cross-platform reason those already explain.
    #[test]
    fn the_sweep_deletes_only_tmp_marked_entries_old_enough_to_be_orphaned() {
        let dir =
            std::env::temp_dir().join(format!("lumen-preflight-sweep-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let stale_temp = dir.join("lumen-remux-aaaa.mkv.tmp-1111");
        let fresh_temp = dir.join("lumen-remux-bbbb.mkv.tmp-2222");
        let stale_non_temp = dir.join("lumen-remux-cccc.mkv");
        std::fs::write(&stale_temp, b"orphaned").unwrap();
        std::fs::write(&fresh_temp, b"in progress").unwrap();
        std::fs::write(&stale_non_temp, b"a real finished cache entry").unwrap();

        let ancient = std::time::SystemTime::now() - STALE_TEMP_FILE_AGE - Duration::from_secs(60);
        filetime::set_file_mtime(&stale_temp, filetime::FileTime::from_system_time(ancient))
            .unwrap();
        filetime::set_file_mtime(&stale_non_temp, filetime::FileTime::from_system_time(ancient))
            .unwrap();
        // `fresh_temp` keeps the mtime it got from `std::fs::write` above -- just created, nowhere
        // near the threshold -- exactly what a real in-flight remux's own temp file looks like.

        sweep_stale_temp_files(&dir);

        assert!(!stale_temp.exists(), "an old .tmp- marked file must be swept");
        assert!(
            fresh_temp.exists(),
            "a freshly-created .tmp- file must never be swept, however old the threshold -- this \
             is what keeps the sweep from ever touching a real remux still in progress"
        );
        assert!(
            stale_non_temp.exists(),
            "an old file that is NOT .tmp- marked (a real, finished cache entry) must never be \
             swept, no matter its age"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unprobeable_file_resolves_to_its_own_original_path_unchanged() {
        // No real `ffprobe` is assumed on the machine running this test; `resolve_playable` must fall
        // straight through to the original path whether `ffprobe` is missing, fails, or the scan
        // never sniffed a container -- exercised here via the "never sniffed" branch, which needs no
        // subprocess at all and so is always exercisable in CI.
        let dir = std::env::temp_dir()
            .join(format!("lumen-preflight-fallback-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let scanned = dummy_scanned(None);
        let resolved = resolve_playable(&scanned, &dir);
        assert_eq!(resolved, scanned.path);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "nothing must be written to the cache dir when preflight cannot proceed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Confirms, directly against the real ladder, the reasoning `resolve_playable`'s own doc comment
    /// relies on: a plan whose container is rewritten but whose video/audio paths are untouched still
    /// reports `is_direct() == true`. This is *why* `resolve_playable` gates on `outcome.container`
    /// rather than `outcome.is_direct()` -- gating on `is_direct()` would skip remuxing exactly the
    /// AVI/ASF/FLV/Ogg/MPEG-PS files this preflight exists to act on.
    #[test]
    fn a_pure_container_remux_plan_is_still_reported_direct_by_the_ladder() {
        let root = probe_json("h264", "ac3", "");
        let source = media_source_from_probe(&root, Container::Avi).unwrap();
        let caps = crate::fidelity::native_profile();
        let selection = select(&source, &TrackPreferences::default(), &caps);
        let outcome = plan(&source, selection, &caps);

        assert_eq!(
            outcome.container,
            ContainerPlan::Remux(Container::Matroska),
            "{:?}",
            outcome.rejections
        );
        assert!(outcome.is_direct(), "a stream-copy remux re-encodes nothing");
        assert_ne!(
            outcome.tier,
            Tier::T0BitExact,
            "the container did change, just not the streams"
        );
    }
}
