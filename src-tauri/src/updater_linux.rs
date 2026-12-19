use super::validate_endpoint;
use std::io::Write;
use std::{env, fs, io, path::Path};
use tauri::utils::{config::BundleType, platform::bundle_type};
use tauri_plugin_updater::{Error, Update};
use tokio::process::Command;

#[derive(Clone, Copy)]
enum Package {
    AppImage,
    Deb,
    Rpm,
    Arch,
    Flatpak,
}

impl Package {
    fn detect() -> Option<Self> {
        if Path::new("/.flatpak-info").is_file() {
            return Some(Self::Flatpak);
        }
        match bundle_type() {
            Some(BundleType::Deb) => Some(Self::Deb),
            Some(BundleType::Rpm) => Some(Self::Rpm),
            Some(BundleType::AppImage) => Some(Self::AppImage),
            _ if env::var_os("APPIMAGE").is_some() => Some(Self::AppImage),
            _ => {
                let executable = env::current_exe().ok()?;
                let status = std::process::Command::new("/usr/bin/pacman")
                    .arg("-Qoq")
                    .arg(executable)
                    .output()
                    .ok()?;
                (status.status.success() && status.stdout.trim_ascii() == b"nodesend")
                    .then_some(Self::Arch)
            }
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::AppImage => ".AppImage",
            Self::Deb => ".deb",
            Self::Rpm => ".rpm",
            Self::Arch => ".pkg.tar.zst",
            Self::Flatpak => ".flatpak",
        }
    }

    fn manifest_suffix(self) -> &'static str {
        match self {
            Self::Deb => "-deb",
            Self::Rpm => "-rpm",
            Self::Arch => "-arch",
            Self::Flatpak => "-flatpak",
            Self::AppImage => "",
        }
    }
}

pub(super) fn select_package(mut update: Update) -> Result<Update, Error> {
    let package = Package::detect()
        .ok_or_else(|| Error::TargetNotFound("Linux installation format".into()))?;
    let key = format!("linux-{}{}", env::consts::ARCH, package.manifest_suffix());
    let entry = update.raw_json["platforms"]
        .get(&key)
        .ok_or_else(|| Error::TargetNotFound(key.clone()))?;
    let url = entry["url"]
        .as_str()
        .and_then(|url| validate_endpoint(url).ok())
        .filter(|url| url.path().ends_with(package.extension()))
        .ok_or_else(|| Error::TargetNotFound(key.clone()))?;
    let signature = entry["signature"]
        .as_str()
        .filter(|signature| !signature.is_empty())
        .ok_or(Error::TargetNotFound(key))?;
    update.download_url = url;
    update.signature = signature.to_owned();
    Ok(update)
}

pub(super) fn requires_manual_install(update: &Update) -> bool {
    update
        .download_url
        .path()
        .ends_with(Package::Flatpak.extension())
}

pub(super) async fn install(update: &Update, bytes: &[u8]) -> Result<(), Error> {
    let package = Package::detect().ok_or(Error::InvalidUpdaterFormat)?;
    if !update.download_url.path().ends_with(package.extension()) {
        return Err(Error::InvalidUpdaterFormat);
    }
    let (manager, option) = match package {
        Package::AppImage => return replace_appimage(bytes),
        Package::Deb => ("/usr/bin/dpkg", "-i"),
        Package::Rpm => ("/usr/bin/rpm", "-U"),
        Package::Arch => ("/usr/bin/pacman", "-U"),
        Package::Flatpak => {
            return Err(io::Error::other(
                "Install the signed Flatpak bundle from the release page",
            )
            .into());
        }
    };
    let directory = tempfile::tempdir()?;
    let path = directory
        .path()
        .join(format!("nodesend{}", package.extension()));
    fs::write(&path, bytes)?;
    let mut command = Command::new("/usr/bin/pkexec");
    command.args(["--disable-internal-agent", manager, option]);
    if matches!(package, Package::Arch) {
        command.arg("--noconfirm");
    }
    let output = command.arg(path).output().await?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Package installation exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
        .into());
    }
    Ok(())
}

fn replace_appimage(bytes: &[u8]) -> Result<(), Error> {
    let path = fs::canonicalize(env::var_os("APPIMAGE").ok_or(Error::InvalidUpdaterFormat)?)?;
    let parent = path.parent().ok_or(Error::InvalidUpdaterFormat)?;
    let permissions = fs::metadata(&path)?.permissions();
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().set_permissions(permissions)?;
    staged.as_file().sync_all()?;
    staged.persist(&path).map_err(|error| error.error)?;
    Ok(())
}
