//! Build identity and the diagnostics that report it.
//!
//! The build identifier answers one question: which source produced the
//! executable that is running right now? It is baked in by `build.rs` from
//! `git rev-parse` at compile time, so it cannot drift from the binary the way
//! a version string in a document can. `--version` prints it for a person;
//! `--build-id` prints it as one bare token for a script to compare.

use std::path::PathBuf;
use std::time::SystemTime;

/// Crate version from `Cargo.toml`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Version plus short commit, with a `.dirty` suffix when the tree was modified
/// at compile time. This is the identifier a script compares.
pub const BUILD_ID: &str = env!("ISLAND_BUILD_ID");
/// Short commit, or `unknown` when built outside a git checkout.
pub const COMMIT: &str = env!("ISLAND_COMMIT");
/// `clean` or `dirty` at compile time.
pub const DIRTY: &str = env!("ISLAND_DIRTY");
/// `release` or `debug`.
pub const PROFILE: &str = env!("ISLAND_PROFILE");
/// Target triple the binary was compiled for.
pub const TARGET: &str = env!("ISLAND_TARGET");

/// The executable's own path, so a report says which file on disk it came
/// from and not just which source it was compiled from.
pub fn exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// Size and modification time of the running executable. The modification time
/// is the honest `built at`: a timestamp baked in by the build script goes stale
/// whenever the build script does not re-run, the file's does not.
pub fn exe_stamp() -> Option<(u64, SystemTime)> {
    let path = exe_path()?;
    let meta = std::fs::metadata(&path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// The report `--version` prints and `--diagnostics` starts with.
pub fn report() -> String {
    let mut out = String::new();
    out.push_str(&format!("island {BUILD_ID}\n"));
    out.push_str(&format!("  version : {VERSION}\n"));
    out.push_str(&format!("  commit  : {COMMIT} ({DIRTY} at build)\n"));
    out.push_str(&format!("  profile : {PROFILE}\n"));
    out.push_str(&format!("  target  : {TARGET}\n"));
    match exe_path() {
        Some(path) => out.push_str(&format!("  exe     : {}\n", path.display())),
        None => out.push_str("  exe     : unknown\n"),
    }
    match exe_stamp() {
        Some((len, modified)) => {
            let secs = modified
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push_str(&format!("  built   : unix {secs} (file time)\n"));
            out.push_str(&format!("  size    : {len} bytes\n"));
        }
        None => out.push_str("  built   : unknown\n"),
    }
    out
}

/// Handle the switches that answer a question and exit: `--version`,
/// `--build-id`, `--diagnostics`. Returns whether one of them was handled.
///
/// These run before the single-instance mutex, so a dev script can ask a running
/// build which source it came from without being refused as a second instance.
pub fn cli(args: &[String]) -> bool {
    if args.iter().any(|a| a == "--version" || a == "-V") {
        print!("{}", report());
        return true;
    }
    if args.iter().any(|a| a == "--build-id") {
        // One bare token, for a script to compare against the build it produced.
        println!("{}", BUILD_ID);
        return true;
    }
    if args.iter().any(|a| a == "--diagnostics") {
        print!("{}", report());
        diagnostics();
        return true;
    }
    false
}

fn diagnostics() {
    println!("[diag] pid {}", std::process::id());
    let (ws, private) = crate::process_memory();
    println!(
        "[diag] memory workingset={:.2} MB private={:.2} MB",
        ws as f64 / 1_048_576.0,
        private as f64 / 1_048_576.0
    );
    // Only the switches that change behaviour, so a bug report carries the
    // settings it was produced under without dumping the whole environment.
    let mut switches: Vec<String> = std::env::vars()
        .filter(|(k, _)| k.starts_with("ISLAND_"))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    switches.sort();
    println!(
        "[diag] env {}",
        if switches.is_empty() {
            "(none)".to_string()
        } else {
            switches.join(" ")
        }
    );
    for line in crate::smtc::SmtcSource::new().dump_sessions() {
        println!("[diag] session {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_build_id_starts_with_the_crate_version() {
        assert!(BUILD_ID.starts_with(VERSION), "{BUILD_ID} vs {VERSION}");
    }

    #[test]
    fn the_build_id_is_one_token_without_spaces() {
        // A script compares this string to another copy of it, so it has to be
        // a single shell-safe word: no spaces, no quotes, no newlines.
        assert!(!BUILD_ID.contains(char::is_whitespace), "{BUILD_ID}");
    }

    #[test]
    fn the_report_names_the_build_id_and_the_exe() {
        let text = report();
        assert!(text.contains(BUILD_ID));
        assert!(text.contains("island "));
        assert!(text.lines().count() >= 6);
    }
}
