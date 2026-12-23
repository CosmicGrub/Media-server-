//! Recursive library scan.
//!
//! Walks a directory, decides what each file actually is by reading its first bytes, and parses the
//! name for a title. The output is a playlist and a report — the two things needed to answer "does my
//! collection play?".
//!
//! **Content decides, not the extension.** `lumen_probe::sniff` reads the magic bytes. An extension
//! that disagrees with the content is recorded rather than obeyed: a `.avi` that is really Matroska
//! plays fine and the mismatch is a note, while trusting the extension would have set up the wrong
//! demuxer. The reverse case matters more — a `.mkv` whose bytes are not Matroska is usually a
//! truncated download, and knowing that before playback beats a mystery failure during it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lumen_identity::ContentSketch;
use lumen_match::{EpisodeSpec, ParsedName};
use lumen_model::Container;
use lumen_probe::{Candidate, Confidence, sniff};

/// Bytes read from the head of each file for sniffing.
///
/// Enough for every signature in `lumen_probe::magic` plus the `ftyp` brand list, and small enough
/// that scanning a thousand files over a network share stays interactive.
const HEAD_BYTES: usize = 4096;

/// Directories never worth descending into. Skipped by name at any depth.
///
/// `pub(crate)` so `reindex.rs`'s lightweight candidate walker applies exactly the same skip list
/// rather than maintaining a second one that could drift from this one.
pub(crate) const SKIP_DIRS: &[&str] = &[
    ".git",
    ".svn",
    "node_modules",
    "$RECYCLE.BIN",
    "System Volume Information",
    ".Trash",
    ".Trashes",
    "@eaDir",
    "lost+found",
    "target",
];

/// Directory names that mark a disc structure. `docs/05` §_ (server-library): "Disc structures
/// (`BDMV/`, `VIDEO_TS/`) are recognised as *one item*, not hundreds of `.m2ts` files." Matched
/// case-insensitively, mirroring every other name-based check in this scanner.
const DISC_STRUCTURE_DIRS: &[&str] = &["BDMV", "VIDEO_TS"];

/// Extensions that are sidecar subtitles rather than playable media.
pub(crate) const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "sub", "idx", "vtt", "sup", "smi"];

/// Extensions for audio-only files. Container sniffing cannot tell an audio-only MP4 from a video
/// one without parsing tracks, so the extension is the cheap first pass and mpv corrects it later.
pub(crate) const AUDIO_EXTS: &[&str] =
    &["mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "wma", "alac", "aiff", "ape", "dsf", "wv"];

/// Extensions worth opening even when the bytes are unrecognised.
///
/// Sniffing cannot identify a raw elementary stream or a fragmented segment from its head, and
/// refusing those would violate the "no refusal" guarantee (`docs/11` §G2) at the scan stage — before
/// the player ever gets a chance to try.
pub(crate) const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "wmv", "flv", "webm", "ts", "m2ts", "mts", "mpg", "mpeg",
    "vob", "ogv", "3gp", "divx", "rmvb", "asf", "m2v", "mxf", "iso",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MediaKind {
    Video,
    Audio,
    /// A sidecar subtitle. Not played on its own; attached to its neighbour by mpv's own auto-load.
    Subtitle,
    /// Read as media by neither content nor extension.
    Other,
}

// `PartialEq` is derived (not just `Clone`) so a fresh `Scan` can be compared against a previous one
// by content -- see `remote::server::rescan_library`, which uses exactly this to decide whether a
// rescan actually found anything different before bumping `library_version`. Every field type here
// already derives `PartialEq` for its own crate's reasons (`Container`, `Confidence`, `ContentSketch`,
// `ParsedName`), so this adds nothing new to derive transitively.
#[derive(Debug, Clone, PartialEq)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub size: u64,
    pub extension: Option<String>,
    pub kind: MediaKind,
    /// Best container guess from the file's own bytes, if any signature matched.
    pub container: Option<Container>,
    pub confidence: Option<Confidence>,
    /// Why the container was chosen, carried through for the report.
    pub evidence: Option<&'static str>,
    /// The extension claims one container and the bytes say another.
    pub extension_mismatch: bool,
    /// No signature matched at all. Not a refusal — the player still tries.
    pub unidentified: bool,
    /// Content-derived identity, when `--identify` asked for it.
    ///
    /// Survives rename, move and remount, because it is derived from the bytes rather than the path.
    /// Two files with the same sketch are the same content under different names.
    pub identity: Option<ContentSketch>,
    pub parsed: ParsedName,
}

impl ScannedFile {
    pub fn file_name(&self) -> String {
        self.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
    }

    /// A short human label: the parsed title, with episode numbering when present.
    pub fn label(&self) -> String {
        let mut s = self.parsed.title.clone();
        if s.is_empty() {
            return self.file_name();
        }
        if let Some(y) = self.parsed.year {
            s.push_str(&format!(" ({y})"));
        }
        match &self.parsed.episode {
            Some(EpisodeSpec::SeasonEpisode { season, episodes }) => {
                let eps: Vec<String> = episodes.iter().map(|e| format!("E{e:02}")).collect();
                s.push_str(&format!(" S{season:02}{}", eps.join("-")));
            }
            Some(EpisodeSpec::SeasonOnly { season }) => s.push_str(&format!(" S{season:02}")),
            Some(EpisodeSpec::Absolute(n)) => {
                if let Some(first) = n.first() {
                    s.push_str(&format!(" #{first}"));
                }
            }
            Some(EpisodeSpec::Date { year, month, day }) => {
                s.push_str(&format!(" {year}-{month:02}-{day:02}"));
            }
            None => {}
        }
        s
    }

    /// Notes worth showing next to this file in the report.
    pub fn notes(&self) -> Vec<String> {
        let mut n = Vec::new();
        if self.extension_mismatch {
            n.push(format!(
                "extension says .{} but the bytes are {:?}",
                self.extension.as_deref().unwrap_or("?"),
                self.container.expect("a mismatch requires a sniffed container")
            ));
        }
        if self.unidentified && self.kind != MediaKind::Subtitle {
            n.push("no container signature matched; the player will still try it".into());
        }
        if self.parsed.is_sample {
            n.push("looks like a sample clip".into());
        }
        if self.parsed.title.is_empty() {
            n.push("no title could be parsed from the name".into());
        }
        // A "video" file this small is nearly always a stub, a failed download, or a trailer that
        // slipped past the sample check. Worth a note, never a reason to skip.
        if self.kind == MediaKind::Video && self.size > 0 && self.size < 1_000_000 {
            n.push(format!("only {} KiB — likely truncated or a stub", self.size / 1024));
        }
        if self.size == 0 {
            n.push("zero bytes".into());
        }
        n
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanOptions {
    /// Compute a content-derived identity for each playable file, which finds duplicates.
    ///
    /// Off by default because it is real I/O: the sniffer reads 4 KiB per file, and a sketch reads
    /// up to 3 MiB. Across five thousand files that is 15 GiB rather than 20 MiB, which over a
    /// network share is the difference between seconds and an afternoon.
    pub identify: bool,
    /// Include files that parse as sample clips.
    pub include_samples: bool,
    /// Stop after this many playable files. `None` for no limit.
    pub limit: Option<usize>,
    /// Maximum directory depth. `None` for unlimited.
    pub max_depth: Option<usize>,
    /// Keep only files [`matches_query`] accepts against this. `None` (the default) keeps
    /// everything, the same as an explicit empty string would.
    pub search: Option<String>,
}

// `PartialEq`, for the same reason `ScannedFile` above derives it -- `rescan_library` compares a
// whole fresh `Scan` against the previous one by content, the same style `SharedState::publish`
// already uses to decide whether a `PlaybackState` actually changed before bumping its own version.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scan {
    pub files: Vec<ScannedFile>,
    /// Directories that could not be read, with the reason. Recorded rather than fatal: one
    /// unreadable folder must not abort a scan of a whole library.
    pub unreadable: Vec<(PathBuf, String)>,
    pub skipped_samples: usize,
    /// True when `limit` cut the scan short, so the report can say so instead of implying the
    /// library ends here.
    pub truncated: bool,
}

impl Scan {
    pub fn playable(&self) -> impl Iterator<Item = &ScannedFile> {
        self.files.iter().filter(|f| matches!(f.kind, MediaKind::Video | MediaKind::Audio))
    }

    pub fn subtitles(&self) -> impl Iterator<Item = &ScannedFile> {
        self.files.iter().filter(|f| f.kind == MediaKind::Subtitle)
    }
}

fn lower_ext(path: &Path) -> Option<String> {
    path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase())
}

/// The container an extension implies, for the mismatch check.
///
/// Only unambiguous extensions are listed. `.ts` is deliberately absent — it is MPEG-TS to a media
/// library and TypeScript to a source tree, and a mismatch warning on either would be noise.
fn container_for_ext(ext: &str) -> Option<Container> {
    Some(match ext {
        "mkv" => Container::Matroska,
        "webm" => Container::WebM,
        "mp4" | "m4v" | "mov" => Container::Mp4,
        "avi" => Container::Avi,
        "wmv" | "asf" => Container::Asf,
        "flv" => Container::Flv,
        "ogv" => Container::Ogg,
        _ => return None,
    })
}

/// Do a sniffed container and an extension-implied one describe the same file?
///
/// Deliberately lenient about families. MP4, QuickTime and fragmented MP4 share a byte structure and
/// the same demuxer opens all three, so `.mov` holding a fragmented MP4 is not worth a warning; WebM
/// is a Matroska profile, so a `.mkv` sniffed as WebM is correct rather than mismatched. Warning on
/// those would bury the mismatch that matters — a `.mkv` that is really an HTML error page.
fn same_family(a: Container, b: Container) -> bool {
    use Container as C;
    if a == b {
        return true;
    }
    let isobmff = |c: C| matches!(c, C::Mp4 | C::FragmentedMp4);
    let matroska = |c: C| matches!(c, C::Matroska | C::WebM);
    (isobmff(a) && isobmff(b)) || (matroska(a) && matroska(b))
}

fn read_head(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; HEAD_BYTES];
    let n = f.read(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Build the single [`ScannedFile`] representing a disc structure, from the folder it was found in
/// (`title_dir`, whose name is what a real rip is conventionally named after) and the `BDMV`/
/// `VIDEO_TS` marker directory itself (`disc_dir`, used only for its total size).
///
/// `pub(crate)` so `reindex.rs`'s candidate-path classification can build the identical one-item
/// result for the synthesized "one candidate per disc structure" path `walk_candidates` emits,
/// rather than a second, drifting copy of this logic.
pub(crate) fn disc_structure(title_dir: &Path, disc_dir: &Path) -> ScannedFile {
    let name = title_dir.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    ScannedFile {
        path: title_dir.to_path_buf(),
        size: dir_total_size(disc_dir),
        extension: None,
        kind: MediaKind::Video,
        container: Some(Container::DiscStructure),
        confidence: Some(Confidence::Certain),
        evidence: Some("BDMV/VIDEO_TS directory structure"),
        extension_mismatch: false,
        unidentified: false,
        // A disc structure has no single byte stream to sketch; content identity for it is out of
        // scope here regardless of `--identify`.
        identity: None,
        parsed: lumen_match::parse(&name),
    }
}

/// Sum of file sizes under `path`, recursively. Best-effort: an unreadable entry contributes 0
/// rather than aborting the sum, the same "one bad folder must not sink the scan" stance `walk`
/// itself takes.
fn dir_total_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else { return 0 };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total += dir_total_size(&entry.path());
        } else if let Ok(m) = entry.metadata() {
            total += m.len();
        }
    }
    total
}

/// Content identity for one file.
///
/// Failure is `None` rather than an error: a file the sketch cannot read is still a file the player
/// should try, and losing the whole scan over one unreadable item would be the wrong trade.
fn sketch(path: &Path, size: u64) -> Option<ContentSketch> {
    let mut f = std::fs::File::open(path).ok()?;
    lumen_identity::sketch_reader(&mut f, size).ok()
}

/// `pub(crate)` so `reindex.rs` can reuse the exact same sniff/parse/sketch logic as the probe step
/// of an incremental reindex, rather than a second, drifting copy of it.
pub(crate) fn classify(path: &Path, size: u64, identify: bool) -> ScannedFile {
    let ext = lower_ext(path);
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let parsed = lumen_match::parse(&name);

    let is_subtitle = ext.as_deref().is_some_and(|e| SUBTITLE_EXTS.contains(&e));
    // Sniffing a subtitle is pointless — they have no container magic — and reading the head of
    // every .srt in a large library is real time on a network share.
    let candidates: Vec<Candidate> = if is_subtitle {
        Vec::new()
    } else {
        read_head(path).map(|h| sniff(&h)).unwrap_or_default()
    };

    // `sniff` always ends its list with a `Weak` raw-elementary-stream fallback, because the demuxer
    // is entitled to try that on anything. For classification it means the opposite of a match:
    // treating it as identification would make every text file in the tree a video.
    //
    // `find` rather than `max_by_key`: `sniff` returns candidates strongest-first and breaks ties in
    // a meaningful order, and `max_by_key` returns the *last* maximum, which quietly reversed that.
    // It cost every WebM file its identity — WebM and Matroska both match the EBML magic with equal
    // confidence, and the tie went to the wrong one.
    let best = candidates.iter().find(|c| c.confidence > Confidence::Weak);
    let container = best.map(|c| c.container);
    let ext_container = ext.as_deref().and_then(container_for_ext);

    // Only a confident sniff may contradict an extension. A `Weak` candidate is itself derived from
    // guesswork, and letting it raise a mismatch would flag files that are perfectly fine.
    let extension_mismatch = match (container, ext_container, best.map(|c| c.confidence)) {
        (Some(sniffed), Some(claimed), Some(Confidence::Certain | Confidence::Probable)) => {
            !same_family(sniffed, claimed)
        }
        _ => false,
    };

    let kind = if is_subtitle {
        MediaKind::Subtitle
    } else if ext.as_deref().is_some_and(|e| AUDIO_EXTS.contains(&e)) {
        MediaKind::Audio
    } else if container.is_some() || ext.as_deref().is_some_and(|e| VIDEO_EXTS.contains(&e)) {
        MediaKind::Video
    } else {
        MediaKind::Other
    };

    // Only for things that will be played. Sketching a sidecar subtitle costs a read and answers a
    // question nobody asked.
    let identity = (identify && matches!(kind, MediaKind::Video | MediaKind::Audio) && size > 0)
        .then(|| sketch(path, size))
        .flatten();

    ScannedFile {
        path: path.to_path_buf(),
        size,
        extension: ext,
        kind,
        container,
        confidence: best.map(|c| c.confidence),
        evidence: best.map(|c| c.evidence),
        extension_mismatch,
        unidentified: container.is_none(),
        identity,
        parsed,
    }
}

/// Files that share a content identity: the same bytes under different names.
///
/// Returns groups of two or more indices into `scan.files`. A real library accumulates these — the
/// same film downloaded twice, or kept at two qualities — and they are invisible to any check based
/// on filename, which is exactly why they accumulate.
pub fn duplicate_groups(scan: &Scan) -> Vec<Vec<usize>> {
    let mut by_id: BTreeMap<u128, Vec<usize>> = BTreeMap::new();
    for (i, f) in scan.files.iter().enumerate() {
        if let Some(id) = f.identity {
            by_id.entry(id.0).or_default().push(i);
        }
    }
    let mut groups: Vec<Vec<usize>> = by_id.into_values().filter(|g| g.len() > 1).collect();
    // Largest group first: the worst offender is the one worth acting on.
    groups.sort_by_key(|g| std::cmp::Reverse(g.len()));
    groups
}

/// Confirm a candidate duplicate group is genuinely byte-identical, not merely sketch-equal.
///
/// `duplicate_groups` is fast on purpose: it trusts `lumen_identity`'s sampled sketch (head, middle,
/// tail — 3 MiB regardless of file size) rather than reading every file in full. That sketch's own
/// documentation is explicit that a same-length, different-content collision at those three sampled
/// regions is "implausible in practice," not impossible — and this report tells a person "same bytes
/// under different names," a strong enough claim that "implausible" is not the bar for it. This is the
/// full read that actually earns that claim, and it only ever runs on files a sketch already flagged as
/// candidates — a handful of files, not the whole library — so it does not undo the sampling's own cost
/// savings.
///
/// Returns `Ok(true)` only if every file in `paths` is byte-for-byte identical to the first. A read
/// failure on any file — permissions, the file having moved again since the scan — is reported as
/// `Err` rather than silently treated as "not a duplicate", since that is not evidence either way.
pub fn verify_duplicate_group(paths: &[&Path]) -> std::io::Result<bool> {
    let Some((first, rest)) = paths.split_first() else { return Ok(true) };
    for other in rest {
        if !same_bytes(first, other)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_bytes(a: &Path, b: &Path) -> std::io::Result<bool> {
    let mut fa = std::fs::File::open(a)?;
    let mut fb = std::fs::File::open(b)?;
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    const CHUNK: usize = 256 * 1024;
    let mut ba = vec![0u8; CHUNK];
    let mut bb = vec![0u8; CHUNK];
    loop {
        let na = read_full(&mut fa, &mut ba)?;
        let nb = read_full(&mut fb, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

/// Fill `buf` as far as the reader has bytes left, looping on short reads the way a pipe or a network
/// share can produce them. Mirrors `lumen_identity`'s own `read_up_to` so the two crates' streaming
/// reads behave identically rather than by two slightly different conventions.
fn read_full<R: std::io::Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Case-insensitive substring match over a file's label and path -- the one definition of "matched"
/// shared by `--search` (`scan`/`items`/`play`/`test`, via [`apply_options`] and [`scan`]'s own
/// post-walk filtering) and `remote::server`'s `ClientMessage::Search` dispatch arm, so a CLI search
/// and a paired-client search agree on what counts as a match rather than drifting into two
/// independently-maintained definitions of the same idea. Mirrors `dlna.rs`'s own
/// `SearchCriteria::TitleContains` case. Extended to the path as well as the title -- searching by
/// folder name ("the office") is exactly as legitimate as searching by parsed title, and the title
/// alone would miss it. An empty query matches everything, the same "no criteria narrows it"
/// behaviour `MatchAll` gives DLNA's own browse-shaped search.
pub(crate) fn matches_query(title: &str, path: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let needle = query.to_ascii_lowercase();
    title.to_ascii_lowercase().contains(&needle) || path.to_ascii_lowercase().contains(&needle)
}

/// Keep at most `limit` playable files, leaving every non-playable one (a subtitle, an "Other")
/// untouched and uncounted -- a limit caps how much gets *played*, not how many sidecar files tag
/// along with what did. Sets `s.truncated` when it actually had to cut something, so a report can say
/// so rather than imply the library ends here. Shared by [`scan`]'s own post-walk step and
/// [`apply_options`]: both apply it at the same point (after sample-skip and `--search`, over an
/// already-fully-built file list), so there is nothing walk-order-dependent about it to keep separate
/// the way sample-skip is (see [`apply_options`]'s own doc comment for why *that* one stays inline in
/// `walk()` rather than being shared here too).
fn apply_limit(s: &mut Scan, limit: Option<usize>) {
    let Some(limit) = limit else { return };
    let mut kept = 0usize;
    let mut truncated = false;
    s.files.retain(|f| {
        if !matches!(f.kind, MediaKind::Video | MediaKind::Audio) {
            return true;
        }
        if kept < limit {
            kept += 1;
            true
        } else {
            truncated = true;
            false
        }
    });
    s.truncated = truncated;
}

/// Apply `opts`'s sample-skip, `--search`, and `--limit` rules to an already-built [`Scan`] -- the
/// same three post-walk policies [`scan`]'s own `walk`/search-filter/limit-trim apply, but over a
/// `Scan` built by reconstructing already-known records (`reindex::scan_indexed`) rather than by
/// walking the filesystem directly, so there is no `walk` call for those rules to live inside this
/// time.
///
/// Deliberately a small, separate function rather than something refactored out of `scan()` itself
/// and shared for *every* rule: `walk()` applies its own sample-skip inline, file by file, during the
/// recursive descent, and reshaping that to funnel through a shared post-filter would touch the
/// internals of a function this crate already has an exhaustive, passing test suite for, for no
/// benefit beyond avoiding a ~10-line duplicate of one straightforward retain-and-count rule. `--search`
/// and `--limit` have no such excuse -- both already run as standalone, walk-independent post-filters
/// in `scan()` too, so they're shared outright: `--search` via [`matches_query`], `--limit` via
/// [`apply_limit`].
///
/// `--search` is applied *before* `--limit`, in both this function and [`scan`]'s own post-walk
/// block: a limit caps how many *matching* files are kept, not how many files are walked before a
/// match is even looked for, which is the only reading of "search this many, limited to N" a user
/// combining both flags could mean.
pub(crate) fn apply_options(mut s: Scan, opts: &ScanOptions) -> Scan {
    if !opts.include_samples {
        let before = s.files.len();
        s.files.retain(|f| !f.parsed.is_sample);
        s.skipped_samples += before - s.files.len();
    }
    if let Some(query) = &opts.search {
        s.files.retain(|f| matches_query(&f.label(), &f.path.to_string_lossy(), query));
    }
    apply_limit(&mut s, opts.limit);
    s
}

/// Walk `roots` and classify everything found.
///
/// A file given directly on the command line is classified whatever it looks like — an explicit
/// argument is an instruction, not a suggestion, and second-guessing it is how a player ends up
/// refusing to open something the user can see is there.
///
/// `opts.search`, when set, is applied right after the walk and before `opts.limit` -- the same
/// ordering [`apply_options`] uses for the indexed path, so `--search` plus `--limit` together always
/// mean "the first N matches", never "search within the first N files found".
pub fn scan(roots: &[PathBuf], opts: &ScanOptions) -> Scan {
    let mut out = Scan::default();
    for root in roots {
        match std::fs::metadata(root) {
            Ok(m) if m.is_file() => {
                let mut f = classify(root, m.len(), opts.identify);
                if f.kind == MediaKind::Other {
                    f.kind = MediaKind::Video;
                }
                out.files.push(f);
            }
            Ok(_) => walk(root, 0, opts, &mut out),
            Err(e) => out.unreadable.push((root.clone(), e.to_string())),
        }
    }

    // Sort so a scan of the same library twice produces the same playlist. Directory iteration order
    // is not defined by any filesystem, and an unstable playlist makes two runs incomparable.
    out.files.sort_by(|a, b| a.path.cmp(&b.path));

    if let Some(query) = &opts.search {
        out.files.retain(|f| matches_query(&f.label(), &f.path.to_string_lossy(), query));
    }

    apply_limit(&mut out, opts.limit);
    out
}

fn walk(dir: &Path, depth: usize, opts: &ScanOptions, out: &mut Scan) {
    if opts.max_depth.is_some_and(|d| depth > d) {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            // An unreadable folder is recorded and stepped over. Aborting the whole scan because one
            // directory denied permission would be the wrong trade every time.
            out.unreadable.push((dir.to_path_buf(), e.to_string()));
            return;
        }
    };

    // Computed once per directory, before the loop below sees any of its entries, rather than
    // inline per-entry: a title directory holding both a `BDMV` and a `VIDEO_TS` side by side
    // (unusual, but not ruled out by anything here) must still become exactly one record, sharing
    // the same deterministic winner -- `DISC_STRUCTURE_DIRS`'s own declared order, not `read_dir`'s
    // platform-dependent iteration order -- that `disc_structure_marker` already picks for
    // `walk_candidates`'s equivalent path. Picking per-entry as each marker was reached used to let
    // every marker found add its own record, all sharing one path with different sizes.
    let disc_marker = disc_structure_marker(dir);

    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        // `file_type` does not follow symlinks, which is what stops a link pointing at an ancestor
        // from walking the scan into an infinite loop.
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) || name.starts_with('.') {
                continue;
            }
            // A disc structure is one playable item, not a pile of `.m2ts`/`.vob` fragments. The
            // title lives on `dir` (the folder a real rip is conventionally named after), not on
            // `BDMV`/`VIDEO_TS` itself, so the synthesized entry points at the parent and the whole
            // subtree is skipped rather than walked file by file.
            if DISC_STRUCTURE_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                if disc_marker.as_deref() == Some(path.as_path()) {
                    out.files.push(disc_structure(dir, &path));
                }
                continue;
            }
            walk(&path, depth + 1, opts, out);
            continue;
        }
        if name.starts_with('.') {
            continue;
        }

        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let f = classify(&path, size, opts.identify);
        if f.kind == MediaKind::Other {
            continue;
        }
        if f.parsed.is_sample && !opts.include_samples {
            out.skipped_samples += 1;
            continue;
        }
        out.files.push(f);
    }
}

/// Every path under `roots` that is plausibly worth indexing, discovered by extension alone --
/// deliberately not the full content-sniffed `MediaKind` decision `classify` makes.
///
/// This is `reindex.rs`'s cheap pre-pass: enumerating candidates costs one `read_dir` walk, no file
/// content read. The real, content-sniffed classification (and its cost -- a magic-byte read, and for
/// `--identify`, up to a 3 MiB content sketch) only happens inside `classify`, called for a path from
/// `reindex.rs` *only* when `lumen_index::Index::reindex` says the path is new or changed.
///
/// **Known limitation, stated rather than hidden**: a file with a missing or wrong extension that
/// `classify`'s content-sniffing would still recognise (this scanner's own `MediaKind` decision is
/// explicitly content-first, never extension-first, for exactly this reason) is invisible to this
/// candidate pass and so never enters the index. That is a real, narrower guarantee than `docs/11`'s
/// G0 for playback -- G0 is unaffected, since a file `lumen play`/`scan` finds directly is still
/// classified by content as always; this limitation is specific to what an *incremental index* will
/// discover on its own without ever having probed the file at all once before.
pub(crate) fn candidate_paths(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        match std::fs::metadata(root) {
            Ok(m) if m.is_file() => {
                if is_candidate_extension(root) {
                    out.push(root.clone());
                }
            }
            Ok(_) => walk_candidates(root, &mut out),
            Err(_) => {} // unreadable roots are the caller's problem to report; this pass just skips them
        }
    }
    out.sort();
    // A title directory holding more than one disc-structure marker (e.g. both `BDMV` and
    // `VIDEO_TS` side by side -- unusual, but not something `walk`'s own equivalent branch rules
    // out either) would otherwise push the same parent path twice.
    out.dedup();
    out
}

fn is_candidate_extension(path: &Path) -> bool {
    let Some(ext) = lower_ext(path) else { return false };
    let ext = ext.as_str();
    VIDEO_EXTS.contains(&ext) || AUDIO_EXTS.contains(&ext) || SUBTITLE_EXTS.contains(&ext)
}

/// If `dir` is itself a disc-structure "title" directory -- i.e. it directly contains a `BDMV`/
/// `VIDEO_TS` marker subdirectory -- returns that marker subdirectory's path.
///
/// `pub(crate)` for two callers that both need the exact same answer `walk`'s own disc-structure
/// branch acts on: `reindex.rs`'s candidate classification, to recognise the synthesized "one
/// candidate per disc structure" path [`walk_candidates`] emits (the parent, not any of the
/// fragment files inside) and build the same single [`ScannedFile`] rather than trying to sniff the
/// directory itself as if it were a file; and `walk` itself, so a title directory holding both a
/// `BDMV` and a `VIDEO_TS` at once (not how a real disc rip is ever organised, but not ruled out by
/// anything here) still produces exactly one record for that path -- `lumen-index`'s `IndexRecord`
/// is fundamentally one-per-path, so two would already collide there even before reaching it.
/// Checked in [`DISC_STRUCTURE_DIRS`]'s own declared order (`BDMV` before `VIDEO_TS`) rather than
/// `read_dir`'s platform-dependent iteration order, so which one wins is at least a fixed,
/// reproducible choice rather than a race -- and the same choice everywhere this is asked.
pub(crate) fn disc_structure_marker(dir: &Path) -> Option<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().collect();
    for marker in DISC_STRUCTURE_DIRS {
        for entry in &entries {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() && entry.file_name().to_string_lossy().eq_ignore_ascii_case(marker) {
                return Some(entry.path());
            }
        }
    }
    None
}

fn walk_candidates(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) || name.starts_with('.') {
                continue;
            }
            // Mirrors `walk`'s own disc-structure branch exactly: the marker directory is never
            // descended into file by file. The single candidate emitted is its parent (`dir`),
            // which `disc_structure_marker` turns back into the identical one-item `ScannedFile`
            // once `reindex.rs` decides this candidate is due for classification.
            if DISC_STRUCTURE_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                out.push(dir.to_path_buf());
                continue;
            }
            walk_candidates(&path, out);
            continue;
        }
        if name.starts_with('.') {
            continue;
        }
        if is_candidate_extension(&path) {
            out.push(path);
        }
    }
}

/// One logical item — a film, or one season of a show — with the files that make it up.
#[derive(Debug, Clone)]
pub struct Item {
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<u16>,
    pub files: Vec<usize>,
}

/// Group scanned files into logical items.
///
/// This is what turns a pile of paths into a collection view. Films key on title and year; episodes
/// key on title and season so a season lists as one item rather than twenty-four.
pub fn group(scan: &Scan) -> Vec<Item> {
    let mut map: BTreeMap<(String, Option<u16>, Option<u16>), Item> = BTreeMap::new();
    for (i, f) in scan.files.iter().enumerate() {
        if !matches!(f.kind, MediaKind::Video | MediaKind::Audio) {
            continue;
        }
        let season = match &f.parsed.episode {
            Some(
                EpisodeSpec::SeasonEpisode { season, .. } | EpisodeSpec::SeasonOnly { season },
            ) => Some(*season),
            _ => None,
        };
        let title = if f.parsed.title.is_empty() { f.file_name() } else { f.parsed.title.clone() };
        // A series keys on title and season alone. Episode filenames often carry the *episode's* air
        // year, so including the year would scatter one season across several items.
        let year = if season.is_some() { None } else { f.parsed.year };
        let key = (title.to_ascii_lowercase(), year, season);
        map.entry(key)
            .or_insert_with(|| Item { title, year, season, files: Vec::new() })
            .files
            .push(i);
    }
    map.into_values().collect()
}

/// Playlist order: series by season and episode, films by title, parts in order.
///
/// Returns indices into `scan.files`. Sorting by path alone would interleave a show's specials with
/// its episodes and play `Part 10` before `Part 2`.
pub fn playlist_order(scan: &Scan) -> Vec<usize> {
    let mut idx: Vec<usize> = scan
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| matches!(f.kind, MediaKind::Video | MediaKind::Audio))
        .map(|(i, _)| i)
        .collect();

    idx.sort_by(|&a, &b| {
        let (fa, fb) = (&scan.files[a], &scan.files[b]);
        let key = |f: &ScannedFile| {
            let (season, episode) = match &f.parsed.episode {
                Some(EpisodeSpec::SeasonEpisode { season, episodes }) => {
                    (i64::from(*season), episodes.first().map_or(0, |e| i64::from(*e)))
                }
                Some(EpisodeSpec::SeasonOnly { season }) => (i64::from(*season), -1),
                Some(EpisodeSpec::Absolute(n)) => {
                    (0, n.first().map_or(0, |v| i64::from(*v).min(i64::from(u32::MAX))))
                }
                // A dated episode sorts chronologically among its siblings.
                Some(EpisodeSpec::Date { year, month, day }) => {
                    (i64::from(*year), i64::from(*month) * 100 + i64::from(*day))
                }
                None => (-1, -1),
            };
            (
                f.parsed.title.to_ascii_lowercase(),
                season,
                episode,
                i64::from(f.parsed.part.unwrap_or(0)),
            )
        };
        key(fa).cmp(&key(fb)).then_with(|| fa.path.cmp(&fb.path))
    });
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A directory that deletes itself. No tempfile crate, and a test that leaks directories into
    /// the user's tree is its own bug.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            // The address of a local is unique among concurrently-running tests in one process, and
            // the pid separates test binaries. No clock needed, so the name is reproducible enough
            // to debug and unique enough not to collide.
            let anchor = 0u8;
            let dir = std::env::temp_dir().join(format!(
                "lumen-scan-{tag}-{}-{:x}",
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
            let mut f = std::fs::File::create(&p).unwrap();
            f.write_all(bytes).unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Bytes that sniff as Matroska: the EBML magic, padded so size heuristics do not fire.
    fn mkv_bytes() -> Vec<u8> {
        let mut v = vec![0x1A, 0x45, 0xDF, 0xA3];
        v.extend(std::iter::repeat_n(0u8, 2_000_000));
        v
    }

    /// Bytes that sniff as ISOBMFF: `ftyp` at offset 4 with an `isom` brand.
    fn mp4_bytes() -> Vec<u8> {
        let mut v = vec![0x00, 0x00, 0x00, 0x18];
        v.extend_from_slice(b"ftypisom\x00\x00\x02\x00isomiso2");
        v.extend(std::iter::repeat_n(0u8, 2_000_000));
        v
    }

    #[test]
    fn a_library_tree_is_walked_and_classified() {
        let d = TempDir::new("tree");
        d.file("Movies/Arrival (2016) 2160p BluRay x265.mkv", &mkv_bytes());
        d.file("Shows/Chernobyl/Season 01/Chernobyl.S01E03.1080p.mkv", &mkv_bytes());
        d.file("Shows/Chernobyl/Season 01/Chernobyl.S01E03.eng.srt", b"1\n00:00:01,000 --> x\n");
        d.file("Movies/notes.txt", b"not media");

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(s.playable().count(), 2, "{:?}", s.files);
        assert_eq!(s.subtitles().count(), 1);
        assert!(!s.files.iter().any(|f| f.file_name() == "notes.txt"), "a .txt is not media");

        let arrival = s.files.iter().find(|f| f.parsed.title.contains("Arrival")).unwrap();
        assert_eq!(arrival.parsed.year, Some(2016));
        assert_eq!(arrival.container, Some(Container::Matroska));
        assert_eq!(arrival.kind, MediaKind::Video);
    }

    #[test]
    fn content_decides_when_the_extension_disagrees() {
        // The case that matters: a `.mkv` whose bytes are not Matroska is usually a failed download,
        // and finding that at scan time beats a mystery failure mid-playback.
        let d = TempDir::new("mismatch");
        d.file("Film.mkv", &mp4_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let f = &s.files[0];
        assert_eq!(f.container, Some(Container::Mp4));
        assert!(f.extension_mismatch);
        assert!(f.notes().iter().any(|n| n.contains("extension says")), "{:?}", f.notes());
    }

    #[test]
    fn related_container_families_are_not_reported_as_mismatches() {
        // A `.mov` holding a fragmented MP4 opens with the same demuxer, and warning about it would
        // bury the mismatch that actually means something.
        assert!(same_family(Container::Mp4, Container::FragmentedMp4));
        assert!(same_family(Container::Matroska, Container::WebM));
        assert!(!same_family(Container::Matroska, Container::Mp4));
        assert!(!same_family(Container::Avi, Container::Mp4));
    }

    #[test]
    fn a_webm_file_keeps_its_own_identity_rather_than_being_called_matroska() {
        // WebM and Matroska share the EBML magic and are separated only by the header's `DocType`,
        // so both come back with equal confidence and the tie-break decides. It used to go the wrong
        // way, and the cost was not cosmetic: a browser opens WebM and cannot open Matroska, so
        // every `.webm` in a library was reported as needing a remux it does not need.
        let d = TempDir::new("webm");
        let mut bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x87, 0x42, 0x82, 0x84];
        bytes.extend_from_slice(b"webm");
        bytes.extend(std::iter::repeat_n(0u8, 100_000));
        d.file("Doc.2012.720p.WEBRip.VP9.webm", &bytes);

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let f = &s.files[0];
        assert_eq!(f.container, Some(Container::WebM));
        assert!(!f.extension_mismatch);
    }

    #[test]
    fn an_unidentifiable_file_with_a_media_extension_is_still_offered() {
        // Refusing at scan time would break the "no refusal" guarantee before the player ever tried.
        // Plenty of real media has no signature: raw elementary streams, and any file whose header
        // was lost. A media extension is enough reason to hand it to the demuxer.
        let d = TempDir::new("unknown");
        d.file("recovered-stream.mkv", &[0x5Au8; 4096]);
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let f = &s.files[0];
        assert!(f.unidentified, "nothing should have matched these bytes");
        assert_eq!(f.kind, MediaKind::Video, "a media extension is enough to try");
        assert!(f.notes().iter().any(|n| n.contains("will still try")), "{:?}", f.notes());
    }

    #[test]
    fn a_transport_stream_is_recognised_from_its_sync_bytes() {
        // MPEG-TS has no magic sequence — it is the 0x47 sync byte recurring every 188 bytes. Broadcast
        // captures and Blu-ray rips are full of these, so failing to recognise one would be a large
        // hole in a library scan.
        let d = TempDir::new("ts");
        let mut bytes = vec![0u8; 188 * 12];
        for i in 0..12 {
            bytes[i * 188] = 0x47;
        }
        d.file("capture.ts", &bytes);
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(s.files[0].container, Some(Container::MpegTs), "{:?}", s.files[0]);
    }

    #[test]
    fn a_text_file_is_not_media_even_though_the_demuxer_would_try_it() {
        // `sniff` ends every list with a weak "try it as a raw stream" fallback, because the demuxer
        // is entitled to attempt that on anything. Reading it as identification would put every
        // README in the library into the playlist.
        let d = TempDir::new("text");
        d.file("notes.txt", b"not media at all");
        d.file("readme", b"also not media");
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(s.playable().count(), 0, "{:?}", s.files);
    }

    #[test]
    fn hidden_and_junk_directories_are_skipped() {
        let d = TempDir::new("junk");
        d.file(".hidden/Film.mkv", &mkv_bytes());
        d.file("node_modules/Film.mkv", &mkv_bytes());
        d.file("@eaDir/Film.mkv", &mkv_bytes());
        d.file("Real/Film.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(
            s.playable().count(),
            1,
            "{:?}",
            s.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_video_ts_folder_is_one_item_not_a_pile_of_vobs() {
        // docs/05 §_ (server-library): recognised as *one item*, not hundreds of `.m2ts`/`.vob`
        // files. A real DVD rip splits a single title across several VOBs at the old FAT32 limit.
        let d = TempDir::new("videots");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_2.VOB", &[0u8; 1_000_000]);
        d.file("Interstellar (2014)/VIDEO_TS/VIDEO_TS.IFO", &[0u8; 1_000]);

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(
            s.playable().count(),
            1,
            "{:?}",
            s.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );

        let disc = &s.files[0];
        assert!(disc.path.ends_with("Interstellar (2014)"), "{:?}", disc.path);
        assert_eq!(disc.container, Some(Container::DiscStructure));
        assert_eq!(disc.confidence, Some(Confidence::Certain));
        assert_eq!(disc.kind, MediaKind::Video);
        assert!(!disc.unidentified);
        assert_eq!(disc.parsed.title, "Interstellar");
        assert_eq!(disc.parsed.year, Some(2014));
        assert_eq!(disc.size, 2_001_000, "sums every file under the disc structure");
    }

    #[test]
    fn a_title_holding_both_disc_markers_at_once_is_still_only_one_item() {
        // Not how a real disc rip is ever organised, but `walk` used to emit one full record per
        // marker it found rather than per title directory: a BDMV and a VIDEO_TS side by side used
        // to become two records sharing this same path, with different sizes, rather than the one
        // record `disc_structure_marker`'s own documented tie-break (BDMV before VIDEO_TS) picks.
        let d = TempDir::new("two-disc-markers");
        d.file("Both (2014)/BDMV/STREAM/00000.m2ts", &[0u8; 3_000_000]);
        d.file("Both (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 1_000_000]);

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(
            s.playable().count(),
            1,
            "a title dir with both markers must still be exactly one item: {:?}",
            s.files.iter().map(|f| (&f.path, f.size)).collect::<Vec<_>>()
        );

        let disc = &s.files[0];
        assert!(disc.path.ends_with("Both (2014)"), "{:?}", disc.path);
        assert_eq!(disc.container, Some(Container::DiscStructure));
        // BDMV wins the tie-break, so the size is BDMV's alone, not VIDEO_TS's and not their sum.
        assert_eq!(disc.size, 3_000_000);
    }

    #[test]
    fn disc_structure_marker_picks_bdmv_over_video_ts_deterministically_when_both_are_present() {
        // Both markers under one title directory is not how a real disc rip is ever organised, but
        // `disc_structure_marker` must still pick the same one every time rather than whichever
        // `read_dir` happens to yield first on a given platform -- see its own doc comment.
        let d = TempDir::new("both-markers");
        d.file("Weird Disc/BDMV/STREAM/00000.m2ts", &[0u8; 300_000]);
        d.file("Weird Disc/VIDEO_TS/VTS_01_1.VOB", &[0u8; 200_000]);
        let title_dir = d.0.join("Weird Disc");

        for _ in 0..20 {
            let marker = disc_structure_marker(&title_dir).expect("a marker must be found");
            assert!(marker.ends_with("BDMV"), "{:?}", marker);
        }
    }

    #[test]
    fn a_bdmv_folder_is_also_recognised_case_insensitively() {
        let d = TempDir::new("bdmv");
        d.file("Some Movie/bdmv/STREAM/00000.m2ts", &[0u8; 500_000]);
        d.file("Some Movie/bdmv/PLAYLIST/00000.mpls", &[0u8; 200]);

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(s.playable().count(), 1);
        let disc = &s.files[0];
        assert!(disc.path.ends_with("Some Movie"), "{:?}", disc.path);
        assert_eq!(disc.container, Some(Container::DiscStructure));
    }

    #[test]
    fn a_regular_library_next_to_a_disc_structure_is_unaffected() {
        let d = TempDir::new("mixed");
        d.file("Interstellar (2014)/VIDEO_TS/VTS_01_1.VOB", &[0u8; 100_000]);
        d.file("Arrival (2016).mkv", &mkv_bytes());

        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(
            s.playable().count(),
            2,
            "{:?}",
            s.files.iter().map(|f| &f.path).collect::<Vec<_>>()
        );
        assert!(s.files.iter().any(|f| f.container == Some(Container::DiscStructure)));
        assert!(s.files.iter().any(|f| f.container == Some(Container::Matroska)));
    }

    #[test]
    fn samples_are_skipped_by_default_and_counted() {
        let d = TempDir::new("samples");
        d.file("Film-sample.mkv", &mkv_bytes());
        d.file("Film.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert_eq!(s.playable().count(), 1);
        assert_eq!(s.skipped_samples, 1);

        let with = scan(
            std::slice::from_ref(&d.0),
            &ScanOptions { include_samples: true, ..Default::default() },
        );
        assert_eq!(with.playable().count(), 2);
    }

    #[test]
    fn an_explicit_file_argument_is_played_whatever_it_looks_like() {
        // An argument is an instruction. Second-guessing it is how a player ends up refusing to open
        // something the user can plainly see.
        let d = TempDir::new("explicit");
        let p = d.file("no-extension-at-all", &mkv_bytes());
        let s = scan(&[p], &ScanOptions::default());
        assert_eq!(s.playable().count(), 1);
    }

    #[test]
    fn an_unreadable_root_is_recorded_rather_than_fatal() {
        let s = scan(&[PathBuf::from("/definitely/not/here")], &ScanOptions::default());
        assert!(s.files.is_empty());
        assert_eq!(s.unreadable.len(), 1);
    }

    #[test]
    fn scanning_twice_produces_the_same_order() {
        // Directory iteration order is undefined, and an unstable playlist makes two runs
        // incomparable — which defeats the point of a test run.
        let d = TempDir::new("stable");
        for n in ["c.mkv", "a.mkv", "b.mkv"] {
            d.file(n, &mkv_bytes());
        }
        let first = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let second = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let paths = |s: &Scan| s.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&first), paths(&second));
    }

    #[test]
    fn a_limit_truncates_and_says_so() {
        let d = TempDir::new("limit");
        for n in ["a.mkv", "b.mkv", "c.mkv"] {
            d.file(n, &mkv_bytes());
        }
        let s =
            scan(std::slice::from_ref(&d.0), &ScanOptions { limit: Some(2), ..Default::default() });
        assert_eq!(s.playable().count(), 2);
        assert!(s.truncated, "a truncated scan must not read as the whole library");
    }

    // -----------------------------------------------------------------------------------------
    // matches_query -- the predicate shared with `remote::server`'s `ClientMessage::Search`
    // -----------------------------------------------------------------------------------------

    #[test]
    fn matches_query_matches_the_title_case_insensitively() {
        assert!(matches_query("Interstellar (2014)", "/movies/x.mkv", "stellar"));
        assert!(matches_query("Interstellar (2014)", "/movies/x.mkv", "STELLAR"));
        assert!(!matches_query("Interstellar (2014)", "/movies/x.mkv", "arrival"));
    }

    #[test]
    fn matches_query_also_matches_the_path_when_the_title_does_not() {
        // Searching by folder name -- "the office", say -- is exactly as legitimate as searching by
        // parsed title, and the title alone would miss it here.
        assert!(matches_query("S01E01", "/media/The Office/S01E01.mkv", "the office"));
    }

    #[test]
    fn matches_query_with_an_empty_query_matches_everything() {
        assert!(matches_query("Anything", "/a/b.mkv", ""));
    }

    #[test]
    fn matches_query_with_no_match_anywhere_matches_nothing() {
        assert!(!matches_query("Interstellar", "/movies/interstellar.mkv", "arrival"));
    }

    // -----------------------------------------------------------------------------------------
    // ScanOptions::search -- the `--search` flag's own filtering, via `scan()` and `apply_options`
    // -----------------------------------------------------------------------------------------

    #[test]
    fn a_search_option_keeps_only_matching_titles() {
        let d = TempDir::new("search-basic");
        d.file("Interstellar (2014).mkv", &mkv_bytes());
        d.file("Arrival (2016).mkv", &mkv_bytes());

        let s = scan(
            std::slice::from_ref(&d.0),
            &ScanOptions { search: Some("stellar".into()), ..Default::default() },
        );
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert_eq!(s.files[0].parsed.title, "Interstellar");
    }

    #[test]
    fn a_search_with_no_matches_leaves_an_empty_scan_not_an_error() {
        let d = TempDir::new("search-no-match");
        d.file("Interstellar (2014).mkv", &mkv_bytes());

        let s = scan(
            std::slice::from_ref(&d.0),
            &ScanOptions { search: Some("nonexistent".into()), ..Default::default() },
        );
        assert_eq!(s.playable().count(), 0);
    }

    #[test]
    fn a_search_and_limit_together_cap_the_matches_not_the_walk() {
        // `--limit 1 --search movie` must mean "the first matching file", not "look for a match only
        // within whatever the walk happened to visit first" -- the two must compose by applying
        // search before limit, regardless of which file the walk or sort order puts first.
        let d = TempDir::new("search-and-limit");
        d.file("Non-Match A.mkv", &mkv_bytes());
        d.file("Movie One.mkv", &mkv_bytes());
        d.file("Movie Two.mkv", &mkv_bytes());
        d.file("Non-Match B.mkv", &mkv_bytes());

        let s = scan(
            std::slice::from_ref(&d.0),
            &ScanOptions { search: Some("movie".into()), limit: Some(1), ..Default::default() },
        );
        assert_eq!(s.playable().count(), 1, "{:?}", s.files);
        assert!(s.files[0].parsed.title.starts_with("Movie"), "{:?}", s.files[0]);
        assert!(s.truncated, "one of two matches was dropped by the limit");
    }

    #[test]
    fn a_season_groups_as_one_item() {
        let d = TempDir::new("group");
        for e in 1..=3 {
            d.file(&format!("Show.S02E{e:02}.1080p.mkv"), &mkv_bytes());
        }
        d.file("Some Film (1999) 1080p.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let items = group(&s);
        assert_eq!(items.len(), 2, "{items:#?}");
        let season = items.iter().find(|i| i.season == Some(2)).expect("the season");
        assert_eq!(season.files.len(), 3);
    }

    #[test]
    fn episodes_play_in_order_rather_than_alphabetically() {
        // E10 sorts before E2 by path, which is exactly the wrong order to watch a season in.
        let d = TempDir::new("order");
        for e in [10u32, 2, 1] {
            d.file(&format!("Show.S01E{e:02}.mkv"), &mkv_bytes());
        }
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let order = playlist_order(&s);
        let eps: Vec<String> = order.iter().map(|&i| s.files[i].file_name()).collect();
        assert_eq!(eps, vec!["Show.S01E01.mkv", "Show.S01E02.mkv", "Show.S01E10.mkv"], "{eps:?}");
    }

    #[test]
    fn multi_part_films_play_in_part_order() {
        let d = TempDir::new("parts");
        d.file("Long Film (1962) cd2.mkv", &mkv_bytes());
        d.file("Long Film (1962) cd1.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let order = playlist_order(&s);
        let names: Vec<String> = order.iter().map(|&i| s.files[i].file_name()).collect();
        assert!(names[0].contains("cd1"), "{names:?}");
    }

    #[test]
    fn identity_is_off_unless_asked_for() {
        // It is real I/O — 3 MiB a file against the sniffer's 4 KiB. Across a large library over a
        // network share that is the difference between seconds and an afternoon, so it must never
        // happen because someone ran a plain `scan`.
        let d = TempDir::new("noid");
        d.file("Film.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        assert!(s.files[0].identity.is_none());
        assert!(duplicate_groups(&s).is_empty());
    }

    #[test]
    fn the_same_content_under_different_names_is_one_group() {
        // The case a filename-based check can never see, and the reason libraries accumulate
        // duplicates: the same film downloaded twice under two release names.
        let d = TempDir::new("dupe");
        let bytes = mkv_bytes();
        d.file("Arrival (2016) 1080p GROUP.mkv", &bytes);
        d.file("Arrival.2016.1080p.OTHER.mkv", &bytes);
        d.file("Something Else (2019).mkv", &mp4_bytes());

        let s =
            scan(std::slice::from_ref(&d.0), &ScanOptions { identify: true, ..Default::default() });
        let groups = duplicate_groups(&s);
        assert_eq!(groups.len(), 1, "{groups:?}");
        assert_eq!(groups[0].len(), 2);
        // Both members are the two Arrival copies, not the unrelated file.
        for &i in &groups[0] {
            assert!(s.files[i].file_name().contains("Arrival"), "{}", s.files[i].file_name());
        }
    }

    #[test]
    fn different_content_of_the_same_length_does_not_collide() {
        // Length alone is a terrible identity: two different films at the same byte count are
        // ordinary. The sketch mixes length *and* three sampled regions for exactly this reason.
        let d = TempDir::new("samelen");
        let mut a = mkv_bytes();
        let mut b = mkv_bytes();
        // Differ only in the middle, which is where a head-only hash would miss it.
        let mid = a.len() / 2;
        a[mid] = 0x11;
        b[mid] = 0x22;
        d.file("A.mkv", &a);
        d.file("B.mkv", &b);
        let s =
            scan(std::slice::from_ref(&d.0), &ScanOptions { identify: true, ..Default::default() });
        assert_eq!(
            s.files[0].size, s.files[1].size,
            "the test needs equal lengths to mean anything"
        );
        assert_ne!(s.files[0].identity, s.files[1].identity);
        assert!(duplicate_groups(&s).is_empty());
    }

    #[test]
    fn verify_duplicate_group_confirms_genuinely_identical_files() {
        let d = TempDir::new("verify-same");
        let bytes = mkv_bytes();
        let a = d.file("A.mkv", &bytes);
        let b = d.file("B.mkv", &bytes);
        let c = d.file("C.mkv", &bytes);
        assert!(verify_duplicate_group(&[&a, &b, &c]).unwrap());
    }

    #[test]
    fn verify_duplicate_group_refuses_a_group_that_only_agreed_on_the_sketch() {
        // Simulates the exact gap this function exists to close: two files a sketch could plausibly
        // treat as candidates (same length) but whose bytes actually differ somewhere the 3 MiB
        // head/middle/tail sample would not have caught -- deep enough into the middle to miss the
        // sample's own midpoint by a wide margin.
        let d = TempDir::new("verify-diff");
        let mut a = vec![0xAAu8; 8192];
        let mut b = a.clone();
        a[4100] = 0x01;
        b[4100] = 0x02;
        let pa = d.file("A.bin", &a);
        let pb = d.file("B.bin", &b);
        assert!(!verify_duplicate_group(&[&pa, &pb]).unwrap());
    }

    #[test]
    fn verify_duplicate_group_is_trivially_true_for_zero_or_one_paths() {
        let d = TempDir::new("verify-trivial");
        let a = d.file("A.mkv", &mkv_bytes());
        assert!(verify_duplicate_group(&[]).unwrap());
        assert!(verify_duplicate_group(&[&a]).unwrap());
    }

    #[test]
    fn verify_duplicate_group_reports_a_read_failure_rather_than_guessing() {
        let d = TempDir::new("verify-missing");
        let a = d.file("A.mkv", &mkv_bytes());
        let missing = d.0.join("does-not-exist.mkv");
        assert!(verify_duplicate_group(&[&a, &missing]).is_err());
    }

    #[test]
    fn subtitles_are_not_sketched() {
        // Sketching a sidecar costs a read and answers a question nobody asked.
        let d = TempDir::new("subid");
        d.file("Film.mkv", &mkv_bytes());
        d.file("Film.eng.srt", b"1\n00:00:01,000 --> x\n");
        let s =
            scan(std::slice::from_ref(&d.0), &ScanOptions { identify: true, ..Default::default() });
        let sub = s.files.iter().find(|f| f.kind == MediaKind::Subtitle).unwrap();
        assert!(sub.identity.is_none());
        assert!(s.playable().all(|f| f.identity.is_some()));
    }

    #[test]
    fn a_zero_byte_file_is_noted_and_still_listed() {
        let d = TempDir::new("empty");
        d.file("Broken.mkv", b"");
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let f = &s.files[0];
        assert!(f.notes().iter().any(|n| n.contains("zero bytes")), "{:?}", f.notes());
        assert_eq!(f.kind, MediaKind::Video, "still offered; the player reports the real error");
    }

    #[test]
    fn labels_read_the_way_a_person_would_write_them() {
        let d = TempDir::new("label");
        d.file("Chernobyl.S01E03.1080p.mkv", &mkv_bytes());
        d.file("Arrival (2016) 2160p.mkv", &mkv_bytes());
        let s = scan(std::slice::from_ref(&d.0), &ScanOptions::default());
        let labels: Vec<String> = s.files.iter().map(ScannedFile::label).collect();
        assert!(labels.iter().any(|l| l.contains("S01E03")), "{labels:?}");
        assert!(labels.iter().any(|l| l.contains("(2016)")), "{labels:?}");
    }

    #[test]
    fn candidate_paths_finds_media_and_subtitles_but_not_arbitrary_files() {
        let d = TempDir::new("candidates");
        d.file("Film.mkv", &mkv_bytes());
        d.file("Film.eng.srt", b"1\n00:00:01,000 --> x\n");
        d.file("cover.jpg", b"not media");
        d.file("readme.txt", b"not media either");
        let found = candidate_paths(std::slice::from_ref(&d.0));
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().any(|p| p.ends_with("Film.mkv")));
        assert!(found.iter().any(|p| p.ends_with("Film.eng.srt")));
    }

    #[test]
    fn candidate_paths_never_reads_file_content_or_descends_into_skip_dirs() {
        let d = TempDir::new("candidates-skip");
        d.file(".git/HEAD", b"ref: refs/heads/main");
        d.file("node_modules/pkg/index.mkv", &mkv_bytes());
        d.file("Real Movie.mkv", &mkv_bytes());
        let found = candidate_paths(std::slice::from_ref(&d.0));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].ends_with("Real Movie.mkv"));
    }

    #[test]
    fn candidate_paths_is_sorted_so_two_runs_over_an_unchanged_tree_agree() {
        let d = TempDir::new("candidates-sorted");
        d.file("z.mkv", &mkv_bytes());
        d.file("a.mkv", &mkv_bytes());
        d.file("m.mkv", &mkv_bytes());
        let found = candidate_paths(std::slice::from_ref(&d.0));
        let mut sorted = found.clone();
        sorted.sort();
        assert_eq!(found, sorted);
    }
}
