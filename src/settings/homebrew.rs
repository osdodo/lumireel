//! Identify the running bundle by its Caskroom link, not just the presence of brew.
use std::{fs, path::PathBuf, process::Command};

use anyhow::{Context, Result, ensure};
use semver::Version;

#[derive(Clone)]
pub(super) struct Homebrew {
    prefix: PathBuf,
    pub app: PathBuf,
}

impl Homebrew {
    pub fn detect() -> Option<Self> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        Self::for_executable(&exe)
    }

    fn for_executable(exe: &std::path::Path) -> Option<Self> {
        let app = exe.ancestors().nth(3)?;
        if !exe.ends_with("lumireel.app/Contents/MacOS/lumireel") {
            return None;
        }
        ["/opt/homebrew", "/usr/local"]
            .into_iter()
            .find_map(|prefix| {
                let brew = Self {
                    prefix: prefix.into(),
                    app: app.into(),
                };
                brew.installed().ok().map(|_| brew)
            })
    }

    fn installed(&self) -> Result<Version> {
        let room = self.prefix.join("Caskroom/lumireel");
        let receipt = fs::read(room.join(".metadata/INSTALL_RECEIPT.json"))?;
        let receipt: serde_json::Value = serde_json::from_slice(&receipt)?;
        let source = &receipt["source"];
        ensure!(
            source["tap"] == "osdodo/lumireel",
            "unexpected Homebrew tap"
        );
        let version = Version::parse(source["version"].as_str().context("missing cask version")?)?;
        let bundle = room.join(version.to_string()).join("lumireel.app");
        ensure!(
            bundle.canonicalize()? == self.app,
            "different Homebrew installation"
        );
        Ok(version)
    }

    pub fn upgrade(&self, target: &Version) -> Result<Version> {
        if self.installed()? < *target {
            let output = Command::new(self.prefix.join("bin/brew"))
                .args(["upgrade", "--cask", "osdodo/lumireel/lumireel"])
                .env("HOMEBREW_AUTO_UPDATE_SECS", "0")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .context("starting Homebrew")?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let message = stderr
                    .lines()
                    .find(|l| l.starts_with("Error:"))
                    .or_else(|| stderr.lines().last())
                    .unwrap_or("brew upgrade");
                anyhow::bail!(
                    "{} ({})",
                    message.chars().take(200).collect::<String>(),
                    output.status
                );
            }
        }
        // A successful brew command can also mean the tap is still on the old version.
        let installed = self.installed()?;
        ensure!(
            self.app.join("Contents/MacOS/lumireel").is_file(),
            "missing lumireel executable"
        );
        Ok(installed)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn upgrade_verifies_the_cask_and_handles_noop_failure_and_success() -> Result<()> {
        let prefix = std::env::temp_dir().join(format!("lumireel-brew-{}", rand::random::<u64>()));
        fs::create_dir(&prefix)?;
        let prefix = prefix.canonicalize()?;
        let app = prefix.join("lumireel.app");
        let room = prefix.join("Caskroom/lumireel");
        let receipt = room.join(".metadata/INSTALL_RECEIPT.json");
        let brew = Homebrew {
            prefix: prefix.clone(),
            app: app.clone(),
        };
        fs::create_dir_all(receipt.parent().unwrap())?;
        fs::create_dir_all(app.join("Contents/MacOS"))?;
        fs::write(app.join("Contents/MacOS/lumireel"), "")?;
        fs::write(
            &receipt,
            r#"{"source":{"tap":"osdodo/lumireel","version":"0.1.6"}}"#,
        )?;
        fs::create_dir_all(prefix.join("bin"))?;
        let command = prefix.join("bin/brew");
        fs::write(&command, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(&command, fs::Permissions::from_mode(0o755))?;
        let target = Version::new(0, 1, 7);
        assert!(brew.installed().is_err());
        for v in ["0.1.6", "0.1.7"] {
            fs::create_dir(room.join(v))?;
            symlink(&app, room.join(v).join("lumireel.app"))?;
        }
        assert_eq!(brew.upgrade(&target)?, Version::new(0, 1, 6));
        fs::write(&command, "#!/bin/sh\necho 'Error: test' >&2\nexit 1\n")?;
        assert!(
            brew.upgrade(&target)
                .unwrap_err()
                .to_string()
                .contains("Error: test")
        );
        fs::write(
            &command,
            r#"#!/bin/sh
[ "$*" = 'upgrade --cask osdodo/lumireel/lumireel' ] || exit 1
echo '{"source":{"tap":"osdodo/lumireel","version":"0.1.7"}}' > "${0%/bin/brew}/Caskroom/lumireel/.metadata/INSTALL_RECEIPT.json"
"#,
        )?;
        assert_eq!(brew.upgrade(&target)?, target);
        fs::remove_dir_all(prefix)?;
        Ok(())
    }
}
