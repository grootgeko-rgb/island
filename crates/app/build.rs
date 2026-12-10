//! The exe icon, attached through `rc.exe` from the Windows SDK. A missing
//! SDK is a warning, not a failure: the app runs fine without a file icon, and
//! a build that dies over cosmetics is worse than one without them.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Newest SDK's `rc.exe`, if the SDK is installed at all.
fn rc_exe() -> Option<PathBuf> {
    let kits = std::env::var_os("ProgramFiles(x86)")?;
    let bin = Path::new(&kits).join("Windows Kits").join("10").join("bin");
    let mut best: Option<(u64, PathBuf)> = None;
    for entry in std::fs::read_dir(bin).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stamp) = name.split('.').next().and_then(|p| p.parse::<u64>().ok()) else {
            continue;
        };
        let path = entry.path().join("x64").join("rc.exe");
        if path.exists() && best.as_ref().is_none_or(|(seen, _)| stamp > *seen) {
            best = Some((stamp, path));
        }
    }
    best.map(|(_, path)| path)
}

/// Build identity, baked in as environment variables so that a running
/// executable can say exactly which source it came from. A dev loop that copies
/// the binary somewhere else cannot be trusted without this: the copy, the
/// build and the running process are three different files that are easy to
/// confuse, and "did my fix land?" was answered by guessing.
///
/// The commit is read from git rather than passed in, so a plain
/// `cargo build --release` is already correctly labelled. A build without git
/// says `unknown` and stays usable: an unlabelled binary must not be a
/// build failure.
fn emit_build_identity() {
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let root = manifest.join("..").join("..");

    // Re-run when git moves, not on every build: a build script that always
    // re-runs relinks the whole binary on every `cargo test`.
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/index");

    let head = root.join(".git").join("HEAD");
    let git = |args: &[&str]| -> Option<String> {
        if !head.exists() && !root.join(".git").is_file() {
            return None;
        }
        let out = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!text.is_empty()).then_some(text)
    };

    let commit = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_else(|| "unknown".into());
    // Untracked files are excluded: a scratch file in the tree does not change
    // what was compiled, and counting it would report every build as dirty.
    let dirty = match git(&["status", "--porcelain", "--untracked-files=no"]) {
        Some(changes) => !changes.is_empty(),
        None => false,
    };
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".into());
    let profile = std::env::var("PROFILE").unwrap_or_else(|_| "unknown".into());
    let id = if commit == "unknown" {
        version.clone()
    } else if dirty {
        format!("{version}+{commit}.dirty")
    } else {
        format!("{version}+{commit}")
    };

    println!("cargo:rustc-env=ISLAND_BUILD_ID={id}");
    println!("cargo:rustc-env=ISLAND_COMMIT={commit}");
    println!(
        "cargo:rustc-env=ISLAND_DIRTY={}",
        if dirty { "dirty" } else { "clean" }
    );
    println!("cargo:rustc-env=ISLAND_TARGET={target}");
    println!("cargo:rustc-env=ISLAND_PROFILE={profile}");
}

fn main() {
    emit_build_identity();
    println!("cargo:rerun-if-changed=island.rc");
    println!("cargo:rerun-if-changed=../../assets/island.ico");
    let Some(rc) = rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; building without a file icon");
        return;
    };
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    // The .res name carries a hash of the icon: a raw link arg is invisible to
    // cargo's fingerprinting, so a new name is what forces the relink.
    let ico = std::fs::read(manifest.join("../../assets/island.ico")).unwrap_or_default();
    let hash = ico.iter().fold(0xcbf29ce484222325u64, |acc, b| {
        (acc ^ *b as u64).wrapping_mul(0x100000001b3)
    });
    let out =
        PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join(format!("island-{hash:016x}.res"));
    let result = Command::new(&rc)
        .arg("/nologo")
        .arg("/fo")
        .arg(&out)
        .arg("island.rc")
        .current_dir(&manifest)
        .status();
    match result {
        Ok(status) if status.success() => println!("cargo:rustc-link-arg={}", out.display()),
        Ok(status) => {
            println!("cargo:warning=rc.exe failed ({status}); building without a file icon")
        }
        Err(err) => {
            println!("cargo:warning=could not run rc.exe ({err}); building without a file icon")
        }
    }
}
