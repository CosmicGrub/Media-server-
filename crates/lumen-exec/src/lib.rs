//! Executes a [`lumen_playback::PlaybackPlan`]'s remux by shelling out to an LGPL-only `ffmpeg`
//! build (`native/ffmpeg.config`, ADR-0002) -- the piece `docs/13` §2's remux decision procedure
//! never actually runs anywhere in this workspace until now: everything up to this crate only ever
//! *decides* what a remux should look like.
//!
//! **Stage 1, honestly scoped to remuxing, not transcoding.** [`RemuxJob::from_plan`] accepts a plan
//! only when nothing in it is lossy re-encoding -- see its own doc comment for the exact boundary.
//! A real transcode engine (actual video/audio re-encoding, rate control, hardware encoder selection)
//! is a substantially larger, more speculative piece of work than this crate takes on.
//!
//! **Hand-rolled process management, no dependency.** `std::process::Command` runs `ffmpeg` to
//! completion and captures its exit status and stderr; there is no progress streaming, cancellation,
//! or job queue here -- a real production remux service needs all three, and none of them belong in
//! the crate that only knows how to build one correct `ffmpeg` invocation and run it once.
//!
//! **Now wired into local `lumen play`/`lumen test` and `lumen serve`'s `Play` dispatch -- the
//! `/stream/` route and HLS/DASH delivery below are still as unwired as this paragraph used to say
//! the whole crate was.** `lumen-play`'s `preflight::resolve_playable`
//! (`crates/lumen-play/src/preflight.rs`) is this crate's first real caller: before mpv opens a file
//! -- for local playback, or for a `Play` command a paired `lumen serve` client sent, which drives
//! that same server's own local mpv instance -- it runs the file through the same decision ladder
//! `fidelity.rs` already uses to *predict* a tier, against the same hardcoded native reference
//! profile, and when the resulting plan is container-remux-shaped -- exactly the plans
//! [`RemuxJob::from_plan`] accepts -- calls [`RemuxJob::from_plan`] and [`execute`] for real, handing
//! mpv the remuxed cache file instead of the original. Everything that function refuses (a real
//! video/audio transcode, burn-in, out-of-band subtitle extraction) falls straight through to playing
//! the original file unchanged, exactly as every file played before this wiring existed. See
//! `docs/15` §E for both callers.
//!
//! That is the whole extent of it. The `/stream/` route and HLS/DASH delivery still do not call this
//! crate at all: `/stream/` serves raw Direct Play bytes with no plan awareness, and HLS/DASH
//! delivery goes through `lumen-segment`'s own independent `-c copy`-only segmenter -- both remain a
//! separate, later step, not done by this change. And no real transcode engine exists anywhere in
//! this workspace for either path to call even if it wanted to: this crate only ever executes a plan
//! that is still, in substance, a remux. Whenever the playback ladder decides on anything beyond that
//! -- for *any* caller, local or remote -- there is still no code path in the shipped binary that
//! acts on it. Do not assume more of `lumen-play` exercises this crate than `preflight.rs`'s own
//! module doc describes.

mod job;
mod run;

pub use job::{AudioAdaptation, PlanNotExecutable, RemuxJob, build_command};
pub use run::{ExecError, ExecOutcome, execute};
