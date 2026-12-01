//! GLIDECAST_VERSION: the crate's version and the commit it was built from, as
//! `0.1.0 (0911bf7)`. Nix passes the commit in GLIDECAST_REV (its source has no .git);
//! a checkout asks git, marking uncommitted changes.

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=GLIDECAST_REV");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/index");
    let rev = std::env::var("GLIDECAST_REV")
        .ok()
        .filter(|r| !r.is_empty())
        .or_else(|| {
            let out = Command::new("git")
                .args(["describe", "--always", "--dirty", "--abbrev=7"])
                .output()
                .ok()?;
            let r = String::from_utf8(out.stdout).ok()?.trim().to_string();
            (out.status.success() && !r.is_empty()).then_some(r)
        });
    let v = env!("CARGO_PKG_VERSION");
    let full = rev.map_or_else(|| v.to_string(), |r| format!("{v} ({r})"));
    println!("cargo:rustc-env=GLIDECAST_VERSION={full}");
}
