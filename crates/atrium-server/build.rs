use std::process::Command;

/// Stamp local builds so a `cargo build` never claims to be a release.
///
/// CI sets `ATRIUM_VERSION` (CalVer) and `ATRIUM_BUILD_CHANNEL`; when those are
/// missing this is a developer build, so the version becomes `dev-<commit>`.
/// That keeps `atrium upgrade` able to replace it (a CalVer is always newer)
/// and stops the UI from reporting the Cargo package version instead.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../local-app/server/static");
    println!("cargo:rerun-if-env-changed=ATRIUM_VERSION");

    if let Ok(value) = std::env::var("ATRIUM_VERSION") {
        if !value.trim().is_empty() {
            return;
        }
    }

    let version = match git(&["rev-parse", "--short=8", "HEAD"]) {
        Some(sha) if is_clean() => format!("dev-{sha}"),
        Some(sha) => format!("dev-{sha}-dirty"),
        None => "dev-unknown".to_string(),
    };
    println!("cargo:rustc-env=ATRIUM_VERSION={version}");
}

fn is_clean() -> bool {
    match git(&["status", "--porcelain"]) {
        Some(out) => out.is_empty(),
        // Without git metadata, do not claim the build is reproducible.
        None => false,
    }
}

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}
