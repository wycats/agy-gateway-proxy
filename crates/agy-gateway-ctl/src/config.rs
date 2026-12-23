use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

pub const DEFAULT_BIND: &str = "127.0.0.1:18432";
pub const DEFAULT_UPSTREAM_URL: &str = "https://ai-gateway.vercel.sh/coding-agent";
pub const DEFAULT_WIRE_PROTOCOL: &str = "genai";
pub const LOCAL_KEYCHAIN_SENTINEL: &str = "local-keychain-proxy";

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const PROXY_SERVICE_LABEL: &str = "dev.agy-gateway.proxy";
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const ENV_SERVICE_LABEL: &str = "dev.agy-gateway.env";

/// Session-level gateway env vars configured and cleared by `agy-gateway-ctl`.
pub const SESSION_ENV_VARS: &[&str] = &[
    "AGY_LLM_GATEWAY_API_KEY",
    "AGY_LLM_GATEWAY_URL",
    "AGY_LLM_GATEWAY_WIRE_PROTOCOL",
    "AGY_LLM_GATEWAY_MODELS",
];

/// Full set of Antigravity gateway env vars cleared by `env --personal`.
pub const GATEWAY_ENV_VARS: &[&str] = &[
    "AGY_LLM_GATEWAY_URL",
    "AGY_LLM_GATEWAY_API_KEY",
    "AGY_LLM_GATEWAY_WIRE_PROTOCOL",
    "AGY_LLM_GATEWAY_MODELS",
    "AGY_LLM_GATEWAY_EXTRA_MODELS",
    "AGY_LLM_GATEWAY_TIER_FLASH_LITE",
    "AGY_LLM_GATEWAY_TIER_FLASH",
    "AGY_LLM_GATEWAY_TIER_PRO",
    "AGY_LLM_GATEWAY_HEADERS",
    "AGY_LLM_GATEWAY_PROXY_URL",
    "AGY_LLM_GATEWAY_CA_CERT",
    "AGY_LLM_GATEWAY_CLIENT_CERT",
    "AGY_LLM_GATEWAY_CLIENT_KEY",
];

pub const GATEWAY_ENV_SHIM: &str = include_str!("../../../scripts/env/agy-gateway-env.sh");
pub const PERSONAL_ENV_SHIM: &str = include_str!("../../../scripts/env/agy-personal-env.sh");

#[derive(Debug, Clone)]
pub struct EnvSettings {
    pub gateway_url: String,
    pub wire_protocol: String,
    pub api_key: String,
    pub bind_addr: String,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub upstream_url: String,
}

impl EnvSettings {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| env::var(k).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let non_empty = |k: &str| {
            lookup(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let bind_addr = non_empty("AGY_PROXY_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string());
        let gateway_url =
            non_empty("AGY_LLM_GATEWAY_URL").unwrap_or_else(|| format!("http://{bind_addr}"));
        let wire_protocol = non_empty("AGY_LLM_GATEWAY_WIRE_PROTOCOL")
            .unwrap_or_else(|| DEFAULT_WIRE_PROTOCOL.to_string());
        let upstream_url = non_empty("AGY_GATEWAY_UPSTREAM_URL")
            .map(|s| s.trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_UPSTREAM_URL.to_string());

        let api_key = match non_empty("AGY_LLM_GATEWAY_API_KEY") {
            Some(key) => key,
            None if is_loopback_url(&gateway_url) => LOCAL_KEYCHAIN_SENTINEL.to_string(),
            None => {
                return Err(format!(
                    "AGY_LLM_GATEWAY_API_KEY must be set for non-loopback gateway URL: {gateway_url}"
                ));
            }
        };

        Ok(Self {
            gateway_url,
            wire_protocol,
            api_key,
            bind_addr,
            upstream_url,
        })
    }
}

#[derive(Debug, Clone)]
pub struct InstallPaths {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub home: PathBuf,
    pub bin_dir: PathBuf,
    pub libexec_dir: PathBuf,
    pub lib_dir: PathBuf,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub log_dir: PathBuf,
}

impl InstallPaths {
    pub fn from_env() -> Result<Self, String> {
        let home = env::var("HOME")
            .or_else(|_| env::var("USERPROFILE"))
            .map(PathBuf::from)
            .map_err(|_| "HOME environment variable is not set".to_string())?;
        Ok(Self::from_home(home))
    }

    pub fn from_home(home: PathBuf) -> Self {
        let local = home.join(".local");
        Self {
            bin_dir: local.join("bin"),
            libexec_dir: local.join("libexec"),
            lib_dir: local.join("lib"),
            log_dir: local.join("share/agy-gateway"),
            home,
        }
    }

    pub fn with_bin_dir(mut self, bin_dir: PathBuf) -> Self {
        self.bin_dir = bin_dir;
        self
    }

    pub fn proxy_bin(&self) -> PathBuf {
        self.bin_dir
            .join(format!("agy-gateway-proxy{}", env::consts::EXE_SUFFIX))
    }

    pub fn ctl_bin(&self) -> PathBuf {
        self.bin_dir
            .join(format!("agy-gateway-ctl{}", env::consts::EXE_SUFFIX))
    }

    pub fn legacy_libexec_proxy_bin(&self) -> PathBuf {
        self.libexec_dir
            .join(format!("agy-gateway-proxy{}", env::consts::EXE_SUFFIX))
    }

    pub fn legacy_libexec_ctl_bin(&self) -> PathBuf {
        self.libexec_dir
            .join(format!("agy-gateway-ctl{}", env::consts::EXE_SUFFIX))
    }

    pub fn gateway_env_shim(&self) -> PathBuf {
        self.lib_dir.join("agy-gateway-env.sh")
    }

    pub fn personal_env_shim(&self) -> PathBuf {
        self.lib_dir.join("agy-personal-env.sh")
    }
}

/// Returns true when `dir` looks like a Cargo build output directory (such as
/// `target/release` or `<custom-target>/aarch64-apple-darwin/release`) rather
/// than a stable installed bin directory.
pub fn is_cargo_build_dir(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !matches!(name, "debug" | "release" | "dist") {
        return false;
    }
    dir.ancestors().skip(1).take(2).any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "target" || n.ends_with("-target"))
            || ancestor.join("CACHEDIR.TAG").exists()
    })
}

pub fn is_loopback_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(after) = authority.strip_prefix('[') {
        after.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Parse an HTTP loopback URL into `(host, port, base_path)` for `/health` probes.
pub fn parse_loopback_http(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path_tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    let (host, port_str) = if let Some(after) = authority.strip_prefix('[') {
        let (ipv6, tail) = after.split_once(']')?;
        (ipv6, tail.strip_prefix(':'))
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let port = match port_str {
        Some(p) => p.parse::<u16>().ok()?,
        None => 80,
    };
    Some((host.to_string(), port, path_tail.to_string()))
}

/// Write bytes atomically via `<dest>.new` + rename. Returns `Ok(true)` if the
/// destination file was created or changed, `Ok(false)` if already identical.
pub fn write_atomic(dest: &Path, bytes: &[u8], executable: bool) -> io::Result<bool> {
    if let Ok(existing) = fs::read(dest)
        && existing == bytes
    {
        return Ok(false);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension(format!(
        "{}new",
        dest.extension()
            .and_then(|e| e.to_str())
            .map(|e| format!("{e}."))
            .unwrap_or_default()
    ));
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    fs::rename(&tmp, dest)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn env_settings_derives_gateway_url_from_custom_bind() {
        let vars = HashMap::from([("AGY_PROXY_BIND", "127.0.0.1:19999")]);
        let cfg = EnvSettings::from_lookup(|k| vars.get(k).map(|v| (*v).to_string())).unwrap();
        assert_eq!(cfg.bind_addr, "127.0.0.1:19999");
        assert_eq!(cfg.gateway_url, "http://127.0.0.1:19999");
        assert_eq!(cfg.api_key, LOCAL_KEYCHAIN_SENTINEL);
    }

    #[test]
    fn recognizes_loopback_urls_and_parses_ports() {
        assert!(is_loopback_url("http://127.0.0.1:18432"));
        assert!(is_loopback_url("http://localhost:18432/foo"));
        assert!(is_loopback_url("https://[::1]:8443"));
        assert!(!is_loopback_url("https://ai-gateway.vercel.sh/coding-agent"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.test:18432"));

        assert_eq!(
            parse_loopback_http("http://127.0.0.1:18432/"),
            Some(("127.0.0.1".into(), 18432, String::new()))
        );
        assert_eq!(
            parse_loopback_http("http://[::1]:18432/prefix/"),
            Some(("::1".into(), 18432, "/prefix".into()))
        );
        assert_eq!(
            parse_loopback_http("http://localhost"),
            Some(("localhost".into(), 80, String::new()))
        );
        assert_eq!(parse_loopback_http("https://127.0.0.1:18432"), None);
    }

    #[test]
    fn write_atomic_detects_unchanged_content() {
        let dir = env::temp_dir().join(format!("agy-ctl-atomic-{}", std::process::id()));
        let file = dir.join("sample.txt");
        let _ = fs::remove_dir_all(&dir);

        assert!(write_atomic(&file, b"hello", false).unwrap());
        assert!(!write_atomic(&file, b"hello", false).unwrap());
        assert!(write_atomic(&file, b"world", true).unwrap());
        assert_eq!(fs::read(&file).unwrap(), b"world");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn distinguishes_cargo_build_dirs_from_installed_bin_dirs() {
        assert!(is_cargo_build_dir(Path::new("/repo/target/release")));
        assert!(is_cargo_build_dir(Path::new(
            "/repo/target/aarch64-apple-darwin/release"
        )));
        assert!(is_cargo_build_dir(Path::new(
            "/Users/alice/Library/Caches/cargo-target/release"
        )));
        assert!(is_cargo_build_dir(Path::new("/repo/target/dist")));
        assert!(!is_cargo_build_dir(Path::new("/Users/alice/.local/bin")));
        assert!(!is_cargo_build_dir(Path::new("/opt/homebrew/bin")));
        assert!(!is_cargo_build_dir(Path::new("/usr/local/bin")));
    }
}
