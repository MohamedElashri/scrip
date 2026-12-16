use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Deserialize;

const RELEASE_API: &str = "https://api.github.com/repos/MohamedElashri/scrip/releases/latest";
pub const RELEASES: &str = "https://github.com/MohamedElashri/scrip/releases/latest";
const INSTALLER: &str = "share/scrip/install.sh";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Version(u64, u64, u64);

impl Version {
    pub fn running() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("Scrip version is MAJOR.MINOR.PATCH")
    }

    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.split('.');
        let mut number = || {
            let part = parts.next()?;
            if part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
            {
                part.parse().ok()
            } else {
                None
            }
        };
        let version = Self(number()?, number()?, number()?);
        parts.next().is_none().then_some(version)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

fn available_release(json: &[u8], current: Version) -> Result<Option<Version>, String> {
    let release: Release = serde_json::from_slice(json)
        .map_err(|_| "GitHub returned unreadable release information.")?;
    if release.draft || release.prerelease {
        return Err("GitHub did not return a stable Scrip release.".into());
    }
    let version = release
        .tag_name
        .strip_prefix('v')
        .and_then(Version::parse)
        .ok_or("The latest Scrip release has an unsupported version number.")?;
    if version <= current {
        return Ok(None);
    }
    for name in ["scrip-linux-x86_64.tar.gz", "SHA256SUMS"] {
        if !release
            .assets
            .iter()
            .any(|asset| asset.name == name && asset.state == "uploaded")
        {
            return Err(format!(
                "Scrip {version} is missing a release file. Try again later."
            ));
        }
    }
    Ok(Some(version))
}

pub fn check() -> Result<Option<Version>, String> {
    let output = Command::new("curl")
        .args([
            "--disable",
            "--fail",
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "5",
            "--max-time",
            "15",
            "--max-filesize",
            "1048576",
            "--header",
            "Accept: application/vnd.github+json",
            "--user-agent",
            concat!("Scrip/", env!("CARGO_PKG_VERSION")),
            RELEASE_API,
        ])
        .output()
        .map_err(|error| format!("Could not run curl to check for updates. {error}"))?;
    if !output.status.success() {
        return Err(command_error(
            "Could not check for updates.",
            &output.stderr,
        ));
    }
    available_release(&output.stdout, Version::running())
}

#[derive(Clone)]
pub struct Installation {
    data: PathBuf,
    releases: PathBuf,
    installer: PathBuf,
    pub launcher: PathBuf,
}

impl Installation {
    pub fn discover(data: &Path) -> Option<Self> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64"))
            || rustix::process::geteuid().is_root()
        {
            return None;
        }
        let executable = std::env::current_exe().ok()?;
        let path = std::env::var_os("PATH");
        let candidates = std::env::var_os("HLATEX_BIN_DIR")
            .into_iter()
            .map(PathBuf::from)
            .chain(path.iter().flat_map(std::env::split_paths))
            .chain(std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin")))
            .filter(|path| path.is_absolute())
            .map(|path| path.join("scrip"));
        Self::locate(data, &executable, candidates)
    }

    fn locate(
        data: &Path,
        executable: &Path,
        candidates: impl IntoIterator<Item = PathBuf>,
    ) -> Option<Self> {
        let releases = data.join("hlatex/releases").canonicalize().ok()?;
        let executable = executable.canonicalize().ok()?;
        let release = executable.parent()?.parent()?;
        let installer = release.join(INSTALLER);
        if executable != release.join("bin/scrip")
            || release.parent()? != releases
            || release_version(release)? != Version::running()
            || !installer.is_file()
        {
            return None;
        }
        let mut installations = candidates.into_iter().map(|launcher| Self {
            data: data.to_owned(),
            releases: releases.clone(),
            installer: installer.clone(),
            launcher,
        });
        installations.find(|installed| {
            installed
                .installed_version()
                .is_some_and(|version| version >= Version::running())
        })
    }

    pub fn installed_version(&self) -> Option<Version> {
        // The installer updates an absolute symlink to a versioned launcher.
        let target = fs::read_link(&self.launcher).ok()?;
        let release = target.parent()?.canonicalize().ok()?;
        if target.file_name()? != "launch"
            || !target.is_absolute()
            || release.parent()? != self.releases
            || !executable(&release.join("launch"))
            || !executable(&release.join("bin/scrip"))
        {
            return None;
        }
        release_version(&release)
    }

    pub fn install(&self, version: Version) -> Result<Version, String> {
        let installed = self
            .installed_version()
            .ok_or("The Scrip launcher has moved.")?;
        if installed > version {
            return Ok(installed);
        }
        let output = Command::new("sh")
            .arg(&self.installer)
            .arg("--with-scrip")
            .arg(format!("--version=v{version}"))
            .env("XDG_DATA_HOME", &self.data)
            .env(
                "HLATEX_BIN_DIR",
                self.launcher.parent().expect("absolute launcher"),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(|error| format!("Could not start the Scrip installer. {error}"))?;
        if !output.status.success() {
            return Err(command_error(
                "Could not install the update.",
                &output.stderr,
            ));
        }
        self.installed_version()
            .filter(|installed| *installed >= version)
            .ok_or_else(|| format!("The installer finished but Scrip {version} is unavailable."))
    }
}

fn release_version(release: &Path) -> Option<Version> {
    Version::parse(release.file_name()?.to_str()?.strip_prefix("scrip-")?)
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

fn command_error(message: &str, stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    match stderr
        .lines()
        .last()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        Some(detail) => format!("{message} {}", detail.chars().take(240).collect::<String>()),
        None => message.to_owned(),
    }
}

pub fn restart(launcher: &Path, args: &[std::ffi::OsString], project: Option<&Path>) -> io::Error {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(launcher);
    // Let the new launcher supply its own runtime while keeping explicit environment overrides.
    if let Ok(exe) = std::env::current_exe()
        && let Some(release) = exe.parent().and_then(Path::parent)
        && let Ok(tag) = fs::read_to_string(release.join("RUNTIME_TAG"))
    {
        let runtime = release.join("../../runtimes").join(tag.trim());
        for (key, suffix) in [
            ("HLATEX_RUNTIME_ARCHIVE", "academic"),
            ("HLATEX_RUNTIME_ROOT", "academic/rootfs"),
            ("HLATEX_RUNSC", "gvisor/runsc"),
        ] {
            if std::env::var_os(key).is_some_and(|value| Path::new(&value) == runtime.join(suffix))
            {
                command.env_remove(key);
            }
        }
    }
    command.args(args);
    if let Some(project) = project {
        command.arg("--").arg(project);
    }
    command.exec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn release_selection_checks_versions_and_assets() {
        let release = |tag, prerelease, checksum| {
            serde_json::json!({
                "tag_name": tag,
                "draft": false,
                "prerelease": prerelease,
                "assets": [
                    {"name":"scrip-linux-x86_64.tar.gz", "state":"uploaded"},
                    {"name":"SHA256SUMS", "state":checksum}
                ],
            })
            .to_string()
        };
        let current = Version(0, 1, 9);
        let check = |tag, prerelease, checksum| {
            available_release(release(tag, prerelease, checksum).as_bytes(), current)
        };
        assert_eq!(
            check("v0.1.10", false, "uploaded"),
            Ok(Some(Version(0, 1, 10)))
        );
        assert_eq!(check("v0.1.9", false, "uploaded"), Ok(None));
        assert_eq!(check("v0.1.8", false, "uploaded"), Ok(None));
        assert!(check("v0.1.10", false, "open").is_err());
        assert!(check("v0.1.10", true, "uploaded").is_err());
        assert!(check("v0.01.10", false, "uploaded").is_err());
        assert!(check("v0.1.10/../../bad", false, "uploaded").is_err());
        assert!(available_release(b"{}", current).is_err());
    }

    #[test]
    fn updater_uses_the_installed_launcher_and_checks_the_result() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        let store = data.join("hlatex/releases");
        let current = Version::running();
        let newer = Version(current.0 + 1, 0, 0);
        let release = store.join(format!("scrip-{current}"));
        let next = store.join(format!("scrip-{newer}"));
        let bin = temp.path().join("custom bin");
        fs::create_dir(&bin).unwrap();
        let launcher = bin.join("scrip");
        for dir in [&release, &next] {
            fs::create_dir_all(dir.join("bin")).unwrap();
            for path in [dir.join("bin/scrip"), dir.join("launch")] {
                fs::write(&path, "#!/bin/sh\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        symlink(release.join("launch"), &launcher).unwrap();
        let binary = release.join("bin/scrip");
        assert!(Installation::locate(&data, &binary, [launcher.clone()]).is_none());
        fs::create_dir_all(release.join("share/scrip")).unwrap();
        let installer = release.join(INSTALLER);
        fs::write(
            &installer,
            format!("set -eu\n[ \"$1\" = --with-scrip ]\n[ \"$2\" = --version=v{newer} ]\n\
             ln -sfn \"$XDG_DATA_HOME/hlatex/releases/scrip-{newer}/launch\" \"$HLATEX_BIN_DIR/scrip\"\n"),
        )
        .unwrap();
        let installation = Installation::locate(&data, &binary, [launcher.clone()]).unwrap();
        assert_eq!(installation.installed_version(), Some(current));
        assert_eq!(installation.install(newer), Ok(newer));
        assert_eq!(installation.install(current), Ok(newer));
        fs::write(
            &installer,
            "echo 'Checksum verification failed.' >&2\nexit 1\n",
        )
        .unwrap();
        let later = Version(newer.0, 0, 1);
        let error = installation.install(later).unwrap_err();
        assert!(error.ends_with("Checksum verification failed."));
        assert_eq!(installation.installed_version(), Some(newer));
        fs::remove_file(launcher).unwrap();
        assert!(installation.install(later).is_err());
    }
}
