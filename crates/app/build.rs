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

fn main() {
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
