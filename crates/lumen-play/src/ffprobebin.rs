//! Finding ffprobe.
//!
//! A structural mirror of `ffmpegbin.rs`, for the same reason: `ffprobe` is a separate process this
//! binary shells out to, not a library linked in, so "where is it" is a real question. The search
//! order is the same one `ffmpegbin::candidates` already uses — an explicit override, then beside the
//! executable (what makes a release bundle self-contained, since a real ffmpeg download already
//! ships `ffprobe` right next to `ffmpeg`), then wherever the platform normally puts it.
//!
//! **This is a narrower purpose than `ffmpegbin.rs`'s.** `ffprobe` here is used only by `lumen play`'s
//! and `lumen test`'s local container-remux preflight (`preflight.rs`) to describe a file's streams
//! before mpv opens it. When `ffprobe` cannot be found, that preflight is skipped entirely — every
//! file plays exactly as it did before this feature existed, unchanged and unremuxed. Nothing else in
//! this binary depends on it: HLS segmenting (`remote::server::hls`) shells out to `ffmpeg` directly,
//! located by `ffmpegbin::find`, and never touches `ffprobe` at all.
//!
//! Not shared code with `ffmpegbin.rs` on purpose — two small, independent, easy-to-read modules read
//! better here than one generalised over "which binary", for a search this short.

use std::path::{Path, PathBuf};

/// The executable name on this platform.
pub const FFPROBE_EXE: &str = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

/// Where to look, in order. Split out from the filesystem check so the ordering is testable — see
/// `mpvbin::candidates`'s own doc comment for why every input is passed in rather than read from the
/// environment here.
pub fn candidates(
    override_path: Option<&Path>,
    exe_dir: Option<&Path>,
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();

    // 1. An explicit override always wins.
    if let Some(p) = override_path {
        out.push(p.to_path_buf());
    }

    // 2. Beside the executable, or in an `ffmpeg` folder next to it — the same bundle layout
    //    `ffmpegbin::candidates` searches for `ffmpeg` itself, since a real ffmpeg download always
    //    ships `ffprobe` alongside it in the same folder.
    if let Some(dir) = exe_dir {
        out.push(dir.join(FFPROBE_EXE));
        out.push(dir.join("ffmpeg").join(FFPROBE_EXE));
        out.push(dir.join("ffmpeg").join("bin").join(FFPROBE_EXE));
    }

    // 3. Wherever the platform normally puts it. Checked after the bundle so a deliberate local copy
    //    is never overridden by whatever happens to be installed.
    if cfg!(windows) {
        for var in ["LOCALAPPDATA", "PROGRAMFILES", "PROGRAMFILES(X86)"] {
            if let Some(base) = std::env::var_os(var) {
                let base = PathBuf::from(base);
                out.push(base.join("Programs").join("ffmpeg").join("bin").join(FFPROBE_EXE));
                out.push(base.join("ffmpeg").join("bin").join(FFPROBE_EXE));
            }
        }
        if let Some(h) = home {
            // scoop and chocolatey, the two package managers most likely to have installed it.
            out.push(
                h.join("scoop")
                    .join("apps")
                    .join("ffmpeg")
                    .join("current")
                    .join("bin")
                    .join(FFPROBE_EXE),
            );
            out.push(h.join("scoop").join("shims").join(FFPROBE_EXE));
        }
        out.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin").join(FFPROBE_EXE));
    } else {
        for dir in ["/usr/local/bin", "/usr/bin", "/snap/bin"] {
            out.push(Path::new(dir).join(FFPROBE_EXE));
        }
    }
    out
}

/// The ffprobe this run should use, or `None` if there is none.
///
/// Returns a bare `ffprobe` when only `PATH` has it, so the OS does the lookup — resolving it here
/// would mean reimplementing `PATHEXT` handling on Windows for no benefit, the same reasoning
/// `ffmpegbin::find` already applies.
pub fn find() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    let home = home_dir();
    let over =
        std::env::var_os("LUMEN_FFPROBE").map(PathBuf::from).filter(|p| !p.as_os_str().is_empty());
    for c in candidates(over.as_deref(), exe_dir.as_deref(), home.as_deref()) {
        if c.is_file() {
            return Some(c);
        }
    }
    on_path().then(|| PathBuf::from("ffprobe"))
}

/// Is ffprobe on `PATH`? Answered by running it, which is the only reliable test.
pub fn on_path() -> bool {
    std::process::Command::new("ffprobe")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundled_ffprobe_is_preferred_over_whatever_is_installed() {
        let exe_dir = Path::new("/opt/lumen");
        let list = candidates(None, Some(exe_dir), Some(Path::new("/home/u")));
        let beside = list.iter().position(|p| p == &exe_dir.join(FFPROBE_EXE)).expect("beside-exe");
        let system = list
            .iter()
            .position(|p| p.starts_with("/usr") || p.starts_with("C:"))
            .unwrap_or(usize::MAX);
        assert!(beside < system, "bundled must come first: {list:?}");
    }

    #[test]
    fn the_bundle_layouts_a_release_zip_might_use_are_all_searched() {
        let exe_dir = Path::new("/opt/lumen");
        let list = candidates(None, Some(exe_dir), None);
        for expected in [
            exe_dir.join(FFPROBE_EXE),
            exe_dir.join("ffmpeg").join(FFPROBE_EXE),
            exe_dir.join("ffmpeg").join("bin").join(FFPROBE_EXE),
        ] {
            assert!(list.contains(&expected), "{expected:?} missing from {list:?}");
        }
    }

    #[test]
    fn an_explicit_override_beats_everything() {
        let list =
            candidates(Some(Path::new("/custom/ffprobe")), Some(Path::new("/opt/lumen")), None);
        assert_eq!(list.first(), Some(&PathBuf::from("/custom/ffprobe")));
    }

    #[test]
    fn the_search_never_returns_an_empty_list() {
        assert!(!candidates(None, None, None).is_empty());
    }

    #[test]
    fn the_executable_name_matches_the_platform() {
        if cfg!(windows) {
            assert_eq!(FFPROBE_EXE, "ffprobe.exe");
        } else {
            assert_eq!(FFPROBE_EXE, "ffprobe");
        }
    }
}
