//! Background library integrity verification -- `docs/15-next-generation-engines.md` §B, wired to
//! this crate's own persisted index and a real, whole-file read.
//!
//! `lumen_index::Index::verify` decides which files are due, in what priority order, and enforces
//! the byte budget; this module supplies the one thing it deliberately does not do itself: actually
//! reading a file's bytes. It reuses `lumen_identity::digest_reader` -- the same streaming,
//! short-read-tolerant loop `ContentSketch`'s own `sketch_reader` already uses -- so a whole-file
//! hash never needs the file in memory at once.
//!
//! **Rate limiting.** `lumen verify` is a standalone invocation, not something wired into `serve`'s
//! own loop -- the byte budget below is still the primary rate limit: one run reads at most
//! `budget_bytes` before stopping, so a library too large to verify in one sitting is covered by
//! repeated invocations (a daily scheduled task, the same way `Install-LumenServeTask.ps1` already
//! keeps `serve` running) rather than one pass that never ends. On top of that, [`run`] now also
//! defers the whole pass -- not just a byte budget, a full no-op this invocation -- when a `lumen
//! serve --index <db>` running against the same index reports (via [`playing_marker_is_fresh`])
//! that something is actively playing right now: a byte-level pass across a multi-terabyte library
//! competing with active playback for the same spinning disk was a real, concrete failure mode this
//! crate's own design doc once called out as the honest gap left open; it no longer is one.
//!
//! **Fairness.** Deferring has to stop eventually even if playback never does: a client that
//! auto-advances between files, a looped/kiosk deployment, or `--loop-file`/`--loop-playlist`
//! passed through `serve`'s own mpv passthrough can all keep the playing marker fresh indefinitely
//! in perfectly ordinary use, not just a contrived one. [`MAX_CONTINUOUS_DEFERRAL`] bounds how long
//! one continuous streak of deferrals -- tracked across however many separate invocations it spans,
//! since each is a fresh process -- is allowed to go on before [`run`] forces a real pass through
//! regardless. This is the fairness property `docs/15` §B's own test strategy names explicitly:
//! idle-scheduling must never starve indefinitely just because playback runs continuously.

use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lumen_identity::{FileDigest, digest_reader};
use lumen_index::{Index, VerifyReport, load, save};

/// A library goes a month between required re-checks by default -- long enough that this never
/// meaningfully competes with day-to-day use, short enough that bit rot on an actively-used library
/// does not sit undetected for years. Larger files come due sooner than this on their own --
/// `lumen_index`'s own risk-adjusted interval, not something this module has to know about.
pub const DEFAULT_REVERIFY_DAYS: u64 = 30;

/// How much file content one `lumen verify` invocation reads before stopping, by default -- a few
/// minutes of spinning-disk I/O, not an all-night job. A caller wanting an entire large library
/// verified does so via repeated invocations, each one picking up where the last left off,
/// tier-and-oldest-first, never favouring the same subset of files forever.
pub const DEFAULT_BUDGET_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Same race, same fix as `reindex::lock_index`: `persist::save`'s atomic rename only guards against
/// a crash mid-write, not a second `lumen verify` (or `lumen reindex`) process loading the same
/// on-disk snapshot while this one is still between its own `load` and `save`. An exclusive lock on
/// a sidecar `.lock` file, held for the whole load-verify-save cycle, serializes the two instead of
/// letting the second silently clobber whatever the first just persisted.
fn lock_index(db: &Path) -> Result<std::fs::File, String> {
    let mut lock_path = db.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = std::path::PathBuf::from(lock_path);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("locking {}: {e}", lock_path.display()))?;
    fs4::FileExt::lock(&file).map_err(|e| format!("locking {}: {e}", lock_path.display()))?;
    Ok(file)
}

/// Run one verification pass against `db`: load the persisted index, re-check whatever
/// [`lumen_index::Index::verify`] says is due within `budget_bytes`, and save the result back --
/// including any mismatch found, so it stays flagged for the next invocation until resolved.
///
/// `None` rather than an empty [`VerifyReport`] when `lumen serve --index <db>` -- the only thing
/// that can ever create the marker [`playing_marker_is_fresh`] checks -- reports something playing
/// right now and this deferral streak has not yet run long enough to trip [`deferred_too_long`]:
/// a byte-level pass across a library competing with active playback for the same disk being a
/// real, concrete failure mode. `VerifyReport`'s own fields are all zero either way a normal pass
/// finds nothing due, so a distinct `None` is what lets a caller say "deferred, try again later"
/// rather than misreport a deferred pass as "checked, and nothing was due" -- the index is not even
/// loaded or locked in this case, so a long-running verify pass already past this check is never
/// interrupted partway through by playback starting after it began; only the *next* invocation
/// defers (or, once the streak has gone on long enough, forces through instead).
pub fn run(
    db: &Path,
    reverify_days: u64,
    budget_bytes: u64,
) -> Result<Option<(Index, VerifyReport)>, String> {
    let since_marker = deferred_since_marker_path(db);
    if playing_marker_is_fresh(&playing_marker_path(db)) {
        if deferred_too_long(&since_marker) {
            // The fairness bound has been hit: fall through to a real pass below regardless of
            // the still-fresh playing marker. `since_marker` is cleared once that pass actually
            // completes, so a fresh streak (if playback is still going) gets its own full
            // `MAX_CONTINUOUS_DEFERRAL` window rather than tripping this again immediately.
        } else {
            // Still within bounds: mark where this streak began if it has not been already (a
            // true no-op otherwise -- its mtime must keep reflecting the streak's real start, not
            // reset on every deferred call), then defer exactly as before.
            if std::fs::metadata(&since_marker).is_err() {
                let _ = std::fs::write(&since_marker, b"");
            }
            return Ok(None);
        }
    }

    let _lock = lock_index(db)?;

    let mut index = load(db).map_err(|e| format!("reading {}: {e}", db.display()))?;
    let now = unix_now();
    let reverify_after_secs = reverify_days.saturating_mul(24 * 60 * 60);

    let report = index.verify(now, reverify_after_secs, budget_bytes, |path| {
        digest_of(path).map_err(|e| e.to_string())
    });

    save(db, &index).map_err(|e| format!("writing {}: {e}", db.display()))?;
    // A real pass just ran, whatever the reason -- any deferral streak in progress is over.
    // Best-effort, like every other sidecar touch in this module: a failed removal here only
    // risks this safety valve firing one streak later than it ideally would, never losing data.
    let _ = std::fs::remove_file(&since_marker);
    Ok(Some((index, report)))
}

/// Mirrors `remote::server`'s own `playing_marker_path` exactly -- same `.playing` sidecar
/// convention next to the index as `lock_index`'s own `.lock` file, so the two processes agree on
/// the marker's location without either needing a flag naming it directly. Duplicated rather than
/// shared across the `server`/`verify` module boundary, the same way `lock_index` itself is already
/// duplicated between this file and `reindex.rs` (that duplication predates this change) --
/// `remote::server`'s copy lives in a module this one has no reason to otherwise depend on.
fn playing_marker_path(db: &Path) -> std::path::PathBuf {
    let mut p = db.as_os_str().to_os_string();
    p.push(".playing");
    std::path::PathBuf::from(p)
}

/// How long after its last touch the playing-marker is still trusted -- generously above
/// `remote::server`'s own ~400ms poll interval so ordinary scheduling jitter (or a slightly slow
/// disk flush of the touch itself) can never read as "playback just stopped" when it has not.
const PLAYING_MARKER_FRESH_FOR: Duration = Duration::from_secs(5);

/// Whether `marker` exists and was modified recently enough to still mean "something is playing
/// right now", not merely "something was playing at some point in this `lumen serve` process's
/// life". Never removed by the writer on its own (see that side's own doc comment) -- recency, not
/// mere existence, is what answers the question, so a marker from a session that ended hours ago
/// correctly reads as stale here without anything needing to have deleted it first.
fn playing_marker_is_fresh(marker: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(marker) else { return false };
    let Ok(modified) = meta.modified() else { return false };
    modified.elapsed().is_ok_and(|age| age < PLAYING_MARKER_FRESH_FOR)
}

/// Sidecar marking when the *current, unbroken* streak of deferred passes began -- not when any
/// one pass was deferred, but when this run of them started. [`run`] creates it the first time it
/// defers with no streak already in progress, leaves it untouched for every further deferral in
/// the same streak (its mtime has to keep measuring the streak's true start, not reset on every
/// call), and removes it the moment any real pass actually executes -- whether because the playing
/// marker went stale on its own, or because the streak hit [`MAX_CONTINUOUS_DEFERRAL`] and was
/// forced through regardless. A file, not an in-process counter, because the streak this measures
/// routinely spans many separate `lumen verify` invocations (a daily scheduled task, each one a
/// fresh process with nothing of an earlier call's state in memory).
fn deferred_since_marker_path(db: &Path) -> std::path::PathBuf {
    let mut p = db.as_os_str().to_os_string();
    p.push(".deferred-since");
    std::path::PathBuf::from(p)
}

/// How long one continuous streak of deferred passes is allowed to go on before [`run`] forces a
/// real pass through regardless of the playing marker -- `docs/15` §B's own fairness requirement:
/// idle-scheduling must never starve indefinitely just because playback runs continuously. An hour
/// is short enough that bit rot is never left undetected for anywhere near [`DEFAULT_REVERIFY_DAYS`]'s
/// own much longer span, and long enough that an ordinary movie or binge-watch session is never
/// interrupted by a byte-level pass competing for the same disk.
const MAX_CONTINUOUS_DEFERRAL: Duration = Duration::from_secs(60 * 60);

/// Whether the deferral streak `since_marker` tracks has gone on at least [`MAX_CONTINUOUS_DEFERRAL`].
/// `false` when no streak is in progress at all (the marker does not exist) -- there is nothing to
/// have gone on too long yet; the first deferral of a fresh streak always still defers. Any failure
/// actually reading its age (an unreadable clock, say) fails toward forcing a real pass rather than
/// risking a silent indefinite defer, the same posture every other fallback in this crate takes.
fn deferred_too_long(since_marker: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(since_marker) else { return false };
    let Ok(modified) = meta.modified() else { return true };
    modified.elapsed().map_or(true, |age| age >= MAX_CONTINUOUS_DEFERRAL)
}

fn digest_of(path: &Path) -> io::Result<FileDigest> {
    let mut f = std::fs::File::open(path)?;
    digest_reader(&mut f)
}

fn unix_now() -> u64 {
    // A clock that somehow reads before the epoch has bigger problems than this pass; treating
    // that as "now is 0" rather than panicking is consistent with `lumen-play`'s own posture
    // elsewhere of degrading rather than crashing on an unreadable-but-non-fatal condition.
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A short, human-readable summary for the CLI.
pub fn summarize(report: &VerifyReport) -> String {
    let mut s = format!(
        "verify: {} confirmed, {} newly baselined, {} unchecked ({} bytes read)",
        report.confirmed, report.baseline_established, report.skipped_by_budget, report.bytes_read,
    );
    if !report.mismatched.is_empty() {
        s.push_str(&format!(
            "\n{} MISMATCH{}:",
            report.mismatched.len(),
            if report.mismatched.len() == 1 { "" } else { "ES" }
        ));
        for (path, since) in &report.mismatched {
            s.push_str(&format!(
                "\n  {} -- bytes changed since it was last confirmed good ({})",
                path.display(),
                format_since(*since)
            ));
        }
    }
    if !report.read_failed.is_empty() {
        s.push_str(&format!(
            "\n{} file{} could not be read this pass:",
            report.read_failed.len(),
            if report.read_failed.len() == 1 { "" } else { "s" }
        ));
        for (path, reason) in &report.read_failed {
            s.push_str(&format!("\n  {} -- {reason}", path.display()));
        }
    }
    s
}

/// A relative, human-readable age for a unix timestamp -- not a full date library for one line of
/// CLI output. Falls back to the raw timestamp for anything stranger than "some number of days ago",
/// which a clock that reads before the epoch or a caller in the far future both are.
fn format_since(unix_secs: u64) -> String {
    let now = unix_now();
    match now.checked_sub(unix_secs) {
        Some(elapsed) => {
            let days = elapsed / (24 * 60 * 60);
            if days == 0 {
                "less than a day ago".to_string()
            } else if days == 1 {
                "1 day ago".to_string()
            } else {
                format!("{days} days ago")
            }
        }
        None => format!("unix time {unix_secs}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let anchor = 0u8;
            let dir = std::env::temp_dir().join(format!(
                "lumen-verify-{tag}-{}-{:x}",
                std::process::id(),
                std::ptr::from_ref(&anchor) as usize
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            std::fs::File::create(&p).unwrap().write_all(bytes).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn seeded_index(records: &[(&Path, u64)]) -> Index {
        use lumen_identity::FsFingerprint;
        use lumen_index::{IndexRecord, ProbeResult};

        let mut idx = Index::default();
        for (path, size) in records {
            idx.insert_loaded(IndexRecord {
                path: (*path).to_path_buf(),
                fingerprint: FsFingerprint { device_id: 0, inode: 0, size: *size, mtime_ns: 0 },
                probe: ProbeResult {
                    title: path.to_string_lossy().into_owned(),
                    year: None,
                    sketch: None,
                    needs_review: None,
                },
                tombstoned: false,
                last_verified: None,
                mismatch_pending: false,
                resume: None,
            });
        }
        idx
    }

    #[test]
    fn a_first_verify_reads_the_real_file_and_establishes_a_baseline() {
        let d = TempDir::new("baseline");
        let path = d.file("a.mkv", b"real bytes on a real disk");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();

        let (index, report) =
            run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap().unwrap();

        assert_eq!(report.baseline_established, 1);
        assert!(!report.found_a_problem());
        assert!(index.get(&path).unwrap().last_verified.is_some());
    }

    #[test]
    fn a_real_byte_change_between_two_verify_passes_is_flagged() {
        let d = TempDir::new("mismatch");
        let path = d.file("a.mkv", b"original content, twenty bytes");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 31)])).unwrap();

        run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap();

        // Force the record due regardless of the real day-scale interval, by re-verifying with an
        // interval of zero -- this is exercising the real digest_of/File::open path end to end, not
        // re-testing lumen_index's own due-date logic (already covered there).
        std::fs::write(&path, b"the bytes have genuinely changed since the baseline").unwrap();
        let (index, report) = run(&db, 0, DEFAULT_BUDGET_BYTES).unwrap().unwrap();

        assert_eq!(report.mismatched.len(), 1, "{report:?}", report = summarize(&report));
        assert!(index.get(&path).unwrap().mismatch_pending);
    }

    #[test]
    fn a_read_failure_is_reported_rather_than_guessed_at() {
        let d = TempDir::new("readfail");
        let missing = d.0.join("does-not-exist.mkv");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&missing, 100)])).unwrap();

        let (_, report) = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap().unwrap();

        assert_eq!(report.read_failed.len(), 1);
        assert!(report.found_a_problem());
    }

    #[test]
    fn a_second_process_picks_up_what_the_first_persisted() {
        let d = TempDir::new("reload");
        let path = d.file("a.mkv", b"stable content");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 14)])).unwrap();

        run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap();
        // A fresh `run` call with nothing carried over in memory -- simulates a new `lumen verify`
        // process the next day finding the file still due but already baselined.
        let (_, second) = run(&db, 0, DEFAULT_BUDGET_BYTES).unwrap().unwrap();

        assert_eq!(second.confirmed, 1, "must load the prior baseline from disk, not start blind");
    }

    #[test]
    fn lock_index_excludes_a_second_acquirer_while_the_first_holds_it() {
        // Same race, same mechanism as `reindex::lock_index`'s own test: a second `lumen verify` (or
        // `lumen reindex`) process must not be able to begin its own load-verify-save cycle while
        // this one still holds the sidecar lock, or it could load the same stale snapshot and
        // silently clobber whatever this one is about to persist.
        let d = TempDir::new("lock-mutex");
        let db = d.0.join(".lumen-index");

        let first = lock_index(&db).unwrap();

        let mut lock_path = db.as_os_str().to_os_string();
        lock_path.push(".lock");
        let second_handle = std::fs::OpenOptions::new().write(true).open(&lock_path).unwrap();
        assert!(
            matches!(fs4::FileExt::try_lock(&second_handle), Err(fs4::TryLockError::WouldBlock)),
            "a second process must not be able to acquire the lock while the first still holds it"
        );

        drop(first);
        fs4::FileExt::try_lock(&second_handle).expect(
            "once the first process's lock is released, a second must be able to acquire it",
        );
    }

    #[test]
    fn summarize_names_the_mismatched_path_and_the_read_failure_reason() {
        let report = VerifyReport {
            confirmed: 1,
            baseline_established: 0,
            mismatched: vec![(PathBuf::from("/lib/broken.mkv"), 0)],
            read_failed: vec![(PathBuf::from("/lib/gone.mkv"), "not found".into())],
            bytes_read: 12345,
            skipped_by_budget: 0,
        };
        let s = summarize(&report);
        assert!(s.contains("/lib/broken.mkv"), "{s}");
        assert!(s.contains("/lib/gone.mkv"), "{s}");
        assert!(s.contains("not found"), "{s}");
    }

    #[test]
    fn the_playing_marker_path_matches_remote_servers_own_convention() {
        let db = PathBuf::from("/library/.lumen-index");
        assert_eq!(playing_marker_path(&db), PathBuf::from("/library/.lumen-index.playing"));
    }

    #[test]
    fn a_missing_marker_is_never_fresh() {
        let d = TempDir::new("marker-missing");
        assert!(!playing_marker_is_fresh(&d.0.join("nonexistent.playing")));
    }

    #[test]
    fn a_just_touched_marker_is_fresh() {
        let d = TempDir::new("marker-fresh");
        let marker = d.file("x.playing", b"");
        assert!(playing_marker_is_fresh(&marker));
    }

    #[test]
    fn an_old_marker_is_not_fresh() {
        let d = TempDir::new("marker-stale");
        let marker = d.file("x.playing", b"");
        let old = SystemTime::now() - PLAYING_MARKER_FRESH_FOR - Duration::from_secs(1);
        std::fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();
        assert!(!playing_marker_is_fresh(&marker));
    }

    #[test]
    fn run_defers_the_whole_pass_while_the_paired_server_reports_active_playback() {
        let d = TempDir::new("defer");
        let path = d.file("a.mkv", b"twenty-six real bytes!!!!");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();
        // The marker lives next to `db`, written directly rather than through `remote::server`'s
        // own `drive_mpv` -- this module has no reason to depend on that one just to touch a file.
        std::fs::write(playing_marker_path(&db), b"").unwrap();

        let deferred = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap();
        assert!(deferred.is_none(), "a fresh playing marker must defer the whole pass");

        // Nothing about the index itself should have moved -- deferring is a true no-op, not a
        // pass that ran and happened to find nothing due.
        let index = load(&db).unwrap();
        assert!(
            index.get(&path).unwrap().last_verified.is_none(),
            "a deferred pass must not establish a baseline it never actually read"
        );
    }

    #[test]
    fn run_proceeds_normally_once_the_marker_goes_stale() {
        let d = TempDir::new("resume");
        let path = d.file("a.mkv", b"twenty-six real bytes!!!!");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();
        let marker = playing_marker_path(&db);
        std::fs::write(&marker, b"").unwrap();
        let old = SystemTime::now() - PLAYING_MARKER_FRESH_FOR - Duration::from_secs(1);
        std::fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();

        let (_, report) = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap().unwrap();
        assert_eq!(report.baseline_established, 1, "a stale marker must not hold the pass back");
    }

    #[test]
    fn repeated_deferrals_within_the_fairness_bound_keep_deferring() {
        let d = TempDir::new("defer-streak-within-bound");
        let path = d.file("a.mkv", b"twenty-six real bytes!!!!");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();
        std::fs::write(playing_marker_path(&db), b"").unwrap();

        // Several separate "invocations" -- each a fresh call, as a real daily cron firing would
        // be -- all still inside `MAX_CONTINUOUS_DEFERRAL`. All must keep deferring.
        for _ in 0..3 {
            let deferred = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap();
            assert!(deferred.is_none(), "must still defer well within the fairness bound");
        }
        let index = load(&db).unwrap();
        assert!(index.get(&path).unwrap().last_verified.is_none());
    }

    #[test]
    fn run_forces_a_real_pass_once_a_deferral_streak_exceeds_the_fairness_bound() {
        // `docs/15` §B's own fairness property, reproduced directly: continuous playback (the
        // marker never once going stale) must not let `lumen verify` defer forever. Simulates the
        // streak already having run for longer than `MAX_CONTINUOUS_DEFERRAL` by backdating the
        // streak's own start marker, the same `set_modified` technique the staleness tests above
        // already use for the playing marker.
        let d = TempDir::new("defer-streak-exceeds-bound");
        let path = d.file("a.mkv", b"twenty-six real bytes!!!!");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();
        std::fs::write(playing_marker_path(&db), b"").unwrap();

        let since_marker = deferred_since_marker_path(&db);
        std::fs::write(&since_marker, b"").unwrap();
        let streak_started = SystemTime::now() - MAX_CONTINUOUS_DEFERRAL - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&since_marker)
            .unwrap()
            .set_modified(streak_started)
            .unwrap();

        let (_, report) = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap().unwrap();
        assert_eq!(
            report.baseline_established, 1,
            "a deferral streak past the fairness bound must force a real pass despite a still-fresh \
             playing marker"
        );
        assert!(
            !since_marker.exists(),
            "the streak marker must be cleared once a real pass actually runs, so the next streak \
             (if playback is still going) gets its own full window"
        );
    }

    #[test]
    fn a_forced_pass_resets_the_streak_so_playback_gets_a_fresh_window() {
        let d = TempDir::new("defer-streak-resets");
        let path = d.file("a.mkv", b"twenty-six real bytes!!!!");
        let db = d.0.join(".lumen-index");
        save(&db, &seeded_index(&[(&path, 26)])).unwrap();
        std::fs::write(playing_marker_path(&db), b"").unwrap();

        let since_marker = deferred_since_marker_path(&db);
        std::fs::write(&since_marker, b"").unwrap();
        let streak_started = SystemTime::now() - MAX_CONTINUOUS_DEFERRAL - Duration::from_secs(1);
        std::fs::File::options()
            .write(true)
            .open(&since_marker)
            .unwrap()
            .set_modified(streak_started)
            .unwrap();
        run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap().unwrap();

        // Playback (the playing marker) never stopped -- immediately after the forced pass, the
        // very next call must defer again rather than force through a second time in a row.
        let deferred = run(&db, DEFAULT_REVERIFY_DAYS, DEFAULT_BUDGET_BYTES).unwrap();
        assert!(deferred.is_none(), "a freshly reset streak must defer, not force through again");
        assert!(since_marker.exists(), "the new streak must start tracking its own beginning");
    }
}
