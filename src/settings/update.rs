use std::time::Duration;

use anyhow::{Context, Result};
use semver::Version;

const RELEASES: &str = "https://github.com/osdodo/lumireel/releases";

impl gpui_kit::Global for Update {}

#[derive(Default)]
pub(super) enum Update {
    #[default]
    Idle,
    Checking,
    Current,
    Available(Version),
    Failed,
    Installing,
    Installed(Version, std::path::PathBuf),
    Pending,
    UpgradeFailed(Version, String),
}

pub(super) fn current() -> &'static str {
    // Windows and Linux releases are built from tags without rewriting Cargo.toml.
    option_env!("GITHUB_REF")
        .and_then(|s| s.strip_prefix("refs/tags/v"))
        .unwrap_or(env!("CARGO_PKG_VERSION"))
}

pub(super) fn check() -> Result<Update> {
    // GitHub redirects /latest to the latest stable tag. No API token or page download needed.
    let response = ureq::head(format!("{RELEASES}/latest"))
        .config()
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .call()?;
    let location = response
        .headers()
        .get("location")
        .context("missing release redirect")?
        .to_str()?;
    compare(current(), location)
}

fn compare(installed: &str, location: &str) -> Result<Update> {
    let tag = location
        .strip_prefix(&format!("{RELEASES}/tag/v"))
        .context("unexpected release URL")?;
    let latest = Version::parse(tag)?;
    Ok(
        if latest.pre.is_empty() && latest.cmp_precedence(&Version::parse(installed)?).is_gt() {
            Update::Available(latest)
        } else {
            Update::Current
        },
    )
}

pub(super) fn download_url(version: &Version) -> String {
    let package = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macos-arm64.dmg",
        ("macos", "x86_64") => "macos-x86_64.dmg",
        ("windows", "aarch64") => "windows-arm64.exe",
        ("windows", "x86_64") => "windows-x64.exe",
        // Linux users choose between deb and rpm on the release page.
        _ => return format!("{RELEASES}/tag/v{version}"),
    };
    format!("{RELEASES}/download/v{version}/lumireel-{version}-{package}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_offer_newer_stable_lumireel_releases() {
        let check = |tag| compare("0.1.9", &format!("{RELEASES}/tag/{tag}"));
        assert!(matches!(check("v0.1.10"), Ok(Update::Available(_))));
        for tag in ["v0.1.8", "v0.1.9", "v0.1.9+build", "v0.2.0-beta.1"] {
            assert!(matches!(check(tag), Ok(Update::Current)));
        }
        assert!(check("vlatest").is_err());
        assert!(compare("0.1.9", "https://example.org/tag/v1.0.0").is_err());
    }
}
