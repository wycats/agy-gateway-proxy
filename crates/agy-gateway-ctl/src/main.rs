mod config;
mod health;
mod platform;

use config::{
    EnvSettings, GATEWAY_ENV_SHIM, GATEWAY_ENV_VARS, InstallPaths, PERSONAL_ENV_SHIM,
    SESSION_ENV_VARS, is_loopback_url, write_atomic,
};
use health::{fetch_health, wait_for_health};
use platform::{HealOutcome, Platform, ServiceKind, current_platform};
use std::{env, fs, path::PathBuf, process::ExitCode, time::Duration};

fn usage() {
    eprintln!(
        "\
Usage: agy-gateway-ctl <command> [options]

Commands:
  install [--proxy-bin <PATH>] [--no-relaunch]
      Atomically install binaries, shell env shims, and OS background services,
      configure session gateway env, and wait for /health.
  ensure-env [--dry-run] [--no-relaunch]
      Set session gateway env vars and gracefully relaunch desktop apps that
      started before the gateway env was configured (skipping AGY_PERSONAL_MODE=1).
  status | doctor
      Check session env vars, background services, live proxy /health (including
      unmatched/dropped seats), and running desktop apps without disturbing them.
  env [--personal]
      Print POSIX shell export/unset statements for gateway or personal mode.
  uninstall
      Unload and remove installed OS services and unset session gateway env vars."
    );
}

fn configure_session_env(platform: &dyn Platform, env_cfg: &EnvSettings) -> Result<(), String> {
    platform.set_session_env("AGY_LLM_GATEWAY_API_KEY", &env_cfg.api_key)?;
    platform.set_session_env("AGY_LLM_GATEWAY_URL", &env_cfg.gateway_url)?;
    platform.set_session_env("AGY_LLM_GATEWAY_WIRE_PROTOCOL", &env_cfg.wire_protocol)?;
    platform.unset_session_env("AGY_LLM_GATEWAY_MODELS")?;
    Ok(())
}

fn cmd_ensure_env(
    platform: &dyn Platform,
    dry_run: bool,
    no_relaunch: bool,
) -> Result<(), String> {
    let env_cfg = EnvSettings::from_env()?;
    if !dry_run {
        configure_session_env(platform, &env_cfg)?;
        println!(
            "Configured {} session gateway env ({}, protocol={})",
            platform.name(),
            env_cfg.gateway_url,
            env_cfg.wire_protocol
        );
    }

    if no_relaunch {
        return Ok(());
    }

    if is_loopback_url(&env_cfg.gateway_url)
        && let Err(err) = wait_for_health(&env_cfg.gateway_url, 30, Duration::from_millis(500))
    {
        eprintln!(
            "Warning: proxy health check timed out at {}/health ({err}); skipping auto-relaunch",
            env_cfg.gateway_url.trim_end_matches('/')
        );
        if !dry_run {
            platform.notify(
                "Antigravity Gateway",
                &format!(
                    "Local gateway proxy did not respond at {}/health within 15s.",
                    env_cfg.gateway_url.trim_end_matches('/')
                ),
                true,
            );
        }
        return Ok(());
    }

    for report in platform.heal_stale_apps(dry_run) {
        match report.outcome {
            HealOutcome::NotRunning | HealOutcome::AlreadyOnGateway => {}
            HealOutcome::SkippedPersonalMode => {
                println!("Skipping {}: explicit AGY_PERSONAL_MODE=1", report.app_name);
            }
            HealOutcome::WouldRelaunch => {
                println!(
                    "[dry-run] Would gracefully quit and reopen {} (missing AGY_LLM_GATEWAY_URL)",
                    report.app_name
                );
            }
            HealOutcome::Relaunched => {
                println!("Relaunched {} into gateway mode", report.app_name);
            }
            HealOutcome::QuitTimedOut => {
                eprintln!(
                    "{} did not exit within 10s; left running and notified user",
                    report.app_name
                );
            }
            HealOutcome::ReopenFailed => {
                eprintln!(
                    "Failed to reopen {} after graceful quit; notified user",
                    report.app_name
                );
            }
        }
    }
    Ok(())
}

fn dir_on_path(dir: &std::path::Path) -> bool {
    env::var_os("PATH").is_some_and(|raw| env::split_paths(&raw).any(|p| p == dir))
}

fn cmd_install(
    platform: &dyn Platform,
    proxy_bin: Option<PathBuf>,
    no_relaunch: bool,
) -> Result<(), String> {
    let paths = InstallPaths::from_env()?;
    let env_cfg = EnvSettings::from_env()?;

    let current_exe =
        env::current_exe().map_err(|e| format!("failed to locate agy-gateway-ctl binary: {e}"))?;
    let proxy_src = proxy_bin.unwrap_or_else(|| {
        current_exe
            .parent()
            .map(|p| p.join("agy-gateway-proxy"))
            .unwrap_or_else(|| PathBuf::from("agy-gateway-proxy"))
    });

    let proxy_bytes = fs::read(&proxy_src).map_err(|e| {
        format!(
            "failed to read proxy binary {}: {e} (pass --proxy-bin <PATH>)",
            proxy_src.display()
        )
    })?;
    let ctl_bytes = fs::read(&current_exe)
        .map_err(|e| format!("failed to read {}: {e}", current_exe.display()))?;

    write_atomic(&paths.proxy_bin(), &proxy_bytes, true)
        .map_err(|e| format!("failed to install {}: {e}", paths.proxy_bin().display()))?;
    write_atomic(&paths.ctl_bin(), &ctl_bytes, true)
        .map_err(|e| format!("failed to install {}: {e}", paths.ctl_bin().display()))?;
    write_atomic(&paths.gateway_env_shim(), GATEWAY_ENV_SHIM.as_bytes(), false).map_err(|e| {
        format!(
            "failed to install {}: {e}",
            paths.gateway_env_shim().display()
        )
    })?;
    write_atomic(
        &paths.personal_env_shim(),
        PERSONAL_ENV_SHIM.as_bytes(),
        false,
    )
    .map_err(|e| {
        format!(
            "failed to install {}: {e}",
            paths.personal_env_shim().display()
        )
    })?;

    // Remove older libexec copy if agy-gateway-ctl was previously installed there.
    let old_ctl = paths.libexec_dir.join("agy-gateway-ctl");
    if old_ctl != paths.ctl_bin() {
        let _ = fs::remove_file(&old_ctl);
    }

    configure_session_env(platform, &env_cfg)?;
    platform.install_services(&paths, &env_cfg)?;

    let health_url = format!("http://{}", env_cfg.bind_addr);
    let status = wait_for_health(&health_url, 25, Duration::from_millis(200))
        .map_err(|e| format!("timed out waiting for {health_url}/health: {e}"))?;
    println!(
        "Installed and healthy: {} (source={}, models={}, unmatched_seats={}, dropped_seats={})",
        health_url,
        status.catalog_source,
        status.model_count,
        status.unmatched_seats.len(),
        status.dropped_seats.len()
    );
    if !dir_on_path(&paths.bin_dir) {
        println!(
            "Note: {} is not on PATH; add it to run `agy-gateway-ctl` directly.",
            paths.bin_dir.display()
        );
    }

    if !no_relaunch {
        cmd_ensure_env(platform, false, false)?;
    }
    Ok(())
}

fn cmd_status(platform: &dyn Platform) -> Result<bool, String> {
    let paths = InstallPaths::from_env()?;
    let env_cfg = EnvSettings::from_env()?;
    let mut healthy = true;

    println!("Platform: {}", platform.name());
    println!("Session environment:");
    for (key, expected) in [
        ("AGY_LLM_GATEWAY_URL", Some(env_cfg.gateway_url.as_str())),
        (
            "AGY_LLM_GATEWAY_WIRE_PROTOCOL",
            Some(env_cfg.wire_protocol.as_str()),
        ),
        ("AGY_LLM_GATEWAY_API_KEY", None),
    ] {
        let actual = platform.get_session_env(key)?;
        match actual.as_deref() {
            Some(val) => {
                let display = if key == "AGY_LLM_GATEWAY_API_KEY"
                    && val != config::LOCAL_KEYCHAIN_SENTINEL
                {
                    "<redacted>"
                } else {
                    val
                };
                println!("  {key}={display}");
                if let Some(exp) = expected
                    && val != exp
                {
                    healthy = false;
                }
            }
            None => {
                println!("  {key}=<unset>");
                healthy = false;
            }
        }
    }

    println!("Services:");
    for svc in platform.service_statuses(&paths) {
        match svc.kind {
            ServiceKind::Daemon => {
                println!(
                    "  {}: installed={} loaded={}",
                    svc.label, svc.installed, svc.loaded
                );
            }
            ServiceKind::LoginTask => {
                println!(
                    "  {}: installed={} (runs at login; loaded={})",
                    svc.label, svc.installed, svc.loaded
                );
            }
        }
        if !svc.is_healthy() {
            healthy = false;
        }
    }

    println!(
        "Proxy health ({}/health):",
        env_cfg.gateway_url.trim_end_matches('/')
    );
    match fetch_health(&env_cfg.gateway_url, Duration::from_secs(2)) {
        Ok(h) => {
            println!(
                "  ok={} source={} models={} upstream={}",
                h.ok, h.catalog_source, h.model_count, h.upstream
            );
            if let Some(ts) = h.fetched_at_unix_secs {
                println!("  fetchedAtUnixSecs={ts}");
            }
            if let Some(err) = h.last_error {
                println!("  lastError={err}");
                healthy = false;
            }
            if !h.unmatched_seats.is_empty() {
                println!("  unmatchedSeats={:?}", h.unmatched_seats);
            }
            if !h.dropped_seats.is_empty() {
                println!("  droppedSeats={:?}", h.dropped_seats);
            }
            if !h.ok {
                healthy = false;
            }
        }
        Err(err) => {
            println!("  UNREACHABLE: {err}");
            healthy = false;
        }
    }

    println!("Desktop apps (dry-run):");
    for report in platform.heal_stale_apps(true) {
        println!("  {}: {:?}", report.app_name, report.outcome);
        if report.outcome == HealOutcome::WouldRelaunch {
            healthy = false;
        }
    }

    Ok(healthy)
}

fn cmd_env(personal: bool) -> Result<(), String> {
    if personal {
        println!("unset {}", GATEWAY_ENV_VARS.join(" "));
        println!("export AGY_PERSONAL_MODE=1");
    } else {
        let cfg = EnvSettings::from_env()?;
        println!("unset AGY_PERSONAL_MODE");
        println!("export AGY_LLM_GATEWAY_URL='{}'", cfg.gateway_url);
        println!(
            "export AGY_LLM_GATEWAY_WIRE_PROTOCOL='{}'",
            cfg.wire_protocol
        );
        println!("export AGY_LLM_GATEWAY_API_KEY='{}'", cfg.api_key);
    }
    Ok(())
}

fn cmd_uninstall(platform: &dyn Platform) -> Result<(), String> {
    let paths = InstallPaths::from_env()?;
    platform.uninstall_services(&paths)?;
    for key in SESSION_ENV_VARS {
        let _ = platform.unset_session_env(key);
    }
    println!(
        "Uninstalled {} gateway services and cleared session env",
        platform.name()
    );
    Ok(())
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(cmd) = args.next() else {
        usage();
        return ExitCode::from(2);
    };
    let platform = current_platform();

    let result: Result<bool, String> = match cmd.as_str() {
        "-h" | "--help" | "help" => {
            usage();
            return ExitCode::SUCCESS;
        }
        "install" => {
            let mut proxy_bin = None;
            let mut no_relaunch = false;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--proxy-bin" => {
                        let Some(path) = args.next() else {
                            eprintln!("--proxy-bin requires a path");
                            return ExitCode::from(2);
                        };
                        proxy_bin = Some(PathBuf::from(path));
                    }
                    "--no-relaunch" => no_relaunch = true,
                    other => {
                        eprintln!("unknown argument for install: {other}");
                        return ExitCode::from(2);
                    }
                }
            }
            cmd_install(platform.as_ref(), proxy_bin, no_relaunch).map(|()| true)
        }
        "ensure-env" => {
            let mut dry_run = false;
            let mut no_relaunch = false;
            for arg in args {
                match arg.as_str() {
                    "--dry-run" => dry_run = true,
                    "--no-relaunch" => no_relaunch = true,
                    other => {
                        eprintln!("unknown argument for ensure-env: {other}");
                        return ExitCode::from(2);
                    }
                }
            }
            cmd_ensure_env(platform.as_ref(), dry_run, no_relaunch).map(|()| true)
        }
        "status" | "doctor" => cmd_status(platform.as_ref()),
        "env" => {
            let mut personal = false;
            for arg in args {
                match arg.as_str() {
                    "--personal" => personal = true,
                    other => {
                        eprintln!("unknown argument for env: {other}");
                        return ExitCode::from(2);
                    }
                }
            }
            cmd_env(personal).map(|()| true)
        }
        "uninstall" => cmd_uninstall(platform.as_ref()).map(|()| true),
        other => {
            eprintln!("unknown command: {other}");
            usage();
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("agy-gateway-ctl: {err}");
            ExitCode::FAILURE
        }
    }
}
