//! End-to-end coverage of `main.rs`'s two "open it like VLC" entry points against the real `lumen`
//! binary: a bare file/folder path with no subcommand at all, and `play` given no positional paths.
//!
//! Both exist for the same reason: on Linux and Windows alike, "Open With", a double-clicked
//! desktop icon/shortcut, and dropping a file onto either one all invoke a program as `program
//! [path...]` -- no subcommand keyword ever appears on that argv. Before this, `lumen` required one
//! (`lumen play <path>`), so none of those OS-level entry points worked; `lumen <path>` now does, and
//! `lumen` (or `lumen play`) with nothing to play opens an idle window instead of erroring, matching
//! what VLC itself does when started with no file -- ready for one to be opened or dropped onto it.
//!
//! The one piece deliberately left untested here is a file actually being dropped onto that open
//! window: that is mpv's own `--drag-and-drop` feature (default `auto`), which `lumen` never touches
//! or overrides anywhere in this crate -- re-testing an upstream, independently-maintained mpv
//! capability this project does not implement would not be testing `lumen`'s own code. What *is*
//! `lumen`'s own code, and is tested below, is that mpv actually comes up idle with nothing queued
//! and a real IPC connection, ready for that drop to land on.
//!
//! `--vo null --hwdec no -- --ao=null` throughout, the same headless invocation
//! `local_remux_preflight.rs` and `.github/workflows/release.yml` already use to prove a built
//! `lumen` actually plays something without needing a real display -- `--vo=gpu-next`'s default
//! would make these tests dependent on this machine's GPU/display state, which is exactly what the
//! existing suite's own convention avoids. Skipped, not failed, when `mpv` is not on `PATH`.

use std::path::PathBuf;
use std::process::Command;
// Only the one `#[cfg(unix)]` test below needs these -- gated the same way so a Windows build (where
// that test does not exist at all) never sees them as unused, which `-D warnings` turns into a build
// failure rather than a lint.
#[cfg(unix)]
use std::time::{Duration, Instant};

/// One self-deleting temp directory per test, isolating `TMPDIR`/`HOME` the same way
/// `local_remux_preflight.rs`'s own `TempDir` does -- so this test's IPC socket, playlist file, and
/// config/calibration log never touch the real `/tmp` or the invoking user's real home.
struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let anchor = 0u8;
        let d = std::env::temp_dir().join(format!(
            "lumen-cli-it-{tag}-{}-{:x}",
            std::process::id(),
            std::ptr::from_ref(&anchor) as usize
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("home")).unwrap();
        std::fs::create_dir_all(d.join("tmp")).unwrap();
        Self(d)
    }
    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
    fn tmp(&self) -> PathBuf {
        self.0.join("tmp")
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mpv_available() -> bool {
    let ok = Command::new("mpv")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: mpv is not on PATH in this environment");
    }
    ok
}

fn ffmpeg(args: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("ffmpeg must be runnable");
    assert!(status.success(), "fixture encode failed: ffmpeg {args:?}");
}

fn tools_available() -> bool {
    if !mpv_available() {
        return false;
    }
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        eprintln!("skipping: ffmpeg is not on PATH in this environment");
    }
    ok
}

/// A real, short, decodable clip -- the exact fixture shape `local_remux_preflight.rs` builds
/// elsewhere, trimmed to just what a play-it-and-see-it-reach-the-end test needs.
fn make_clip(path: &std::path::Path) {
    ffmpeg(&[
        "-y",
        "-f",
        "lavfi",
        "-i",
        "testsrc=duration=1:size=320x240:rate=10",
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=1000:duration=1",
        "-c:v",
        "libx264",
        "-c:a",
        "aac",
        path.to_str().unwrap(),
    ]);
}

fn combined_output(out: &std::process::Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

/// Kills and waits on the wrapped child when dropped -- including on an unwind through a panic, not
/// just a normal return. Without this, a panic anywhere between spawning the idle `lumen` process and
/// its own final, successful `wait()` abandons the `Child` handle with no process actually killed:
/// `lumen` stays blocked forever in its own `child.wait()` on the real `mpv` it spawned (`idle=yes`,
/// nothing queued, so it never exits on its own either), leaking a real, unkillable-by-proxy mpv
/// window process on every such panic. Mirrors `remote_serve.rs`'s own `KillOnDrop` exactly, including
/// `Deref`/`DerefMut` so every existing `Child` method call (`.stdout.take()`, `.stderr.take()`,
/// `.id()`, `.kill()`, `.wait()`) keeps working unchanged -- `wait_with_output(self)` is the one
/// exception, since it takes the `Child` by value and a type implementing `Drop` cannot have a field
/// moved out of it; this test only ever needs `.wait()` (`&mut self`) instead.
///
/// `#[cfg(unix)]`, like the one test that uses it: on Windows this type would never be constructed at
/// all, which `-D warnings` (`dead_code`) turns into a build failure, not just an unused lint.
#[cfg(unix)]
struct KillOnDrop(std::process::Child);
#[cfg(unix)]
impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
#[cfg(unix)]
impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ---------------------------------------------------------------------------------------------

/// What "Open With" and dropping a file onto a desktop icon/shortcut actually hand a program on
/// both Linux and Windows: the path, with no subcommand keyword anywhere on the argv. Before this
/// feature, `lumen <file>` fell through to the usage error; now it must behave exactly like
/// `lumen play <file>`.
#[test]
fn a_bare_existing_path_with_no_subcommand_plays_it_like_play() {
    if !tools_available() {
        return;
    }
    let dir = TempDir::new("barepath");
    let file = dir.0.join("clip.mp4");
    make_clip(&file);

    let bin = env!("CARGO_BIN_EXE_lumen");
    let out = Command::new(bin)
        .args([file.to_str().unwrap(), "--vo", "null", "--hwdec", "no", "--", "--ao=null"])
        .env("TMPDIR", dir.tmp())
        .env("XDG_CONFIG_HOME", dir.home())
        .env("APPDATA", dir.home())
        .env("HOME", dir.home())
        .output()
        .expect("lumen must be spawnable");

    let text = combined_output(&out);
    assert!(out.status.success(), "bare-path invocation must exit 0: {text}");
    assert!(
        text.contains("1/1 played, 0 failed"),
        "a bare existing path must actually play the file, the same as `play` would: {text}"
    );
    assert!(
        !text.contains("lumen — media library player"),
        "a real, existing path must never fall through to the usage banner: {text}"
    );
}

/// The other half of that same dispatch change must not regress: an unrecognised first argument
/// that is *not* a real path on disk (so it cannot be an implicit `play`) still behaves exactly as
/// it always has -- the usage banner on stderr, exit code 2. Needs no external process at all, so it
/// always runs, unlike every other test in this file.
#[test]
fn an_unrecognized_argument_that_is_not_a_real_path_still_shows_usage() {
    let bin = env!("CARGO_BIN_EXE_lumen");
    // Not a subcommand, and (overwhelmingly likely to be) not a real path on whatever machine runs
    // this test -- if it somehow is, the fixture is wrong, not the assertion.
    let bogus = "--this-is-not-a-real-path-or-subcommand-sentinel";
    assert!(
        !std::path::Path::new(bogus).exists(),
        "test fixture collided with a real path: {bogus}"
    );

    let out = Command::new(bin).arg(bogus).output().expect("lumen must be spawnable");
    let text = combined_output(&out);
    assert_eq!(out.status.code(), Some(2), "an unrecognised non-path argument must exit 2: {text}");
    assert!(
        text.contains("lumen — media library player"),
        "an unrecognised non-path argument must still show the usage banner: {text}"
    );
}

/// `--dry-run` never spawns mpv at all (`session::run_idle` returns before `spawn_mpv` the same way
/// `session::run` does), so this needs no external tools and always runs. Pins the actual claim this
/// feature rests on: with nothing to play, the printed command line carries no `--playlist` and no
/// `loadlist` is queued -- mpv is told to do nothing but sit idle with a real window.
#[test]
fn play_dry_run_with_no_positional_paths_queues_no_playlist() {
    let bin = env!("CARGO_BIN_EXE_lumen");
    let out =
        Command::new(bin).args(["play", "--dry-run"]).output().expect("lumen must be spawnable");
    let text = combined_output(&out);
    assert!(out.status.success(), "an idle dry-run must exit 0: {text}");
    assert!(text.contains("mpv \\"), "must still print the mpv command line: {text}");
    assert!(!text.contains("--playlist"), "an idle launch must never queue a playlist: {text}");
    assert!(!text.contains("loadlist"), "an idle launch must never send loadlist over IPC: {text}");
    assert!(
        text.contains("ready for a file to be opened or dropped onto it"),
        "must say what the idle window is for: {text}"
    );
}

/// The real version of the above: `lumen play` with no positional paths must launch a real mpv with
/// nothing queued, connect to it over IPC (proving it is genuinely up, not just started), and then
/// get out of the way -- `lumen` itself must exit cleanly once mpv does, the same as it would after
/// a viewer closes an ordinary playback window.
///
/// Sends mpv a real `quit` over its own IPC socket to simulate that close, rather than killing the
/// `lumen` process itself: killing `lumen` would leave mpv an orphan and never exercise the
/// `child.wait()` path this test exists to prove.
///
/// Waits for `lumen`'s own "mpv is open and idle" line on stdout before this test opens its own,
/// second IPC connection -- connecting any earlier would race `run_idle`'s own first connection
/// attempt for mpv's listen backlog, which on a loaded machine lost that race often enough to make
/// this test flaky for a reason that has nothing to do with the feature under test: a human opening
/// the player only ever has `lumen` itself as the first client, never a second one connecting out
/// from under it. Finding the socket without `lumen` printing its path relies on
/// `ipc::default_ipc_path`'s own documented, deterministic naming (`{base}/lumen-idle-<pid>.sock`);
/// `XDG_RUNTIME_DIR` is pinned to empty so `base` is predictably this test's own `TMPDIR`.
///
/// Unix-only for the same reason several `remote_serve.rs` tests already are: talking to mpv's own
/// IPC socket directly (rather than through anything `lumen` exposes) means reaching for a
/// `UnixStream`, and mpv's Windows IPC transport is a named pipe, not a socket on a filesystem path
/// this test could poll for in the same way.
#[cfg(unix)]
#[test]
fn play_with_no_positional_paths_opens_an_idle_mpv_that_exits_cleanly_on_quit() {
    if !mpv_available() {
        return;
    }
    let dir = TempDir::new("idle");

    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut child = KillOnDrop(
        Command::new(bin)
            .args(["play", "--vo", "null", "--hwdec", "no", "--", "--ao=null"])
            .env("TMPDIR", dir.tmp())
            .env("XDG_RUNTIME_DIR", "")
            .env("XDG_CONFIG_HOME", dir.home())
            .env("HOME", dir.home())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be spawnable"),
    );

    // mpv's own stderr is inherited into this, so a real VO/decoder failure shows up here too, not
    // just a `lumen`-side symptom with no explanation.
    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in
                std::io::BufRead::lines(std::io::BufReader::new(stderr)).map_while(Result::ok)
            {
                eprintln!("[lumen stderr] {line}");
            }
        });
    }

    let sock = dir.tmp().join(format!("lumen-idle-{}.sock", child.id()));
    let stdout = child.stdout.take().unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stdout));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut saw_ready = false;
    while Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen stdout] {line}");
        if line.contains("mpv is open and idle") {
            saw_ready = true;
            break;
        }
    }
    if !saw_ready {
        // stdout was already drained by the `lines` loop above and stderr by the forwarding thread,
        // so there is nothing left to capture here; `child.wait()` (not `wait_with_output`, which
        // takes `Child` by value and cannot be called through `KillOnDrop`) just confirms it exits
        // once killed, and `KillOnDrop` itself guarantees the kill even if this `panic!` is skipped.
        let _ = child.kill();
        let _ = child.wait();
        panic!("lumen never reported the idle mpv as ready");
    }
    // `lumen`'s own `Mpv::connect` only just succeeded against this exact socket, so a second
    // client connecting right away is expected to succeed too.
    let mut stream = std::os::unix::net::UnixStream::connect(&sock)
        .unwrap_or_else(|e| panic!("idle mpv's own socket must still be connectable ({e})"));

    // The claim under test: nothing was queued, so mpv is genuinely idle, not merely "not yet
    // started playing" on its way to something. A real property read, not an assumption.
    use std::io::{BufRead, BufReader, Write};
    writeln!(stream, r#"{{"command":["get_property","idle-active"],"request_id":1}}"#)
        .expect("write to mpv's own ipc socket");
    let mut reader = BufReader::new(stream.try_clone().expect("clone ipc stream"));
    let mut saw_idle_true = false;
    let read_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < read_deadline {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        if line.contains("\"request_id\":1") && line.contains("\"data\":true") {
            saw_idle_true = true;
            break;
        }
    }
    assert!(saw_idle_true, "mpv launched with nothing to play must report idle-active=true");

    writeln!(stream, r#"{{"command":["quit"]}}"#).expect("send quit over mpv's own ipc socket");

    // stdout/stderr were already drained above (and streamed to this test's own output as they
    // arrived), so there is nothing further to capture here beyond the exit status itself.
    let status = child.wait().expect("lumen must be waitable");
    assert!(
        status.success(),
        "lumen must exit cleanly once the idle mpv it launched quits, got {status}"
    );
}

/// `session::run`'s exit-code decision must tell mpv dying abnormally apart from a viewer's
/// deliberate `q` quit, even when the file that was playing when it happened had already loaded
/// (and is therefore sitting at `Played`, the same outcome a clean run would leave it at) -- before
/// the fix, nothing in that decision looked at *how* mpv's process ended, only at each file's own
/// `Outcome`, so this exact case silently reported exit code 0.
///
/// Forces that abnormal exit the same portable way the existing idle-quit test above forces a clean
/// one: over mpv's own real IPC socket, once `lumen`'s own progress line proves the clip has already
/// loaded. `quit <code>` is a real, documented mpv IPC command -- not a simulation of a crash, but a
/// real non-zero process exit, which is the only thing `session::run`'s fix actually inspects.
#[cfg(unix)]
#[test]
fn mpv_exiting_abnormally_mid_file_is_reported_as_a_failure_not_a_success() {
    if !tools_available() {
        return;
    }
    let dir = TempDir::new("crash");
    let file = dir.0.join("clip.mp4");
    make_clip(&file);

    let bin = env!("CARGO_BIN_EXE_lumen");
    let mut child = KillOnDrop(
        Command::new(bin)
            .args([
                "play",
                file.to_str().unwrap(),
                // Headless `--vo=null --ao=null` has no real clock to pace itself against, so an
                // unpaused file plays through to EOF near-instantly -- `--paused` is what actually
                // gives this test a real window to land the abnormal quit inside `file-loaded`'s
                // "it has loaded" guarantee, rather than racing the clip's own natural end.
                "--paused",
                "--vo",
                "null",
                "--hwdec",
                "no",
                "--",
                "--ao=null",
            ])
            .env("TMPDIR", dir.tmp())
            .env("XDG_RUNTIME_DIR", "")
            .env("XDG_CONFIG_HOME", dir.home())
            .env("HOME", dir.home())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("lumen must be spawnable"),
    );

    if let Some(stderr) = child.stderr.take() {
        std::thread::spawn(move || {
            for line in
                std::io::BufRead::lines(std::io::BufReader::new(stderr)).map_while(Result::ok)
            {
                eprintln!("[lumen stderr] {line}");
            }
        });
    }

    let sock = dir.tmp().join(format!("lumen-play-{}.sock", child.id()));
    let stdout = child.stdout.take().unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(stdout));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut saw_loaded = false;
    let mut captured = String::new();
    while Instant::now() < deadline {
        let Some(Ok(line)) = lines.next() else { break };
        println!("[lumen stdout] {line}");
        captured.push_str(&line);
        captured.push('\n');
        if line.starts_with("[1/1]") {
            saw_loaded = true;
            break;
        }
    }
    if !saw_loaded {
        let _ = child.kill();
        let _ = child.wait();
        panic!("lumen never reported the clip as loaded: {captured}");
    }

    let mut stream = std::os::unix::net::UnixStream::connect(&sock)
        .unwrap_or_else(|e| panic!("the playing mpv's own socket must still be connectable ({e})"));
    use std::io::Write;
    writeln!(stream, r#"{{"command":["quit",1]}}"#)
        .expect("send quit-with-nonzero-code over mpv's own ipc socket");
    stream.flush().expect("flush quit command");
    drop(stream);

    // Drain the rest of stdout so the final report (with its crash NOTE) is actually captured, then
    // wait for `lumen` itself to exit.
    for line in lines.map_while(Result::ok) {
        println!("[lumen stdout] {line}");
        captured.push_str(&line);
        captured.push('\n');
    }
    let status = child.wait().expect("lumen must be waitable");

    assert!(
        !status.success(),
        "mpv exiting abnormally mid-file must not be reported as a successful run: {captured}"
    );
    assert!(
        captured.contains("exited abnormally"),
        "the report must say mpv exited abnormally, not just that it ended early: {captured}"
    );
}
