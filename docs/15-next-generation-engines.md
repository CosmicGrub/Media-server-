# 15 — Six Engines That Close Real Gaps in the Shipped Code

This is not a restatement of [`09-roadmap.md`](09-roadmap.md)'s P2–P6. Those phases describe the
original Tauri/axum/Wasm-plugin vision. What actually shipped, across the three device forks
(`device/windows-pc`, `device/galaxy-z-fold-5`, `device/galaxy-tab-s9-fe`), is leaner: a plain Rust
CLI (`lumen`), a persistent `lumen serve` that a paired phone controls over a hand-rolled
newline-JSON-over-TLS protocol, and a Compose Android client. That codebase already has seven working
engines (detection & naming, the fidelity ladder, identity/subs/model, local playback, remote
control, Android playback, Android fold/posture) — see the Engine Ledger audit for the full accounting.

The engines below are scoped against *that* real codebase — real crates, real structs, real
gaps found by reading the actual source, not aspirational architecture. Each one is buildable without
inventing new infrastructure: no new services, no accounts, no cloud dependency, nothing that
contradicts "this should function offline primarily."

**Engine A shipped** — [`crates/lumen-index`](../crates/lumen-index) plus `lumen reindex` in
`lumen-play`. One design call changed between this pitch and the real build: it persists to a flat,
hand-rolled, tab-separated file (the same convention `TokenStore` already uses in this workspace,
`persist.rs`'s own doc comment explains why) rather than SQLite via `rusqlite` as first proposed
below — no new dependency, no C toolchain risk added to a project that already cross-compiles Windows
via `mingw`, and a personal media library's file count never approaches the scale where a linear
diff/load actually matters. §A below is left as originally written for the reasoning that still
holds; only the storage engine changed.

---

## A. Library Index Engine

### The gap, precisely

`lumen scan` and `lumen serve` both call the same walker in
[`lumen-play/src/scan.rs`](../crates/lumen-play/src/scan.rs), and it is **stateless**: every
invocation re-walks the tree and re-probes every file from zero. `server.rs` holds the result as
`library: Arc<Mutex<Scan>>` — one snapshot taken at startup, held in memory. The wire protocol already
has a `library_version: u64` field on `PlaybackState`
([`protocol.rs`](../crates/lumen-play/src/remote/protocol.rs)) — its own doc comment says a client
uses it "to cheaply decide whether its cached listing is stale."

**Update: the manual-trigger half of this is done, a real filesystem watcher on top of it is done, and
the persisted/incremental half below is now done too.** `ClientMessage::Rescan` re-walks
`library_root` on request, replaces the in-memory `Scan`, and bumps a real
`ServerContext::library_version` that every subsequent `PlaybackState` push carries — the exact
"periodic re-diff on `serve` startup plus the manual command is a legitimate MVP" shape this section's
own CLI note below already pre-approved. On top of that manual trigger, `server.rs`'s
`spawn_library_watcher` runs a background thread (`notify`, recursive, the platform-recommended
backend) that calls the same rescan path automatically whenever the library actually changes on disk,
debounced so a burst of raw filesystem events (a multi-file copy, or one file's own
create+write+close sequence) collapses into a single rescan rather than one per event. Both triggers
share one function — `rescan_library` — so there is exactly one definition of what a rescan does,
manual or automatic. A watcher that fails to start (permission denied, an exhausted inotify watch
limit, an unsupported filesystem) logs a warning and leaves automatic refresh absent for that session;
the manual command still works either way, and `lumen serve` itself never fails to start over it.

**`lumen serve <path> --index <db-path>` is now exactly that opt-in flag.** `remote::server::run`
takes the same `--index` path `lumen reindex`/`lumen verify` already use, and `scan_library`/
`scan_library_indexed` give both the first scan a `lumen serve` process ever does and every
`rescan_library` call after it (manual or watcher-triggered) the real incremental behaviour this
section always described: `lumen_index::Index::reindex` diffs `(path, size, mtime)` against the
persisted index and calls `classify_and_probe` only for a path it has decided is new or changed,
never for one it already knows is unchanged — a library that hasn't changed since the last pass
costs a stat-only walk, not a full re-probe. An in-memory `scan_cache` keyed by path (not persisted;
the persisted `lumen_index::Index` is what survives a process restart) is what lets the rest of
`lumen serve` keep reading a full `Scan`, not just `lumen-index`'s own narrower change-detection
fields. Falls back to the unchanged, stateless `scan::scan()` on any lock, load, or reconcile
failure — never a stale or incomplete `Scan`, only ever slower on that one pass than it otherwise
would have been.

One real bug the watcher's own live end-to-end test caught, worth naming because the reasoning below
in this section's original CLI note got it wrong: "a rescan itself doesn't write to the watched
directory" is true but not sufficient for "a rescan can't retrigger the watcher". `rescan_library`'s
walk *opens and reads* every file to sniff its header (`scan.rs`'s own module doc: "decides what each
file actually is by reading its first bytes"), and on Linux `notify`'s inotify backend watches
`IN_OPEN`/`IN_CLOSE` right alongside real content changes by default — without filtering those out,
every rescan's own read of the library it had just walked looked exactly like a fresh external change,
and the watcher rescanned itself in an unbroken loop. The fix is filtering out `notify::EventKind::Access`
(open/read/close, nothing created, written, removed, or renamed) everywhere the watcher looks at an
event, both when deciding whether a burst has started and when deciding whether one is still ongoing.
Confirmed fixed by a live test that keeps watching well past the point a burst should have settled and
asserts `library_version` does not keep climbing on its own.

Separately: `lumen-meta` (provider fragments, artwork selection, field merge with provenance) and
`lumen-subs` (subtitle acquisition ladder, sync correction) are both fully built, independently
tested crates — 38 and 62 tests respectively.

**Update: `lumen-meta`'s merge is now reachable from a real index record, but nothing yet calls it.**
`lumen_index::IndexRecord::bundle()` turns one record's `ProbeResult` (title, year) into a
`lumen_meta::MetadataFragment` and runs it through `merge_fragments` — the one line in `lumen-index`
that actually calls into `lumen-meta` — and every `IndexRecord` `reindex::classify_and_probe`
produces, whether via the standalone `lumen reindex` or via `lumen serve --index`'s own
`scan_library_indexed`, now carries the data `.bundle()` needs. But `.bundle()` itself is not called
anywhere outside `lumen-index`'s own test for it: with only one fragment source ever supplied
(filename-derived; no real provider from `docs/14` is wired in yet), calling it today would return
exactly the same title/year a `ScannedFile`'s own `.label()` already shows, so wiring it into
`lumen serve`'s library listing right now would be plumbing with no observable effect, not a real
feature — and claiming otherwise would be exactly the kind of unearned claim this doc exists to
avoid. The real remaining gap is a provider worth merging against the filename fragment at all;
`lumen-subs` remains fully unwired for a different reason — the real `SubtitleTrack`/
`SubtitleRequest`/`has_in_video_captions` signal `lumen_subs::plan_acquisition` needs (embedded
track language, detected audio-track language) does not exist anywhere in this pipeline yet, and
fabricating it would itself be a Rule 3 violation.

### Design

New crate, `lumen-index`, keeping the same one-crate-per-concern convention as `lumen-probe` /
`lumen-match` / `lumen-identity`. Backing store: SQLite via `rusqlite` (`bundled` feature — public
domain, no LGPL interaction, and already the documented choice for `lumen-server` in
[`02-architecture.md`](02-architecture.md)), one file next to the library root or in
`XDG_CONFIG_HOME` per platform, matching `TokenStore`'s existing config-directory convention.

**Incremental re-scan**, the actual point of "incremental":

1. Walk the tree; for every file, compute a cheap digest — `(path, size, mtime)` — no I/O beyond a
   `stat`.
2. Diff against the persisted index. `(path, size, mtime)` unchanged → skip re-probe entirely. On a
   library that hasn't changed since last run, this turns a full re-probe into a stat-only walk —
   the actual speedup, not just "now it remembers things."
3. Changed or new → run the existing pipeline for real: `lumen-probe` → `lumen-match` →
   `lumen-identity` (`ContentSketch`) → **`lumen-meta` (now actually wired)** → persist.
4. Missing from disk but present in the index → tombstone, never hard-delete. A resume position or
   watch-state keyed by `ContentKey` (the Android side already keys resume by content identity, not
   path — see `ResumeStore`) must survive a file being temporarily unavailable on a flaky SMB mount,
   not silently orphan.
5. `library_version` becomes real: a monotonic counter incremented on any committed index mutation.
   Paired clients' `library_version` check starts meaning what the protocol doc already claims it
   means.

**Failure isolation**, learned from this codebase's own history: the property test
`truncation_at_any_offset_never_panics` in `lumen-probe` found a panic-on-malformed-input bug —
described in the roadmap as "a denial of service on a watched folder, since anyone who can drop a
file into one controls its bytes." A re-index pass inherits that risk at scale: one bad file must
never abort a 20,000-file re-index. Per-file probe/match/enrich failures are recorded as a
`needs_review` status on that entry, not propagated as an error that kills the batch.

**CLI**: `lumen serve <path> --index <db-path>` — opt-in, so the existing stateless mode keeps
working unchanged for anyone who doesn't want a database file sitting in their library.
`lumen reindex <path>` for a manual trigger.

**Update: the live filesystem watcher named below is no longer a future item, and it now drives the
incremental, persisted engine too when `--index` is supplied.** `server.rs`'s `spawn_library_watcher`
uses the `notify` crate exactly as originally proposed here (recursive, platform-recommended backend,
debounced) to trigger `rescan_library` automatically. `rescan_library` calls the same `scan_library`
the manual `rescan` command and the startup scan both go through — so a watcher-triggered rescan is
indistinguishable from a manual one from this point on: with `--index <db-path>` configured, it is
`scan_library_indexed`, diffing `(path, size, mtime)` against the persisted index and re-probing only
what actually moved, with the result saved back to `lumen-index` on disk. Only when `--index` was
never given does the watcher fall back to the same full in-memory re-walk it always did.

**New wire messages**, once search is cheap because the index is real:
`ClientMessage::Search { id, query }` → `ReplyBody::SearchResults(Vec<LibraryEntry>)`, matched
against `lumen-match`'s already-parsed titles — no new parsing logic, just a query over what's
already extracted.

### Test strategy

- Property: re-indexing twice with no filesystem change produces zero probe/match/enrich calls
  (mock the pipeline, assert call count).
- Property: a file renamed with byte-identical content is recognized via `ContentSketch`, never
  treated as delete+create — this is the entire reason `lumen-identity`'s move-survival design
  exists, and right now nothing in the shipped code exercises that design end to end.
- A forced probe failure on one file in a batch of many never aborts the remaining files.

---

## B. Library Integrity & Self-Healing Engine

**Shipped** — [`Index::verify`](../crates/lumen-index/src/store.rs) plus `lumen verify` in
`lumen-play`. Several design calls changed between this pitch and the real build, all recorded
honestly below rather than left for the code to contradict silently:

- **Digest algorithm: `lumen_identity::FileDigest`/`digest_reader` (xxh3-128), not BLAKE3.** Same
  reasoning as Engine A's SQLite→flat-file swap — `xxhash-rust` is already in the dependency graph
  via `lumen-identity`, reusing it adds nothing new to the license gate or the build matrix. It isn't
  cryptographic, same as `ContentSketch` isn't — this defends against bit rot, not an adversary.
  Chunked in 1 MiB reads of its own (`lumen_identity::CHUNK`), not literally the same 256 KiB
  constant `scan.rs`'s `same_bytes` uses for duplicate confirmation, as the Design section below
  originally described — two different functions with two different chunk sizes, not one reused
  pattern between them.
- **Rate limiting: a per-invocation byte budget, plus a live playback signal.** `lumen verify` runs as
  its own standalone, budget-bounded invocation (`--budget`, default 8 GiB), meant to be scheduled the
  same way `Install-LumenServeTask.ps1` already keeps `serve` alive — that part was always the primary
  limit. **Update: backing off specifically because something is playing is no longer the gap this
  left open.** `lumen serve --index <db>`'s driver thread touches a `.playing` sidecar next to the
  index roughly every 400ms while mpv reports real, unpaused playback; `verify::run` checks that
  marker's recency *before* even locking or loading the index, and returns a distinct "deferred this
  pass" result rather than a `VerifyReport` that happened to find nothing due. Deferring can't go on
  forever just because playback does, either: a `.deferred-since` sidecar tracks how long one
  continuous streak of deferrals has run — across however many separate `lumen verify` invocations it
  spans, since each is its own process — and past one hour a real pass is forced through regardless,
  the fairness property the Test strategy below names explicitly.
- **Selection is tier-and-risk-prioritised, not flat oldest-first**, per explicit direction mid-build:
  an unresolved mismatch is always reselected first (regardless of the reverify interval, until a
  later pass confirms it or `reindex` sees the file legitimately change); then anything never
  verified at all; then anything `reindex` itself already flagged via `needs_review`; then everything
  else due, oldest-confirmed-first. The size-based risk adjustment (halved per size-doubling above
  4 GiB, capped at a quarter) applies to both of the last two, interval-gated tiers — a large flagged
  file comes due sooner than an unflagged one of the same size, not just a large routine one — not
  only "that last tier" as an earlier version of this note said. `mismatch_pending` is a new
  persisted field specifically to make "unresolved" survive across process restarts, not just within
  one run.
- **The mismatch diagnostic is a plain formatted string** (`lumen-play/src/verify.rs`'s
  `summarize`), not a `RejectReason`-shaped value from `lumen-playback`'s taxonomy as the Design
  section below originally proposed — `RejectReason` describes why a client *can't play* a file,
  a different question from "these bytes changed since they were last confirmed good." The message
  still says the thing Rule 3 requires plainly and without guessing at a cause, just as its own
  string rather than borrowing a type built for something else.

### The gap, precisely

This session already shipped `verify_duplicate_group` in
[`lumen-play/src/scan.rs`](../crates/lumen-play/src/scan.rs) — a chunked byte-for-byte comparison
that closes the gap between "these files' content sketches match" (implausible-but-not-impossible to
collide) and "these files are actually identical." It runs once, on demand, inside `lumen scan
--identify`, printing `(unconfirmed -- ...)` when two files only agree on the sketch. That is a
sound primitive with no scheduler around it: it verifies *agreement between files*, never *drift in
a single file over time* — bit rot, a botched network copy, a failing drive — which is the failure
mode that actually matters for a media library meant to sit on a disk for years (the stated target
per [`01-competitive-analysis.md`](01-competitive-analysis.md): people with libraries Plex/Jellyfin
already serve).

### Design

Depends on Engine A for persistence — verification needs somewhere to store "last confirmed good"
per file. For each index entry, store a full-file digest (BLAKE3, computed once, not the sampled
3-region sketch — this pass exists specifically to catch what the sketch is honest about not
catching) alongside the timestamp it was taken.

A background pass, run at `serve` idle time or via `lumen verify <path>`:

1. Select entries not verified in the last N days (configurable; default long — this is a background
   job, not a scan).
2. Re-read the file in 256 KiB chunks (reusing the exact `same_bytes` chunking pattern already
   written for `verify_duplicate_group`), recompute the digest, compare to the stored one.
3. Match → bump `last_verified`. Mismatch → **never silently re-index as if nothing happened.**
   Record a `RejectReason`-shaped diagnostic in the same voice as `lumen-playback`'s existing
   taxonomy: "this file's bytes have changed since it was verified on `<date>`; if this wasn't an
   intentional re-encode, the underlying media may be failing" — a Rule 3 (`CONTRIBUTING.md` — no
   silent degradation) violation is exactly what a naive "just re-hash and move on" implementation
   would commit, and the whole point of this engine is to be the thing that doesn't.
4. **Idle-scheduled, rate-limited I/O.** A byte-level pass across a multi-terabyte library competing
   with active playback for the same spinning disk is a real, concrete failure mode — this must never
   cause buffering during a movie someone is actually watching. Ties a token-bucket limiter to the
   same `Arc<Mutex<...>>` playback-state the server already holds, so "something is currently
   playing" is a real backpressure signal, not a guess.

### Test strategy

Direct analog to the four tests already written for `verify_duplicate_group` this session: a file
whose bytes change between two verify passes is always flagged, never silently accepted as
re-verified; a read failure is reported, never guessed at; verifying an empty or single-entry set is
trivially true; idle-scheduling never starves indefinitely if playback runs continuously (a fairness
property, not just a functional one).

---

## C. Fidelity Telemetry & Calibration Engine

**Shipped** — [`calibration.rs`](../crates/lumen-play/src/calibration.rs) in `lumen-play`, wired into
both `run()` (records after every `play`/`test` session) and `doctor()` (prints the running summary).
Two design calls changed between this pitch and the real build:

- **Scope narrowed to hardware video decode at the time this was first shipped; audio passthrough
  calibration has since landed too, and this section was out of date about it.** Investigating the
  IPC path this pitch assumed originally found that `session.rs` never passed `--audio-spdif` to
  mpv at all — mpv decoded every bitstream audio format (TrueHD, DTS-HD MA) to PCM regardless of
  what the AVR could do, so comparing `audio-out-params` against a passthrough prediction would have
  made every single file "miss" for a reason that had nothing to do with the fidelity model's
  honesty. That would have been evidence about a missing feature, not about the model. The
  hardware-decode half shipped first because it checked something the codebase already did for
  real: `session.rs` already queries `hwdec-current` for every session, `fidelity::assess` already
  predicts a decode path for the same file on the same struct — the gap really was just the missing
  comparison, exactly as pitched. Passthrough itself is no longer a missing feature:
  `PlayOptions::audio_passthrough` (`--audio-passthrough`) now has `session.rs` pass
  `--audio-spdif=ac3,dts,dts-hd,eac3,truehd` to mpv, and `calibration.rs`'s
  `predicted_audio_passthrough`/`observed_audio_out_format` close the same comparison for audio that
  this engine already did for video — gated on `audio_spdif_requested` so a session that never asked
  for passthrough makes no claim either way, surfaced in `lumen doctor`'s summary alongside the
  video-decode one.
- **Storage is hand-rolled JSON Lines via this crate's existing `json` module, not a new
  serialization dependency.** Same reasoning as Engine A and B's dependency-avoidance calls — `lumen`
  already parses and emits this shape of JSON for `--json` reports, so a fourth crate for one small
  append-only log would be pure overhead.

A real end-to-end run against actual mpv (a genuine H.264 file, headless, no hardware decoder
available) caught a real bug before this shipped: the first draft compared mpv's human-readable
`video-codec` property (`"H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10"`) against the codec-name table
`fidelity::assess` itself matches against short FFmpeg names (`"h264"`) — silently never matching
anything, exactly the kind of drift the module's own doc comment warns against. Fixed to read the
selected video track's short codec name from `r.tracks` instead, the same field
`fidelity::assess`'s own `mpv_selection` already reads — confirmed against that same real mpv run
afterward, which correctly flagged the (real, expected) software-decode miss.

### The gap, precisely

The fidelity module's own PR description says it plainly: fidelity tiers are **"modeled, not
measured"** — real demux data in, capability profiles applied, a projected tier out. The Engine
Ledger audit flagged the two genuinely large, hardware-dependent verification efforts (bitstream
Atmos/DTS:X + Dolby Vision detection; live 4-platform hardware-decode probing) as future work,
correctly, because they need real device labs. But there is a much smaller piece sitting right next
to it that needs no lab at all: **mpv already knows the truth about every real playback session, and
nothing asks it.**

`lumen-play`'s `ipc` module already speaks mpv's JSON IPC for local playback. mpv exposes
`hwdec-current` (did it actually hardware-decode, or silently fall back to software?),
`frame-drop-count`, and `audio-params`/`audio-out-params` (did passthrough actually happen, or did
mpv quietly downmix TrueHD to stereo PCM?) as ordinary queryable properties over that same
connection.

### Design

After any `lumen play`- or `serve`-driven playback session ends, query those three properties from
mpv over the already-open IPC connection — no new dependency, no new protocol, the exact same
mechanism `remote_serve.rs`'s existing integration test already drives against a real mpv process.
Compare the observed values against what the fidelity ladder predicted for that
file × client-capability combination going in. A mismatch — predicted hardware decode, mpv reports
software; predicted TrueHD passthrough, mpv reports a downmixed PCM format — is recorded as a
`CalibrationMiss`.

Storage is a strictly local, append-only log —
`~/.config/lumen/calibration.jsonl` on the same convention `TokenStore` already uses — **never
transmitted anywhere.** This is a calibration log a user can `cat`, not telemetry in the
surveillance sense; the distinction matters enough to state explicitly given this project's own
"should function offline primarily" stance, and it should say so in its own doc comment, not just in
this pitch.

This turns S5 from the roadmap ("audio passthrough... not started, needs a physical AVR") from a
blocked spike into something every real playback session on every real user's real hardware
contributes evidence toward, incrementally, with zero lab requirement. `lumen doctor` gains a new
section: predicted-vs-observed fidelity over the last N sessions — the capability model stops being
purely theoretical the moment this ships.

### Test strategy

Unit tests against a scripted fake-mpv IPC transcript (same fixture shape `remote_serve.rs` already
uses for its real-mpv assertions, just replayed instead of live) covering: a correct prediction
records nothing, a hardware-decode miss is flagged, a passthrough miss is flagged, and a session that
never reports a completion event does not silently mark the prediction as confirmed by omission.

---

## D. Paired-Server Health & Diagnostics Engine

**Shipped (server side)** — a new `ClientMessage::Health`/`ReplyBody::Health(HealthReport)` pair in
[`remote/protocol.rs`](../crates/lumen-play/src/remote/protocol.rs), answered in
[`remote/server.rs`](../crates/lumen-play/src/remote/server.rs) exactly as pitched: mpv IPC
round-trip time, TLS certificate expiry, library index freshness, free disk space, and active
paired-client count. Two design calls changed between this pitch and the real build, and one part of
the original pitch was not built at all this session — all recorded honestly below:

- **The pinned TLS certificate now has a real, finite expiry — 825 days, the historical CA/Browser
  Forum ceiling on public certificate lifetime — instead of `rcgen::generate_simple_self_signed`'s
  actual default of year 4096.** The pitch's own framing ("if the certificate is approaching expiry")
  assumed a certificate that meaningfully expires; the code this session found generates one that, as
  originally written, effectively never does. Rather than build an expiry check that could only ever
  report "harmless for the next two thousand years," `tls::ServerCert` now generates an explicit,
  finite validity window and persists it in a small sidecar file next to the DER cert/key so a restart
  reuses the same expiry rather than recomputing it. A certificate generated before this change (no
  sidecar present) reports its expiry as honestly unknown, not a fabricated date — this is a
  behavioral change to certificate generation, not just to how an existing value gets read.
- **Paired-client count is tracked with an `Arc<AtomicU32>` incremented once per authenticated
  connection and decremented by an RAII guard on every path out of `handle_connection`**, rather than
  derived from the token store (which counts tokens ever issued, not sockets connected *right now* —
  the pitch's own distinction, made precise in the implementation).
- **The Android "Server" card — shipped in a later round of this session, not the first.** It reuses
  `RemoteClient`/`RemoteProtocol` in `RemoteScreen.kt` exactly as this design's test strategy calls
  for: `ClientMessage.Rescan`/`Health`, `RescanResult`/`HealthReport` mirroring the Rust structs
  field-for-field (a JSON `null` stays a Kotlin `null`, never a `0` that would read as "expires now"
  or "disk full"), a "Server" card inside the existing Connected layout rather than a new screen, and
  a listing that re-fetches itself whenever a `state` push's `library_version` differs from the one
  the listing was last requested under. Verified by JVM unit tests that mirror `protocol.rs`'s own
  tests by name and intent (the exact request lines, every reply shape including nulls and a negative
  certificate expiry, the stale-version decision, and a wire-line serialisation test that catches two
  concurrent requests sharing a line) and by `.github/workflows/android.yml` (`testDebugUnitTest`,
  `assembleDebug`, and the emulator install-and-launch job), which as of this round actually runs —
  every earlier run of that workflow had died in seconds to a runner-allocation outage, which is why
  a malformed-XML resource that would have failed its first real build was only caught now. The bar
  this document holds every engine to is a real end-to-end test, and the honest accounting is: the
  wire protocol side has one (`remote_serve.rs` makes genuine `health` and `rescan` requests over a
  real TLS connection to a real `lumen serve` and asserts on the real replies); the Android side has
  real compilation and unit execution (in this sandbox via the Kotlin compiler bundled with the
  Gradle distribution for everything Android-free, then for real in CI), but no run in this
  repository has yet driven the built app against a live `lumen serve` on a device — `dl.google.com`
  is still unreachable from here, so that remains the one gap.

### The gap, precisely

`DEVICE.md` documents `lumen serve` running as a Windows Scheduled Task specifically so it can run
headless, with no window open, restarting itself if it exits. That is the deployment model. But the
only thing a paired phone can currently ask the server is what it's playing — the wire protocol has
no health surface at all. If the scheduled task silently stops, if the disk holding the library fills
up, or — the freshly-relevant one — if the self-signed pinned TLS certificate this session just
shipped is approaching expiry, **the first sign is the phone's connection just failing**, with no
prior warning and no way to check without walking over to the PC.

### Design

Extend the existing `id`-echoed request/reply pattern with one new pair:
`ClientMessage::Health { id }` → `ReplyBody::Health(HealthReport)`, where `HealthReport` carries:

- mpv IPC round-trip time (a slow or hung response is a directly actionable signal — "the player is
  wedged" is different from "nothing is playing")
- TLS certificate expiry, read from the same cert this session's pinning work already generates —
  the one concrete follow-on gap that work left open: pinning has no rotation story yet, and a
  client finding out via a hard connection failure is a worse experience than a warning with days of
  notice
- library index freshness — last successful `reindex` timestamp, once Engine A exists
- free disk space on the library volume
- active paired-client count

### Why this is the right shape, not a bigger one

This is deliberately *not* a general telemetry/metrics system. It answers exactly the questions the
existing deployment model (headless, no console, phone-first control) makes otherwise unanswerable
from the phone, using data the server already has in memory or one syscall away — no new
subsystem, no persistence of its own beyond what Engines A–C already store.

### Test strategy

Extend `remote_serve.rs`'s existing real-mpv integration test with a `Health` round-trip assertion.
Android side reuses the established `RemoteClient`/`RemoteProtocol` pattern already proven by every
other message type in `RemoteScreen.kt` — a small "Server" card, not a new screen.

---

## E. Local Playback Remux Preflight — the Ladder's First Real Executor

**Shipped, narrowly.** `preflight::resolve_playable` (`crates/lumen-play/src/preflight.rs`), called
from `session::run` for `lumen play`/`lumen test` local playback, and from `remote::server.rs`'s
`Play` dispatch for `lumen serve`, is this crate's first production caller.

### The gap, precisely

`lumen_playback::plan()`/`select()` is a pure, correct, fully-tested decision ladder. Its only
production caller anywhere in this workspace was `fidelity.rs`, and only to *predict* a tier for the
`lumen test`/`lumen verify` report — never to change what actually gets played. `lumen-exec` can turn
a `PlaybackPlan` into a real `ffmpeg` remux and run it, but until now nothing called it either: it was
not even in `lumen-play`'s dependency graph. The ladder deciding something and that decision actually
happening were two unconnected facts about this codebase.

### What is now wired, and exactly how far it reaches

Before mpv opens a file for local `lumen play`/`lumen test`, `resolve_playable` runs it through
`lumen_playback::select`/`plan` against `fidelity::native_profile()` — the same hardcoded native
reference profile `fidelity.rs` already uses to predict a tier, **not** a new real-local-machine
capability probe (one still does not exist anywhere in this codebase). When the resulting plan is a
pure, lossless stream-copy remux — exactly what `lumen_exec::RemuxJob::from_plan` accepts — a real
`ffprobe` describes the file's streams, a real `ffmpeg` performs the remux into a cache file keyed on
the source's own path/size/mtime (so replaying the same file, or a rescan revisiting it, never
re-remuxes it), and mpv is handed that cache file instead of the original.

**The concrete, named effect:** a file in AVI, ASF, FLV, Ogg, or MPEG-PS — the five containers
`reference_native()` does not accept, even though mpv's own demuxer usually opens them directly
anyway — whose video and audio codecs are otherwise fine gets stream-copied into Matroska before mpv
opens it, with zero quality loss and zero re-encoding. That is the entire scope of the effect: a
file already accepted by the native profile is untouched (no `ffprobe`, no `ffmpeg`, nothing written
to the cache directory), and a file that genuinely needs a real video/audio transcode, subtitle
burn-in, or out-of-band subtitle extraction is refused by `lumen-exec` and falls straight through to
playing the original, exactly as it always has — because no real transcode engine exists anywhere in
this workspace for this or any other caller to hand that work to.

### `lumen serve`'s `Play` dispatch now runs the same preflight

A client paired to `lumen serve` is, as far as this preflight is concerned, just another way of
driving that server's own local mpv instance — there is no separate remote capability-matching
problem to solve, and no wire-protocol change was needed to close this gap. `dispatch`'s `Play` arm
(`remote::server.rs`) calls `resolve_remux_if_needed`, on the connection's own thread and strictly
before `run_command` ever reaches the single mpv driver thread, mirroring exactly the reasoning the
`Rescan` dispatch arm already documented for itself: an `ffprobe`/`ffmpeg` remux has nothing to do
with mpv, and routing it through `ctx.commands` would block every other paired client's own commands
behind it for as long as the remux takes.

`resolve_remux_if_needed` looks up the matching `ScannedFile` for the requested (already
library-contained) path from the server's own in-memory `Scan`, and falls back to playing the
original path unchanged — matching every other fallback `resolve_playable` itself already takes — if
no match is found (a file on disk that was never classified as playable, or was added after the last
rescan).

**One shared cache, not two.** `preflight::default_cache_dir()` is the single directory both local
play and `lumen serve` resolve against (`std::env::temp_dir().join("lumen-remux-cache")`), swept for
orphaned temp files once per `lumen play`/`lumen test` invocation as before, and now also once at
`lumen serve` startup (mirroring `hls_cache_root`/`dash_cache_root`'s own eager-create-and-sweep
pattern) rather than per-request, since a long-running server has no later moment that plays the
"once per invocation" role. A file remuxed once by either entry point is reused by the other.

**Coalescing concurrent `Play` requests for the same file.** `ServerContext::remux_locks` is a
per-file `Mutex` in the same double-checked-locking shape as `hls_locks`/`dash_locks`, ensuring two
paired clients independently choosing to play the same not-yet-remuxed file at the same moment
coalesce onto one `ffmpeg` run rather than each paying the full remux cost. This is not purely an
optimization — `preflight`'s own per-attempt temp filename is unique only across *processes*
(`std::process::id()`), since its only previous caller (`session::run`) resolved files strictly one
at a time, never concurrently, within a single process. `lumen serve` is multi-threaded by design
(one thread per connection), so without this lock two threads in the same server process could end
up inside `resolve_playable` for the same file at the same time, both writing to the same
PID-suffixed temp file. The lock makes that impossible: within one process, resolves of the same
file are now always serialized.

It is not an *exact* mirror of `hls_locks`/`dash_locks`, in two respects, both explained in
`remux_locks`'s own doc comment: it is keyed on the file's bare canonicalized path rather than a
content fingerprint (path plus size and mtime), and it has no pre-lock "already built" fast path —
both because, unlike HLS/DASH's own cheap metadata-only cache key, the remux's real cache key is not
knowable without first running the ladder against a real `ffprobe` call, so there is no free
pre-lock check to hoist above the lock. Neither difference weakens the coalescing property above;
the coarser key can only ever share a lock between two distinct files unnecessarily, never let two
different files collide in the cache, and the missing fast path costs one uncontended mutex
acquisition on an already-cached replay, nothing more.

### Known limitation: AVI/ASF sources encoded with B-frames never actually remux

Any AVI or ASF (WMV) source whose video stream was encoded with B-frames fails this remux attempt
and falls back to playing the original file via mpv's own native demuxer — **always**, not
occasionally, and independent of codec or color depth. `ffmpeg`'s AVI and ASF demuxers cannot
represent a B-frame-reordered stream's presentation timestamps in a form its muxers (Matroska
included) can carry through a stream copy, and fail outright with "Timestamps are unset in a packet
for stream 0". This is a real, upstream ffmpeg/container limitation, not a bug in this crate, and
not fixable from here — `resolve_playable`'s existing fallback (a failed `ffmpeg` run falls straight
through to playing the original file, exactly as every other refused or failed remux already does)
already handles it correctly and safely.

This is a meaningful real-world narrowing of the feature's actual reach, worth stating plainly: most
ordinary encoder settings default to using B-frames, so most real-world ripped AVI/ASF/WMV content
never benefits from this remux path at all and simply falls back every time — only the minority of
AVI/ASF files encoded without B-frames (for example with an `ultrafast`-style preset) are actually
remuxed. `crates/lumen-play/tests/local_remux_preflight.rs`'s
`avi_with_default_bframe_settings_falls_back_to_the_original_file_rather_than_a_corrupt_remux` and
`asf_with_default_bframe_settings_falls_back_to_the_original_file_rather_than_a_corrupt_remux` prove
the fallback with fixtures built using ordinary, non-`ultrafast` encoder settings (B-frames present,
confirmed via `ffprobe`'s own `has_b_frames`) — the common real-world case the file's other,
`ultrafast`-built AVI/ASF fixtures do not exercise.

### Concurrency: the shared remux cache is safe under concurrent `lumen` processes

`resolve_playable`'s cache directory is one fixed, shared location per machine
(`std::env::temp_dir().join("lumen-remux-cache")`), not one per process, so two `lumen` processes
resolving the same source file at the same time is a real scenario (the same library opened twice,
a scan overlapping a still-running playback session, two users on a shared machine). `ffmpeg` never
writes straight to the final, deterministic cache path: each attempt writes to its own temp file in
the same cache directory, suffixed with that process's own `std::process::id()`, and only after
`lumen_exec::execute` has independently verified the result (its own container-sniff check) is that
temp file renamed onto the final path with `std::fs::rename` — a POSIX `rename(2)` on Unix and a
`MoveFileExW`-with-`MOVEFILE_REPLACE_EXISTING` call on Windows, both of which replace an existing
destination atomically rather than racing a delete-then-write. Two processes remuxing the same file
therefore never target the same destination while writing, and whichever one finishes second simply
replaces the first's (equally valid) output — never a half-written or corrupted file at the shared
path. `crates/lumen-play/tests/local_remux_preflight.rs`'s
`concurrent_resolves_of_the_same_file_never_corrupt_the_shared_cache` proves this against two real
concurrently-launched `lumen test` processes, repeated across several rounds.

### What this deliberately leaves unwired

- **`/stream/` and HLS/DASH delivery.** `/stream/` still serves raw Direct Play bytes with no plan
  awareness, and HLS/DASH still goes through `lumen-segment`'s own independent `-c copy`-only
  segmenter. Neither route was touched.
- **Browser/remote client capability negotiation.** The wire protocol carries no capability message
  of any kind yet, so there is nothing for a remote preflight to plan against even once that round
  starts.
- **Any real transcode.** `lumen-exec` only ever executes a plan that is still, in substance, a
  remux — see its own module doc for the exact boundary. A real video or audio transcode engine
  remains unbuilt, for every caller, local or remote.
- **A real local-machine capability probe.** `fidelity::native_profile()` is the same hardcoded
  reference profile this ladder already used for prediction, not a measurement of what this specific
  machine's GPU/AVR/display can actually do.

### Test strategy

Real fixtures built with the real system `ffmpeg`, not mocks: an already-accepted container (MKV)
proven to produce no new cache file and no `ffprobe`/`ffmpeg` invocation; at least three unaccepted
containers (AVI, FLV, and ASF or Ogg) each proven to resolve to a different path that sniffs back as
Matroska with the source's own codecs intact (a true stream copy); a case `lumen-exec` genuinely
refuses (Ogg/Theora, since Theora is not in the native profile's video decode table at all) proven to
fall back cleanly, with a real headless `lumen test` run still playing it via mpv's own native decode;
a real HDR10 fixture proving the ffprobe-based `MediaSource` builder's defaulted color info never
turns a container-only remux into a spuriously-claimed transcode requirement; a dry-run regression
test confirming `--dry-run` output is byte-for-byte unchanged, with the cache directory left empty;
a cache-reuse test confirming a second `resolve_playable` call on the same fixture never re-invokes
`ffmpeg`; a full real end-to-end run through the actual `lumen` binary (`lumen test` against an
AVI fixture, headless, `--json`) confirming the report describes a Matroska-wrapped file whose codecs
match the AVI source — proof that preflight, remux, and mpv actually-playing-the-remuxed-file all work
together, not just at the unit level; two fixtures built with ordinary (non-`ultrafast`,
B-frames-present, confirmed via `ffprobe`) encoder settings proving the documented AVI/ASF B-frame
limitation above falls back cleanly rather than ever producing a corrupt remux; and two real `lumen
test` processes launched concurrently against the same source file and the same shared cache
directory, repeated across several rounds, proving the cache never ends up holding a corrupted or
half-written file no matter how their `ffmpeg` spawns interleave.

The `lumen serve` side of this preflight (above) has its own equivalent real-process coverage, in
`crates/lumen-play/tests/remote_serve.rs`, against a real `lumen serve` process, a real paired TLS
client, and the same real `ffmpeg`/`ffprobe`/mpv: `an_avi_file_played_over_remote_serve_is_remuxed_before_mpv_opens_it`
proves a paired client's `Play` request for an unaccepted container is remuxed before mpv ever opens
it (read back via the state push's own `now_playing.path`, which must name the cache file, not the
original AVI, and must itself sniff as a lossless Matroska stream copy of the source);
`an_already_accepted_container_played_over_remote_serve_is_untouched` proves the converse — an
already-accepted container is handed to mpv completely unchanged, with nothing written to the remux
cache at all; and `two_clients_playing_the_same_new_avi_file_at_once_never_corrupt_the_shared_remux_cache`
drives two independently paired connections to the same running server through a real race on the
same brand-new file, proving `remux_locks`'s coalescing actually holds and the shared cache never
ends up with a corrupted or half-written file.

---

## F. "Open It Like VLC" — a Bare File/Folder Argument, and an Idle Window With Nothing Queued

**Shipped.** `main.rs`'s dispatch now accepts a bare existing file/folder path with no subcommand
keyword, and both `lumen` with zero arguments and `lumen play` with zero positional paths open an
idle mpv window instead of erroring.

### The gap, precisely

Before this, `lumen` required a subcommand
(`doctor|setup|scan|items|play|test|serve|unpair|reindex|verify|...`) as its very first argument;
anything else — including a bare file path, or no arguments
at all — fell straight through to the usage banner and exit code 2 (confirmed by reading `main()`'s
dispatch match before this change). That is also exactly the argv every "Open With" menu entry and
every desktop icon/shortcut drop hands a program on Linux and Windows: the dropped/opened file's
path, with no subcommand in front of it. So although mpv itself already opens a real, visible window
during ordinary `lumen play`/`lumen serve` playback (`--force-window=yes`, never `--vo=null` unless
asked for), and already has its own native, untouched `--drag-and-drop=auto` default active on that
window (confirmed by `grep -rn "drag" crates/` finding nothing — this crate never touches that
option), there was no way to *reach* that window in the first place other than typing a full `lumen
play <path>` command — not what double-clicking an icon, or dragging a file onto one, ever produces.
Separately, even the explicit `lumen play` command itself required at least one positional path
(`run()`'s `roots.is_empty()` check unconditionally errored, `play` included), so there was no "just
open the player, like VLC with nothing loaded" path at all.

### What is now wired, and exactly how far it reaches

Two small, independent changes to `main.rs`, and a new `session::run_idle`:

- `main()`'s dispatch gained two new arms, reached only after every exact subcommand keyword has
  already failed to match: `None` (no arguments at all) delegates to `run("play", &[])`, and
  `Some(other) if Path::new(other).exists()` treats the whole argument vector as an implicit `play`
  invocation. A first argument that is neither a known subcommand nor a real, existing path on disk
  still falls through to the usage banner and exit code 2, exactly as before.
- `run()`'s `roots.is_empty()` branch now only errors for `scan`/`items`/`test` (which have nothing
  to scan or test without a path); for `play`, it instead builds a `PlayOptions` from the same flags
  the full path already reads (`--paused`, `--vo`, `--windowed`, `--audio-passthrough`, `--hwdec`,
  `--dry-run`, and passthrough args after `--` — not `--seconds`/`--shuffle`, which mean nothing with
  nothing queued) and calls the new `session::run_idle`.
- `session::run_idle` reuses `mpv_args` completely unmodified — it already builds an idle,
  real-window, no-playlist mpv command line for every caller, since the playlist is always sent over
  IPC rather than on the command line (see that function's own long-standing comment on why). The
  only thing `run_idle` does differently from `session::run` is that it never sends a
  `loadlist`/`loadfile` command after connecting: mpv's own `--idle=yes` keeps it open and waiting,
  and mpv's own `--drag-and-drop` default is what actually plays a file dropped onto that window.
  `run_idle` otherwise reuses `session::run`'s own spawn/connect error-handling and `--dry-run`
  printing conventions verbatim, with none of the per-file result tracking that has nothing to track
  here. It also cleans up its own IPC socket file once mpv exits, the same as `session::run` already
  does at the end of an ordinary session — an adversarial review round caught this missing on the
  first pass (every idle launch that ends normally, unlike a playlist session, has no "finished" state
  but "the viewer quit mpv", so the cleanup line had nowhere else to live), now fixed.

**Known, accepted limitation:** every exact-keyword arm is still checked before the new bare-path
arm, so a file or folder literally named `play`, `scan`, `doctor`, etc. with no extension can never
be opened via this dispatch — `lumen play` always runs the `play` subcommand. Deliberate: reordering
this so a same-named path could shadow a subcommand would make the far more common case — typing an
actual subcommand — silently do the wrong thing instead, which is worse than the narrow gap it would
close. Real media files and directories essentially never collide with a reserved word.

**The concrete, named effect:** `lumen some/movie.mkv` now plays that file exactly as `lumen play
some/movie.mkv` always has — which is what both "Open With → lumen" and dropping a file onto a lumen
desktop icon or Windows shortcut actually invoke, on their respective platforms, with zero
lumen-side OS integration code beyond accepting that argv shape. `lumen` with no arguments, or `lumen
play` with no path, opens a real mpv window with nothing queued and waits — the same experience VLC
gives when started with no file — ready for a file to be opened from inside mpv or dropped onto its
window.

### Desktop integration: icon, `.desktop` entry, Windows shortcut

The CLI/session-layer plumbing above is what the OS-level entry points actually need; what follows
is the thinnest layer that gets a real icon in front of a user without building an installer.

`crates/lumen-play/assets/` holds a generated placeholder icon (`lumen.png`, 256×256, and
`lumen.ico`, a multi-resolution Windows icon built from the same source image) and a freedesktop
`lumen.desktop` entry (`Exec=lumen %f`, `MimeType=` listing the container types this project actually
handles, `Terminal=false`). Neither is branding work — both exist only so "Open With" and a desktop
icon have something to show and a correct `Exec=`/shortcut target to invoke.

- **Linux:** `scripts/linux/install-desktop-entry.sh`, shipped beside the binary by
  `package-linux.sh`, installs the icon and desktop entry per-user
  (`~/.local/share/{applications,icons}`), rewriting `Exec=` to the real resolved `lumen` path (PATH
  takes precedence over the bundle's own copy, so an old extracted bundle's shortcut still resolves
  correctly if a packaged install later supersedes it) rather than shipping a path that only happens
  to be correct for one machine. `--uninstall` removes both files again. Idempotent — rerunning it
  just overwrites the same two files. That rewrite is done with `awk`'s plain string concatenation,
  not `sed` or bash's own `${var/pattern/replacement}` — an adversarial review round found and
  reproduced, against the real built bundle, that both of those treat a bare `&` in the resolved path
  as "the whole match" (silently corrupting the written `Exec=` line, exit 0, no warning) and `sed`
  additionally treats a bare `|` (its own delimiter here) as a syntax error (a hard but at least
  visible failure). A path like `~/Movies & TV` is not exotic for a media library tool, so this was a
  real bug, not a theoretical one; both characters were re-tested against the fix and now round-trip
  correctly.
- **Windows:** `scripts/windows/Install-LumenShortcut.ps1`, shipped beside `lumen.exe` by
  `package-windows.sh`, creates a Desktop shortcut (`-StartMenu` adds one there too) targeting
  `lumen.exe` with no arguments and the bundled `.ico`, using only the `WScript.Shell` COM object —
  no extra module, the same reasoning `Install-LumenServeTask.ps1` already gives for using only the
  built-in `ScheduledTasks` module. `-Uninstall` removes both shortcuts again.

Both installers were run for real in this environment (sandboxed `$HOME`/`TMPDIR`, against the
actual binary `package-linux.sh` produces) for the Linux side, proving the installed `Exec=` line
resolves to the real binary, survives a rerun, and is cleanly removed by `--uninstall`. The Windows
script could not be executed in this Linux-only environment — no `pwsh`/`powershell` is available —
so it was instead written to, and carefully checked against, the exact style and PowerShell idioms
`Install-LumenServeTask.ps1` already uses successfully in this same repository.

### What this deliberately leaves unwired (Phase 2)

No GUI shell wraps mpv's window, deliberately: an abandoned Tauri spike
(`spikes/s1-compositing/ui/src-tauri/tauri.conf.json`) already has `"dragDropEnabled": false`, with a
comment that embedding mpv's render surface inside another GUI framework's window breaks
drag-and-drop on Windows — giving mpv its own native top-level window, as this section does,
sidesteps that known failure mode entirely rather than risking reproducing it. No `.deb`/`.rpm`/MSI
installer exists either — the two scripts above are the no-package path, run by hand from an
extracted release bundle, not a double-clickable installer in their own right. The broader
VLC-beating UI shell and server-side features asked about afterward remain unscoped, by agreement,
until described concretely in a later round.

### Test strategy

`crates/lumen-play/tests/cli_dispatch.rs`, four tests against the real compiled binary:
`a_bare_existing_path_with_no_subcommand_plays_it_like_play` encodes a real clip with `ffmpeg` and
proves a bare path argument actually plays it end to end, headlessly (`--vo null`, matching this
crate's established no-GPU-dependency testing convention);
`an_unrecognized_argument_that_is_not_a_real_path_still_shows_usage` is the regression guard that an
unrecognised argument which is *not* a real path still gets the usage banner and exit 2, unchanged;
`play_dry_run_with_no_positional_paths_queues_no_playlist` pins, via `--dry-run` (which
`session::run_idle` guarantees never spawns mpv at all), that the printed command line carries no
`--playlist` and nothing is ever `loadlist`-ed;
`play_with_no_positional_paths_opens_an_idle_mpv_that_exits_cleanly_on_quit` launches the idle path
for real, waits for `lumen`'s own "mpv is open and idle" line (confirming its own `Mpv::connect`
succeeded against a genuinely running mpv), opens a second IPC connection to confirm `idle-active`
really is `true`, sends mpv a real `quit`, and confirms `lumen` exits cleanly once mpv does — the
same path a viewer closing an ordinary playback window already exercises. Wraps the spawned `lumen`
process in the same `KillOnDrop` guard `remote_serve.rs` already uses, so a panic anywhere between
spawning it and its own final `wait()` still kills it on unwind — an adversarial review round found
and reproduced a real double-orphan (`lumen` stuck forever in its own `child.wait()` on the `mpv` it
spawned, `mpv` itself never exiting on `--idle=yes` with nothing queued) on the handful of assertions
between the two IPC connections that were not already guarded this way; this closes all of them
uniformly instead of relying on one hand-placed `kill()` at the first such point.

Deliberately left untested, as a matter of scope rather than oversight: mpv's own `--drag-and-drop`
behavior, which is an upstream, independently-maintained mpv feature this crate never touches or
overrides anywhere, so re-testing it here would not be testing any of `lumen`'s own code; and the
literal zero-argument `None` dispatch arm's real-mpv launch, which is a two-line delegation to the
already-tested `run("play", &[])` path and was instead verified by hand in this environment (a real
mpv process starting, connecting over IPC, and exiting cleanly when told to quit) rather than
automated, since doing so without a flag like `--vo null` to keep it GPU/display-independent would
make an automated version of that one check flaky across machines for no further coverage gained.

The two desktop-integration installers have no automated test (neither `cli_dispatch.rs` nor anywhere
else) — `install-desktop-entry.sh` was instead run for real against a sandboxed `$HOME`/`TMPDIR` and
the actual binary `package-linux.sh` produces, confirmed idempotent on a rerun and fully reversed by
`--uninstall`; `Install-LumenShortcut.ps1` could not be run at all in this Linux-only environment and
was only reviewed by eye against `Install-LumenServeTask.ps1`'s own already-shipped conventions.

---

## Why these six and not others

Each engine above extends code that already exists and is already tested, rather than opening a new
front. None require an account, a cloud service, or new infrastructure — consistent with the
project's stated LAN-first, offline-primary posture. Each closes a gap that was found by reading the
actual source, not by extrapolating from the aspirational roadmap: a `library_version` nothing drove
(now driven by a manual rescan trigger — see §A's own update note for exactly how much of the section
that does and does not close), two fully-built crates nothing depends on, a fidelity model with no
feedback loop, a headless server with no way to ask it how it's doing, a decision ladder whose own
output nothing ever acted on, and — §F, the newest of the six — a CLI that could play a file but could
never be *handed* one the way every other player on the desktop is. That is the bar for
"engineering-grade" this document tries to hold itself to — a precise, named gap in real code, a
design that reuses this codebase's own established patterns, and an explicit test strategy, for every
item.
