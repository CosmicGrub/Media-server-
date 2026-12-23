# Media Server — Architecture & Research

Research, recommendations, and an implementation plan for a multi-platform media **player first**, media **server**
second — combining what's best about mpv, VLC, Kodi, Jellyfin, and Plex, with a sandboxed plugin ecosystem and an
optional, off-by-default AI operator agent.

> Codename used in the docs: **Lumen** (placeholder).

## Start here

| # | Document | What's in it |
|---|---|---|
| **00** | [Executive Summary & Recommended Stack](docs/00-executive-summary.md) | **Read this first.** The recommended stack, the five decisions that matter, honest scope assessment |
| 01 | [Competitive Analysis](docs/01-competitive-analysis.md) | Teardown of Plex/Jellyfin/Kodi/VLC/mpv/Infuse; the ten gaps to exploit |
| 02 | [System Architecture](docs/02-architecture.md) | Component map, crate layout, data flows, deployment topologies, non-functional targets |
| 03 | [Playback Engine](docs/03-playback-engine.md) | Codecs, containers, HDR/Dolby Vision, **remux & lossless-audio deep dive**, subtitles, shaders, the decision ladder, conformance corpus |
| 04 | [Platform Strategy](docs/04-platform-strategy.md) | Per-platform plans for PC / Android / iOS / web / TV; capability matrix; build, CI, distribution |
| 05 | [Server, Library & Streaming](docs/05-server-library.md) | Scanner, file identity, matching, metadata, artwork, transcoding, sync, search, live TV, API |
| 06 | [Plugin System](docs/06-plugin-system.md) | WebAssembly component plugins, WIT interfaces, permissions, registry, developer experience |
| 07 | [The Optional AI Agent](docs/07-ai-agent.md) | MCP tool surface, guardrails, local-vs-cloud models, the features that justify it |
| 08 | [Legal & Licensing](docs/08-legal-licensing.md) | FFmpeg/mpv licensing, codec patents, App Store conflicts, metadata provider terms, compliance checklist |
| 09 | [Roadmap & Effort](docs/09-roadmap.md) | Phasing, spikes with kill criteria, honest effort estimates, team shape |
| 10 | [Research Plan](docs/10-research-plan.md) | Open questions, reading list, codebases to study, competitive intelligence to gather |
| **11** | [**Compatibility Charter**](docs/11-compatibility-charter.md) | **The Universal Play Guarantee** — playback tiers, the complete container/codec/subtitle matrix, the full quality and resolution spectrum, and the honest list of what cannot work |
| **12** | [**Container Conformance**](docs/12-container-conformance.md) | **"Every MP4 and MKV plays perfectly"** — the exhaustive Matroska and ISOBMFF feature surface, track auto-selection, the universal recovery ladder |
| **13** | [**Remux & Transcode Matrices**](docs/13-remux-transcode-matrix.md) | Remux legality per codec×container, transcode decisions for video/audio/subtitles, segmented delivery, offline optimize jobs |
| — | [Conformance Corpus](conformance/) | The machine-readable test corpus that proves 11–13, with per-platform expected tiers |
| 14 | [Metadata, Artwork & Subtitles](docs/14-metadata-and-subtitles.md) | Provider fragments and merge, artwork selection, the subtitle acquisition ladder |
| **15** | [**Next-Generation Engines**](docs/15-next-generation-engines.md) | Four engines scoped against the code that actually shipped — persistent library index, integrity self-healing, fidelity calibration, paired-server health |

**Architecture Decision Records**
- [ADR-0001 — libmpv as the playback core](docs/adr/0001-playback-core.md)
- [ADR-0002 — LGPL-only native stack, dynamically linked](docs/adr/0002-lgpl-only-build.md)
- [ADR-0003 — Plugins as sandboxed WebAssembly components](docs/adr/0003-plugin-runtime.md)
- [ADR-0004 — Shared Rust core, thin native shells](docs/adr/0004-shared-rust-core-native-shells.md)

## The recommendation in one table

| Layer | Choice |
|---|---|
| AV core | **libmpv** (LGPL build) + FFmpeg (`--disable-gpl`) + **libplacebo** / `gpu-next` |
| Shared logic | **Rust** → UniFFI (Kotlin/Swift), Tauri (desktop), wasm-bindgen / REST (web) |
| Server | **Rust + axum + SQLite (WAL)**, Postgres optional |
| Desktop | **Tauri v2** + React (fallback: Qt 6) |
| Android / TV | **Kotlin + Compose / Compose for TV**, libmpv via NDK |
| Apple | **Swift + SwiftUI**, libmpv XCFramework, AVPlayer as a secondary path |
| Web | **React PWA**, MSE/CMAF + LL-HLS, WASM libass, WebCodecs enhancement path |
| Plugins | **Wasmtime + Component Model (WIT)**, capability-scoped, signed |
| AI agent | Separate opt-in process speaking **MCP**; local model default, cloud opt-in |

## The compatibility promise

Three guarantees, enforced by [the conformance corpus](conformance/) in CI on every platform — not marketing copy:

- **G0 — Universal Play.** If a file contains a stream FFmpeg can demux and decode, it plays. Container quirks,
  missing indexes, damaged headers, wrong extensions, and non-conformant muxing are the player's problem.
- **G1 — No Silent Degradation.** Any departure from bit-exact source reproduction is stated on screen, in plain
  language, with the specific cause.
- **G2 — No Refusal.** The player never says "unsupported format." Only DRM, physically-impossible hardware demands,
  and files with no decodable data may fail — each with a specific, actionable message.

Full specification in [11](docs/11-compatibility-charter.md), [12](docs/12-container-conformance.md), and
[13](docs/13-remux-transcode-matrix.md).

## The four things that make this different from what already exists

1. **Playback transparency.** Never transcode without an on-screen, human-readable reason. A one-key Playback Report
   showing the source streams, the chosen path, and every rejected path with its cause.
2. **Remux-grade correctness.** Real sink-level audio capability probing, TrueHD/Atmos and DTS-HD MA/DTS:X
   passthrough where the platform allows it, bit-perfect mode, BDMV/ISO/`.mpls` disc-structure fidelity — with an
   honest, in-app capability matrix instead of forum archaeology.
3. **mpv's quality ceiling in a mainstream product.** libplacebo tone mapping, and Anime4K / FSRCNNX / CAS shader
   packs as one-click per-library presets. No competitor has this.
4. **A library that survives you moving your files.** Content-derived identity as a stable key, so renames, moves,
   and remounts never cost watch state.

## Honest scope note

This is roughly **8+ engineer-years** to reach "all of the above, production-ready, on four platforms." The roadmap
is sequenced so each phase ships something usable on its own, starting with a desktop + Android player that beats VLC
on hard files. If resources are limited, stopping at Phase 2 or 3 and being excellent there is a real product;
40% of ten features on six platforms is not. See [docs/09-roadmap.md](docs/09-roadmap.md).

## Repository layout

| Path | Contents |
|---|---|
| [`docs/`](docs/) | Architecture, research, and the compatibility specification (00–15 + ADRs) |
| [`crates/`](crates/) | The shared Rust core — see below |
| [`conformance/`](conformance/) | The machine-readable corpus proving docs 11–13 |
| [`native/`](native/) | LGPL-only build recipes for FFmpeg / mpv / libplacebo (ADR-0002) |
| [`ci/`](ci/) | Blocking gates, incl. `license-gate.sh` |

## Status

**Phase 0 in progress.** Research and architecture complete; the shared core that everything else
depends on is implemented and tested.

```bash
cargo test --workspace     # 1017 tests (doc-tests aside), 52 of them in the *_props property suites
ci/license-gate.sh         # ADR-0002 licence posture
python3 conformance/runner/coverage.py
```

| Crate | What it is | Tests |
|---|---|---|
| [`lumen-model`](crates/lumen-model) | Containers, codecs, streams, colour/HDR, remux carriage rules | 38 |
| [`lumen-caps`](crates/lumen-caps) | Client and **sink-level** capability model | 9 |
| [`lumen-playback`](crates/lumen-playback) | **The playback decision ladder** and track auto-selection | 35 + 23 |
| [`lumen-identity`](crates/lumen-identity) | Move-surviving content sketch | 18 |
| [`lumen-probe`](crates/lumen-probe) | Content sniffing, MKV/MP4 structural analysis, the recovery ladder | 88 + 10 |
| [`lumen-match`](crates/lumen-match) | Filename parsing and candidate ranking (research R8) | 41 + 18 |
| [`lumen-meta`](crates/lumen-meta) | Provider abstraction, artwork selection, field merge with provenance | 50 + 8 |
| [`lumen-subs`](crates/lumen-subs) | Subtitle acquisition ladder, ASR/translation gating, sync correction | 62 |
| [`lumen-index`](crates/lumen-index) | Persisted incremental library index and byte-level verification | 53 |
| [`lumen-exec`](crates/lumen-exec) | Remux execution engine | 20 |
| [`lumen-segment`](crates/lumen-segment) | HLS/DASH playlist and segment planning | 42 |
| [`lumen-discovery`](crates/lumen-discovery) | SSDP responder, DLNA `ContentDirectory`, DIDL-Lite | 49 |
| [`lumen-play`](crates/lumen-play) | **The runnable thing**: `lumen` CLI, and `lumen serve` — paired TLS remote control, HLS/DASH/VR delivery, DLNA | 360 + 35 |

Where a row reads `a + b`, `a` is the crate's unit tests and `b` its `tests/` suites — the property
suites (`parse_props` 11, `meta_props` 8, `ladder_props` 23, `probe_props` 10) plus `lumen-match`'s
corpus and `lumen-play`'s four end-to-end suites (`cli_dispatch`, `dlna_serve`,
`local_remux_preflight`, `remote_serve`). The rows sum to 959; the other 58 of the 1017 belong to
[`spikes/s1-compositing`](spikes/s1-compositing), a workspace member but not a crate of the core.

The runnable player and server is [`crates/lumen-play`](crates/lumen-play) — its README covers the
commands, `lumen serve`, pairing, and what has and has not been verified on real hardware.

Two deliberate choices about order. The **ladder** came first because ADR-0004 makes it the one piece
that must never diverge across clients. The **probe layer** came second because guarantees G0 and G2
rest on it: content sniffing over extension trust, and an escalation ladder that only DRM, an absent
decoder, or genuinely undecodable data may exhaust.

Everything is property-tested, and the properties plus the labelled filename corpus have found
**eighteen real bugs** so far — including plans that emitted a container the client could not open, a
panic on any 12–15 byte MP4 header (a denial of service on a watched folder), and an asymmetric title
similarity that made candidate ranking depend on argument order.

The filename parser scores **100% on all three fields** across the 83-row labelled corpus
([`crates/lumen-match/fixtures/filenames.tsv`](crates/lumen-match/fixtures/filenames.tsv)) — the
research-item-R8 benchmark. Its distinguishing feature is using the **probed runtime** as a matching
signal, which resolves remakes that title-and-year scoring cannot, and treating ambiguity as a real
outcome rather than silently taking the first result.

Remaining Phase 0 spikes and their status: [docs/09-roadmap.md](docs/09-roadmap.md) §2.
See [CONTRIBUTING.md](CONTRIBUTING.md) for the four rules that govern changes here.
