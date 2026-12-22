use super::{HealOutcome, HealReport};
use std::{thread, time::Duration};

#[derive(Debug, Clone)]
pub(crate) struct DesktopApp {
    pub name: String,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub launch_target: String,
    pub main_exec: String,
    pub helper_exec: Option<String>,
}

/// Process-inspection and GUI relaunch hooks used by the macOS login-race
/// healer. Isolated here so non-macOS `Platform` backends do not have to
/// implement macOS-specific process/AppleScript primitives.
pub(crate) trait DesktopProcessOps {
    fn desktop_apps(&self) -> Vec<DesktopApp>;
    fn find_pids(&self, exec_path: &str) -> Result<Vec<u32>, String>;
    fn pid_has_env(&self, pid: u32, key: &str, exact_value: Option<&str>) -> Result<bool, String>;
    fn request_quit(&self, app: &DesktopApp) -> Result<(), String>;
    fn open_app(&self, app: &DesktopApp) -> Result<(), String>;
    fn notify(&self, title: &str, message: &str, urgent: bool);
}

#[cfg(target_os = "macos")]
pub(crate) fn heal_desktop_apps(ops: &dyn DesktopProcessOps, dry_run: bool) -> Vec<HealReport> {
    heal_desktop_apps_with_timings(
        ops,
        dry_run,
        Duration::from_millis(500),
        20,
        Duration::from_secs(1),
        5,
    )
}

fn heal_desktop_apps_with_timings(
    ops: &dyn DesktopProcessOps,
    dry_run: bool,
    quit_poll_interval: Duration,
    quit_polls: usize,
    reopen_delay: Duration,
    reopen_attempts: usize,
) -> Vec<HealReport> {
    let mut reports = Vec::new();
    for app in ops.desktop_apps() {
        let outcome = heal_single_app(
            ops,
            &app,
            dry_run,
            quit_poll_interval,
            quit_polls,
            reopen_delay,
            reopen_attempts,
        );
        reports.push(HealReport {
            app_name: app.name,
            outcome,
        });
    }
    reports
}

fn heal_single_app(
    ops: &dyn DesktopProcessOps,
    app: &DesktopApp,
    dry_run: bool,
    quit_poll_interval: Duration,
    quit_polls: usize,
    reopen_delay: Duration,
    reopen_attempts: usize,
) -> HealOutcome {
    let pids = match ops.find_pids(&app.main_exec) {
        Ok(pids) if !pids.is_empty() => pids,
        _ => return HealOutcome::NotRunning,
    };

    let mut needs_heal = false;
    for pid in pids {
        if ops
            .pid_has_env(pid, "AGY_PERSONAL_MODE", Some("1"))
            .unwrap_or(false)
        {
            return HealOutcome::SkippedPersonalMode;
        }
        if !ops
            .pid_has_env(pid, "AGY_LLM_GATEWAY_URL", None)
            .unwrap_or(false)
        {
            needs_heal = true;
        }
    }
    if !needs_heal {
        return HealOutcome::AlreadyOnGateway;
    }

    // Electron IDEs resolve the interactive shell env on startup and pass it to
    // their plugin hosts without mutating the main process's own env.
    if let Some(helper) = &app.helper_exec {
        let helper_pids = match ops.find_pids(helper) {
            Ok(pids) if !pids.is_empty() => pids,
            _ => return HealOutcome::AlreadyOnGateway,
        };
        let mut helper_needs_heal = false;
        for hpid in helper_pids {
            if ops
                .pid_has_env(hpid, "AGY_PERSONAL_MODE", Some("1"))
                .unwrap_or(false)
            {
                return HealOutcome::SkippedPersonalMode;
            }
            if !ops
                .pid_has_env(hpid, "AGY_LLM_GATEWAY_URL", None)
                .unwrap_or(false)
            {
                helper_needs_heal = true;
            }
        }
        if !helper_needs_heal {
            return HealOutcome::AlreadyOnGateway;
        }
    }

    if dry_run {
        return HealOutcome::WouldRelaunch;
    }

    let _ = ops.request_quit(app);
    for _ in 0..quit_polls {
        let still_running = ops
            .find_pids(&app.main_exec)
            .map(|p| !p.is_empty())
            .unwrap_or(false);
        if !still_running {
            if !reopen_delay.is_zero() {
                thread::sleep(reopen_delay);
            }
            for _ in 0..reopen_attempts {
                if ops.open_app(app).is_ok() {
                    ops.notify(
                        "Antigravity Gateway",
                        &format!("Relaunched {} so it connects to Vercel AI Gateway.", app.name),
                        false,
                    );
                    return HealOutcome::Relaunched;
                }
                if !reopen_delay.is_zero() {
                    thread::sleep(reopen_delay);
                }
            }
            ops.notify(
                "Antigravity Gateway",
                &format!(
                    "Quit {} to switch it to AI Gateway, but could not reopen it automatically. Please open it manually.",
                    app.name
                ),
                true,
            );
            return HealOutcome::ReopenFailed;
        }
        if !quit_poll_interval.is_zero() {
            thread::sleep(quit_poll_interval);
        }
    }

    ops.notify(
        "Antigravity Gateway",
        &format!(
            "{} started before AI Gateway env was ready and could not auto-quit. Quit and reopen it.",
            app.name
        ),
        true,
    );
    HealOutcome::QuitTimedOut
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, sync::Mutex};

    struct MockProcessOps {
        apps: Vec<DesktopApp>,
        pids: Mutex<HashMap<String, Vec<u32>>>,
        envs: HashMap<u32, HashMap<String, String>>,
        open_failures_left: Mutex<usize>,
        notifications: Mutex<Vec<(String, bool)>>,
    }

    impl DesktopProcessOps for MockProcessOps {
        fn desktop_apps(&self) -> Vec<DesktopApp> {
            self.apps.clone()
        }
        fn find_pids(&self, exec_path: &str) -> Result<Vec<u32>, String> {
            Ok(self
                .pids
                .lock()
                .unwrap()
                .get(exec_path)
                .cloned()
                .unwrap_or_default())
        }
        fn pid_has_env(
            &self,
            pid: u32,
            key: &str,
            exact_value: Option<&str>,
        ) -> Result<bool, String> {
            Ok(self
                .envs
                .get(&pid)
                .and_then(|m| m.get(key))
                .is_some_and(|v| exact_value.is_none_or(|exp| v == exp)))
        }
        fn request_quit(&self, app: &DesktopApp) -> Result<(), String> {
            self.pids.lock().unwrap().remove(&app.main_exec);
            Ok(())
        }
        fn open_app(&self, _: &DesktopApp) -> Result<(), String> {
            let mut left = self.open_failures_left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err("transient -600".into());
            }
            Ok(())
        }
        fn notify(&self, _: &str, message: &str, urgent: bool) {
            self.notifications
                .lock()
                .unwrap()
                .push((message.to_string(), urgent));
        }
    }

    #[test]
    fn healer_respects_personal_mode_helper_env_and_reopen_retries() {
        let mut pids = HashMap::new();
        pids.insert("/app/personal".into(), vec![10]);
        pids.insert("/app/vscode".into(), vec![20]);
        pids.insert("/app/vscode-helper".into(), vec![21]);
        pids.insert("/app/stale".into(), vec![30]);

        let mut envs = HashMap::new();
        envs.insert(
            10,
            HashMap::from([("AGY_PERSONAL_MODE".into(), "1".into())]),
        );
        envs.insert(20, HashMap::new());
        envs.insert(
            21,
            HashMap::from([("AGY_LLM_GATEWAY_URL".into(), "http://127.0.0.1:18432".into())]),
        );
        envs.insert(30, HashMap::new());

        let mock = MockProcessOps {
            apps: vec![
                DesktopApp {
                    name: "Personal".into(),
                    launch_target: "/app/personal".into(),
                    main_exec: "/app/personal".into(),
                    helper_exec: None,
                },
                DesktopApp {
                    name: "VSCode".into(),
                    launch_target: "/app/vscode".into(),
                    main_exec: "/app/vscode".into(),
                    helper_exec: Some("/app/vscode-helper".into()),
                },
                DesktopApp {
                    name: "Stale".into(),
                    launch_target: "/app/stale".into(),
                    main_exec: "/app/stale".into(),
                    helper_exec: None,
                },
            ],
            pids: Mutex::new(pids),
            envs,
            open_failures_left: Mutex::new(2),
            notifications: Mutex::new(Vec::new()),
        };

        let dry = heal_desktop_apps_with_timings(&mock, true, Duration::ZERO, 3, Duration::ZERO, 5);
        assert_eq!(dry[0].outcome, HealOutcome::SkippedPersonalMode);
        assert_eq!(dry[1].outcome, HealOutcome::AlreadyOnGateway);
        assert_eq!(dry[2].outcome, HealOutcome::WouldRelaunch);

        let live =
            heal_desktop_apps_with_timings(&mock, false, Duration::ZERO, 3, Duration::ZERO, 5);
        assert_eq!(live[2].outcome, HealOutcome::Relaunched);
        assert_eq!(mock.notifications.lock().unwrap().len(), 1);
    }
}
