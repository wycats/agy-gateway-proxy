use super::{
    HealReport, Platform, ServiceKind, ServiceStatus,
    heal::{DesktopApp, DesktopProcessOps, heal_desktop_apps},
};
use crate::config::{
    ENV_SERVICE_LABEL, EnvSettings, InstallPaths, PROXY_SERVICE_LABEL, write_atomic,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

pub struct MacOsPlatform;

fn current_uid() -> Result<String, String> {
    let out = Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .map_err(|e| format!("failed to run /usr/bin/id: {e}"))?;
    if !out.status.success() {
        return Err("failed to determine current UID".into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn launch_agents_dir(paths: &InstallPaths) -> PathBuf {
    paths.home.join("Library/LaunchAgents")
}

fn plist_path(paths: &InstallPaths, label: &str) -> PathBuf {
    launch_agents_dir(paths).join(format!("{label}.plist"))
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub(crate) fn render_proxy_plist(paths: &InstallPaths, env: &EnvSettings) -> String {
    let bin = xml_escape(&paths.proxy_bin().display().to_string());
    let bind = xml_escape(&env.bind_addr);
    let upstream = xml_escape(&env.upstream_url);
    let stdout = xml_escape(&paths.log_dir.join("proxy.stdout.log").display().to_string());
    let stderr = xml_escape(&paths.log_dir.join("proxy.stderr.log").display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{PROXY_SERVICE_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AGY_PROXY_BIND</key>
    <string>{bind}</string>
    <key>AGY_GATEWAY_UPSTREAM_URL</key>
    <string>{upstream}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>2</integer>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{stdout}</string>
  <key>StandardErrorPath</key>
  <string>{stderr}</string>
</dict>
</plist>
"#
    )
}

pub(crate) fn render_env_plist(paths: &InstallPaths, env: &EnvSettings) -> String {
    let bin = xml_escape(&paths.ctl_bin().display().to_string());
    let gateway_url = xml_escape(&env.gateway_url);
    let wire_protocol = xml_escape(&env.wire_protocol);
    let stdout = xml_escape(
        &paths
            .log_dir
            .join("launchd-env.stdout.log")
            .display()
            .to_string(),
    );
    let stderr = xml_escape(
        &paths
            .log_dir
            .join("launchd-env.stderr.log")
            .display()
            .to_string(),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{ENV_SERVICE_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>ensure-env</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>AGY_LLM_GATEWAY_URL</key>
    <string>{gateway_url}</string>
    <key>AGY_LLM_GATEWAY_WIRE_PROTOCOL</key>
    <string>{wire_protocol}</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{stdout}</string>
  <key>StandardErrorPath</key>
  <string>{stderr}</string>
</dict>
</plist>
"#
    )
}

fn launchctl_loaded(uid: &str, label: &str) -> bool {
    Command::new("/bin/launchctl")
        .args(["print", &format!("gui/{uid}/{label}")])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn launchctl_bootout(uid: &str, label: &str) {
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &format!("gui/{uid}/{label}")])
        .output();
    // `launchctl bootout` returns while launchd is still tearing down a live
    // KeepAlive job; wait briefly for the domain entry to clear so an
    // immediate `bootstrap` does not race with EIO (error 5).
    for _ in 0..30 {
        if !launchctl_loaded(uid, label) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn launchctl_bootstrap(uid: &str, plist: &Path) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..5 {
        let out = Command::new("/bin/launchctl")
            .args(["bootstrap", &format!("gui/{uid}")])
            .arg(plist)
            .output()
            .map_err(|e| format!("failed to run launchctl bootstrap: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if attempt < 4 {
            thread::sleep(Duration::from_millis(200));
        }
    }
    Err(format!(
        "launchctl bootstrap {} failed: {last_err}",
        plist.display()
    ))
}

fn launchctl_kickstart(uid: &str, label: &str) -> Result<(), String> {
    let out = Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &format!("gui/{uid}/{label}")])
        .output()
        .map_err(|e| format!("failed to run launchctl kickstart: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "launchctl kickstart {label} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn parse_ps_pids(output: &str, target: &str) -> Vec<u32> {
    output
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let (pid_str, rest) = trimmed.split_once(char::is_whitespace)?;
            let comm = rest.trim_start();
            (comm == target)
                .then(|| pid_str.parse::<u32>().ok())
                .flatten()
        })
        .collect()
}

fn ps_eww_has_env(output: &str, key: &str, exact_value: Option<&str>) -> bool {
    let prefix = format!("{key}=");
    output.split_whitespace().any(|token| {
        token
            .strip_prefix(&prefix)
            .is_some_and(|val| exact_value.is_none_or(|exp| val == exp))
    })
}

fn send_notification(title: &str, message: &str, urgent: bool) {
    let script = if urgent {
        "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv) sound name \"Basso\"\nend run"
    } else {
        "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run"
    };
    let _ = Command::new("/usr/bin/osascript")
        .args(["-e", script, "--", title, message])
        .output();
}

impl DesktopProcessOps for MacOsPlatform {
    fn desktop_apps(&self) -> Vec<DesktopApp> {
        vec![
            DesktopApp {
                name: "Antigravity".into(),
                launch_target: "/Applications/Antigravity.app".into(),
                main_exec: "/Applications/Antigravity.app/Contents/MacOS/Antigravity".into(),
                helper_exec: None,
            },
            DesktopApp {
                name: "Visual Studio Code".into(),
                launch_target: "/Applications/Visual Studio Code.app".into(),
                main_exec: "/Applications/Visual Studio Code.app/Contents/MacOS/Code".into(),
                helper_exec: Some(
                    "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Plugin).app/Contents/MacOS/Code Helper (Plugin)".into(),
                ),
            },
            DesktopApp {
                name: "Antigravity IDE".into(),
                launch_target: "/Applications/Antigravity IDE.app".into(),
                main_exec: "/Applications/Antigravity IDE.app/Contents/MacOS/Electron".into(),
                helper_exec: Some(
                    "/Applications/Antigravity IDE.app/Contents/Frameworks/Antigravity IDE Helper (Plugin).app/Contents/MacOS/Antigravity IDE Helper (Plugin)".into(),
                ),
            },
        ]
    }

    fn find_pids(&self, exec_path: &str) -> Result<Vec<u32>, String> {
        let out = Command::new("/bin/ps")
            .args(["-axo", "pid=,comm="])
            .output()
            .map_err(|e| format!("failed to run /bin/ps: {e}"))?;
        if !out.status.success() {
            return Ok(Vec::new());
        }
        Ok(parse_ps_pids(
            &String::from_utf8_lossy(&out.stdout),
            exec_path,
        ))
    }

    fn pid_has_env(&self, pid: u32, key: &str, exact_value: Option<&str>) -> Result<bool, String> {
        let out = Command::new("/bin/ps")
            .args(["eww", "-p", &pid.to_string()])
            .output()
            .map_err(|e| format!("failed to run /bin/ps eww: {e}"))?;
        if !out.status.success() {
            return Ok(false);
        }
        Ok(ps_eww_has_env(
            &String::from_utf8_lossy(&out.stdout),
            key,
            exact_value,
        ))
    }

    fn request_quit(&self, app: &DesktopApp) -> Result<(), String> {
        let _ = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv\ntell application (item 1 of argv) to quit\nend run",
                "--",
                &app.name,
            ])
            .output();
        Ok(())
    }

    fn open_app(&self, app: &DesktopApp) -> Result<(), String> {
        let out = Command::new("/usr/bin/open")
            .args(["-a", &app.launch_target])
            .output()
            .map_err(|e| format!("failed to run /usr/bin/open: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(())
    }

    fn notify(&self, title: &str, message: &str, urgent: bool) {
        send_notification(title, message, urgent);
    }
}

impl Platform for MacOsPlatform {
    fn name(&self) -> &'static str {
        "macos"
    }

    fn set_session_env(&self, key: &str, value: &str) -> Result<(), String> {
        let out = Command::new("/bin/launchctl")
            .args(["setenv", key, value])
            .output()
            .map_err(|e| format!("launchctl setenv {key} failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "launchctl setenv {key} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    }

    fn unset_session_env(&self, key: &str) -> Result<(), String> {
        let _ = Command::new("/bin/launchctl")
            .args(["unsetenv", key])
            .output();
        Ok(())
    }

    fn get_session_env(&self, key: &str) -> Result<Option<String>, String> {
        let out = Command::new("/bin/launchctl")
            .args(["getenv", key])
            .output()
            .map_err(|e| format!("launchctl getenv {key} failed: {e}"))?;
        if !out.status.success() {
            return Ok(None);
        }
        let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!value.is_empty()).then_some(value))
    }

    fn install_services(&self, paths: &InstallPaths, env: &EnvSettings) -> Result<(), String> {
        fs::create_dir_all(&paths.log_dir)
            .map_err(|e| format!("failed to create {}: {e}", paths.log_dir.display()))?;
        let uid = current_uid()?;

        let proxy_plist = plist_path(paths, PROXY_SERVICE_LABEL);
        let proxy_changed = write_atomic(
            &proxy_plist,
            render_proxy_plist(paths, env).as_bytes(),
            false,
        )
        .map_err(|e| format!("failed to write {}: {e}", proxy_plist.display()))?;

        let env_plist = plist_path(paths, ENV_SERVICE_LABEL);
        let env_changed =
            write_atomic(&env_plist, render_env_plist(paths, env).as_bytes(), false)
                .map_err(|e| format!("failed to write {}: {e}", env_plist.display()))?;

        if proxy_changed {
            launchctl_bootout(&uid, PROXY_SERVICE_LABEL);
            launchctl_bootstrap(&uid, &proxy_plist)?;
        } else if launchctl_loaded(&uid, PROXY_SERVICE_LABEL) {
            launchctl_kickstart(&uid, PROXY_SERVICE_LABEL)?;
        } else {
            launchctl_bootstrap(&uid, &proxy_plist)?;
        }

        // `dev.agy-gateway.env` is a one-shot `RunAtLoad` LaunchAgent that
        // launchd loads automatically on every Aqua login. Bootstrapping it
        // immediately would fire `ensure-env` in the background (violating
        // `--no-relaunch` or racing with `install`'s foreground `ensure-env`),
        // so only evict stale definitions here and let login/foreground handle it.
        if env_changed && launchctl_loaded(&uid, ENV_SERVICE_LABEL) {
            launchctl_bootout(&uid, ENV_SERVICE_LABEL);
        }

        Ok(())
    }

    fn uninstall_services(&self, paths: &InstallPaths) -> Result<(), String> {
        let uid = current_uid()?;
        for label in [PROXY_SERVICE_LABEL, ENV_SERVICE_LABEL] {
            launchctl_bootout(&uid, label);
            let _ = fs::remove_file(plist_path(paths, label));
        }
        Ok(())
    }

    fn service_statuses(&self, paths: &InstallPaths) -> Vec<ServiceStatus> {
        let uid = current_uid().unwrap_or_default();
        [
            (PROXY_SERVICE_LABEL, ServiceKind::Daemon),
            (ENV_SERVICE_LABEL, ServiceKind::LoginTask),
        ]
        .into_iter()
        .map(|(label, kind)| ServiceStatus {
            label: label.to_string(),
            kind,
            installed: plist_path(paths, label).exists(),
            loaded: !uid.is_empty() && launchctl_loaded(&uid, label),
        })
        .collect()
    }

    fn heal_stale_apps(&self, dry_run: bool) -> Vec<HealReport> {
        heal_desktop_apps(self, dry_run)
    }

    fn notify(&self, title: &str, message: &str, urgent: bool) {
        send_notification(title, message, urgent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_home_templated_plists_with_custom_env() {
        let paths = InstallPaths::from_home(PathBuf::from("/Users/alice"));
        let env = EnvSettings {
            gateway_url: "http://127.0.0.1:19999".into(),
            wire_protocol: "genai".into(),
            api_key: "local-keychain-proxy".into(),
            bind_addr: "127.0.0.1:19999".into(),
            upstream_url: "https://ai-gateway.vercel.sh/coding-agent".into(),
        };

        let proxy = render_proxy_plist(&paths, &env);
        assert!(proxy.contains("<string>dev.agy-gateway.proxy</string>"));
        assert!(proxy.contains("/Users/alice/.local/bin/agy-gateway-proxy"));
        assert!(proxy.contains("<string>127.0.0.1:19999</string>"));

        let env_plist = render_env_plist(&paths, &env);
        assert!(env_plist.contains("<string>dev.agy-gateway.env</string>"));
        assert!(env_plist.contains("/Users/alice/.local/bin/agy-gateway-ctl"));
        assert!(env_plist.contains("<string>ensure-env</string>"));
        assert!(env_plist.contains("<string>http://127.0.0.1:19999</string>"));
        assert!(env_plist.contains("<string>genai</string>"));
    }

    #[test]
    fn parses_ps_pids_and_env_tokens() {
        let ps = "  123 /Applications/Visual Studio Code.app/Contents/MacOS/Code\n  456 /bin/zsh\n";
        assert_eq!(
            parse_ps_pids(
                ps,
                "/Applications/Visual Studio Code.app/Contents/MacOS/Code"
            ),
            vec![123]
        );
        let eww = "  PID TT STAT TIME COMMAND\n  123 ?? S 0:01 /App AGY_LLM_GATEWAY_URL=http://127.0.0.1:18432 AGY_PERSONAL_MODE=1\n";
        assert!(ps_eww_has_env(eww, "AGY_LLM_GATEWAY_URL", None));
        assert!(ps_eww_has_env(eww, "AGY_PERSONAL_MODE", Some("1")));
        assert!(!ps_eww_has_env(eww, "AGY_PERSONAL_MODE", Some("0")));
    }
}
