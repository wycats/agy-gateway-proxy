#[cfg(any(target_os = "macos", test))]
mod heal;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

use crate::config::{EnvSettings, InstallPaths};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum ServiceKind {
    Daemon,
    LoginTask,
}

#[derive(Debug, Clone)]
pub struct ServiceStatus {
    pub label: String,
    pub kind: ServiceKind,
    pub installed: bool,
    pub loaded: bool,
}

impl ServiceStatus {
    pub fn is_healthy(&self) -> bool {
        match self.kind {
            ServiceKind::Daemon => self.installed && self.loaded,
            ServiceKind::LoginTask => self.installed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum HealOutcome {
    NotRunning,
    AlreadyOnGateway,
    SkippedPersonalMode,
    WouldRelaunch,
    Relaunched,
    QuitTimedOut,
    ReopenFailed,
}

#[derive(Debug, Clone)]
pub struct HealReport {
    pub app_name: String,
    pub outcome: HealOutcome,
}

pub trait Platform {
    fn name(&self) -> &'static str;
    fn set_session_env(&self, key: &str, value: &str) -> Result<(), String>;
    fn unset_session_env(&self, key: &str) -> Result<(), String>;
    fn get_session_env(&self, key: &str) -> Result<Option<String>, String>;
    fn install_services(&self, paths: &InstallPaths, env: &EnvSettings) -> Result<(), String>;
    fn uninstall_services(&self, paths: &InstallPaths) -> Result<(), String>;
    fn service_statuses(&self, paths: &InstallPaths) -> Vec<ServiceStatus>;

    /// Inspect (and when `!dry_run`, heal) desktop apps that launched before
    /// the session gateway environment was configured. Backends whose OS does
    /// not exhibit login-restore env races inherit the empty default.
    fn heal_stale_apps(&self, _dry_run: bool) -> Vec<HealReport> {
        Vec::new()
    }

    fn notify(&self, _title: &str, _message: &str, _urgent: bool) {}
}

pub fn current_platform() -> Box<dyn Platform> {
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsPlatform)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Box::new(unsupported::UnsupportedPlatform)
    }
}
