use super::{Platform, ServiceStatus};
use crate::config::{EnvSettings, InstallPaths};

pub struct UnsupportedPlatform;

impl Platform for UnsupportedPlatform {
    fn name(&self) -> &'static str {
        std::env::consts::OS
    }

    fn set_session_env(&self, _: &str, _: &str) -> Result<(), String> {
        Err(format!(
            "session env management is not yet implemented for {}",
            std::env::consts::OS
        ))
    }

    fn unset_session_env(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    fn get_session_env(&self, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn install_services(&self, _: &InstallPaths, _: &EnvSettings) -> Result<(), String> {
        Err(format!(
            "service installation is not yet implemented for {}; run agy-gateway-proxy directly",
            std::env::consts::OS
        ))
    }

    fn uninstall_services(&self, _: &InstallPaths) -> Result<(), String> {
        Err(format!(
            "service uninstallation is not yet implemented for {}",
            std::env::consts::OS
        ))
    }

    fn service_statuses(&self, _: &InstallPaths) -> Vec<ServiceStatus> {
        Vec::new()
    }
}
