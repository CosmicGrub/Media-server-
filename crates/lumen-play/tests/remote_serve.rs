//! End-to-end verification of `lumen serve` against real mpv.
//!
//! Every other test of `remote::protocol` and `remote::pairing` checks logic in isolation. This is
//! the one that proves the pieces actually work assembled: a real `lumen serve` process, a TLS
//! connection standing in for a phone -- pinning the fingerprint the server prints, the same way a
//! real client is meant to on first pair -- pairing with the code the server printed, then driving a
//! real mpv instance through play, seek, and volume and reading real state back. It is skipped
//! rather than failed when mpv is not on `PATH`, the same convention the rest of the crate's
//! mpv-dependent tests use — this is infrastructure, not a defect, when it happens in CI on a
//! platform without mpv preinstalled.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use sha2::{Digest, Sha256};

/// One TLS connection standing in for a phone. `rustls::StreamOwned` implements both `Write` and
/// `BufRead` itself (see `remote/tls.rs`'s doc on why the production server relies on the same
/// thing) — no separate `BufReader` wrapper needed, and no `try_clone` split either, since this test
/// only ever writes a request and then reads its reply, never both at once.
type ClientTls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// Verifies a server's certificate against one pinned fingerprint, exactly the way a real client is
/// meant to the moment it is shown a fingerprint alongside a pairing code (trust-on-first-use — see
/// `remote/tls.rs`'s module doc). No hostname or CA chain is ever checked; the fingerprint is this
/// server's entire identity as far as this test (and a real client) is concerned.
#[derive(Debug)]
struct PinnedFingerprint(String);

/// `ring::default_provider()` is deprecated in favor of the post-quantum-capable `aws-lc-rs`
/// backend -- the same deliberate, not-yet-made decision `remote/tls.rs`'s own
/// `install_crypto_provider` documents and allows. This test cannot import that helper directly
/// (`lumen-play` is a binary crate with no library target an integration test can link against,
/// per this file's own module doc), so it gets one local copy of the same reasoning instead of
/// six independent ones.
#[allow(deprecated)]
impl ServerCertVerifier for PinnedFingerprint {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = Sha256::digest(end_entity.as_ref());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if hex == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "certificate fingerprint mismatch: pinned {}, got {hex}",
                self.0
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Installs rustls's crypto backend for this test's own `ClientConfig`/`ClientConnection` -- the
/// one-helper-not-six version of the deprecation this file's `#[allow(deprecated)]` on
/// `ServerCertVerifier for PinnedFingerprint` already explains. Idempotent: a second, failed
/// install because one is already there is the expected, harmless outcome across this file's many
/// independent `#[test]` functions, each standing up its own server and client.
#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// A tiny hand-rolled JSON line, matching exactly the shape `lumen_play::remote::protocol::ClientMessage::parse` expects. Not the `json` module's own writer — that is a private detail of the
/// binary crate, unreachable from an external integration test, and duplicating four lines of
/// `format!` here is cheaper than exposing internals just to test them from the outside.
fn request(id: &str, body: &str) -> String {
    format!("{{\"id\":\"{id}\",{body}}}\n")
}

/// One JSON object per line back from the server. Only pulls out the handful of fields the test
/// needs to assert on — this is a probe, not a second protocol implementation.
struct Reply(serde_json_lite::Map);

mod serde_json_lite {
    //! Just enough of a JSON reader to check the server's replies, independent of the crate under
    //! test's own parser — using `lumen_play`'s own JSON reader to verify `lumen_play`'s own output
    //! would not catch a bug shared by both.
    use std::collections::BTreeMap;

    #[derive(Debug, Clone)]
    #[allow(dead_code)] // Num's payload rounds out the JSON grammar; this probe never reads it back.
    pub enum Val {
        Null,
        Bool(bool),
        Num(f64),
        Str(String),
        Map(BTreeMap<String, Val>),
    }
    pub type Map = BTreeMap<String, Val>;

    pub fn parse(s: &str) -> Map {
        let mut chars = s.trim().chars().peekable();
        let v = value(&mut chars);
        match v {
            Val::Map(m) => m,
            _ => BTreeMap::new(),
        }
    }

    fn skip_ws(c: &mut std::iter::Peekable<std::str::Chars>) {
        while matches!(c.peek(), Some(w) if w.is_whitespace()) {
            c.next();
        }
    }

    fn value(c: &mut std::iter::Peekable<std::str::Chars>) -> Val {
        skip_ws(c);
        match c.peek() {
            Some('{') => object(c),
            Some('"') => Val::Str(string(c)),
            Some('t') => {
                for _ in 0..4 {
                    c.next();
                }
                Val::Bool(true)
            }
            Some('f') => {
                for _ in 0..5 {
                    c.next();
                }
                Val::Bool(false)
            }
            Some('n') => {
                for _ in 0..4 {
                    c.next();
                }
                Val::Null
            }
            Some('[') => {
                c.next();
                loop {
                    skip_ws(c);
                    if c.peek() == Some(&']') {
                        c.next();
                        break;
                    }
                    value(c);
                    skip_ws(c);
                    if c.peek() == Some(&',') {
                        c.next();
                    }
                }
                Val::Null // Arrays are not needed by this probe today.
            }
            _ => {
                let mut s = String::new();
                while matches!(c.peek(), Some(ch) if !",}] \t\n".contains(*ch)) {
                    s.push(c.next().unwrap());
                }
                Val::Num(s.parse().unwrap_or(0.0))
            }
        }
    }

    fn string(c: &mut std::iter::Peekable<std::str::Chars>) -> String {
        c.next(); // opening quote
        let mut s = String::new();
        while let Some(ch) = c.next() {
            match ch {
                '"' => break,
                '\\' => {
                    if let Some(esc) = c.next() {
                        s.push(match esc {
                            'n' => '\n',
                            't' => '\t',
                            '"' => '"',
                            '\\' => '\\',
                            other => other,
                        });
                    }
                }
                other => s.push(other),
            }
        }
        s
    }

    fn object(c: &mut std::iter::Peekable<std::str::Chars>) -> Val {
        c.next(); // '{'
        let mut m = BTreeMap::new();
        loop {
            skip_ws(c);
            if c.peek() == Some(&'}') {
                c.next();
                break;
            }
            skip_ws(c);
            let key = string(c);
            skip_ws(c);
            c.next(); // ':'
            let v = value(c);
            m.insert(key, v);
            skip_ws(c);
            if c.peek() == Some(&',') {
                c.next();
            }
        }
        Val::Map(m)
    }
}

impl Reply {
    fn parse(line: &str) -> Self {
        Self(serde_json_lite::parse(line))
    }
    fn str(&self, key: &str) -> Option<String> {
        match self.0.get(key) {
            Some(serde_json_lite::Val::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }
    fn bool(&self, key: &str) -> Option<bool> {
        match self.0.get(key) {
            Some(serde_json_lite::Val::Bool(b)) => Some(*b),
            _ => None,
        }
    }
    fn ty(&self) -> Option<String> {
        self.str("type")
    }
    /// A nested object field — `Health`'s reply carries its payload under `result` rather than at the
    /// top level, the same shape `Library`'s reply already uses.
    fn map(&self, key: &str) -> Option<serde_json_lite::Map> {
        match self.0.get(key) {
            Some(serde_json_lite::Val::Map(m)) => Some(m.clone()),
            _ => None,
        }
    }
}

/// A numeric field inside any parsed object, not just a top-level [`Reply`] — needed for `Health`'s
/// `result` object, which [`Reply`]'s own accessors do not reach into.
fn num_in(m: &serde_json_lite::Map, key: &str) -> Option<f64> {
    match m.get(key) {
        Some(serde_json_lite::Val::Num(n)) => Some(*n),
        _ => None,
    }
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let anchor = 0u8;
        let d = std::env::temp_dir().join(format!(
            "lumen-serve-it-{tag}-{}-{:x}",
            std::process::id(),
            std::ptr::from_ref(&anchor) as usize
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Kills the wrapped `lumen serve` child process (and, via `Child::kill`, its own child mpv) on drop
/// -- including when a panicking assertion unwinds through the scope holding it, which a bare `Child`
/// never does (`std` never kills a child process just because its handle was dropped). Without this,
/// a single failed assertion anywhere between spawning the server and this test's own explicit
/// `kill()`/`wait()` at the end leaks a `lumen serve` process still bound to this test's port --
/// exactly the kind of leak that turns one flaky assertion into an unrelated "address already in use"
/// failure in a later run. `Deref`/`DerefMut` to `Child` so every existing call site
/// (`.stdout.take()`, `.stderr.take()`, `.kill()`, `.wait()`) keeps working unchanged.
struct KillOnDrop(std::process::Child);
impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mpv_on_path() -> bool {
    std::process::Command::new("mpv")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A short, real, playable file — encoded once per test run rather than checked into the repo,
/// matching how the rest of the crate's mpv-dependent tests source their media.
fn encode_probe_file(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("Probe.mkv");
    let status = std::process::Command::new("mpv")
        .args([
            "av://lavfi:testsrc2=size=160x90:rate=8:duration=3",
            "--audio-file=av://lavfi:sine=frequency=440:duration=3",
            &format!("--o={}", path.display()),
            "--ovc=libx264",
            "--ovcopts=preset=ultrafast",
            "--oac=aac",
            "--msg-level=all=error",
        ])
        .status()
        .expect("mpv must be runnable to encode the probe file");
    assert!(status.success(), "encoding the probe file failed");
    assert!(path.exists());
    path
}

#[test]
fn a_client_pairs_plays_seeks_and_reads_state_back_from_real_mpv() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("basic");
    let file = encode_probe_file(&dir.0);

    // `dirs_next_config_dir` (pairing tokens, the pinned TLS cert, its expiry sidecar) resolves from
    // `XDG_CONFIG_HOME`/`HOME`/`APPDATA` depending on platform -- pointed at a fresh directory under
    // this test's own `TempDir` rather than left to fall through to whatever this machine's real
    // `~/.config/lumen` happens to already hold. Without this, a cert left over from an earlier run
    // (generated before, say, expiry tracking existed) gets silently reused, and this test's own
    // assertions about a *freshly generated* cert would be exercising leftover state instead.
    let config_dir = dir.0.join("config");
    // A distinct, unlikely-to-collide port per test run, so this test can run alongside CI's other
    // suites without fighting anyone else for a fixed port number.
    let port = 17000 + (std::process::id() % 4000) as u16;
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--",
                "--vo=null", // No display in CI or this container; audio/video pipeline still runs.
                "--ao=null", // No audio device either, for the same reason.
                // `spawn_idle_mpv` hardcodes `--force-window=yes` so a real desktop `lumen serve` shows a
                // window the moment it starts, before any file is loaded. `--vo=null` alone does not
                // cancel that: mpv still tries to create the window, and on a Windows CI runner (which has
                // no interactive window station — it runs as a service session) that creation call can
                // block indefinitely, well before mpv ever reaches its IPC command loop. That is why every
                // property/command sent over the pipe just sat there un-drained: mpv was never getting far
                // enough into startup to read it, not any bug in the client-side IPC or driver code. Extra
                // args come last and win (see `spawn_idle_mpv`'s doc comment), so this cancels it.
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    // mpv's own errors -- an unopenable file, a missing decoder, a rejected IPC command -- land on
    // the server's stderr and were previously discarded outright, so a failure here had no more to
    // go on than "the player is not responding". Forwarded live rather than buffered and printed on
    // panic: the reader thread outlives the `Command` handle, and a buffer nothing ever flushes is
    // no more useful than /dev/null.
    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    // The pairing code is on stdout, the first useful thing the server prints. Read lines until it
    // shows up rather than sleeping a fixed guess, which would be either too slow or too flaky.
    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        // Every line the server prints before this point was previously discarded silently unless
        // it happened to be the one this loop was looking for -- which swallowed whole diagnostics
        // (`drive_mpv`'s own startup/timing lines among them) before a human ever saw them.
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");
    assert_eq!(code.len(), 6, "pairing code should be six digits, got {code:?}");

    // The TLS fingerprint is on stdout too, right after the pairing code -- a real client pins this
    // the same moment it is shown the code (see remote/tls.rs's module doc). Keep reading the same
    // `lines` iterator rather than starting a new deadline loop, so the two lines cannot be confused
    // even if the server's print order ever changes.
    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
            break;
        }
    }
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");

    // Everything the server logs after this point (including `drive_mpv`'s own per-command timing)
    // still has to be drained, or two real bugs follow: the lines themselves are invisible to this
    // test's own output, and -- worse -- once the OS pipe buffer behind `Stdio::piped()` fills, the
    // server's next `println!` blocks waiting for a reader that will never come back, which would
    // make the server itself appear to hang for a reason that has nothing to do with mpv at all.
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();

    // Give the listener a moment to actually be accepting connections — it starts after the
    // pairing code is printed, so there is a real (if short) window between the two.
    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));

    // Pair.
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let paired = read_reply(&mut tls);
    assert_eq!(
        paired.ty().as_deref(),
        Some("paired"),
        "expected a paired reply, got {:?}",
        paired.0
    );
    let token = paired.str("token").expect("a paired reply must carry a token");
    assert_eq!(token.len(), 32, "token should be 32 hex characters");

    // A wrong code afterwards must fail — the code was consumed by the successful pairing above and
    // must not be replayable.
    let mut second = connect_tls(port, &fingerprint, Duration::from_secs(5));
    second
        .write_all(request("x", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let replay = read_reply(&mut second);
    assert_eq!(replay.bool("ok"), Some(false), "a consumed pairing code must not work twice");
    drop(second);

    // Play the real file.
    let escaped = file.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
    tls.write_all(request("2", &format!("\"type\":\"play\",\"path\":\"{escaped}\"")).as_bytes())
        .unwrap();
    let play_reply = read_reply(&mut tls);
    assert_eq!(play_reply.bool("ok"), Some(true), "play must be accepted: {:?}", play_reply.0);

    // A state push should arrive on its own — nobody asked for it — naming the file now playing.
    // Read lines until a `state` message names a path (an earlier idle `state` with nothing playing
    // may arrive first, since the driver thread polls on its own schedule).
    let mut saw_playing = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let msg = read_message(&mut tls);
        if msg.ty().as_deref() == Some("state")
            && let Some(serde_json_lite::Val::Map(np)) = msg.0.get("now_playing")
            && np.get("path").is_some()
        {
            saw_playing = true;
            break;
        }
    }
    assert!(saw_playing, "expected an unprompted state push naming the file now playing");

    // Seek and set the volume; both must be accepted by the real mpv process, not just parsed.
    tls.write_all(request("3", "\"type\":\"seek\",\"position_ms\":1500").as_bytes()).unwrap();
    assert_eq!(read_reply(&mut tls).bool("ok"), Some(true));

    tls.write_all(request("4", "\"type\":\"volume\",\"level\":40").as_bytes()).unwrap();
    assert_eq!(read_reply(&mut tls).bool("ok"), Some(true));

    // An unauthenticated second connection must be refused any command other than pair/auth — this
    // is the one behaviour that, if broken, means anyone on the LAN controls the player.
    let mut stranger = connect_tls(port, &fingerprint, Duration::from_secs(5));
    stranger.write_all(request("5", "\"type\":\"pause\"").as_bytes()).unwrap();
    let refused = read_reply(&mut stranger);
    assert_eq!(
        refused.bool("ok"),
        Some(false),
        "an unauthenticated socket must not control playback"
    );

    // A returning client authenticates with the token rather than the (already consumed) code.
    stranger
        .write_all(request("6", &format!("\"type\":\"auth\",\"token\":\"{token}\"")).as_bytes())
        .unwrap();
    let authed = read_reply(&mut stranger);
    assert_eq!(
        authed.bool("ok"),
        Some(true),
        "the token from pairing must work on a new connection"
    );

    // Health -- docs/15 §D. Two connections (`tls` and `stranger`) are authenticated and still open
    // at this point, so the count must reflect both, not just the one that asked.
    tls.write_all(request("7", "\"type\":\"health\"").as_bytes()).unwrap();
    let health = read_reply(&mut tls);
    assert_eq!(health.bool("ok"), Some(true), "health must be accepted: {:?}", health.0);
    let result = health.map("result").expect("a health reply must carry a result object");

    let roundtrip = num_in(&result, "mpv_roundtrip_ms")
        .expect("mpv_roundtrip_ms must be a real number for a live, responsive mpv");
    assert!(
        roundtrip < 5000.0,
        "a live mpv should answer well under the 5s command deadline: {roundtrip}ms"
    );

    let cert_expiry = num_in(&result, "tls_cert_expires_in_secs")
        .expect("a freshly generated certificate must report a real expiry, not null");
    assert!(
        cert_expiry > 0.0,
        "a freshly generated cert must not already be expired: {cert_expiry}s"
    );

    let disk = num_in(&result, "free_disk_bytes")
        .expect("free disk space on a real, existing temp directory must be a real number");
    assert!(disk > 0.0, "a real volume must report some free space: {disk}");

    let paired =
        num_in(&result, "paired_client_count").expect("paired_client_count must be a number");
    assert!(paired >= 2.0, "both `tls` and `stranger` are authenticated and still open: {paired}");

    // This library was only ever scanned in memory by `lumen serve`, never reindexed via `lumen
    // reindex`/`lumen verify` -- honestly unknown, not fabricated as "just now".
    assert!(
        matches!(
            result.get("library_last_indexed_unix_secs"),
            None | Some(serde_json_lite::Val::Null)
        ),
        "a never-reindexed library must report unknown freshness, got {:?}",
        result.get("library_last_indexed_unix_secs")
    );

    // Tier 3a: HTTP media streaming, multiplexed onto the same TLS listener and pinned fingerprint --
    // no second port, no second certificate to trust. A real GET, authenticated with the token pairing
    // already issued, must return the file's real bytes with a container-derived Content-Type.
    let full_bytes = std::fs::read(&file).unwrap();
    let encoded_path = file.to_str().unwrap().replace(' ', "%20");

    let mut whole = connect_tls(port, &fingerprint, Duration::from_secs(5));
    whole
        .write_all(
            format!("GET /stream/{encoded_path}?token={token} HTTP/1.1\r\nHost: x\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let (status, headers, body) = read_http_response(&mut whole);
    assert_eq!(status, 200, "a plain GET with a valid token must succeed");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("matroska")),
        "expected a Matroska content-type, got {headers:?}"
    );
    assert_eq!(body, full_bytes, "the streamed bytes must match the file on disk exactly");

    // A ranged request -- the mechanism every real player uses to seek -- gets back exactly the slice
    // asked for, as 206, not the whole file.
    let mut ranged = connect_tls(port, &fingerprint, Duration::from_secs(5));
    ranged
        .write_all(
            format!(
                "GET /stream/{encoded_path}?token={token} HTTP/1.1\r\nHost: x\r\n\
                 Range: bytes=0-99\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let (status, headers, body) = read_http_response(&mut ranged);
    assert_eq!(status, 206, "a Range request must be answered as Partial Content");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-range") && v.starts_with("bytes 0-99/")),
        "expected a Content-Range header naming the served slice, got {headers:?}"
    );
    assert_eq!(body, &full_bytes[0..100], "a ranged GET must return exactly that slice");

    // No token at all -- the whole point of putting streaming behind the same auth as control -- must
    // be refused, not silently served.
    let mut anon = connect_tls(port, &fingerprint, Duration::from_secs(5));
    anon.write_all(format!("GET /stream/{encoded_path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .unwrap();
    let (status, _, _) = read_http_response(&mut anon);
    assert_eq!(status, 401, "streaming without a token must be refused");

    // Tier 3d: the VR cinema shell is the same static bytes for anyone, no token required to fetch
    // the page itself -- only the `/stream/<path>` URL it builds client-side is ever checked.
    let mut vr = connect_tls(port, &fingerprint, Duration::from_secs(5));
    vr.write_all(b"GET /vr HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let (status, headers, body) = read_http_response(&mut vr);
    assert_eq!(status, 200, "the VR shell needs no token to fetch");
    assert!(
        headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("html")),
        "expected an HTML content-type, got {headers:?}"
    );
    let page = String::from_utf8(body).expect("the VR page must be valid UTF-8");
    assert!(page.contains("requestSession"), "the page must actually request an XR session");
    assert!(page.contains("/stream/"), "the page must build a /stream/ URL, not invent a new one");

    // Kept explicit even though `KillOnDrop` will do this again on scope exit regardless -- a
    // double kill()/wait() is harmless (both discard their `Result`), and an explicit stop here
    // reaps the process the moment the test's real work is done rather than waiting for drop order.
    let _ = server.kill();
    let _ = server.wait();
}

/// `docs/15` §A's manual-trigger MVP, proven against a real `lumen serve` process: `library_version`
/// starts at 0 (unchanged from before this existed), a file dropped into the library after startup is
/// invisible until a real `rescan` request re-walks the tree, and the version that comes back in the
/// `Rescan` reply is the same one the very next unprompted `state` push carries -- not a second,
/// independently-tracked number that could drift from what clients actually see. Also proves the
/// version only moves when a rescan actually finds something different: a rescan that sees the exact
/// same library it already had must leave `library_version` untouched, and a later rescan that finds
/// a genuinely new file must bump it again -- a real content comparison, not a counter that either
/// bumps on every call or stops bumping altogether.
#[test]
fn rescan_makes_library_version_real_and_reflects_a_newly_added_file() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("rescan");
    let first = encode_probe_file(&dir.0);
    let config_dir = dir.0.join("config");
    let port = 21500 + (std::process::id() % 4000) as u16;
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--",
                "--vo=null",
                "--ao=null",
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
        }
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
        }
        if code.is_some() && fingerprint.is_some() {
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();
    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let paired = read_reply(&mut tls);
    assert_eq!(paired.ty().as_deref(), Some("paired"));

    // The very first unprompted state push must carry the same `library_version: 0` every state push
    // did before this feature existed -- a server that has never been asked to rescan must not report
    // a version that implies it already re-walked something on its own.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut saw_initial_version = None;
    while std::time::Instant::now() < deadline {
        let msg = read_message(&mut tls);
        if msg.ty().as_deref() == Some("state") {
            saw_initial_version = num_in(&msg.0, "library_version");
            break;
        }
    }
    assert_eq!(
        saw_initial_version,
        Some(0.0),
        "library_version must start at 0, unchanged from before a rescan was ever requested"
    );

    // Drop a second real file into the library while the server is already running -- exactly the
    // scenario `server.rs`'s own "one snapshot taken at startup, never refreshed" limitation named.
    let second = encode_probe_file2(&dir.0);
    assert_ne!(second, first, "the two probe files must actually be distinct paths");

    tls.write_all(request("2", "\"type\":\"rescan\"").as_bytes()).unwrap();
    let rescan_reply = read_reply(&mut tls);
    assert_eq!(
        rescan_reply.bool("ok"),
        Some(true),
        "rescan must be accepted: {:?}",
        rescan_reply.0
    );
    let result = rescan_reply.map("result").expect("a rescan reply must carry a result object");
    assert_eq!(
        num_in(&result, "file_count"),
        Some(2.0),
        "the fresh walk must see both the original and the newly added file"
    );
    assert_eq!(
        num_in(&result, "library_version"),
        Some(1.0),
        "the first rescan must bump the version from 0 to 1"
    );

    // The very next state push must carry the same version the rescan reply just reported -- a client
    // watching state pushes alone (never issuing its own rescan) must see the same number a client
    // that requested the rescan directly was told, not a second, independently-tracked value.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saw_bumped_version = None;
    while std::time::Instant::now() < deadline {
        let msg = read_message(&mut tls);
        if msg.ty().as_deref() == Some("state") {
            let v = num_in(&msg.0, "library_version");
            if v == Some(1.0) {
                saw_bumped_version = v;
                break;
            }
        }
    }
    assert_eq!(
        saw_bumped_version,
        Some(1.0),
        "the next state push must carry the version the rescan reply just reported"
    );

    // A second rescan with nothing new on disk must NOT bump the version -- a fresh walk that finds
    // exactly the same library it already had is not a change, and bumping anyway would spuriously
    // invalidate every paired client's cached library listing on a rescan that found nothing.
    // (Diffing against a previous run's *content*, not skipping unchanged files during the walk
    // itself -- that finer-grained tracking is the larger, deliberately deferred `lumen-index`-backed
    // engine `docs/15` §A describes, not this.)
    tls.write_all(request("3", "\"type\":\"rescan\"").as_bytes()).unwrap();
    let second_rescan = read_reply(&mut tls);
    let result = second_rescan.map("result").expect("a rescan reply must carry a result object");
    assert_eq!(num_in(&result, "file_count"), Some(2.0), "still the same two real files");
    assert_eq!(
        num_in(&result, "library_version"),
        Some(1.0),
        "a rescan that finds nothing different must not bump the version"
    );

    // A third rescan, after a genuinely new file appears, must bump the version again -- proof this
    // is a real content comparison against the previous scan, not a mode that simply stopped bumping
    // altogether. A dummy file is enough here -- `scan::scan` classifies by extension and name, not
    // by successfully decoding the bytes (see the watcher tests below), and this rescan is never
    // asked to play it.
    std::fs::write(dir.0.join("Third.mkv"), b"not a real container, just needs to exist").unwrap();
    tls.write_all(request("4", "\"type\":\"rescan\"").as_bytes()).unwrap();
    let third_rescan = read_reply(&mut tls);
    let result = third_rescan.map("result").expect("a rescan reply must carry a result object");
    assert_eq!(num_in(&result, "file_count"), Some(3.0), "the fresh walk must see all three files");
    assert_eq!(
        num_in(&result, "library_version"),
        Some(2.0),
        "a rescan that genuinely finds something new must bump the version"
    );

    // An unauthenticated socket must not be able to trigger a filesystem walk any more than it can
    // control playback -- the same posture the existing test already proves for `pause`.
    let mut stranger = connect_tls(port, &fingerprint, Duration::from_secs(5));
    stranger.write_all(request("5", "\"type\":\"rescan\"").as_bytes()).unwrap();
    let refused = read_reply(&mut stranger);
    assert_eq!(
        refused.bool("ok"),
        Some(false),
        "an unauthenticated socket must not trigger a rescan"
    );

    let _ = server.kill();
    let _ = server.wait();
}

/// The pid of a direct child process of `parent_pid` whose command name contains `name_substr`, or
/// `None` if no such child exists right now — polled by [`wait_for_child_pid_named`] rather than
/// trusted on a single read, since mpv's launch is asynchronous from this test's point of view. Shells
/// out to `ps` rather than reading `/proc` by hand: `unsafe_code` is denied workspace-wide the same
/// way the crate's own dependencies note elsewhere, and a plain external command needs none.
#[cfg(unix)]
fn find_child_pid_named(parent_pid: u32, name_substr: &str) -> Option<u32> {
    let out = std::process::Command::new("ps").args(["-eo", "pid=,ppid=,comm="]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let pid: u32 = parts.next()?.parse().ok()?;
        let ppid: u32 = parts.next()?.parse().ok()?;
        let comm = parts.next().unwrap_or("");
        if ppid == parent_pid && comm.contains(name_substr) {
            return Some(pid);
        }
    }
    None
}

/// Polls [`find_child_pid_named`] until it finds a match or `timeout` elapses — the same
/// deadline-loop convention every other wait in this file already follows for server-side behaviour
/// whose timing is this test's to observe, not to control.
#[cfg(unix)]
fn wait_for_child_pid_named(parent_pid: u32, name_substr: &str, timeout: Duration) -> Option<u32> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(pid) = find_child_pid_named(parent_pid, name_substr) {
            return Some(pid);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The pid of *any* direct child of `parent_pid`, regardless of its command name — used where the
/// child's `comm` is not reliably predictable up front (a shebang script executed via `binfmt_script`
/// reports the interpreter's own name, e.g. `sh` or `dash`, not the script's), but exactly one child
/// process is known to exist at the point this is called, so "any child" and "the child this test
/// cares about" are the same thing.
#[cfg(unix)]
fn find_any_child_pid(parent_pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps").args(["-eo", "pid=,ppid="]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let pid: u32 = parts.next()?.parse().ok()?;
        let ppid: u32 = parts.next()?.parse().ok()?;
        if ppid == parent_pid {
            return Some(pid);
        }
    }
    None
}

/// Polls [`find_any_child_pid`] until it finds a match or `timeout` elapses — the same deadline-loop
/// convention [`wait_for_child_pid_named`] already follows.
#[cfg(unix)]
fn wait_for_any_child_pid(parent_pid: u32, timeout: Duration) -> Option<u32> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Some(pid) = find_any_child_pid(parent_pid) {
            return Some(pid);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether a process with this pid still exists — `kill -0` sends no signal, it only checks.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // Stderr is suppressed, not left to inherit: a dead pid answering "No such process" is the
    // expected, common case every poll loop below hits at least once, not a real error worth
    // printing into this test's own output every time.
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// mpv-orphaned-on-exit: a SIGTERM delivered to a real `lumen serve` process must kill the mpv child
/// it already spawned before the process itself exits, not leave it running with nothing left to
/// reap it -- the documented Windows Scheduled Task / systemd / Docker restart path (`DEVICE.md`,
/// `docs/05`) sends exactly this signal on every restart. Unix-only: this drives the signal by
/// shelling out to `kill -TERM`, which has no equivalent on Windows, and `Child::kill` (used
/// everywhere else in this file to end a test's own server) sends `SIGKILL`, not `SIGTERM`, so it
/// cannot stand in for what this test actually needs to prove.
#[cfg(unix)]
#[test]
fn sigterm_kills_the_mpv_child_before_the_server_exits() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("sigterm");
    let port = 39000 + (std::process::id() % 4000) as u16;
    let (mut server, _tls) = spawn_paired_server(&dir.0, port);
    let server_pid = server.id();

    let mpv_pid = wait_for_child_pid_named(server_pid, "mpv", Duration::from_secs(10))
        .expect("mpv must be running as a direct child of the server process");
    assert!(pid_alive(mpv_pid), "the mpv child must be alive right after startup");

    // Send a real SIGTERM -- not `Child::kill`, which is `SIGKILL` and would bypass the handler this
    // test exists to prove exists.
    let status = std::process::Command::new("kill")
        .args(["-TERM", &server_pid.to_string()])
        .status()
        .expect("the `kill` utility must be runnable");
    assert!(status.success(), "sending SIGTERM to the server process must succeed");

    // The server must actually exit -- `wait()` blocks until it does, with the deadline this test's
    // own harness timeout provides.
    let exit = server.0.wait().expect("the server process must be waitable after SIGTERM");
    assert!(!exit.success(), "a process that caught its own termination signal does not exit 0");

    // The real proof: the mpv child must be gone too, not merely reparented and still running. A
    // short poll rather than an immediate check -- `kill`/`wait` above already blocked until the
    // server process itself was gone, but the SIGTERM handler's own `Child::kill`/`wait` on mpv runs
    // just before that process actually exits, not necessarily before this test's next instruction.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_alive(mpv_pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !pid_alive(mpv_pid),
        "the mpv child (pid {mpv_pid}) must not outlive a server that caught SIGTERM"
    );
}

/// mpv-orphaned-on-exit, the harder case a first pass at this fix missed: a SIGTERM arriving *while
/// `lumen serve` is still inside its initial `Mpv::connect` retry loop* -- which, per `Mpv::connect`'s
/// own doc comment, can legitimately run for the full 20-second timeout on a slow or loaded host --
/// must still kill the mpv child that was already spawned. An earlier version of `run()` stored the
/// child into the shared `Arc<Mutex<Option<Child>>>` and installed the SIGTERM handler only *after*
/// `Mpv::connect` returned `Ok`, leaving that entire handshake as a window where a SIGTERM fell
/// through to the OS's default disposition (the process dies immediately, no handler runs) instead of
/// killing the mpv child that was already running. Reproduced here by pointing `LUMEN_MPV` at a
/// wrapper script that sleeps before `exec`ing into the real mpv binary, so the child process exists
/// immediately (proving mpv really has been spawned) while `Mpv::connect`'s IPC socket does not appear
/// until long after this test's SIGTERM lands.
///
/// Deliberately does not reuse `spawn_paired_server`: that helper waits for a pairing code and TLS
/// fingerprint on stdout, both printed only *after* `Mpv::connect` succeeds, so waiting for them would
/// by construction let `run()` get past the exact window this test exists to still be inside of.
#[cfg(unix)]
#[test]
fn sigterm_during_the_initial_mpv_connect_wait_still_kills_the_mpv_child() {
    use std::os::unix::fs::PermissionsExt;

    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("sigterm-during-connect");

    // Stands in for mpv: sleeps long enough to guarantee this test's SIGTERM lands while `run()` is
    // still inside `Mpv::connect`'s retry loop, then `exec`s into the real mpv with every argument
    // `spawn_idle_mpv` passed it (`--input-ipc-server` included), so a genuine mpv would come up
    // exactly as it does in every other test in this file once the sleep ends -- this test only needs
    // to interrupt before that.
    let wrapper = dir.0.join("slow-mpv.sh");
    std::fs::write(&wrapper, "#!/bin/sh\nsleep 8\nexec mpv \"$@\"\n").unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();

    let config_dir = dir.0.join("config");
    let bin = env!("CARGO_BIN_EXE_lumen");
    let port = 41000 + (std::process::id() % 4000) as u16;
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--",
                "--vo=null",
                "--ao=null",
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            // Overrides `mpvbin::find()`'s own search so `spawn_idle_mpv` launches the slow wrapper
            // above instead of a real mpv directly.
            .env("LUMEN_MPV", &wrapper)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );
    if let Some(stdout) = server.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                println!("[lumen serve stdout] {line}");
            }
        });
    }
    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }
    let server_pid = server.id();

    // The wrapper (not yet mpv itself, since it is still inside its own `sleep`) as the server's only
    // direct child -- proof `run()` really is still waiting on `Mpv::connect`, not already past it.
    let child_pid = wait_for_any_child_pid(server_pid, Duration::from_secs(5))
        .expect("the slow-mpv wrapper must be running as a direct child of the server process");
    assert!(pid_alive(child_pid), "the wrapper child must be alive right after startup");

    // Fire the SIGTERM now, deliberately still inside the sleep -- the exact window the fix above
    // closes: mpv (via the wrapper) already spawned, `Mpv::connect` not yet returned.
    let status = std::process::Command::new("kill")
        .args(["-TERM", &server_pid.to_string()])
        .status()
        .expect("the `kill` utility must be runnable");
    assert!(status.success(), "sending SIGTERM to the server process must succeed");

    let exit = server.0.wait().expect("the server process must be waitable after SIGTERM");
    assert!(!exit.success(), "a process that caught its own termination signal does not exit 0");

    // The real proof: the wrapper child (which, `exec`, never changes pid even once it becomes real
    // mpv) must not survive the server's exit. A short poll, not an immediate check -- the handler's
    // own `Child::kill`/`wait` on it runs just before the server process actually exits, not
    // necessarily before this test's very next instruction.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while pid_alive(child_pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        !pid_alive(child_pid),
        "the mpv child (pid {child_pid}, still inside its startup sleep when SIGTERM was sent) must \
         not outlive a server that caught SIGTERM during the initial `Mpv::connect` wait"
    );
}

/// mpv-no-self-heal: when mpv dies out from under a running `lumen serve` (a crash, or here, a
/// deliberate `SIGKILL` standing in for one), the driver thread must relaunch a fresh idle mpv,
/// reconnect over its IPC socket, and resume serving commands -- not exit for good and leave the
/// server answering every subsequent command with "the player is not responding" until a human
/// restarts the whole process by hand. Unix-only for the same reason `sigterm_kills_the_mpv_child...`
/// above is: finding and signalling the mpv child by pid shells out to `ps`/`kill`, neither of which
/// exists on Windows.
#[cfg(unix)]
#[test]
fn drive_mpv_respawns_after_the_player_dies_and_commands_keep_working() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("respawn");
    let file = encode_probe_file(&dir.0);
    let port = 43000 + (std::process::id() % 4000) as u16;
    let (mut server, mut tls) = spawn_paired_server(&dir.0, port);
    let server_pid = server.id();

    let mpv_pid = wait_for_child_pid_named(server_pid, "mpv", Duration::from_secs(10))
        .expect("mpv must be running as a direct child of the server process");

    // Kill mpv out from under the server with `SIGKILL` -- a crash, not a graceful `quit` the driver
    // might have a separate, easier path for.
    let status = std::process::Command::new("kill")
        .args(["-KILL", &mpv_pid.to_string()])
        .status()
        .expect("the `kill` utility must be runnable");
    assert!(status.success(), "killing the mpv child must succeed");

    // The driver must notice, relaunch a fresh idle mpv, and resume serving commands -- proven by a
    // real `play` request eventually succeeding again, not just by the server process staying alive
    // (which it would anyway; only the driver thread died in the pre-fix behaviour).
    let escaped = file.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let mut recovered = false;
    let mut attempt = 0;
    while std::time::Instant::now() < deadline {
        attempt += 1;
        tls.write_all(
            request(&format!("r{attempt}"), &format!("\"type\":\"play\",\"path\":\"{escaped}\""))
                .as_bytes(),
        )
        .unwrap();
        let reply = read_reply(&mut tls);
        if reply.bool("ok") == Some(true) {
            recovered = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(
        recovered,
        "the driver must respawn mpv and resume accepting commands after it dies out from under it"
    );

    // The respawned mpv must be a genuinely different process, not the same pid somehow still
    // running -- confirms this really was a fresh launch, not a fluke where the kill missed.
    let new_pid = wait_for_child_pid_named(server_pid, "mpv", Duration::from_secs(5))
        .expect("a fresh mpv must be running as a child of the server process");
    assert_ne!(new_pid, mpv_pid, "the driver must have launched a genuinely new mpv process");

    let _ = server.kill();
    let _ = server.wait();
}

/// no-search-wire-message: `ClientMessage::Search` over a real `lumen serve`, proving the whole path
/// end to end -- the request is parsed, matched against the real in-memory library `Library` itself
/// reads from, and answered with `ReplyBody::SearchResults` carrying only the matching entries.
#[test]
fn search_matches_titles_and_paths_case_insensitively_against_the_real_library() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("search");
    // Dummy files, not real encodes -- `scan::scan` classifies by extension and name, and this test
    // never plays anything, only lists and searches it. Two distinct titles under two distinct
    // folders, so a title-only search and a path-only search can each be proven to find one but not
    // the other.
    std::fs::create_dir_all(dir.0.join("Interstellar (2014)")).unwrap();
    std::fs::write(
        dir.0.join("Interstellar (2014)").join("Interstellar.mkv"),
        b"not a real container, just needs to exist",
    )
    .unwrap();
    std::fs::create_dir_all(dir.0.join("The Office")).unwrap();
    std::fs::write(
        dir.0.join("The Office").join("S01E01.mkv"),
        b"not a real container, just needs to exist",
    )
    .unwrap();
    let port = 47000 + (std::process::id() % 4000) as u16;
    let (mut server, mut tls) = spawn_paired_server(&dir.0, port);

    // Case-insensitive, matched against the title.
    let by_title = raw_reply(&mut tls, "s1", "\"type\":\"search\",\"query\":\"INTERSTELLAR\"");
    assert!(by_title.contains("\"ok\":true"), "search must be accepted: {by_title}");
    assert!(
        by_title.contains("Interstellar"),
        "a title search for \"INTERSTELLAR\" must find the Interstellar entry: {by_title}"
    );
    assert!(
        !by_title.contains("S01E01"),
        "a title search for \"INTERSTELLAR\" must not also return The Office: {by_title}"
    );

    // Matched against the path (a folder name the parsed title never carries) rather than the title.
    let by_path = raw_reply(&mut tls, "s2", "\"type\":\"search\",\"query\":\"the office\"");
    assert!(by_path.contains("\"ok\":true"), "a path-matching search must be accepted: {by_path}");
    assert!(
        by_path.contains("S01E01") || by_path.contains("The Office"),
        "a search for \"the office\" must match by folder path, not just title: {by_path}"
    );
    assert!(
        !by_path.contains("Interstellar.mkv"),
        "a search for \"the office\" must not also return Interstellar: {by_path}"
    );

    // A query nothing matches returns an accepted, empty result -- not an error.
    let empty = raw_reply(&mut tls, "s3", "\"type\":\"search\",\"query\":\"nonexistent\"");
    assert!(empty.contains("\"ok\":true"), "an unmatched query must still be accepted: {empty}");
    assert!(
        empty.contains("\"result\":[]"),
        "a query that matches nothing must return an empty result, not an error: {empty}"
    );

    // The pre-auth boundary itself (`ClientMessage::Search::is_pre_auth`) is already covered at the
    // wire-protocol level by `protocol.rs`'s own `a_search_request_parses_and_carries_its_query`, and
    // the general "an unauthenticated socket gets nothing but pair/auth" behaviour is already proven
    // end to end by `a_client_pairs_plays_seeks_and_reads_state_back_from_real_mpv` above -- this test
    // stays scoped to what is actually new here: the matching itself.
    let _ = server.kill();
    let _ = server.wait();
}

/// Sends one request and returns the raw reply line, skipping any interleaved `state` pushes --
/// generalises `library_reply_raw`'s own approach (kept as a thin wrapper around this) to an
/// arbitrary request body, needed here because `Reply`'s parser discards array structure (see
/// `serde_json_lite`'s own comment) and a search/library reply's `result` array is exactly what these
/// tests need to look inside.
fn raw_reply(tls: &mut ClientTls, id: &str, request_body: &str) -> String {
    tls.write_all(request(id, request_body).as_bytes()).unwrap();
    let deadline = std::time::Instant::now() + SETTLE_TIMEOUT;
    // One accumulator across every iteration, not a fresh one per read -- see `poll_read_line`'s own
    // doc for why a reply straddling a timed-out read would otherwise lose its own first half.
    let mut pending = String::new();
    while std::time::Instant::now() < deadline {
        match tls.read_line(&mut pending) {
            Ok(0) => panic!("connection closed while a message was expected"),
            Ok(_) => {
                let line = std::mem::take(&mut pending);
                let reply = Reply::parse(&line);
                if reply.ty().as_deref() != Some("state") {
                    return line;
                }
            }
            Err(e) if is_client_timeout(&e) => continue,
            Err(e) => panic!("unexpected I/O error reading from the server: {e}"),
        }
    }
    panic!("no reply arrived within the deadline for request {id:?}");
}

/// Spawns a real `lumen serve` pointed at `dir`, waits for its pairing code and TLS fingerprint on
/// stdout, then pairs and hands back the ready connection -- the exact startup sequence
/// `rescan_makes_library_version_real_and_reflects_a_newly_added_file` above already performs once,
/// factored out here because both automatic-rescan tests below need to repeat it verbatim.
fn spawn_paired_server(dir: &std::path::Path, port: u16) -> (KillOnDrop, ClientTls) {
    let (server, tls, _fingerprint, _token) = spawn_paired_server_with_env(dir, port, &[]);
    (server, tls)
}

/// [`spawn_paired_server`], with extra environment variables set on the spawned `lumen serve`
/// process, and also returning the server's TLS fingerprint and this connection's pairing token --
/// everything a caller needs to open a *second*, independently authenticated connection to the same
/// running server (the pairing code itself is single-use and already consumed by the time this
/// returns, so a second connection must authenticate with the token instead, exactly the way a
/// returning real client would -- see the token-based `auth` path `a_client_pairs_plays_seeks_...`
/// above already exercises).
///
/// `extra_env` is needed by this file's remux-preflight tests, which must point `TMPDIR` at their own
/// directory rather than the real system temp directory, since `preflight::default_cache_dir()` is
/// not configurable from the CLI and lands under `std::env::temp_dir()` by construction (see that
/// function's own doc comment). Without this, concurrently-running tests in this crate's own test
/// suite would all share one real `/tmp/lumen-remux-cache` and could collide on, or race to create,
/// the same cache files -- `local_remux_preflight.rs`'s own per-test `TMPDIR` isolates the same way,
/// for the same reason. Every other call site passes `&[]` and is unaffected.
fn spawn_paired_server_with_env(
    dir: &std::path::Path,
    port: u16,
    extra_env: &[(&str, &std::ffi::OsStr)],
) -> (KillOnDrop, ClientTls, String, String) {
    let config_dir = dir.join("config");
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut cmd = std::process::Command::new(bin);
    cmd.args([
        "serve",
        dir.to_str().unwrap(),
        "--port",
        &port.to_string(),
        "--bind",
        "127.0.0.1",
        "--",
        "--vo=null",
        "--ao=null",
        "--force-window=no",
    ])
    .env("XDG_CONFIG_HOME", &config_dir)
    .env("APPDATA", &config_dir)
    .env("HOME", &config_dir);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut server = KillOnDrop(
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
        }
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
        }
        if code.is_some() && fingerprint.is_some() {
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();
    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let paired = read_reply(&mut tls);
    assert_eq!(paired.ty().as_deref(), Some("paired"));
    let token = paired.str("token").expect("a paired reply must carry a token");

    (server, tls, fingerprint, token)
}

/// Mirrors `library_watch::WATCHER_DEBOUNCE` (1.5s). Duplicated here, named, rather than left as an
/// unexplained magic number in the deadlines below: this file is a separate binary's external test and
/// drives `lumen serve` only as a subprocess, so it cannot import a `pub(crate)` item from the crate
/// under test the way an in-crate test could.
const WATCHER_DEBOUNCE_MS: u64 = 1500;

/// How long a poll loop waits for a `state` push carrying a real, expected change before concluding it
/// is never coming -- the debounce period above plus real filesystem-walk time, multiplied up with real
/// headroom rather than padded by an unrelated flat number of seconds. A quiet, idle machine sees the
/// change land in a small fraction of this budget; what the multiplier actually buys is room for a
/// `cargo test --workspace` run at full parallelism -- contending with dozens of other tests' own
/// `lumen serve` and real `mpv` processes for the same handful of CPU cores -- to still get scheduled
/// and finish a real walk before this gives up.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(WATCHER_DEBOUNCE_MS * 10);

/// How long a poll loop keeps watching a connection that has already reached the version it expects, to
/// catch one that keeps climbing when it should not -- `POST_RESCAN_QUIET_PERIOD` (equal to
/// `WATCHER_DEBOUNCE_MS`, see `library_watch.rs`) plus the same real-world headroom `SETTLE_TIMEOUT`
/// above already reasons through.
const CONFIRM_SETTLED_TIMEOUT: Duration = Duration::from_millis(WATCHER_DEBOUNCE_MS * 4);

/// A short read timeout on `tls`'s own socket, so a poll loop waiting on this connection can retry
/// rather than block forever. Needed because the server only ever pushes a fresh `state` line when
/// something in it actually changed (see `handle_connection`) -- unlike `read_message` elsewhere in
/// this file, which assumes a reply is always imminent, a test proving "nothing further happens"
/// has to time out gracefully instead of hanging on a line that is never coming.
fn set_poll_timeout(tls: &mut ClientTls) {
    tls.sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("setting a socket read timeout must not fail");
}

/// Mirrors `server.rs`'s own `is_timeout` exactly: `WouldBlock` is Unix's spelling of a timed-out
/// socket read, `TimedOut` is Windows'.
fn is_client_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// The logic behind [`try_read_message`], factored out from the concrete `ClientTls` type so it can be
/// exercised against a scripted fake reader in a deterministic unit test (see
/// `a_line_split_by_a_read_timeout_still_assembles_whole` below) instead of only ever being provoked by
/// rerunning the real, timing-dependent integration tests until a loaded machine happens to split a
/// `state` push across more than one read.
///
/// `pending` is the caller's own accumulator, threaded through every call in one poll loop rather than
/// a fresh buffer started here each time. `read_line`'s own default `BufRead` implementation appends
/// into whatever buffer it is given and *consumes* those bytes off the connection before it can know
/// whether a trailing `\n` is coming yet -- so a version of this function that started a brand new
/// buffer on every call and simply dropped it on timeout (an earlier version of this helper did exactly
/// that) throws already-consumed bytes away for good the instant one message happens to arrive split
/// across more than one `read()`. An idle CI machine's loopback socket rarely does that; a machine
/// contending with dozens of other tests' own `lumen serve` and real `mpv` processes for the same
/// handful of CPU cores under a full `cargo test --workspace` run does it routinely -- this is the
/// "timing assumption that does not hold under load" the flaky failures this fixes were actually
/// tripping on. Reusing the same buffer across every call in the loop instead means a message split
/// across several consecutive timeouts still assembles correctly.
fn poll_read_line(
    src: &mut impl BufRead,
    pending: &mut String,
    is_timeout: impl Fn(&std::io::Error) -> bool,
) -> Option<String> {
    match src.read_line(pending) {
        Ok(0) => panic!("connection closed while a message was expected"),
        Ok(_) => Some(std::mem::take(pending)),
        Err(e) if is_timeout(&e) => None,
        Err(e) => panic!("unexpected I/O error reading from the server: {e}"),
    }
}

/// One line, tolerating a timed-out read (nothing new yet) rather than panicking on it -- `None` in
/// that case. Requires [`set_poll_timeout`] to have been called on `tls` already, or this blocks
/// exactly like `read_message` does. `pending` must be the same accumulator across every call in one
/// poll loop -- see [`poll_read_line`]'s own doc for why.
fn try_read_message(tls: &mut ClientTls, pending: &mut String) -> Option<Reply> {
    poll_read_line(tls, pending, is_client_timeout).map(|line| Reply::parse(&line))
}

/// Reproduces exactly the scenario [`poll_read_line`]'s own doc explains: one line's worth of bytes
/// arrives as two separate reads with a timed-out read in between -- the shape a server under real
/// machine contention delivers a `state` push in, not the single clean read an idle CI box's loopback
/// socket almost always provides. A `pending` buffer threaded across calls, as every real caller in
/// this file does, must still reassemble the whole line once the rest arrives, rather than losing the
/// first half the moment the timeout in between is treated as "no news" and that call's own buffer is
/// thrown away -- which is exactly what this test would catch if `poll_read_line` ever went back to
/// starting a fresh buffer internally instead of accumulating into the caller's.
#[test]
fn a_line_split_by_a_read_timeout_still_assembles_whole() {
    /// A fake connection that answers a fixed sequence of `Read::read` calls -- some real bytes, one
    /// simulated timeout partway through a line, then the rest -- so the split can be reproduced
    /// deterministically instead of chased by rerunning the real integration tests until it happens.
    struct ScriptedReads(std::collections::VecDeque<std::io::Result<Vec<u8>>>);
    impl Read for ScriptedReads {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.pop_front() {
                Some(Ok(bytes)) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    Ok(bytes.len())
                }
                Some(Err(e)) => Err(e),
                None => Ok(0), // Script exhausted: behave as a clean EOF.
            }
        }
    }

    let scripted = ScriptedReads(std::collections::VecDeque::from([
        Ok(b"{\"type\":\"sta".to_vec()),
        Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "would block")),
        Ok(b"te\",\"library_version\":1}\n".to_vec()),
    ]));
    let mut reader = BufReader::new(scripted);
    let mut pending = String::new();

    // First poll: the first half arrives, then the simulated timeout -- nothing to report yet, but
    // the first half must not be discarded.
    assert_eq!(poll_read_line(&mut reader, &mut pending, is_client_timeout), None);
    // Second poll: the rest of the line arrives -- the whole thing must come back intact, not just
    // the second half that arrived on this call alone.
    let line = poll_read_line(&mut reader, &mut pending, is_client_timeout)
        .expect("the rest of the line must complete the message");
    assert_eq!(line, "{\"type\":\"state\",\"library_version\":1}\n");
}

/// Polls `tls` until a `state` push carries a `library_version` different from `since`, or `timeout`
/// elapses (`None` on timeout). A deadline loop, not a sleep-and-hope -- the same convention every
/// other wait in this file already follows for server-side async behaviour whose timing is this
/// test's to observe, not to control.
fn wait_for_library_version_change(
    tls: &mut ClientTls,
    since: Option<u64>,
    timeout: Duration,
) -> Option<u64> {
    let deadline = std::time::Instant::now() + timeout;
    let mut pending = String::new();
    while std::time::Instant::now() < deadline {
        let Some(msg) = try_read_message(tls, &mut pending) else { continue };
        if msg.ty().as_deref() == Some("state") {
            let v = num_in(&msg.0, "library_version").map(|n| n as u64);
            if v != since {
                return v;
            }
        }
    }
    None
}

/// Every `library_version` a `state` push carries over `window` that is strictly greater than
/// `baseline` (the value the caller has already confirmed is current), in increasing order -- used to
/// tell "a burst of filesystem events was coalesced into exactly one rescan" (nothing beyond baseline)
/// apart from "another rescan happened on its own" (a real value above it).
///
/// Compared against `baseline`, not just deduped against whatever this call happens to see first:
/// `SharedState::publish` republishes a `state` line whenever *any* `PlaybackState` field changes, not
/// only `library_version` -- `now_playing` toggling (a real, if brief, quirk this suite has already
/// observed from mpv's own idle-state reporting on Windows CI) can resend the *same*, already-current
/// `library_version` on a connection that has not seen a real rescan at all. Deduping only against the
/// previous value seen *within this one call* (as an earlier version of this helper did) misreads that
/// redundant, unchanged resend as a fresh transition the moment it is first observed here, even though
/// it carries no new information the caller doesn't already have. A value that isn't actually higher
/// than what's already confirmed can never indicate a genuine additional rescan -- `library_version`
/// only ever increases via `rescan_library`'s own `fetch_add` -- so it is real signal to filter out,
/// not something a correctness check should trip on.
fn distinct_library_versions_over(
    tls: &mut ClientTls,
    baseline: u64,
    window: Duration,
) -> Vec<u64> {
    let deadline = std::time::Instant::now() + window;
    let mut max_seen = baseline;
    let mut beyond_baseline: Vec<u64> = Vec::new();
    let mut pending = String::new();
    while std::time::Instant::now() < deadline {
        let Some(msg) = try_read_message(tls, &mut pending) else { continue };
        if msg.ty().as_deref() == Some("state")
            && let Some(v) = num_in(&msg.0, "library_version").map(|n| n as u64)
            && v > max_seen
        {
            beyond_baseline.push(v);
            max_seen = v;
        }
    }
    beyond_baseline
}

/// Sends a `library` request and returns the raw reply line -- needed where a test wants to see
/// inside the array `ReplyBody::Library` carries, which `serde_json_lite`'s array parsing (see its own
/// comment) deliberately discards. A raw substring check on the file name is enough to confirm a
/// specific entry is listed without teaching the probe parser to understand arrays just for this.
fn library_reply_raw(tls: &mut ClientTls, id: &str) -> String {
    raw_reply(tls, id, "\"type\":\"library\"")
}

/// Proves `docs/15` §A's phase-2 item: `library_version` moves on its own when a file appears on disk,
/// with no client ever sending a `rescan` message. Everything else about the manual trigger is already
/// covered by `rescan_makes_library_version_real_and_reflects_a_newly_added_file` above; this test's
/// whole point is what happens to the same number when nobody asks.
#[test]
fn an_unprompted_filesystem_change_triggers_an_automatic_rescan() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("watch-single");
    // A dummy file is enough -- `scan::scan` classifies by extension and name, not by successfully
    // decoding the bytes (see `scan.rs`'s own `VIDEO_EXTS` doc comment), and this test never plays
    // anything. Real mpv is still required because `server::run` unconditionally spawns an idle mpv
    // regardless of what the library actually contains.
    std::fs::write(dir.0.join("Existing.mkv"), b"not a real container, just needs to exist")
        .unwrap();
    let port = 29500 + (std::process::id() % 4000) as u16;
    let (mut server, mut tls) = spawn_paired_server(&dir.0, port);
    set_poll_timeout(&mut tls);

    // The very first unprompted state push must still start at version 0 -- same invariant the
    // manual-rescan test above already proves, re-checked here because this test's premise is what
    // happens to that number *without* a `rescan` message ever being sent.
    let initial = wait_for_library_version_change(&mut tls, None, SETTLE_TIMEOUT);
    assert_eq!(initial, Some(0), "library_version must start at 0");

    // Drop a new real file into the library on disk. No `rescan` message is sent anywhere in this
    // test -- if the version ever moves, the watcher is what moved it.
    std::fs::write(dir.0.join("AutoDetected.mkv"), b"not a real container, just needs to exist")
        .unwrap();

    // `WATCHER_DEBOUNCE_MS` plus real walk time, generously bounded -- a poll loop, not a fixed sleep,
    // proves "it happens", not just "it happens within some sleep duration this test picked".
    let bumped = wait_for_library_version_change(&mut tls, Some(0), SETTLE_TIMEOUT);
    assert_eq!(
        bumped,
        Some(1),
        "the watcher must bump library_version on its own once the new file settles"
    );

    // Confirm the fresh walk actually saw the new file, not just that some counter moved.
    let library = library_reply_raw(&mut tls, "lib1");
    assert!(
        library.contains("AutoDetected.mkv"),
        "the library listing after an automatic rescan must include the newly dropped file: {library}"
    );

    // No self-triggered loop: a rescan itself writes nothing into the watched directory (it only
    // replaces an in-memory `Scan` and bumps an `AtomicU64`), so once the change above has settled,
    // the version must not rise any further -- `bumped.unwrap()` (1) is the baseline, not empty: a
    // redundant `state` push repeating that same confirmed value (see `distinct_library_versions_over`'s
    // own doc) is not itself a failure.
    let after_settling =
        distinct_library_versions_over(&mut tls, bumped.unwrap(), CONFIRM_SETTLED_TIMEOUT);
    assert!(
        after_settling.is_empty(),
        "library_version must not keep climbing once nothing further has changed on disk: saw {after_settling:?}"
    );

    let _ = server.kill();
    let _ = server.wait();
}

/// Proves the debounce actually debounces: several files written back to back (a small burst, the way
/// a real multi-file copy or extraction would produce) collapse into exactly one automatic rescan that
/// reflects all of them, not several racing rescans each catching a different partial state of the
/// burst.
#[test]
fn a_burst_of_new_files_is_coalesced_into_one_automatic_rescan() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("watch-burst");
    std::fs::write(dir.0.join("Existing.mkv"), b"not a real container, just needs to exist")
        .unwrap();
    let port = 34000 + (std::process::id() % 4000) as u16;
    let (mut server, mut tls) = spawn_paired_server(&dir.0, port);
    set_poll_timeout(&mut tls);

    let initial = wait_for_library_version_change(&mut tls, None, SETTLE_TIMEOUT);
    assert_eq!(initial, Some(0), "library_version must start at 0");

    // Write several files back to back, with no delay between them -- the burst a batch copy or
    // archive extraction produces, and exactly the shape a per-event (rather than debounced) rescan
    // trigger would answer with several overlapping walks instead of one.
    const BURST_FILES: [&str; 4] = ["Burst0.mkv", "Burst1.mkv", "Burst2.mkv", "Burst3.mkv"];
    for name in BURST_FILES {
        std::fs::write(dir.0.join(name), b"not a real container, just needs to exist").unwrap();
    }

    let bumped = wait_for_library_version_change(&mut tls, Some(0), SETTLE_TIMEOUT);
    assert_eq!(
        bumped,
        Some(1),
        "a whole burst written back to back must still only bump the version once"
    );

    // The one rescan the burst triggered must have seen every file in it, not just the first or the
    // last to land -- proof this is a single walk after the burst settled, not a walk that started
    // partway through it.
    let library = library_reply_raw(&mut tls, "lib1");
    for name in BURST_FILES {
        assert!(
            library.contains(name),
            "the post-burst library listing must include every file from the burst, missing {name}: {library}"
        );
    }

    // The real proof the debounce coalesced the burst rather than merely happening to settle on the
    // same value: no version *beyond* the one confirmed above was ever observed -- not 2, not 3, not
    // one per file.
    let after_settling =
        distinct_library_versions_over(&mut tls, bumped.unwrap(), CONFIRM_SETTLED_TIMEOUT);
    assert!(
        after_settling.is_empty(),
        "a coalesced burst must produce exactly one version transition, with nothing further \
         afterward: saw {after_settling:?} beyond it"
    );

    let _ = server.kill();
    let _ = server.wait();
}

/// A second, distinctly-named real encoded clip, for the rescan test's "a file appeared after startup"
/// scenario -- kept separate from `encode_probe_file` rather than parameterizing it, since every other
/// call site wants exactly `Probe.mkv` and gains nothing from a filename argument threaded through it.
fn encode_probe_file2(dir: &std::path::Path) -> PathBuf {
    let path = dir.join("SecondProbe.mkv");
    let status = std::process::Command::new("mpv")
        .args([
            "av://lavfi:testsrc2=size=160x90:rate=8:duration=2",
            "--audio-file=av://lavfi:sine=frequency=220:duration=2",
            &format!("--o={}", path.display()),
            "--ovc=libx264",
            "--ovcopts=preset=ultrafast",
            "--oac=aac",
            "--msg-level=all=error",
        ])
        .status()
        .expect("mpv must be runnable to encode the second probe file");
    assert!(status.success(), "encoding the second probe file failed");
    assert!(path.exists());
    path
}

/// Connect over TCP, then complete a TLS handshake pinned to `fingerprint` — the same trust-on-first-
/// use a real client performs, not a bypass of it. `ServerName` is required by the API but never
/// actually checked: [`PinnedFingerprint`] verifies the certificate by its hash alone.
///
/// `ClientConfig::builder()` is deprecated in favor of `builder_with_provider()`, which takes a
/// provider explicitly rather than reading whatever [`install_crypto_provider`] last installed
/// process-wide -- the same "not changing this as a side effect" reasoning as that function's own
/// `#[allow(deprecated)]`.
#[allow(deprecated)]
fn connect_tls(port: u16, fingerprint: &str, timeout: Duration) -> ClientTls {
    let tcp = connect_with_retry(port, timeout);
    let pinned = fingerprint.replace(':', "").to_lowercase();
    let verifier = Arc::new(PinnedFingerprint(pinned));
    let config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let name = ServerName::try_from("lumen-serve").unwrap();
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .expect("a valid pinned-verifier config must build a client connection");
    rustls::StreamOwned::new(conn, tcp)
}

/// Skips any `state` lines to find the reply matching what was just sent — the two interleave on the
/// same socket by design, and a naive "read one line, assume it is the reply" would be exactly the
/// bug the id-echoing protocol exists to make impossible to write correctly by accident.
fn read_reply(tls: &mut ClientTls) -> Reply {
    loop {
        let msg = read_message(tls);
        if msg.ty().as_deref() != Some("state") {
            return msg;
        }
    }
}

fn read_message(tls: &mut ClientTls) -> Reply {
    let mut line = String::new();
    tls.read_line(&mut line).expect("the server must not have closed the connection");
    assert!(!line.is_empty(), "connection closed while a message was expected");
    Reply::parse(&line)
}

/// Read one full HTTP/1.1 response -- status code, headers, and a body read to exactly
/// `Content-Length` (or nothing, if the header is absent). A minimal, purpose-built reader, the same
/// "test independently of the crate's own parser" reasoning [`serde_json_lite`] states for the JSON
/// side of this file.
fn read_http_response(tls: &mut ClientTls) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = tls.read(&mut chunk).expect("reading the HTTP response must not fail");
        assert!(n > 0, "connection closed before a complete header block arrived");
        buf.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buf[..header_end]).expect("headers must be valid UTF-8");
    let mut lines = head.split("\r\n");
    let status_line = lines.next().expect("a response must have a status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("a status line must carry a code")
        .parse()
        .expect("the status code must be numeric");

    let mut headers = Vec::new();
    let mut content_length = None;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim().to_string(), v.trim().to_string());
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.parse::<usize>().ok();
        }
        headers.push((k, v));
    }

    let mut body = buf[header_end..].to_vec();
    let want = content_length.unwrap_or(0);
    while body.len() < want {
        let n = tls.read(&mut chunk).expect("reading the HTTP body must not fail");
        assert!(n > 0, "connection closed before the full body arrived");
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(want);
    (status, headers, body)
}

/// Tier 5 integration coverage: HLS delivery wired into `lumen serve`'s HTTP surface (see
/// `remote::server::hls`). A real `ffmpeg` binary is not required -- a tiny fake shell script stands
/// in for it, the same "spawn a real subprocess, verify against real files it actually wrote" trick
/// `lumen-segment`'s own `command.rs` tests already use, pointed at via `LUMEN_FFMPEG` (see
/// `ffmpegbin::find`). Real mpv is still required: `server::run` unconditionally spawns an idle mpv on
/// startup regardless of whether any HLS route is ever hit, so this test is skipped under the same
/// convention as every other mpv-dependent test in this crate when mpv is not on `PATH`.
#[cfg(unix)]
#[test]
fn hls_playlist_and_segments_are_generated_lazily_cached_and_authenticated() {
    use std::os::unix::fs::PermissionsExt;

    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("hls");
    let outside = TempDir::new("hls-outside");

    // Three dummy sources. Their bytes are never read by ffmpeg -- the fake script below ignores its
    // real input entirely and always writes the same fixed output -- only their existence, size, and
    // mtime matter, since those alone feed `hls::cache_key`.
    let source_a = dir.0.join("A.mkv");
    let source_b = dir.0.join("B.mkv");
    let source_c = dir.0.join("C.mkv");
    std::fs::write(&source_a, b"source a").unwrap();
    std::fs::write(&source_b, b"source b").unwrap();
    std::fs::write(&source_c, b"source c").unwrap();
    let outsider = outside.0.join("Secret.mkv");
    std::fs::write(&outsider, b"not in the library").unwrap();

    // `$init` (the value following `-hls_fmp4_init_filename`) is a bare file name, not a path --
    // `lumen_segment::command::build_command` gives ffmpeg only "init.mp4", matching a real ffmpeg
    // build's own behavior (confirmed against ffmpeg 6.1.1): unlike `-hls_segment_filename` and the
    // playlist path, which it honors as given even when absolute, its HLS muxer resolves
    // `-hls_fmp4_init_filename` relative to the output's own directory regardless -- an absolute
    // value there is naively concatenated onto that directory rather than replacing it, which is
    // exactly the bug a real-ffmpeg test in `lumen-segment` now exists to catch. This fake script
    // mirrors that same resolution rule (`$dir/$init`) rather than treating `$init` as standalone.
    let log_path = dir.0.join("ffmpeg-invocations.log");
    let fake_ffmpeg = dir.0.join("fake-ffmpeg.sh");
    std::fs::write(
        &fake_ffmpeg,
        format!(
            "#!/bin/sh\n\
             echo invoked >> \"{log}\"\n\
             prev=\"\"\n\
             init=\"\"\n\
             for a in \"$@\"; do\n\
             \x20\x20if [ \"$prev\" = \"-hls_fmp4_init_filename\" ]; then init=\"$a\"; fi\n\
             \x20\x20prev=\"$a\"\n\
             \x20\x20last=\"$a\"\n\
             done\n\
             dir=$(dirname \"$last\")\n\
             printf 'seg0' > \"$dir/seg_00000.m4s\"\n\
             printf 'seg1' > \"$dir/seg_00001.m4s\"\n\
             printf 'seg2' > \"$dir/seg_00002.m4s\"\n\
             printf 'init' > \"$dir/$init\"\n\
             printf '#EXTM3U\\n' > \"$last\"\n\
             printf '#EXT-X-VERSION:7\\n' >> \"$last\"\n\
             printf '#EXT-X-TARGETDURATION:6\\n' >> \"$last\"\n\
             printf '#EXTINF:6.000,\\n' >> \"$last\"\n\
             printf 'seg_00000.m4s\\n' >> \"$last\"\n\
             printf '#EXTINF:6.000,\\n' >> \"$last\"\n\
             printf 'seg_00001.m4s\\n' >> \"$last\"\n\
             printf '#EXTINF:3.000,\\n' >> \"$last\"\n\
             printf 'seg_00002.m4s\\n' >> \"$last\"\n\
             printf '#EXT-X-ENDLIST\\n' >> \"$last\"\n\
             exit 0\n",
            log = log_path.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let invocation_count = |log: &std::path::Path| -> usize {
        std::fs::read_to_string(log).map(|s| s.lines().count()).unwrap_or(0)
    };

    let config_dir = dir.0.join("config");
    // A disjoint port range from the main pairing/playback test above (17000..20999), so both tests
    // can run concurrently in the same `cargo test` process without contending for a listener.
    let port = 21000 + (std::process::id() % 4000) as u16;
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--",
                "--vo=null",
                "--ao=null",
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            .env("LUMEN_FFMPEG", &fake_ffmpeg)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");

    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
            break;
        }
    }
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");

    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();

    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let paired = read_reply(&mut tls);
    assert_eq!(
        paired.ty().as_deref(),
        Some("paired"),
        "expected a paired reply, got {:?}",
        paired.0
    );
    let token = paired.str("token").expect("a paired reply must carry a token");
    drop(tls);

    let enc = |p: &std::path::Path| p.to_str().unwrap().replace(' ', "%20");

    // A missing/invalid token is refused before any generation is even attempted.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /hls/notarealtoken00000000000000000/{}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&source_a)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 401, "an invalid token must be refused before touching ffmpeg at all");
    }

    // A source outside the served library root is refused, exactly like `/stream/`.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /hls/{token}/{}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&outsider)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 404, "a source outside the library root must not be segmentable");
    }

    // A segment name requested before any playlist request for that source has ever run is a stale
    // or forged URL, not a legitimate race -- 404, never a wait-and-retry.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /hls/{token}/{}/seg_00000.m4s HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&source_b)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 404, "a segment can never be fetched before its playlist generates it");
    }

    // The first playlist request for a genuinely new source triggers real generation (through the
    // fake ffmpeg) and returns bare, relative segment/init URIs -- never the absolute build-directory
    // paths ffmpeg itself was invoked with.
    let before = invocation_count(&log_path);
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /hls/{token}/{}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, headers, body) = read_http_response(&mut c);
    assert_eq!(status, 200, "generation must succeed against the fake ffmpeg");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("mpegurl")),
        "expected an HLS playlist content-type, got {headers:?}"
    );
    let playlist = String::from_utf8(body).expect("a playlist must be valid UTF-8");
    assert!(playlist.contains("#EXTM3U"), "not a real playlist: {playlist:?}");
    assert!(playlist.contains("seg_00000.m4s"), "expected a bare segment URI: {playlist:?}");
    assert!(
        !playlist.contains(dir.0.to_str().unwrap()),
        "the served playlist must never leak the server's own build-directory path: {playlist:?}"
    );
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "exactly one ffmpeg run for a fresh source"
    );

    // A segment named by that playlist now resolves, with the fake script's own fixed bytes.
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /hls/{token}/{}/seg_00000.m4s HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, headers, body) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert!(
        headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "video/mp4")
    );
    assert_eq!(body, b"seg0", "expected the fake ffmpeg's own segment bytes");

    // A second request for the *same, unchanged* source must not regenerate anything -- served
    // straight from the on-disk cache.
    let before = invocation_count(&log_path);
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /hls/{token}/{}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, _, _) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert_eq!(
        invocation_count(&log_path),
        before,
        "an unchanged, already-cached source must not re-run ffmpeg"
    );

    // Concurrent first-time requests for one new source coalesce onto exactly one ffmpeg run.
    let before = invocation_count(&log_path);
    let fp = fingerprint.clone();
    let tok = token.clone();
    let src = enc(&source_c);
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let fp = fp.clone();
            let tok = tok.clone();
            let src = src.clone();
            std::thread::spawn(move || {
                let mut c = connect_tls(port, &fp, Duration::from_secs(10));
                c.write_all(
                    format!("GET /hls/{tok}/{src}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n")
                        .as_bytes(),
                )
                .unwrap();
                read_http_response(&mut c).0
            })
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), 200, "every coalesced requester must still see success");
    }
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "six concurrent requests for the same new source must invoke ffmpeg exactly once"
    );

    // Touching the source's mtime changes its cache key -- the next playlist request must generate
    // fresh output, not keep serving what was cached under the old key.
    let before = invocation_count(&log_path);
    let touched = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::open(&source_a).unwrap().set_modified(touched).unwrap();
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /hls/{token}/{}/playlist.m3u8 HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, _, body) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert!(String::from_utf8(body).unwrap().contains("#EXTM3U"));
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "a changed mtime must trigger a fresh generation under its new cache key"
    );

    // Kept explicit even though `KillOnDrop` will do this again on scope exit regardless -- see the
    // matching comment at the end of the other integration test in this file.
    let _ = server.kill();
    let _ = server.wait();
}

/// Tier 5 integration coverage: DASH delivery wired into `lumen serve`'s HTTP surface (see
/// `remote::server::dash`), mirroring the HLS integration test above closely -- same fake-ffmpeg
/// approach, same coverage shape, adapted to DASH's own artifact names and its bare
/// `-init_seg_name`/`-media_seg_name` addressing (confirmed live against a real ffmpeg build in
/// `lumen-segment`'s own `dash.rs` tests -- see that crate for the genuine subprocess/ffprobe proof;
/// this test only needs a fake ffmpeg for CI speed, per this session's own established split between
/// "prove the real tool's behavior once, at the crate level" and "prove the wiring, fast, everywhere
/// else"). Real mpv is still required for the same reason the HLS test needs it: `server::run`
/// unconditionally spawns an idle mpv on startup regardless of whether any DASH route is ever hit.
#[cfg(unix)]
#[test]
fn dash_manifest_and_segments_are_generated_lazily_cached_and_authenticated() {
    use std::os::unix::fs::PermissionsExt;

    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("dash");
    let outside = TempDir::new("dash-outside");

    // Three dummy sources. Their bytes are never read by ffmpeg -- the fake script below ignores its
    // real input entirely and always writes the same fixed output -- only their existence, size, and
    // mtime matter, since those alone feed `dash::cache_key`.
    let source_a = dir.0.join("A.mkv");
    let source_b = dir.0.join("B.mkv");
    let source_c = dir.0.join("C.mkv");
    std::fs::write(&source_a, b"source a").unwrap();
    std::fs::write(&source_b, b"source b").unwrap();
    std::fs::write(&source_c, b"source c").unwrap();
    let outsider = outside.0.join("Secret.mkv");
    std::fs::write(&outsider, b"not in the library").unwrap();

    // Writes a manifest shaped exactly like a real ffmpeg DASH-MPD run against a video+audio source:
    // two representations ("0" video, "1" audio), each with its own bare-relative-named
    // `SegmentTemplate`, representation "0" producing one chunk and representation "1" producing two
    // -- reproducing, not just asserting, the independent-per-representation segment counts confirmed
    // live against a real ffmpeg build (see `lumen-segment/src/dash.rs`'s own module doc).
    let log_path = dir.0.join("ffmpeg-invocations.log");
    let fake_ffmpeg = dir.0.join("fake-ffmpeg.sh");
    std::fs::write(
        &fake_ffmpeg,
        format!(
            "#!/bin/sh\n\
             echo invoked >> \"{log}\"\n\
             for a in \"$@\"; do last=\"$a\"; done\n\
             dir=$(dirname \"$last\")\n\
             printf 'chunk0' > \"$dir/chunk-0-00001.m4s\"\n\
             printf 'achunk0' > \"$dir/chunk-1-00001.m4s\"\n\
             printf 'achunk1' > \"$dir/chunk-1-00002.m4s\"\n\
             printf 'init0' > \"$dir/init-0.m4s\"\n\
             printf 'init1' > \"$dir/init-1.m4s\"\n\
             printf '<?xml version=\"1.0\" encoding=\"utf-8\"?><MPD><Period>' > \"$last\"\n\
             printf '<AdaptationSet><Representation id=\"0\"><SegmentTemplate \
             initialization=\"init-$RepresentationID$.m4s\" \
             media=\"chunk-$RepresentationID$-$Number%%05d$.m4s\"/></Representation></AdaptationSet>' \
             >> \"$last\"\n\
             printf '<AdaptationSet><Representation id=\"1\"><SegmentTemplate \
             initialization=\"init-$RepresentationID$.m4s\" \
             media=\"chunk-$RepresentationID$-$Number%%05d$.m4s\"/></Representation></AdaptationSet>' \
             >> \"$last\"\n\
             printf '</Period></MPD>' >> \"$last\"\n\
             exit 0\n",
            log = log_path.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();

    let invocation_count = |log: &std::path::Path| -> usize {
        std::fs::read_to_string(log).map(|s| s.lines().count()).unwrap_or(0)
    };

    let config_dir = dir.0.join("config");
    // A disjoint port range from both the pairing/playback test (17000..20999) and the HLS test
    // (21000..24999) above, so all three can run concurrently in the same `cargo test` process
    // without contending for a listener.
    let port = 25000 + (std::process::id() % 4000) as u16;
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--",
                "--vo=null",
                "--ao=null",
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            .env("LUMEN_FFMPEG", &fake_ffmpeg)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");

    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
            break;
        }
    }
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");

    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();

    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    let paired = read_reply(&mut tls);
    assert_eq!(
        paired.ty().as_deref(),
        Some("paired"),
        "expected a paired reply, got {:?}",
        paired.0
    );
    let token = paired.str("token").expect("a paired reply must carry a token");
    drop(tls);

    let enc = |p: &std::path::Path| p.to_str().unwrap().replace(' ', "%20");

    // A missing/invalid token is refused before any generation is even attempted.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /dash/notarealtoken00000000000000000/{}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&source_a)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 401, "an invalid token must be refused before touching ffmpeg at all");
    }

    // A source outside the served library root is refused, exactly like `/stream/` and `/hls/`.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /dash/{token}/{}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&outsider)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 404, "a source outside the library root must not be segmentable");
    }

    // A chunk name requested before any manifest request for that source has ever run is a stale or
    // forged URL, not a legitimate race -- 404, never a wait-and-retry.
    {
        let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
        c.write_all(
            format!(
                "GET /dash/{token}/{}/chunk-0-00001.m4s HTTP/1.1\r\nHost: x\r\n\r\n",
                enc(&source_b)
            )
            .as_bytes(),
        )
        .unwrap();
        let (status, _, _) = read_http_response(&mut c);
        assert_eq!(status, 404, "a chunk can never be fetched before its manifest generates it");
    }

    // The first manifest request for a genuinely new source triggers real generation (through the
    // fake ffmpeg) and returns bare, relative init/chunk URIs -- never the absolute build-directory
    // paths ffmpeg itself was invoked with.
    let before = invocation_count(&log_path);
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /dash/{token}/{}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, headers, body) = read_http_response(&mut c);
    assert_eq!(status, 200, "generation must succeed against the fake ffmpeg");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("dash+xml")),
        "expected a DASH manifest content-type, got {headers:?}"
    );
    let manifest = String::from_utf8(body).expect("a manifest must be valid UTF-8");
    assert!(manifest.contains("<MPD"), "not a real manifest: {manifest:?}");
    // A manifest's own `SegmentTemplate` carries the *pattern*, never a resolved literal segment
    // name -- `$RepresentationID$` is filled in by the player per representation, not by ffmpeg when
    // it writes the manifest (confirmed live: see `lumen-segment/src/dash.rs`'s own module doc).
    assert!(
        manifest.contains(r#"initialization="init-$RepresentationID$.m4s""#)
            && manifest.contains(r#"media="chunk-$RepresentationID$-$Number%05d$.m4s""#),
        "expected bare segment template patterns for both representations: {manifest:?}"
    );
    assert!(
        !manifest.contains(dir.0.to_str().unwrap()),
        "the served manifest must never leak the server's own build-directory path: {manifest:?}"
    );
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "exactly one ffmpeg run for a fresh source"
    );

    // An init segment named by that manifest now resolves, with the fake script's own fixed bytes.
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /dash/{token}/{}/init-0.m4s HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, headers, body) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert!(
        headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v == "video/mp4")
    );
    assert_eq!(body, b"init0", "expected the fake ffmpeg's own init segment bytes");

    // Representation "1"'s *second* chunk resolves too -- proving this route family does not assume
    // every representation shares one segment count the way HLS's single timeline would.
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!(
            "GET /dash/{token}/{}/chunk-1-00002.m4s HTTP/1.1\r\nHost: x\r\n\r\n",
            enc(&source_a)
        )
        .as_bytes(),
    )
    .unwrap();
    let (status, _, body) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert_eq!(body, b"achunk1", "expected the fake ffmpeg's own second-chunk bytes");

    // A second request for the *same, unchanged* source must not regenerate anything -- served
    // straight from the on-disk cache.
    let before = invocation_count(&log_path);
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /dash/{token}/{}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, _, _) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert_eq!(
        invocation_count(&log_path),
        before,
        "an unchanged, already-cached source must not re-run ffmpeg"
    );

    // Concurrent first-time requests for one new source coalesce onto exactly one ffmpeg run.
    let before = invocation_count(&log_path);
    let fp = fingerprint.clone();
    let tok = token.clone();
    let src = enc(&source_c);
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let fp = fp.clone();
            let tok = tok.clone();
            let src = src.clone();
            std::thread::spawn(move || {
                let mut c = connect_tls(port, &fp, Duration::from_secs(10));
                c.write_all(
                    format!("GET /dash/{tok}/{src}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n")
                        .as_bytes(),
                )
                .unwrap();
                read_http_response(&mut c).0
            })
        })
        .collect();
    for h in handles {
        assert_eq!(h.join().unwrap(), 200, "every coalesced requester must still see success");
    }
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "six concurrent requests for the same new source must invoke ffmpeg exactly once"
    );

    // Touching the source's mtime changes its cache key -- the next manifest request must generate
    // fresh output, not keep serving what was cached under the old key.
    let before = invocation_count(&log_path);
    let touched = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::open(&source_a).unwrap().set_modified(touched).unwrap();
    let mut c = connect_tls(port, &fingerprint, Duration::from_secs(5));
    c.write_all(
        format!("GET /dash/{token}/{}/manifest.mpd HTTP/1.1\r\nHost: x\r\n\r\n", enc(&source_a))
            .as_bytes(),
    )
    .unwrap();
    let (status, _, body) = read_http_response(&mut c);
    assert_eq!(status, 200);
    assert!(String::from_utf8(body).unwrap().contains("<MPD"));
    assert_eq!(
        invocation_count(&log_path),
        before + 1,
        "a changed mtime must trigger a fresh generation under its new cache key"
    );

    // Kept explicit even though `KillOnDrop` will do this again on scope exit regardless -- see the
    // matching comment at the end of the other integration tests in this file.
    let _ = server.kill();
    let _ = server.wait();
}

fn connect_with_retry(port: u16, timeout: Duration) -> TcpStream {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => return s,
            Err(e) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(100));
                let _ = e;
            }
            Err(e) => panic!("could not connect to the server on port {port}: {e}"),
        }
    }
}

/// `docs/15` §B's rate-limiting signal, proved end to end against the real driver thread: `lumen
/// serve --index <db>` must actually touch `<db>.playing` while real mpv reports something playing,
/// and stop touching it once mpv has nothing left to play. `verify.rs`'s own unit tests already
/// cover the consuming side (a fresh marker defers a pass, a stale one does not) against a
/// hand-written marker file; this is the producing side, which only a real `drive_mpv` loop can
/// prove.
#[test]
fn drive_mpv_touches_the_playing_marker_while_real_mpv_is_actually_playing() {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return;
    }

    let dir = TempDir::new("playing-marker");
    let file = encode_probe_file(&dir.0);
    let config_dir = dir.0.join("config");
    let db = dir.0.join(".lumen-index");
    // Matches `remote::server::playing_marker_path`'s and `verify::playing_marker_path`'s own
    // `<db>.playing` convention exactly -- `Path::with_extension` would be the wrong tool here since
    // `db`'s own filename (`.lumen-index`) already starts with a dot.
    let marker = {
        let mut p = db.as_os_str().to_os_string();
        p.push(".playing");
        PathBuf::from(p)
    };

    let port = 17000 + (std::process::id() % 4000) as u16 + 500;
    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut server = KillOnDrop(
        std::process::Command::new(bin)
            .args([
                "serve",
                dir.0.to_str().unwrap(),
                "--port",
                &port.to_string(),
                "--bind",
                "127.0.0.1",
                "--index",
                db.to_str().unwrap(),
                "--",
                "--vo=null",
                "--ao=null",
                "--force-window=no",
            ])
            .env("XDG_CONFIG_HOME", &config_dir)
            .env("APPDATA", &config_dir)
            .env("HOME", &config_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be runnable"),
    );

    if let Some(stderr) = server.stderr.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[lumen serve stderr] {line}");
            }
        });
    }

    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut code = None;
    let mut fingerprint = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen serve stdout] {line}");
        if let Some(rest) = line.strip_prefix("pairing code: ") {
            code = Some(rest.split_whitespace().next().unwrap().to_string());
        }
        if let Some(rest) = line.strip_prefix("tls fingerprint: ") {
            fingerprint = Some(rest.split("  ").next().unwrap().to_string());
        }
        if code.is_some() && fingerprint.is_some() {
            break;
        }
    }
    let code = code.expect("the server must print a pairing code on startup");
    let fingerprint = fingerprint.expect("the server must print a TLS fingerprint on startup");
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            println!("[lumen serve stdout] {line}");
        }
    });

    install_crypto_provider();
    let mut tls = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls.write_all(request("1", &format!("\"type\":\"pair\",\"code\":\"{code}\"")).as_bytes())
        .unwrap();
    assert_eq!(read_reply(&mut tls).ty().as_deref(), Some("paired"));

    assert!(
        !marker.exists(),
        "the marker must not exist before anything has ever played -- an idle server has nothing \
         playing to report"
    );

    let escaped = file.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
    tls.write_all(request("2", &format!("\"type\":\"play\",\"path\":\"{escaped}\"")).as_bytes())
        .unwrap();
    assert_eq!(read_reply(&mut tls).bool("ok"), Some(true), "play must be accepted");

    // The marker should appear, and keep getting touched, for as long as the 3-second probe file is
    // genuinely still playing -- polled rather than slept for a fixed guess, matching every other
    // real-mpv-timing assertion in this file.
    let mut saw_fresh_marker = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        if let Ok(meta) = std::fs::metadata(&marker)
            && let Ok(modified) = meta.modified()
            && modified.elapsed().is_ok_and(|age| age < Duration::from_secs(2))
        {
            saw_fresh_marker = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        saw_fresh_marker,
        "drive_mpv must touch the playing marker while mpv is really playing"
    );

    // Once the 3-second probe file finishes, `--keep-open=yes` parks mpv paused on the last frame --
    // `now_playing.paused` goes true, so nothing should touch the marker again, and it must go stale
    // (not be deleted; see its own doc comment for why recency, not existence, is the signal) within
    // `verify::PLAYING_MARKER_FRESH_FOR`'s window of its last real touch.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut went_stale = false;
    while std::time::Instant::now() < deadline {
        if let Ok(meta) = std::fs::metadata(&marker)
            && let Ok(modified) = meta.modified()
            && modified.elapsed().is_ok_and(|age| age >= Duration::from_secs(6))
        {
            went_stale = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(went_stale, "the marker must stop being touched once mpv has nothing left to play");
}

// ---------------------------------------------------------------------------------------------
// Remote `Play` dispatch now runs the same local container-remux preflight local `lumen play`/`lumen
// test` already had wired (docs/15 §E) -- `dispatch`'s `Play` arm calls `resolve_remux_if_needed`
// before `run_command` ever reaches mpv (`remote/server.rs`). These tests prove that against a real
// `lumen serve` process, a real paired TLS client, and real `ffmpeg`/`ffprobe`/mpv -- not against
// `preflight::resolve_playable` directly, which is `pub(crate)` and already covered end to end from
// the local-play side by `local_remux_preflight.rs`.

/// `ffmpeg`/`ffprobe` both real and on `PATH`, on top of [`mpv_on_path`] -- every test below needs
/// all three: `mpv` to run the server's driver instance, `ffmpeg`/`ffprobe` for the remux itself.
fn remux_tools_available() -> bool {
    if !mpv_on_path() {
        eprintln!("skipping: mpv is not on PATH in this environment");
        return false;
    }
    for (name, arg) in [("ffmpeg", "-version"), ("ffprobe", "-version")] {
        let ok = std::process::Command::new(name)
            .arg(arg)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipping: {name} is not on PATH in this environment");
            return false;
        }
    }
    true
}

fn ffmpeg(args: &[&str]) {
    let status = std::process::Command::new("ffmpeg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("ffmpeg must be runnable");
    assert!(status.success(), "fixture encode failed: ffmpeg {args:?}");
}

/// A short AVI/H.264/AC3 fixture. `reference_native()` (`lumen-caps`) does not accept AVI, so this
/// is the one practical, reachable trigger for `preflight::resolve_playable`'s remux path -- see that
/// module's own doc comment. `-preset ultrafast` disables B-frames, side-stepping the real, documented
/// AVI/ASF B-frame limitation `docs/15` §E and `local_remux_preflight.rs` already cover in depth; this
/// file only needs one fixture guaranteed to actually remux, not a second exploration of that
/// limitation from the server side too.
fn make_avi_h264_ac3(path: &std::path::Path) {
    ffmpeg(&[
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x90:rate=8:duration=2",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=2",
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-c:a",
        "ac3",
        "-f",
        "avi",
        path.to_str().unwrap(),
    ]);
}

/// Real `(codec_type, codec_name)` pairs, in stream order, read back with a real `ffprobe`. Mirrors
/// `local_remux_preflight.rs`'s own helper of the same name exactly (including its ffprobe csv
/// field-order note: ffprobe emits `codec_name` before `codec_type` regardless of the order named in
/// `-show_entries`) -- duplicated rather than shared because this crate's integration tests are each
/// their own standalone binary, with no shared support module between them.
fn probe_streams(path: &std::path::Path) -> Vec<(String, String)> {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type,codec_name", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe must be runnable");
    assert!(
        out.status.success(),
        "ffprobe failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(2, ',');
            let name = parts.next()?.trim().to_string();
            let kind = parts.next()?.trim().to_string();
            Some((kind, name))
        })
        .collect()
}

fn probe_format(path: &std::path::Path) -> String {
    let out = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "format=format_name", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe must be runnable");
    String::from_utf8_lossy(&out.stdout).trim().trim_matches('"').to_string()
}

/// Reads messages on `tls` until a `state` push names a file now playing, returning the resolved
/// path mpv actually reports back via its own live `path` property (`read_state` in
/// `remote/server.rs`) -- which is, directly, whatever string `dispatch`'s `Play` arm handed to
/// `CommandBody::Play`, after `resolve_remux_if_needed` has already run. An earlier idle `state` with
/// nothing playing may arrive first, since the driver thread polls on its own schedule, so this keeps
/// reading until one actually names a path rather than trusting the very next line.
fn wait_for_reported_path(tls: &mut ClientTls) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline {
        let msg = read_message(tls);
        if msg.ty().as_deref() == Some("state")
            && let Some(serde_json_lite::Val::Map(np)) = msg.0.get("now_playing")
            && let Some(serde_json_lite::Val::Str(reported)) = np.get("path")
        {
            return reported.clone();
        }
    }
    panic!("expected an unprompted state push naming the file now playing");
}

/// Sends `play` for `path`, then waits for the `state` push naming it -- see
/// [`wait_for_reported_path`] for what "reports back" means and why this cannot just trust the very
/// next line.
fn play_and_read_reported_path(tls: &mut ClientTls, id: &str, path: &std::path::Path) -> String {
    let escaped = path.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
    tls.write_all(request(id, &format!("\"type\":\"play\",\"path\":\"{escaped}\"")).as_bytes())
        .unwrap();
    let play_reply = read_reply(tls);
    assert_eq!(play_reply.bool("ok"), Some(true), "play must be accepted: {:?}", play_reply.0);
    wait_for_reported_path(tls)
}

#[test]
fn an_avi_file_played_over_remote_serve_is_remuxed_before_mpv_opens_it() {
    if !remux_tools_available() {
        return;
    }

    let dir = TempDir::new("remux-avi");
    let avi = dir.0.join("Movie.avi");
    make_avi_h264_ac3(&avi);
    let tmp_dir = dir.0.join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let port = 18000 + (std::process::id() % 2000) as u16;
    let (mut server, mut tls, ..) =
        spawn_paired_server_with_env(&dir.0, port, &[("TMPDIR", tmp_dir.as_os_str())]);

    let reported = play_and_read_reported_path(&mut tls, "2", &avi);

    // The whole point of this preflight: mpv is never told to open the AVI file directly. It is
    // handed a different, cache-produced path instead.
    assert_ne!(
        reported,
        avi.to_str().unwrap(),
        "lumen serve must hand mpv the remuxed cache file, not the original AVI, for a container \
         reference_native() does not accept"
    );
    let reported_path = PathBuf::from(&reported);
    assert!(
        reported_path.starts_with(&tmp_dir),
        "the remux must land under this test's own isolated cache directory ({}), got {reported}",
        tmp_dir.display()
    );
    assert!(
        reported_path.is_file(),
        "the path mpv reported playing must actually exist: {reported}"
    );

    // The remux must be a real, lossless stream copy: same codecs as the AVI source, carried into a
    // container `reference_native()` does accept.
    assert_eq!(probe_format(&reported_path), "matroska,webm");
    let original_streams = probe_streams(&avi);
    let remuxed_streams = probe_streams(&reported_path);
    assert_eq!(
        remuxed_streams, original_streams,
        "a pure stream-copy remux must carry the exact same codecs straight through"
    );

    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn an_already_accepted_container_played_over_remote_serve_is_untouched() {
    if !remux_tools_available() {
        return;
    }

    let dir = TempDir::new("remux-mkv");
    let file = encode_probe_file(&dir.0);
    let tmp_dir = dir.0.join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let port = 18000 + (std::process::id() % 2000) as u16 + 1;
    let (mut server, mut tls, ..) =
        spawn_paired_server_with_env(&dir.0, port, &[("TMPDIR", tmp_dir.as_os_str())]);

    let reported = play_and_read_reported_path(&mut tls, "2", &file);

    // Matroska is already in `reference_native()`'s accepted list, so nothing should have been
    // remuxed at all -- mpv must be told to open the exact original file.
    assert_eq!(
        reported,
        file.to_str().unwrap(),
        "an already-accepted container must be played unchanged, not remuxed"
    );
    let cache_dir = tmp_dir.join("lumen-remux-cache");
    assert!(
        !cache_dir.is_dir() || cache_entries_remote(&cache_dir).is_empty(),
        "nothing should have been written to the remux cache for an already-accepted container"
    );

    let _ = server.kill();
    let _ = server.wait();
}

/// Every file sitting in `cache_dir` -- empty when the directory was never created (nothing ever
/// needed remuxing) or exists but has nothing in it. Named distinctly from
/// `local_remux_preflight.rs`'s own `cache_entries` only because the two are separate compilation
/// units; there is nothing to actually share between them.
fn cache_entries_remote(cache_dir: &std::path::Path) -> Vec<PathBuf> {
    std::fs::read_dir(cache_dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default()
}

#[test]
fn two_clients_playing_the_same_new_avi_file_at_once_never_corrupt_the_shared_remux_cache() {
    if !remux_tools_available() {
        return;
    }

    let dir = TempDir::new("remux-concurrent");
    let avi = dir.0.join("Shared.avi");
    make_avi_h264_ac3(&avi);
    let tmp_dir = dir.0.join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let port = 18000 + (std::process::id() % 2000) as u16 + 2;
    let (mut server, mut tls_a, fingerprint, token) =
        spawn_paired_server_with_env(&dir.0, port, &[("TMPDIR", tmp_dir.as_os_str())]);

    // A second, independently authenticated connection to the same running server -- the pairing
    // code itself is single-use and already consumed by `spawn_paired_server_with_env`, so this
    // connection authenticates with the token instead, exactly the way a returning real client would
    // (the same token-based `auth` path `a_client_pairs_plays_seeks_...` above already exercises).
    let mut tls_b = connect_tls(port, &fingerprint, Duration::from_secs(10));
    tls_b
        .write_all(request("auth", &format!("\"type\":\"auth\",\"token\":\"{token}\"")).as_bytes())
        .unwrap();
    assert_eq!(
        read_reply(&mut tls_b).bool("ok"),
        Some(true),
        "the token issued on pairing must authenticate a second connection"
    );

    // Issue both `Play` requests for the exact same, brand-new file back to back, before reading
    // either reply -- deliberately racing two connection threads inside the one `lumen serve`
    // process against `resolve_remux_if_needed`'s `remux_locks`, which is what this test exists to
    // prove is safe (see that field's own doc comment for the corruption it guards against: without
    // it, both threads could end up writing to the exact same PID-suffixed temp file at once).
    let escaped = avi.to_str().unwrap().replace('\\', "\\\\").replace('"', "\\\"");
    tls_a
        .write_all(request("a", &format!("\"type\":\"play\",\"path\":\"{escaped}\"")).as_bytes())
        .unwrap();
    tls_b
        .write_all(request("b", &format!("\"type\":\"play\",\"path\":\"{escaped}\"")).as_bytes())
        .unwrap();

    let reply_a = read_reply(&mut tls_a);
    let reply_b = read_reply(&mut tls_b);
    assert_eq!(
        reply_a.bool("ok"),
        Some(true),
        "play must be accepted on connection a: {:?}",
        reply_a.0
    );
    assert_eq!(
        reply_b.bool("ok"),
        Some(true),
        "play must be accepted on connection b: {:?}",
        reply_b.0
    );

    // There is exactly one mpv instance and exactly one deterministic cache key for this file, so
    // both connections' own `state` pushes must agree on the same resolved path once each catches up
    // -- regardless of which of the two `Play` commands the single driver thread actually applied
    // last.
    let reported_a = wait_for_reported_path(&mut tls_a);
    let reported_b = wait_for_reported_path(&mut tls_b);
    assert_eq!(reported_a, reported_b, "both connections must agree on the same resolved path");

    let reported_path = PathBuf::from(&reported_a);
    assert!(reported_path.is_file(), "the resolved path must actually exist: {reported_a}");
    assert_eq!(probe_format(&reported_path), "matroska,webm");
    assert_eq!(
        probe_streams(&reported_path),
        probe_streams(&avi),
        "the shared cache file must be a correct, uncorrupted stream copy of the source regardless \
         of how the two concurrent remux attempts interleaved"
    );

    let _ = server.kill();
    let _ = server.wait();
}
