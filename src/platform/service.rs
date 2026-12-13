use std::{
    env, fs,
    io::{Error, ErrorKind, Result, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tracing::{info, warn};

use crate::util::exe_path;

/// The bundle identifier for the `paneru` service.
pub const ID: &str = "com.github.karinushka.paneru";

/// `Service` manages the installation, uninstallation, starting, and stopping of the `paneru` application as a launchd service.
/// It encapsulates the `launchctl::Service` and the path to the executable.
#[derive(Debug)]
pub struct Service {
    /// The underlying `launchctl::Service` instance.
    pub raw: launchctl::Service,
    /// The absolute path to the `paneru` executable.
    pub bin_path: PathBuf,
    /// The user's home directory.
    home_dir: PathBuf,
}

impl Service {
    /// Creates a new `Service` instance.
    /// It determines the executable path and constructs the `launchctl::Service` with appropriate settings.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the service (e.g., "com.github.karinushka.paneru").
    ///
    /// # Returns
    ///
    /// `Ok(Self)` if the service is created successfully, otherwise `Err(Error)` if the executable path or home directory cannot be found.
    pub fn try_new(name: &str) -> Result<Self> {
        let home_dir = env::home_dir().ok_or(Error::new(
            ErrorKind::NotFound,
            "Cannot find home directory.",
        ))?;
        Ok(Self {
            bin_path: exe_path().ok_or(Error::new(
                ErrorKind::NotFound,
                "Cannot find current executable path.",
            ))?,
            raw: launchctl::Service::builder()
                .name(name)
                .uid(unsafe { libc::getuid() }.to_string())
                .plist_path(format!(
                    "{home}/Library/LaunchAgents/{name}.plist",
                    home = home_dir.display()
                ))
                .build(),
            home_dir,
        })
    }

    /// Returns the path to the launchd plist file for this service.
    #[must_use]
    pub fn plist_path(&self) -> &Path {
        Path::new(&self.raw.plist_path)
    }

    /// Checks if the service is currently installed (i.e., its plist file exists).
    #[must_use]
    pub fn is_installed(&self) -> bool {
        self.plist_path().is_file()
    }

    /// Installs the service as a launch agent by writing its plist file.
    /// If the service is already installed, a warning is logged, and installation is skipped.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service is installed successfully or already exists, otherwise `Err(Error)` if a file system error occurs.
    pub fn install(&self) -> Result<()> {
        let plist_path = self.plist_path();
        let dir = plist_path.parent().ok_or(Error::last_os_error())?;
        if !dir.exists() {
            fs::create_dir_all(dir)?;
        }

        if self.is_installed() {
            warn!(
                "existing launch agent detected at `{}`, skipping installation",
                plist_path.display()
            );
            self.warn_if_stale_plist();
            return Ok(());
        }

        let mut plist = fs::File::create(plist_path)?;
        plist.write_all(self.launchd_plist().as_bytes())?;
        info!("installed launch agent to `{}`", plist_path.display());
        info!("check logfile /tmp/com.github.karinushka.paneru*.log for potential error messages");
        Ok(())
    }

    /// Uninstalls the service by removing its plist file.
    /// If the service is not installed, a warning is logged, and uninstallation is skipped.
    /// It also attempts to stop the service before removing the file.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service is uninstalled successfully or not found, otherwise `Err(Error)` if a file system error occurs.
    pub fn uninstall(&self) -> Result<()> {
        let plist_path = self.plist_path();
        if !self.is_installed() {
            warn!(
                "no launch agent detected at `{}`, skipping uninstallation",
                plist_path.display(),
            );
            return Ok(());
        }

        if let Err(e) = self.stop() {
            warn!("failed to stop service: {e:?}");
        }

        fs::remove_file(plist_path)?;
        info!(
            "removed existing launch agent at `{}`",
            plist_path.display()
        );
        Ok(())
    }

    /// Reinstalls the service by first uninstalling it and then installing it again.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service is reinstalled successfully, otherwise `Err(Error)` from underlying install/uninstall operations.
    pub fn reinstall(&self) -> Result<()> {
        self.uninstall()?;
        self.install()
    }

    /// Starts the service using `launchctl`.
    /// If the service is not installed, it will be installed first.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service starts successfully, otherwise `Err(Error)` from `launchctl`.
    pub fn start(&self) -> Result<()> {
        if self.is_installed() {
            self.warn_if_stale_plist();
        } else {
            self.install()?;
        }
        info!("starting service...");
        self.create_log_files()?;
        for args in start_commands(&self.raw, self.is_bootstrapped()?) {
            Self::run_launchctl(&args)?;
        }
        info!("service started");
        Ok(())
    }

    fn warn_if_stale_plist(&self) {
        let plist_path = self.plist_path();
        let Ok(contents) = fs::read_to_string(plist_path) else {
            return;
        };
        if !plist_has_mach_service(&contents, &self.raw.name) {
            warn!(
                "launch agent plist at `{}` is missing MachServices for `{}` (pre-0.6 plist?); run `paneru reinstall` to update it",
                plist_path.display(),
                self.raw.name,
            );
        }
    }

    fn create_log_files(&self) -> Result<()> {
        for path in [&self.raw.error_log_path, &self.raw.out_log_path] {
            if !Path::new(path).exists() {
                fs::File::create(path)?;
            }
        }
        Ok(())
    }

    fn is_bootstrapped(&self) -> Result<bool> {
        let output = Self::launchctl(&["print", self.raw.service_target.as_str()])?;
        Ok(output.status.success())
    }

    fn run_launchctl(args: &[&str]) -> Result<()> {
        let output = Self::launchctl(args)?;
        if output.status.success() {
            return Ok(());
        }

        Err(Error::other(format!(
            "launchctl {} failed with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    fn launchctl(args: &[&str]) -> Result<Output> {
        Command::new("/bin/launchctl").args(args).output()
    }

    /// Stops the service using `launchctl`.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service stops successfully, otherwise `Err(Error)` from `launchctl`.
    pub fn stop(&self) -> Result<()> {
        info!("stopping service...");
        self.raw.stop()?;
        info!("service stopped");
        Ok(())
    }

    /// Restarts the service by first stopping it and then starting it again.
    ///
    /// # Returns
    ///
    /// `Ok(())` if the service restarts successfully, otherwise `Err(Error)` from underlying stop/start operations.
    pub fn restart(&self) -> Result<()> {
        self.stop()?;
        self.start()
    }

    /// Spawns a detached `paneru restart` subprocess.
    /// Used by the in-daemon restart command so launchctl stop/start runs outside
    /// the process being stopped.
    pub fn request_restart() -> Result<()> {
        let bin_path = exe_path().ok_or(Error::new(
            ErrorKind::NotFound,
            "Cannot find current executable path.",
        ))?;
        Command::new(bin_path)
            .arg("restart")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }

    /// Generates the content of the launchd plist file for this service.
    /// This string is formatted with the service name, executable path, and log paths.
    #[must_use]
    pub fn launchd_plist(&self) -> String {
        let xdg_config_home = env::var("XDG_CONFIG_HOME")
            .unwrap_or_else(|_| format!("{}/.config", self.home_dir.display()));
        let rust_log = env::var("RUST_LOG").unwrap_or_else(|_| "info".to_string());
        format!(
            include_str!("../../assets/launchd.plist"),
            name = self.raw.name,
            bin_path = self.bin_path.display(),
            out_log_path = self.raw.out_log_path,
            error_log_path = self.raw.error_log_path,
            xdg_config_home = xdg_config_home,
            rust_log = rust_log,
        )
    }
}

/// Reports whether an installed launchd plist declares `MachServices` for `name`.
fn plist_has_mach_service(plist: &str, name: &str) -> bool {
    let Some((_, after_key)) = plist.split_once("<key>MachServices</key>") else {
        return false;
    };
    let Some((_, dict_body)) = after_key.split_once("<dict>") else {
        return false;
    };
    let Some((dict_body, _)) = dict_body.split_once("</dict>") else {
        return false;
    };
    dict_body.contains(&format!("<key>{name}</key>"))
}

fn start_commands(service: &launchctl::Service, bootstrapped: bool) -> Vec<Vec<&str>> {
    if bootstrapped {
        vec![vec!["kickstart", service.service_target.as_str()]]
    } else {
        vec![
            vec!["enable", service.service_target.as_str()],
            vec![
                "bootstrap",
                service.domain_target.as_str(),
                service.plist_path.as_str(),
            ],
        ]
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        os::unix::process::CommandExt,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    const FIXTURE_DIR: &str = "PANERU_TEST_SERVICE_HELPER_DIR";

    #[test]
    fn helper_has_its_own_process_group() {
        if env::var_os(FIXTURE_DIR).is_some() {
            super::Service::request_restart().unwrap();
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &raw mut status, 0) };
            assert!(
                pid > 0,
                "cannot reap helper: {}",
                std::io::Error::last_os_error()
            );
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "helper failed: {status:#x}"
            );
            return;
        }
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let dir = env::temp_dir().join(format!(
            "paneru-service-{}-{}",
            std::process::id(),
            unique.as_nanos()
        ));
        fs::create_dir(&dir).unwrap();
        let _cleanup = scopeguard::guard((), |()| {
            let _ = fs::remove_dir_all(&dir);
        });
        let child = Command::new(env::current_exe().unwrap())
            .arg("--exact")
            .arg("platform::service::tests::helper_has_its_own_process_group")
            .arg("--nocapture")
            .env(FIXTURE_DIR, &dir)
            .process_group(0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let daemon_pid = child.id().to_string();
        let mut child = scopeguard::guard(child, |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "daemon fixture failed: {status}");
                break;
            }
            assert!(Instant::now() < deadline, "daemon fixture timed out");
            thread::sleep(Duration::from_millis(10));
        }
        let report = fs::read_to_string(dir.join("helper")).unwrap();
        let (helper_pid, group) = report.trim().split_once(' ').unwrap();
        assert_eq!(group, helper_pid, "helper must lead its own process group");
        assert_ne!(group, daemon_pid, "helper must leave the daemon group");
    }

    /// Runs inside the helper, which libtest's `restart` filter selects.
    #[test]
    fn restart() {
        if let Some(dir) = env::var_os(FIXTURE_DIR) {
            let report = format!("{} {}\n", std::process::id(), unsafe { libc::getpgrp() });
            fs::write(std::path::Path::new(&dir).join("helper"), report).unwrap();
        }
    }

    use super::{plist_has_mach_service, start_commands};

    fn service() -> launchctl::Service {
        launchctl::Service::builder()
            .name("com.github.karinushka.paneru")
            .uid("501")
            .plist_path("/Users/test/Library/LaunchAgents/com.github.karinushka.paneru.plist")
            .build()
    }

    #[test]
    fn start_kickstarts_a_bootstrapped_service_by_service_target() {
        assert_eq!(
            start_commands(&service(), true),
            vec![vec!["kickstart", "gui/501/com.github.karinushka.paneru"]]
        );
    }

    #[test]
    fn start_enables_and_bootstraps_an_unloaded_service() {
        assert_eq!(
            start_commands(&service(), false),
            vec![
                vec!["enable", "gui/501/com.github.karinushka.paneru"],
                vec![
                    "bootstrap",
                    "gui/501",
                    "/Users/test/Library/LaunchAgents/com.github.karinushka.paneru.plist"
                ]
            ]
        );
    }

    #[test]
    fn plist_mach_service_detection_handles_current_and_pre_0_6_plists() {
        let current = format!(
            include_str!("../../assets/launchd.plist"),
            name = "com.github.karinushka.paneru",
            bin_path = "/opt/homebrew/bin/paneru",
            out_log_path = "/tmp/paneru.out.log",
            error_log_path = "/tmp/paneru.err.log",
            xdg_config_home = "/Users/test/.config",
            rust_log = "info",
        );
        assert!(plist_has_mach_service(
            &current,
            "com.github.karinushka.paneru"
        ));
        assert!(!plist_has_mach_service(&current, "com.example.other"));

        let legacy = r"
            <plist><dict>
                <key>Label</key><string>com.github.karinushka.paneru</string>
                <key>Program</key><string>/opt/homebrew/bin/paneru</string>
            </dict></plist>
        ";
        assert!(!plist_has_mach_service(
            legacy,
            "com.github.karinushka.paneru"
        ));
    }
}
