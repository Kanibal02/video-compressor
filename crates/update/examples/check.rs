//! Prints the update status for a version given on the command line.
//!
//! cargo run -p vidcomp-update --example check -- 0.9.0

use std::process::ExitCode;

use vidcomp_update::{UpdateStatus, check};

fn main() -> ExitCode {
    let current = std::env::args()
        .nth(1)
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned());
    match check(&current) {
        Ok(UpdateStatus::UpToDate { latest }) => {
            println!("{current} is up to date (latest release: {latest})");
            ExitCode::SUCCESS
        }
        Ok(UpdateStatus::Available(release)) => {
            println!("update available: {} -> {}", current, release.version);
            println!("  name:      {}", release.name);
            println!("  tag:       {}", release.tag);
            println!(
                "  published: {}",
                release.published_at.as_deref().unwrap_or("?")
            );
            println!("  page:      {}", release.html_url);
            match &release.installer {
                Some(a) => {
                    println!("  installer: {} ({} bytes)", a.name, a.size);
                    println!("  url:       {}", a.download_url);
                    println!(
                        "  sha256:    {}",
                        a.sha256.as_deref().unwrap_or("(none published)")
                    );
                }
                None => println!("  installer: (none in this release)"),
            }
            println!("  notes:     {} lines", release.notes.lines().count());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("update check failed: {e}");
            ExitCode::FAILURE
        }
    }
}
