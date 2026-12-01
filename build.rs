//! Stamps the version string: `v0.1.0 (2026-11-07)` for releases (tag from
//! `YTARCHIVE_VERSION`), else `v0.1.0+abc1234 (2026-11-07)`. The commit is
//! SemVer build metadata (`+`), so the build still compares equal to its
//! version; the date is the commit's, so rebuilds give the same string.
//! Without git (a source archive), only `v0.1.0`.

use std::env;
use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    for path in ["HEAD", "refs/heads", "packed-refs"] {
        if let Some(git_path) = git(&["rev-parse", "--git-path", path])
            && Path::new(&git_path).exists()
        {
            println!("cargo:rerun-if-changed={git_path}");
        }
    }
    println!("cargo:rerun-if-env-changed=YTARCHIVE_VERSION");

    // A source archive has no git: just the version, like a release.
    let date = git(&["log", "-1", "--format=%cs"]).map_or_else(String::new, |date| format!(" ({date})"));
    let full = match env::var("YTARCHIVE_VERSION").ok().filter(|tag| !tag.trim().is_empty()) {
        Some(tag) => format!("{tag}{date}"),
        None => match git(&["rev-parse", "--short=7", "HEAD"]) {
            Some(commit) => format!("v{}+{commit}{date}", env!("CARGO_PKG_VERSION")),
            None => format!("v{}", env!("CARGO_PKG_VERSION")),
        },
    };
    println!("cargo:rustc-env=YTARCHIVE_VERSION_STRING={full}");
}
