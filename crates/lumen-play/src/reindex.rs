//! Incremental library reindexing -- `lumen-index` wired to this crate's own scanner and probing.
//!
//! `lumen_index::Index::reindex` does the reconciliation (what changed, what moved, what vanished)
//! but deliberately knows nothing about walking a filesystem or reading a media file's bytes -- both
//! of those already exist, tested, in `scan.rs`. This module is the seam: `scan::candidate_paths` for
//! "what's on disk right now", `scan::classify` for "what is this file", called only when the index
//! says a path actually needs it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lumen_index::{Index, ProbeResult, ReindexReport, Resume, load, save};
use lumen_meta::{FieldGroup, MetadataFragment};

use crate::scan::{self, Scan, ScanOptions};

/// Default location for a library's persisted index: a hidden file at the library root.
///
/// `scan::candidate_paths`'s own hidden-file skip rule (the same one `scan::scan`'s walker uses)
/// already excludes any dotfile from being treated as a media candidate, so the index quietly keeps
/// itself out of its own library listing with no special-casing required.
pub fn default_index_path(root: &Path) -> PathBuf {
    root.join(".lumen-index")
}

/// `persist::save`'s atomic temp-file-then-rename protects a reindex against a crash mid-write, but
/// nothing stops a *second* `lumen reindex` (or `lumen verify`) process from loading the same
/// on-disk snapshot while this one is still between its own `load` and `save` -- each would discover
/// a different newly-added file, and whichever saves second silently clobbers the file with its own
/// stale view, erasing the first process's already-persisted record. An exclusive lock on a sidecar
/// `.lock` file, held for the whole load-reindex-save cycle, closes that window: a second process
/// blocks here until the first's lock is dropped, by which point the first's save has already landed
/// and the second's own `load` picks it up instead of racing it.
///
/// `pub(crate)` rather than private: `remote::server`'s own index-backed rescan path (`docs/15` §A,
/// the half of this engine that runs inside `lumen serve` rather than only via the standalone `lumen
/// reindex`/`lumen verify` subcommands) needs the exact same cross-process exclusion around its own
/// load-reindex-save cycle, and a second near-identical lock function would be exactly the kind of
/// fork `CONTRIBUTING.md`'s Rule 1 warns against.
pub(crate) fn lock_index(db: &Path) -> Result<std::fs::File, String> {
    let mut lock_path = db.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("locking {}: {e}", lock_path.display()))?;
    fs4::FileExt::lock(&file).map_err(|e| format!("locking {}: {e}", lock_path.display()))?;
    Ok(file)
}

/// Like [`lock_index`], but never blocks longer than `deadline` -- `lock_index`'s own plain,
/// unbounded `flock` wait is the right call for a one-shot `lumen reindex`/`lumen verify`
/// invocation with nobody else waiting on it, but `remote::server`'s indexed rescan runs on a
/// thread a connected client's `Rescan` command or the background filesystem watcher is itself
/// blocked on. Without a bound, an external `lumen reindex`/`lumen verify` holding this same lock
/// for the whole of its own load-{reindex,verify}-save cycle (not instantaneous against a real
/// library under the default multi-gigabyte verify budget) would stall that caller indefinitely,
/// with no error and no feedback, even though nothing about mpv or playback is actually wrong.
/// `None` on a timeout (or any other failure opening the lock file) -- the caller's own fallback is
/// the same "never a hard error, only ever slower" full scan a lock/load failure already takes.
/// Shared bound for every caller that must not block indefinitely on another process holding the
/// same index lock: `remote::server`'s own indexed rescan (a thread a connected client's command is
/// itself blocked on) and [`scan_indexed`] below (an interactive one-shot CLI invocation -- nobody
/// staring at a terminal wants `lumen play` to hang because some other `lumen reindex`/`verify`
/// happens to be running against the same `--index` file right now). One constant, not two
/// independently-chosen magic numbers that could silently drift apart.
pub(crate) const INDEX_LOCK_WAIT: Duration = Duration::from_secs(2);

pub(crate) fn try_lock_index_within(db: &Path, deadline: Duration) -> Option<std::fs::File> {
    let mut lock_path = db.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .ok()?;
    let start = Instant::now();
    loop {
        match fs4::FileExt::try_lock(&file) {
            Ok(()) => return Some(file),
            Err(fs4::TryLockError::WouldBlock) => {
                if start.elapsed() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

/// Run one incremental reindex pass against `db`: load the persisted index (or start empty),
/// reconcile it against what `scan::candidate_paths` finds under `root` right now -- probing only
/// what a cheap fingerprint says has actually changed -- and save the result back.
///
/// Returns the loaded-and-updated index plus the report of what happened, so a caller can print a
/// summary, decide whether to tell paired clients the library changed, or both.
pub fn run(root: &Path, db: &Path) -> Result<(Index, ReindexReport), String> {
    let _lock = lock_index(db)?;

    let mut index = load(db).map_err(|e| format!("reading {}: {e}", db.display()))?;
    let observed = scan::candidate_paths(std::slice::from_ref(&root.to_path_buf()));

    let report = index
        .reindex(&observed, |path, _fingerprint| classify_and_probe(path).map(|(_, p)| p))
        .map_err(|e| e.to_string())?;

    save(db, &index).map_err(|e| format!("writing {}: {e}", db.display()))?;
    Ok((index, report))
}

/// The probe closure proper: real content-sniffed classification via `scan::classify`, called only
/// for a path `Index::reindex` has already decided is new or changed. Returns the full
/// [`scan::ScannedFile`] alongside the thin [`ProbeResult`] `lumen-index` actually persists, so a
/// caller that also needs the richer classification this pass already paid for -- `remote::server`'s
/// own index-backed rescan, which has to reconstruct a complete `Scan` for the rest of `lumen serve`
/// to keep serving from, not just `lumen-index`'s own narrower change-detection fields -- does not
/// have to re-classify the same file a second time to get it.
///
/// `identify: true` is not optional here the way it is for a plain `lumen scan` -- a persisted index
/// with no content sketch could never recognise a move, which is half the reason to persist one at
/// all. `None` means the path could not even be `stat`ed a second time between the caller's walk and
/// here (a genuine race, not a judgement about the file); every other outcome, however messy, is
/// reported through `ProbeResult` and stays indexed rather than being silently dropped.
///
/// `path` is a directory, not a file, exactly when it is the synthesized "one candidate per disc
/// structure" path `scan::candidate_paths` emits for a `BDMV`/`VIDEO_TS` folder -- `scan::classify`
/// assumes a real byte stream to sniff, so that case is detected first via
/// `scan::disc_structure_marker` and built the same way `scan::scan`'s own `walk` already does,
/// rather than trying to open a directory as if it were a file.
pub(crate) fn classify_and_probe(path: &Path) -> Option<(scan::ScannedFile, ProbeResult)> {
    if let Some(marker) = scan::disc_structure_marker(path) {
        let f = scan::disc_structure(path, &marker);
        let probe = ProbeResult {
            title: f.parsed.title.clone(),
            year: f.parsed.year,
            sketch: f.identity,
            needs_review: None,
        };
        return Some((f, probe));
    }
    let size = std::fs::metadata(path).ok()?.len();
    let f = scan::classify(path, size, true);
    let notes = f.notes();
    let probe = ProbeResult {
        title: f.parsed.title.clone(),
        year: f.parsed.year,
        sketch: f.identity,
        needs_review: (!notes.is_empty()).then(|| notes.join("; ")),
    };
    Some((f, probe))
}

/// Build a full [`Scan`] of `root`, backed by a persisted [`lumen_index::Index`] instead of walking
/// and classifying every file on every single invocation -- `docs/15` §A, the one-shot-CLI
/// counterpart to `remote::server`'s own `scan_library_indexed`.
///
/// That function exists for a *long-lived* `lumen serve` process: its in-memory cache pays the full
/// classify-with-identify cost (a magic-byte sniff plus, for a new/changed path, up to a 3 MiB
/// content sketch) once, ever, per process lifetime, amortised across however many later rescans that
/// one process goes on to do. A one-shot `lumen scan`/`items`/`play`/`test` invocation starts a
/// fresh, empty cache every single time it runs -- reusing that function's strategy verbatim here
/// would pay the full cost on every single invocation, which is exactly the "stop re-probing
/// everything every time" problem this function exists to fix. So this takes a different strategy
/// suited to that different cost shape: load the index, let [`Index::reindex`] decide what actually
/// needs [`classify_and_probe`]'s full identify cost (new, modified, or moved paths only -- the
/// incremental win `Index::reindex`'s own doc comment describes), save the result back, then rebuild
/// *every* live record into a full [`scan::ScannedFile`] without reclassifying a single one of them a
/// second time: `scan::classify(path, size, false)` -- the cheap half of `classify`, no content
/// sketch, just the same magic-byte sniff `scan::scan()`'s own default (non-`--identify`) walk
/// already pays per file on every invocation regardless -- rebuilds `kind`/`container`/`confidence`/
/// etc, and the record's own already-known `probe.sketch` is spliced in afterward as `identity`
/// rather than recomputed, which is the entire point of having persisted it in the first place.
///
/// `identity` is therefore populated here unconditionally, regardless of `opts.identify`: indexed
/// mode already has to compute a content sketch for every new/changed file to do its own
/// move-detection (`classify_and_probe` hardcodes it on, same as always), so there is no reason to
/// throw that answer away again just because the caller did not separately ask for `--identify` --
/// duplicate detection (`duplicate_groups`) comes along for free the moment `--index` is in use.
///
/// Likewise, every live record's `.nfo` sidecar (if any) is read and merged here too -- `docs/14`
/// §1.2's local-sidecar-outranks-everything-below-a-lock rule, applied the same way regardless of
/// `opts.identify`, since reading a sidecar is cheap (one small file, same directory, already being
/// visited) compared to the content sketch that *is* gated. Like `identity` above, this is a free
/// bonus of indexed mode, not something a plain `scan::scan()` pays for.
///
/// Never a hard error: a lock/load/reindex failure falls back to a plain `scan::scan(&[root], opts)`,
/// the same "an opt-in speed-up must never be the reason the library goes missing, only ever slower"
/// posture `scan_library_indexed` already takes for the same three failure modes.
///
/// Uses [`try_lock_index_within`], not [`lock_index`]'s own unbounded wait: unlike the standalone
/// `lumen reindex`/`lumen verify` subcommands, where blocking indefinitely is the right call because
/// nothing else is waiting on the result, this is an interactive invocation of `scan`/`items`/`play`/
/// `test` -- a person staring at a terminal must not have it hang because some other `lumen reindex`/
/// `verify`, or a `lumen serve --index` sharing the same db, happens to hold the lock right now.
pub fn scan_indexed(root: &Path, db: &Path, opts: &ScanOptions) -> Scan {
    let fallback = || scan::scan(std::slice::from_ref(&root.to_path_buf()), opts);

    let Some(_lock) = try_lock_index_within(db, INDEX_LOCK_WAIT) else { return fallback() };
    let Ok(mut index) = load(db) else { return fallback() };
    let observed = scan::candidate_paths(std::slice::from_ref(&root.to_path_buf()));

    if index.reindex(&observed, |path, _fp| classify_and_probe(path).map(|(_, p)| p)).is_err() {
        return fallback();
    }
    // Best-effort, same as `scan_library_indexed`: losing this save just means the next invocation
    // re-probes a little more than it strictly needed to, never wrong or missing data.
    let _ = save(db, &index);

    let mut files: Vec<scan::ScannedFile> = index
        .iter()
        .map(|r| {
            let mut f = if let Some(marker) = scan::disc_structure_marker(&r.path) {
                scan::disc_structure(&r.path, &marker)
            } else {
                scan::classify(&r.path, r.fingerprint.size, false)
            };
            f.identity = r.probe.sketch;
            overlay_sidecar_metadata(&mut f, r);
            f
        })
        .collect();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    scan::apply_options(
        Scan { files, unreadable: Vec::new(), skipped_samples: 0, truncated: false },
        opts,
    )
}

/// Merge `record`'s `.nfo` sidecar (if any) with its filename-derived title/year and overlay the
/// result back onto `f.parsed` -- the one place this happens, shared by [`scan_indexed`]'s own
/// reconstruction loop and `remote::server::scan_library_indexed`'s cache-fill path, so a running
/// `lumen serve --index` process and a one-shot `lumen scan`/`play --index` CLI invocation apply
/// `docs/14` §1.2's sidecar-over-filename-parse precedence to the exact same file identically,
/// rather than the two drifting into "the CLI path shows the real title, the server path doesn't."
///
/// `f.path` is used to look up the sidecar (not `record.path`, though today the two are always the
/// same path) because this is the one piece of a [`scan::ScannedFile`] that is independently correct
/// for either caller's own on-disk reality, while `record` supplies everything `.bundle()` needs to
/// know about the file's own probed identity.
///
/// A sidecar `<year>` tag that fails to parse as a number is dropped silently here -- the same
/// documented "an optional field a sidecar got wrong is not a reason to lose the rest of its real
/// data, nor the file's own derived parse" policy [`read_sidecar_fragment`] already takes for a
/// missing or unreadable `.nfo` altogether, just one field narrower: the title half of the same
/// sidecar still applies even when its year half doesn't parse.
pub(crate) fn overlay_sidecar_metadata(
    f: &mut scan::ScannedFile,
    record: &lumen_index::IndexRecord,
) {
    let sidecar = read_sidecar_fragment(&f.path);
    let bundle = record.bundle(sidecar.as_ref());
    if let Some(title) = bundle.value(FieldGroup::Titles, "title") {
        f.parsed.title = title.to_string();
    }
    if let Some(year) = bundle.value(FieldGroup::ReleaseDates, "year").and_then(|y| y.parse().ok())
    {
        f.parsed.year = Some(year);
    }
}

/// Locate `media_path`'s `.nfo` sidecar under three of Kodi's own naming conventions -- `None` when
/// none of them exist, which is the overwhelmingly common case, not something worth an error for.
///
/// A disc structure (`media_path` is a directory, per `scan::disc_structure_marker`) is checked both
/// for `movie.nfo` inside it (the convention Kodi itself uses for a folder-based title) and, failing
/// that, for a same-name sibling *next to* the folder (`Interstellar (2014)/` -> `Interstellar
/// (2014).nfo`) -- Kodi accepts either placement for a disc rip, and real libraries use both. A
/// regular file is checked for a same-stem sibling (`Movie (2020).mkv` -> `Movie (2020).nfo`).
///
/// Deliberately does not look for a series-level `tvshow.nfo`: that is show-wide metadata meant to
/// be merged across every episode under it, a different shape of problem from "one sidecar, one
/// item" this function (and `read_sidecar_fragment`'s one-fragment-per-file return type) is built
/// around, not something this function degrading past without comment.
fn sidecar_nfo_path(media_path: &Path) -> Option<PathBuf> {
    if media_path.is_dir() {
        let inside = media_path.join("movie.nfo");
        if inside.is_file() {
            return Some(inside);
        }
        let sibling = media_path.with_extension("nfo");
        return sibling.is_file().then_some(sibling);
    }
    let candidate = media_path.with_extension("nfo");
    candidate.is_file().then_some(candidate)
}

/// Read and parse `media_path`'s `.nfo` sidecar, if one exists.
///
/// `None` covers both "no sidecar" and "a sidecar exists but could not be read" (permissions, a
/// dangling symlink, a race against something deleting it) -- same "degrade, never abort the scan
/// over a metadata nicety" posture as every other fallback in this module. Read as raw bytes and
/// lossily re-decoded rather than `read_to_string`, so a `.nfo` some older tool wrote in Latin-1 or
/// with a stray invalid byte still yields whatever tags `lumen_meta::parse_nfo` can find, instead of
/// losing the whole file to a UTF-8 validation error.
fn read_sidecar_fragment(media_path: &Path) -> Option<MetadataFragment> {
    let path = sidecar_nfo_path(media_path)?;
    let bytes = std::fs::read(&path).ok()?;
    Some(lumen_meta::parse_nfo(&String::from_utf8_lossy(&bytes)))
}

/// Build a path -> saved-resume-seconds lookup from the index at `db`, for a `play` session to seek
/// each file to before it starts -- the read side of `docs/15` §A's watch-state slice.
///
/// Best-effort, same posture as [`scan_indexed`]: a lock/load failure just means no file resumes
/// this run, not a hard error that would abort playback over a convenience feature.
pub fn load_resume_positions(db: &Path) -> BTreeMap<PathBuf, f64> {
    let Some(_lock) = try_lock_index_within(db, INDEX_LOCK_WAIT) else { return BTreeMap::new() };
    let Ok(index) = load(db) else { return BTreeMap::new() };
    index.iter().filter_map(|r| r.resume.map(|res| (r.path.clone(), res.seconds))).collect()
}

/// Apply a finished `play` session's own resume findings back onto the index at `db` -- the write
/// side of the same slice. `updates` is `session::SessionReport::resume_updates` exactly as `play`
/// produced it: `Some(seconds)` saves a position, `None` clears one.
///
/// A deliberately separate, short lock/load/save cycle of its own, not the same lock [`scan_indexed`]
/// held while reconciling: that lock cannot be held across an entire playback session (minutes to
/// hours of real viewing), which would stall any other `lumen reindex`/`verify`/`serve --index`
/// sharing the same db file for as long as the viewer kept watching. A real failure here (unlike
/// every *other* indexed-mode fallback in this module) is reported to the caller rather than
/// silently swallowed -- a session that genuinely played has nothing left to fall back to for this
/// step, and a person who just watched most of a film is owed a reason their progress was not saved.
pub fn save_resume_updates(db: &Path, updates: &[(PathBuf, Option<f64>)]) -> Result<(), String> {
    if updates.is_empty() {
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let Some(_lock) = try_lock_index_within(db, INDEX_LOCK_WAIT) else {
        return Err(format!("could not lock {} within {:?}", db.display(), INDEX_LOCK_WAIT));
    };
    let mut index = load(db).map_err(|e| format!("reading {}: {e}", db.display()))?;
    for (path, seconds) in updates {
        let resume = seconds.map(|seconds| Resume { seconds, updated_at_unix_secs: now });
        index.set_resume(path, resume);
    }
    save(db, &index).map_err(|e| format!("writing {}: {e}", db.display()))
}

/// A short, human-readable line for the CLI -- not the only way to consume a [`ReindexReport`], but
/// the one `lumen reindex` prints.
pub fn summarize(index: &Index, report: &ReindexReport) -> String {
    format!(
        "index v{}: {} files ({} new, {} modified, {} moved, {} tombstoned, {} unchanged{})",
        index.version(),
        index.len(),
        report.new,
        report.modified,
        report.moved,
        report.tombstoned,
        report.unchanged,
        if report.failed > 0 { format!(", {} need review", report.failed) } else { String::new() },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let anchor = 0u8;
            let dir = std::env::temp_dir().join(format!(
                "lumen-reindex-{tag}-{}-{:x}",
                std::process::id(),
                std::ptr::from_ref(&anchor) as usize
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::File::create(&p).unwrap().write_all(bytes).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mkv_bytes() -> Vec<u8> {
        let mut v = vec![0x1A, 0x45, 0xDF, 0xA3];
        v.extend(std::iter::repeat_n(0u8, 64));
        v
    }

    #[test]
    fn a_first_reindex_discovers_everything_as_new() {
        let d = TempDir::new("first");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let (index, report) = run(&d.0, &db).unwrap();

        assert_eq!(report.new, 1);
        assert_eq!(index.len(), 1);
        assert!(db.exists(), "the index must actually be persisted to disk");
    }

    #[test]
    fn a_second_reindex_over_an_untouched_library_changes_nothing() {
        let d = TempDir::new("stable");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let (_, first) = run(&d.0, &db).unwrap();
        let (index, second) = run(&d.0, &db).unwrap();

        assert_eq!(second.unchanged, 1);
        assert_eq!(second.new, 0);
        assert_eq!(
            index.version(),
            1,
            "version bumps once on discovery, not again when nothing changed"
        );
        let _ = first;
    }

    #[test]
    fn the_index_file_itself_never_appears_in_its_own_library() {
        let d = TempDir::new("self-exclude");
        d.file("Movie.mkv", &mkv_bytes());
        let db = default_index_path(&d.0);

        run(&d.0, &db).unwrap();
        let (index, _) = run(&d.0, &db).unwrap();

        assert_eq!(index.len(), 1, "only the real movie, never the index's own dotfile");
    }

    #[test]
    fn a_second_reindex_process_picks_up_what_the_first_persisted() {
        let d = TempDir::new("reload");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        run(&d.0, &db).unwrap();

        // Simulates a fresh `lumen reindex` invocation in a new process: nothing carried over in
        // memory, only what `run` persisted to `db`.
        let (index, report) = run(&d.0, &db).unwrap();
        assert_eq!(
            report.new, 0,
            "a fresh process must load prior state from disk, not start blind"
        );
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn lock_index_excludes_a_second_acquirer_while_the_first_holds_it() {
        let d = TempDir::new("lock-mutex");
        let db = d.0.join(".lumen-index");

        let first = lock_index(&db).unwrap();

        // The same mechanism a real second `lumen reindex` process would use to open the sidecar
        // lock file: a fresh `File` handle on the identical path. `flock` locks are scoped to the
        // open file description, not the process, so this is a faithful stand-in for "a second
        // process tries to start its own cycle" without actually spawning one.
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
    fn a_disc_structure_reindexes_as_one_item_not_a_pile_of_fragments() {
        // The sibling of `scan.rs`'s own `a_video_ts_folder_is_one_item_not_a_pile_of_vobs`, for the
        // candidate-path walk `run`/`classify_and_probe` share with `remote::server`'s indexed
        // rescan: a DVD rip must reindex as the same single `DiscStructure` record `scan::scan`'s
        // own walker produces, not one bogus, garbage-titled record per `.vob`/`.ifo` fragment.
        let d = TempDir::new("disc");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_2.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VIDEO_TS.IFO", &[0u8; 1_000]);
        let db = d.0.join(".lumen-index");

        let (index, report) = run(&d.0, &db).unwrap();

        assert_eq!(report.new, 1, "one disc-structure item, not one per fragment file");
        assert_eq!(index.len(), 1);
        let disc_path = d.0.join("Interstellar (2014)");
        assert!(
            index.get(&disc_path).is_some(),
            "{:?}",
            index.iter().map(|r| &r.path).collect::<Vec<_>>()
        );

        // A second, unchanged pass must keep seeing it as one unchanged record, not re-fragment it.
        let (index, second) = run(&d.0, &db).unwrap();
        assert_eq!(second.unchanged, 1);
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn two_overlapping_reindex_cycles_lose_neither_discovery() {
        // Reproduces the finding's own race: two "processes" load the same on-disk snapshot, each
        // discovers a different newly-added file, and -- without the lock -- whichever saves second
        // used to silently clobber the file with its own stale view, erasing the first process's
        // already-persisted record. `lock_index` closes that window by holding the lock for the
        // whole load-reindex-save cycle, so a second process cannot even begin its own `load` until
        // the first's `save` has already landed.
        let d = TempDir::new("race");
        let existing = d.file("existing.mkv", &mkv_bytes());
        let movie_a = d.file("Movie A.mkv", &mkv_bytes());
        let movie_b = d.file("Movie B.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        // Baseline, already indexed and persisted before either process starts -- matches the
        // finding's own repro's starting state ("baseline saved: 1 live record(s)").
        let mut baseline = Index::default();
        baseline
            .reindex(std::slice::from_ref(&existing), |path, _| {
                classify_and_probe(path).map(|(_, p)| p)
            })
            .unwrap();
        save(&db, &baseline).unwrap();

        let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::channel::<()>();
        let (cycle_done_tx, cycle_done_rx) = std::sync::mpsc::channel::<()>();
        let db_a = db.clone();
        let existing_a = existing.clone();
        let movie_a_a = movie_a.clone();

        // "Process A": acquires the lock first (signalled below, so ordering is deterministic
        // rather than a timing guess), then runs a full load-reindex-save cycle discovering
        // `Movie A.mkv`, and only releases the lock once that closure returns.
        let a = std::thread::spawn(move || {
            let _lock = lock_index(&db_a).unwrap();
            lock_acquired_tx.send(()).unwrap();

            let mut index = load(&db_a).unwrap();
            index
                .reindex(&[existing_a.clone(), movie_a_a.clone()], |path, _| {
                    classify_and_probe(path).map(|(_, p)| p)
                })
                .unwrap();
            save(&db_a, &index).unwrap();

            cycle_done_tx.send(()).unwrap();
            // `_lock` drops here, at the end of the closure -- strictly after `save` and after the
            // `cycle_done` signal above.
        });

        // Wait until process A definitely holds the lock before "process B" tries for it, so the
        // test exercises a real, deterministic contention rather than a race on who gets there
        // first.
        lock_acquired_rx.recv().unwrap();

        // This is exactly where, before the fix, process B would load the same stale baseline
        // process A started from and go on to silently erase `Movie A.mkv` with its own save. With
        // the lock in place this call blocks -- a real OS-level `flock` wait, not a timeout -- until
        // process A's lock (and therefore its whole cycle, including its `save`) is gone.
        let lock_b = lock_index(&db).unwrap();
        assert!(
            cycle_done_rx.try_recv().is_ok(),
            "process B must not be able to start its own cycle until process A's has fully finished"
        );

        let mut index_b = load(&db).unwrap();
        index_b
            .reindex(&[existing.clone(), movie_a.clone(), movie_b.clone()], |path, _| {
                classify_and_probe(path).map(|(_, p)| p)
            })
            .unwrap();
        save(&db, &index_b).unwrap();
        drop(lock_b);
        a.join().unwrap();

        let final_index = load(&db).unwrap();
        assert!(
            final_index.get(&movie_a).is_some(),
            "process A's discovery must survive process B's save"
        );
        assert!(final_index.get(&movie_b).is_some(), "process B's own discovery must be present");
        assert!(final_index.get(&existing).is_some(), "the original baseline record must survive");
    }

    // -----------------------------------------------------------------------------------------
    // scan_indexed -- the one-shot-CLI counterpart to `remote::server::scan_library_indexed`
    // -----------------------------------------------------------------------------------------

    #[test]
    fn scan_indexed_finds_the_same_playable_files_a_plain_scan_would() {
        let d = TempDir::new("scan-indexed-basic");
        d.file("Movie (2020).mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Movie");
        assert_eq!(s.files[0].parsed.year, Some(2020));
        assert!(db.exists(), "the index must actually be persisted as a side effect");
    }

    #[test]
    fn scan_indexed_populates_identity_even_without_identify_being_asked_for() {
        // Indexed mode already has to compute a content sketch to do its own move-detection, so
        // duplicate detection comes along for free -- unlike a plain `scan::scan()`, where identity
        // is `None` unless `--identify` is explicitly requested.
        let d = TempDir::new("scan-indexed-identity");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert!(s.files[0].identity.is_some(), "{:?}", s.files[0]);
    }

    #[test]
    fn scan_indexed_over_an_unchanged_library_reprobes_nothing_but_still_reports_every_file() {
        let d = TempDir::new("scan-indexed-unchanged");
        d.file("A.mkv", &mkv_bytes());
        d.file("B.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let first = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(first.playable().count(), 2);

        // A second pass over an untouched library must still return every file, fully reconstructed,
        // even though `Index::reindex` itself probed none of them again this time.
        let second = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(second.playable().count(), 2, "{:?}", second.files);
        assert!(second.files.iter().all(|f| f.identity.is_some()));
        let first_paths: Vec<_> = first.files.iter().map(|f| f.path.clone()).collect();
        let second_paths: Vec<_> = second.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(first_paths, second_paths);
    }

    #[test]
    fn scan_indexed_rebuilds_a_disc_structure_as_one_item_with_its_real_recursive_size() {
        // The reconstruction path must recognise a disc-structure record by its marker rather than
        // trying to `scan::classify` a directory as if it were a file (which would either fail to
        // open or silently misclassify it as `MediaKind::Other`, dropping it from `playable()`
        // entirely) -- and must use `scan::disc_structure`'s own recursive size, not the directory's
        // own tiny on-disk metadata size that `IndexRecord::fingerprint.size` actually stores for it.
        let d = TempDir::new("scan-indexed-disc");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_2.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VIDEO_TS.IFO", &[0u8; 1_000]);
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        let disc = &s.files[0];
        assert!(disc.path.ends_with("Interstellar (2014)"), "{:?}", disc.path);
        assert_eq!(disc.size, 2_001_000, "must be the recursive disc size, not the dir's own size");
        assert_eq!(disc.parsed.title, "Interstellar");

        // And again on a second, unchanged pass, to prove the reconstruction path (not just the
        // first-probe path) handles a disc structure correctly too.
        let second = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(second.playable().count(), 1, "{:?}", second.files);
        assert_eq!(second.files[0].size, 2_001_000);
    }

    #[test]
    fn scan_indexed_applies_the_limit_and_sample_skip_options_like_a_plain_scan() {
        let d = TempDir::new("scan-indexed-options");
        d.file("Film-sample.mkv", &mkv_bytes());
        d.file("A.mkv", &mkv_bytes());
        d.file("B.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 2, "the sample clip must be skipped by default");
        assert_eq!(s.skipped_samples, 1);

        let limited =
            scan_indexed(&d.0, &db, &ScanOptions { limit: Some(1), ..Default::default() });
        assert_eq!(limited.playable().count(), 1);
        assert!(limited.truncated);
    }

    #[test]
    fn scan_indexed_applies_the_search_option_like_a_plain_scan() {
        let d = TempDir::new("scan-indexed-search");
        d.file("Interstellar (2014).mkv", &mkv_bytes());
        d.file("Arrival (2016).mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(
            &d.0,
            &db,
            &ScanOptions { search: Some("stellar".into()), ..Default::default() },
        );
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Interstellar");
    }

    #[test]
    fn scan_indexed_combines_resume_an_nfo_overlay_and_search_on_the_same_call() {
        // Resume, the NFO overlay, and `--search` each have their own isolated test elsewhere in
        // this file; this one exercises all three together, including the one real ordering
        // dependency between them -- the sidecar overlay is applied per-record, before
        // `scan::apply_options` (and its `--search` filter) ever runs, so a query must be able to
        // match the *overlaid* title, not just the raw filename-derived one it would otherwise
        // never see.
        let d = TempDir::new("nfo-resume-search");
        d.file("Alpha.mkv", &mkv_bytes());
        d.file("Alpha.nfo", b"<movie><title>Stellar Voyage</title></movie>");
        d.file("Beta.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        scan_indexed(&d.0, &db, &ScanOptions::default());
        save_resume_updates(&db, &[(d.0.join("Alpha.mkv"), Some(777.0))]).unwrap();

        // "stellar" matches nothing in Alpha's raw filename -- only the sidecar-overlaid title.
        let opts = ScanOptions { search: Some("stellar".into()), ..Default::default() };
        let s = scan_indexed(&d.0, &db, &opts);
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Stellar Voyage");

        // The resume position saved before the search-filtered call must survive it -- the two
        // features share one index file but must not corrupt one another.
        let resumes = load_resume_positions(&db);
        assert_eq!(resumes.get(&d.0.join("Alpha.mkv")), Some(&777.0));
    }

    #[test]
    fn scan_indexed_falls_back_to_a_plain_scan_when_the_lock_cannot_be_acquired() {
        let d = TempDir::new("scan-indexed-fallback");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let _held = lock_index(&db).unwrap();
        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(
            s.playable().count(),
            1,
            "a busy lock must degrade to a full scan, not an error"
        );
    }

    // -----------------------------------------------------------------------------------------
    // .nfo sidecar overlay -- docs/14 §1.2's local-sidecar-outranks-everything-below-a-lock rule
    // -----------------------------------------------------------------------------------------

    #[test]
    fn scan_indexed_overlays_an_nfo_sidecars_title_and_year_over_the_filename_parse() {
        let d = TempDir::new("nfo-overlay");
        d.file("Movie.mkv", &mkv_bytes());
        d.file("Movie.nfo", b"<movie><title>The Real Title</title><year>1999</year></movie>");
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "The Real Title");
        assert_eq!(s.files[0].parsed.year, Some(1999));
    }

    #[test]
    fn scan_indexed_with_no_sidecar_keeps_the_filename_parsed_title() {
        let d = TempDir::new("nfo-absent");
        d.file("Movie (2020).mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.files[0].parsed.title, "Movie");
        assert_eq!(s.files[0].parsed.year, Some(2020));
    }

    #[test]
    fn scan_indexed_ignores_a_sidecar_with_an_unparseable_year_rather_than_erroring() {
        let d = TempDir::new("nfo-bad-year");
        d.file("Movie.mkv", &mkv_bytes());
        d.file("Movie.nfo", b"<movie><year>unknown</year></movie>");
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(
            s.files[0].parsed.year, None,
            "a non-numeric sidecar year must be dropped, not panic or poison the real parse"
        );
    }

    #[test]
    fn scan_indexed_finds_a_disc_structures_movie_nfo_inside_the_folder() {
        let d = TempDir::new("nfo-disc");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VIDEO_TS.IFO", &[0u8; 1_000]);
        d.file(
            "Interstellar (2014)/movie.nfo",
            b"<movie><title>Interstellar (IMAX Edition)</title></movie>",
        );
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Interstellar (IMAX Edition)");
    }

    #[test]
    fn scan_indexed_finds_a_disc_structures_nfo_sibling_next_to_the_folder() {
        // Kodi's other disc-rip convention: the `.nfo` sits beside the disc structure's folder,
        // same-named, rather than as `movie.nfo` inside it.
        let d = TempDir::new("nfo-disc-sibling");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VIDEO_TS.IFO", &[0u8; 1_000]);
        d.file(
            "Interstellar (2014).nfo",
            b"<movie><title>Interstellar (IMAX Edition)</title></movie>",
        );
        let db = d.0.join(".lumen-index");

        let s = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Interstellar (IMAX Edition)");
    }

    #[test]
    fn scan_indexed_overlays_the_sidecar_again_on_an_unchanged_reindex_pass() {
        // The reconstruction path reads the sidecar on every call, not just the first-probe path --
        // a second, unchanged `Index::reindex` pass must still produce the overlay.
        let d = TempDir::new("nfo-persists");
        d.file("Movie.mkv", &mkv_bytes());
        d.file("Movie.nfo", b"<movie><title>The Real Title</title></movie>");
        let db = d.0.join(".lumen-index");

        scan_indexed(&d.0, &db, &ScanOptions::default());
        let second = scan_indexed(&d.0, &db, &ScanOptions::default());
        assert_eq!(second.files[0].parsed.title, "The Real Title");
    }

    #[test]
    fn read_sidecar_fragment_degrades_gracefully_on_invalid_utf8() {
        let d = TempDir::new("nfo-invalid-utf8");
        let mut bytes = b"<movie><title>".to_vec();
        bytes.push(0xFF);
        bytes.extend_from_slice(b"</title></movie>");
        d.file("Movie.nfo", &bytes);

        // Must not panic; the lossy decode replaces the invalid byte, so the tag is still found.
        // `Movie.mkv` itself need not exist -- `sidecar_nfo_path` only swaps the extension.
        let fragment = read_sidecar_fragment(&d.0.join("Movie.mkv"))
            .expect("the sidecar must still be found and read despite the bad byte");
        assert_eq!(fragment.fields.len(), 1, "{:?}", fragment.fields);
    }

    // -----------------------------------------------------------------------------------------
    // load_resume_positions / save_resume_updates -- the resume slice's own short lock cycles
    // -----------------------------------------------------------------------------------------

    #[test]
    fn save_resume_updates_then_load_resume_positions_round_trips_a_saved_position() {
        let d = TempDir::new("resume-roundtrip");
        let movie = d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");
        run(&d.0, &db).unwrap();

        save_resume_updates(&db, &[(movie.clone(), Some(1_234.5))]).unwrap();

        let positions = load_resume_positions(&db);
        assert_eq!(positions.get(&movie), Some(&1_234.5), "{positions:?}");
    }

    #[test]
    fn save_resume_updates_with_none_clears_a_previously_saved_position() {
        let d = TempDir::new("resume-clear");
        let movie = d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");
        run(&d.0, &db).unwrap();

        save_resume_updates(&db, &[(movie.clone(), Some(500.0))]).unwrap();
        assert!(load_resume_positions(&db).contains_key(&movie));

        save_resume_updates(&db, &[(movie.clone(), None)]).unwrap();
        assert!(
            !load_resume_positions(&db).contains_key(&movie),
            "a None update must clear the position, not leave the old one behind"
        );
    }

    #[test]
    fn load_resume_positions_on_a_library_with_no_resume_data_is_empty() {
        let d = TempDir::new("resume-empty");
        d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");
        run(&d.0, &db).unwrap();

        assert!(load_resume_positions(&db).is_empty());
    }

    #[test]
    fn save_resume_updates_is_a_no_op_on_an_empty_slice() {
        // Must short-circuit before ever touching the lock or the (possibly nonexistent) db file --
        // a `play` run with `track_resume` off produces no updates, and that must never fail.
        let d = TempDir::new("resume-noop");
        let db = d.0.join(".lumen-index");

        assert_eq!(save_resume_updates(&db, &[]), Ok(()));
        assert!(!db.exists());
    }

    #[test]
    fn load_resume_positions_returns_empty_when_the_lock_is_busy() {
        let d = TempDir::new("resume-load-busy");
        let movie = d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");
        run(&d.0, &db).unwrap();
        save_resume_updates(&db, &[(movie, Some(42.0))]).unwrap();

        let _held = lock_index(&db).unwrap();
        assert_eq!(
            load_resume_positions(&db),
            BTreeMap::new(),
            "a busy lock must degrade to no resume data, not block or panic"
        );
    }

    #[test]
    fn save_resume_updates_returns_an_error_when_the_lock_is_busy() {
        let d = TempDir::new("resume-save-busy");
        let movie = d.file("Movie.mkv", &mkv_bytes());
        let db = d.0.join(".lumen-index");
        run(&d.0, &db).unwrap();

        let _held = lock_index(&db).unwrap();
        assert!(
            save_resume_updates(&db, &[(movie, Some(42.0))]).is_err(),
            "unlike every other indexed-mode fallback, a real save failure must be reported, not swallowed"
        );
    }
}
