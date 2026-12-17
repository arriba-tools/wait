//! Replaces this executable with the latest GitHub release, then exports the skills installed from
//! it again.

use anyhow::{Context, Result, bail};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;

use self_update::backends::github::Update;
use self_update::{ReleaseAsset, UpdateStrategy};

use crate::cli::UpgradeArgs;
use crate::output::print_json;
use crate::skill::{self, SKILLS};

const OWNER: &str = "arriba-tools";
const REPO: &str = "wait";
const BIN: &str = "wait-arriba";

/// Install the TLS provider that self_update's reqwest client needs, once per process. Ring builds
/// static musl binaries without cmake, and fetching a release needs no post-quantum key exchange.
#[allow(deprecated)]
fn init_tls() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub fn run(args: &UpgradeArgs, json: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let exe = std::env::current_exe().context("Failed to find the wait-arriba executable")?;
    let updater = updater(None, &exe, current)?;
    if args.check {
        let releases = updater.get_latest_release()?;
        let latest = releases
            .latest()
            .context("GitHub listed no release")?
            .version();
        let newer = releases.is_update_available()?;
        if json {
            return print_json(&json!({ "current": current, "latest": latest, "newer": newer }));
        }
        match newer {
            true => println!("{BIN} {latest} is out, and this is {current}. Run `{BIN} upgrade`."),
            false => println!("{BIN} {current} is the latest release"),
        }
        return Ok(());
    }
    let Some(release) = updater.update_extended()?.into_updated_release() else {
        if json {
            return print_json(&json!({ "current": current, "upgraded": false }));
        }
        println!("{BIN} {current} is the latest release");
        return Ok(());
    };
    let latest = release.version();
    // The new executable is in place, so a failure from here on leaves it installed.
    let skills = refresh_skills(&exe);
    if json {
        return print_json(&json!({
            "current": current,
            "latest": latest,
            "upgraded": true,
            "skills": skills,
        }));
    }
    println!("Upgraded {BIN} {current} → {latest}");
    if !skills.is_empty() {
        println!("  Exported again: {}", skills.join(", "));
    }
    Ok(())
}

/// An updater from the latest release at `api`, or GitHub's own API, installing to `install`.
fn updater(api: Option<&str>, install: &Path, current: &str) -> Result<Update> {
    // self_update builds its own reqwest client, which needs the process's TLS provider.
    init_tls();
    let asset = format!("{BIN}-{}{}", platform()?, std::env::consts::EXE_SUFFIX);
    let mut update = Update::configure();
    update
        .repo_owner(OWNER)
        .repo_name(REPO)
        .bin_name(BIN)
        .bin_install_path(install)
        .current_version(current)
        .update_strategy(UpdateStrategy::Latest)
        .asset_matcher(move |assets: &[ReleaseAsset]| {
            assets.iter().find(|a| a.name() == asset).cloned()
        })
        // A binary that cannot report its version, as one built for another machine, never
        // replaces a working one.
        .verify_binary(|path| {
            // A plain asset is staged with the default file mode, so it cannot run until set.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
            }
            let ran = Command::new(path).arg("--version").output()?;
            let printed = String::from_utf8_lossy(&ran.stdout);
            if !ran.status.success() || !printed.starts_with(&format!("{BIN} ")) {
                let reason = format!("{} --version printed {:?}", path.display(), printed.trim());
                return Err(std::io::Error::other(reason).into());
            }
            Ok(())
        })
        // GH_TOKEN or GITHUB_TOKEN lifts the anonymous rate limit when set.
        .auth_token_from_env()
        .no_confirm(true)
        .show_output(false)
        .show_download_progress(false);
    if let Some(api) = api {
        update.api_base_url(api);
    }
    Ok(update.build()?)
}

/// The platform in release asset names, as in `wait-arriba-darwin-arm64`.
fn platform() -> Result<String> {
    platform_of(std::env::consts::OS, std::env::consts::ARCH)
}

fn platform_of(os: &str, arch: &str) -> Result<String> {
    let os = match os {
        "macos" => "darwin",
        "linux" | "windows" => os,
        _ => bail!("No release is built for {os}"),
    };
    let arch = match arch {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        _ => bail!("No release is built for {arch}"),
    };
    Ok(format!("{os}-{arch}"))
}

/// Export the installed skills again from the executable now at `exe`, so they describe it. Each
/// failure is a warning, since the upgrade itself is done.
fn refresh_skills(exe: &Path) -> Vec<&'static str> {
    let Some(dir) = skills_dir() else {
        return Vec::new();
    };
    let mut refreshed = Vec::new();
    for skill in SKILLS {
        if !dir.join(skill.id).join("SKILL.md").is_file() {
            continue;
        }
        match export(exe, skill.id).and_then(|tar| skill::unpack(&tar, &dir)) {
            Ok(()) => refreshed.push(skill.id),
            Err(e) => eprintln!(
                "warning: could not export the {} skill again: {e:#}",
                skill.id
            ),
        }
    }
    refreshed
}

/// The export of skill `id` from the executable at `exe`.
fn export(exe: &Path, id: &str) -> Result<Vec<u8>> {
    let ran = Command::new(exe)
        .args(["--skill", "export", id])
        .output()
        .with_context(|| format!("Failed to run {}", exe.display()))?;
    if !ran.status.success() {
        bail!("{}", String::from_utf8_lossy(&ran.stderr).trim());
    }
    Ok(ran.stdout)
}

/// Where Claude Code keeps personal skills: under `CLAUDE_CONFIG_DIR`, or `~/.claude`.
fn skills_dir() -> Option<PathBuf> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".claude"))
        })?;
    Some(config.join("skills"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A release 9.9.9 whose asset for this platform is `script`, published with `digest`, beside
    /// another platform's asset.
    #[cfg(unix)]
    fn release(server: &mockito::Server, digest: &str) -> serde_json::Value {
        let asset = |name: &str, path: &str, digest: &str| {
            let url = format!("{}/{path}", server.url());
            json!({ "name": name, "url": url, "browser_download_url": url, "digest": digest })
        };
        let ours = format!("{BIN}-{}", platform().unwrap());
        json!({
            "tag_name": "9.9.9",
            "created_at": "2026-01-01T00:00:00Z",
            "name": "9.9.9",
            "body": "",
            "assets": [
                asset(&format!("{BIN}-other-arch"), "other", "sha256:00"),
                asset(&ours, "ours", digest),
            ],
        })
    }

    #[cfg(unix)]
    fn sha256(bytes: &[u8]) -> String {
        let sum = ring::digest::digest(&ring::digest::SHA256, bytes);
        let hex: String = sum.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }

    /// Serve `release` from both the listing and the latest-release endpoints, with its assets.
    #[cfg(unix)]
    fn serve(server: &mut mockito::Server, release: &serde_json::Value, script: &str) {
        let base = format!("/repos/{OWNER}/{REPO}/releases");
        server
            .mock("GET", base.as_str())
            .match_query(mockito::Matcher::Any)
            .with_body(json!([release]).to_string())
            .create();
        server
            .mock("GET", format!("{base}/latest").as_str())
            .with_body(release.to_string())
            .create();
        server.mock("GET", "/ours").with_body(script).create();
        server.mock("GET", "/other").with_body("wrong").create();
    }

    #[cfg(unix)]
    #[test]
    fn upgrades_install_this_platforms_asset_once_it_checks_out() {
        let script = format!("#!/bin/sh\necho {BIN} 9.9.9\n");
        let mut server = mockito::Server::new();
        let release = release(&server, &sha256(script.as_bytes()));
        serve(&mut server, &release, &script);
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join(BIN);
        std::fs::write(&install, "old").unwrap();
        let updater = updater(Some(&server.url()), &install, "1.0.0").unwrap();
        let status = updater.update_extended().unwrap();
        assert_eq!(status.version(), Some("9.9.9"));
        assert_eq!(std::fs::read_to_string(&install).unwrap(), script);
    }

    #[cfg(unix)]
    #[test]
    fn upgrades_keep_the_old_binary_when_the_digest_differs() {
        let script = format!("#!/bin/sh\necho {BIN} 9.9.9\n");
        let mut server = mockito::Server::new();
        let release = release(&server, &sha256(b"something else"));
        serve(&mut server, &release, &script);
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path().join(BIN);
        std::fs::write(&install, "old").unwrap();
        let updater = updater(Some(&server.url()), &install, "1.0.0").unwrap();
        let err = updater.update_extended().unwrap_err();
        assert!(
            matches!(err, self_update::errors::Error::ChecksumMismatch { .. }),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&install).unwrap(), "old");
    }

    #[test]
    fn platforms_name_the_release_assets() {
        assert_eq!(platform_of("macos", "aarch64").unwrap(), "darwin-arm64");
        assert_eq!(platform_of("linux", "x86_64").unwrap(), "linux-amd64");
        assert_eq!(platform_of("windows", "x86_64").unwrap(), "windows-amd64");
        assert!(platform_of("freebsd", "x86_64").is_err());
        assert!(platform_of("linux", "riscv64").is_err());
    }
}
