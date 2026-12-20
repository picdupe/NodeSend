use super::validate_endpoint;
use fs2::FileExt;
use std::io::Write;
use std::{
    env, fs, io,
    os::unix::process::CommandExt,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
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
        if env::var_os("APPIMAGE").is_some() {
            return Some(Self::AppImage);
        }
        // Repackaged executables can retain a marker from a different bundle.
        // Prefer the package manager's ownership information when available.
        if let Ok(executable) = env::current_exe() {
            if let Ok(status) = std::process::Command::new("/usr/bin/pacman")
                .arg("-Qoq")
                .arg(&executable)
                .output()
            {
                if status.status.success() && status.stdout.trim_ascii() == b"nodesend" {
                    return Some(Self::Arch);
                }
            }
            for (program, arguments, package) in [
                ("/usr/bin/dpkg-query", &["-S"][..], Self::Deb),
                ("/usr/bin/rpm", &["-qf"][..], Self::Rpm),
            ] {
                if let Ok(output) = std::process::Command::new(program)
                    .args(arguments)
                    .arg(&executable)
                    .output()
                {
                    if output.status.success() {
                        let owner = String::from_utf8_lossy(&output.stdout);
                        let name = owner.trim().split([':', '\n']).next().unwrap_or("");
                        if name == "nodesend" || name.starts_with("nodesend-") {
                            return Some(package);
                        }
                    }
                }
            }
        }
        match bundle_type() {
            Some(BundleType::Deb) => Some(Self::Deb),
            Some(BundleType::Rpm) => Some(Self::Rpm),
            // An AppImage marker alone cannot identify the writable image.
            // APPIMAGE is provided by the runtime when it is actually mounted.
            _ => None,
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
    // System tools must use the host libraries when running inside an AppImage.
    command.env_remove("LD_LIBRARY_PATH");
    command.args([manager, option]);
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

pub(super) async fn schedule_restart(update: &Update) -> Result<(), String> {
    let executable = if update
        .download_url
        .path()
        .ends_with(Package::AppImage.extension())
    {
        fs::canonicalize(env::var_os("APPIMAGE").ok_or("Missing AppImage path")?)
            .map_err(|error| error.to_string())?
    } else {
        std::path::PathBuf::from("/usr/bin/nodesend")
    };
    let mut command = Command::new(&executable);
    command.as_std_mut().process_group(0);
    let mut helper = command
        .arg("--restart-after-update")
        .arg(&executable)
        .env_remove("APPIMAGE")
        .env_remove("APPDIR")
        .env_remove("ARGV0")
        .env_remove("OWD")
        .env_remove("LD_LIBRARY_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    let stdout = helper
        .stdout
        .take()
        .ok_or("Missing restart helper output")?;
    let ready = tokio::time::timeout(Duration::from_secs(10), async move {
        use tokio::io::AsyncBufReadExt;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            if line == "NODESEND_RESTART_READY" {
                return Ok::<_, io::Error>(true);
            }
        }
        Ok(false)
    })
    .await;
    if !matches!(ready, Ok(Ok(true))) {
        let _ = helper.kill().await;
        return Err("The updated NodeSend restart helper did not start".into());
    }
    if let Err(error) = crate::cli::control("exit_for_update", vec![]).await {
        if !error.contains("Unknown service command: exit_for_update")
            && !error.contains("Unknown CLI command: exit_for_update")
        {
            let _ = helper.kill().await;
            return Err(error);
        }
        // Older running services do not recognize exit_for_update.
        // Their normal exit commands still allow the service to shut down.
        let fallback = async {
            crate::cli::control("exit_cli", vec![]).await?;
            crate::cli::control("exit_gui", vec![]).await?;
            Ok::<(), String>(())
        }
        .await;
        if fallback.is_err() {
            let _ = helper.kill().await;
            return Err(error);
        }
    }
    Ok(())
}

pub(crate) fn restart_after_update() -> i32 {
    crate::process_host::init_gui_log();
    if env::args_os().nth(2).is_none() {
        return 1;
    }
    println!("NODESEND_RESTART_READY");
    if io::stdout().flush().is_err() {
        return 1;
    }
    match wait_for_old_processes() {
        Ok(()) => {
            let Some(executable) = env::args_os().nth(2) else {
                return 1;
            };
            let error = std::process::Command::new(executable)
                .env_remove("APPIMAGE")
                .env_remove("APPDIR")
                .env_remove("ARGV0")
                .env_remove("OWD")
                .env_remove("LD_LIBRARY_PATH")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .exec();
            tracing::error!(%error, "Failed to launch updated NodeSend");
            restore_service();
            1
        }
        Err(error) => {
            tracing::error!(%error, "NodeSend update restart failed");
            restore_service();
            1
        }
    }
}

fn restore_service() {
    if let Ok(runtime) = tokio::runtime::Runtime::new() {
        if let Err(error) = runtime.block_on(crate::cli::control("cancel_update_exit", vec![])) {
            tracing::warn!(%error, "Could not restore the previous NodeSend service");
        }
    }
}

fn wait_for_old_processes() -> io::Result<()> {
    let socket = crate::cli::local_unix::socket_path()?;
    let gui = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(socket.with_file_name("gui.lock"))?;
    let service = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(socket.with_file_name("service.lock"))?;
    let cli = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(socket.with_file_name("cli.lock"))?;
    let started = Instant::now();
    loop {
        match gui.try_lock_exclusive() {
            Ok(()) => {
                match service.try_lock_exclusive() {
                    Ok(()) => {
                        match cli.try_lock_exclusive() {
                            Ok(()) => return Ok(()),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                            Err(error) => return Err(error),
                        }
                        FileExt::unlock(&service)?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
                FileExt::unlock(&gui)?;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if started.elapsed() >= Duration::from_secs(60) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "NodeSend processes did not exit. Reopen NodeSend after closing them.",
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
