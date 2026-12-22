use std::{env, sync::Arc};
use tokio::sync::RwLock;

const DEFAULT_KEYCHAIN_SERVICE: &str = "Vercel AI Gateway";
pub const LOCAL_KEYCHAIN_SENTINEL: &str = "local-keychain-proxy";

pub fn is_sentinel_token(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == LOCAL_KEYCHAIN_SENTINEL {
        return true;
    }
    let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    scheme.eq_ignore_ascii_case("bearer") && rest.trim() == LOCAL_KEYCHAIN_SENTINEL
}

type SecretLoader = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct KeyResolver {
    cached: Arc<RwLock<Option<String>>>,
    loader: Option<SecretLoader>,
}

impl KeyResolver {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn with_static(key: impl Into<String>) -> Self {
        let key = key.into();
        Self {
            cached: Arc::new(RwLock::new(Some(key.clone()))),
            loader: Some(Arc::new(move || Some(key.clone()))),
        }
    }

    #[cfg(test)]
    pub fn with_loader(loader: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self {
            cached: Arc::new(RwLock::new(None)),
            loader: Some(Arc::new(loader)),
        }
    }

    pub async fn invalidate(&self) {
        *self.cached.write().await = None;
    }

    pub async fn resolve(&self) -> Option<String> {
        if let Some(existing) = self.cached.read().await.clone() {
            return Some(existing);
        }
        if let Some(loader) = &self.loader {
            let found = loader();
            if let Some(ref key) = found {
                *self.cached.write().await = Some(key.clone());
            }
            return found;
        }
        if let Ok(v) = env::var("AGY_GATEWAY_UPSTREAM_API_KEY")
            && !v.trim().is_empty()
        {
            let key = v.trim().to_string();
            *self.cached.write().await = Some(key.clone());
            return Some(key);
        }
        let service = env::var("AGY_GATEWAY_KEYCHAIN_SERVICE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_KEYCHAIN_SERVICE.to_string());
        let found = tokio::task::spawn_blocking(move || read_os_secret(&service))
            .await
            .ok()
            .flatten();
        if let Some(ref key) = found {
            *self.cached.write().await = Some(key.clone());
        }
        found
    }

    /// Resolve the upstream `Authorization` header and report whether the credential
    /// came from the local resolver cache (so callers can invalidate it on 401).
    pub async fn bearer_header(&self, incoming: Option<&str>) -> Option<(String, bool)> {
        match incoming {
            Some(header) if !header.trim().is_empty() && !is_sentinel_token(header) => {
                Some((header.to_string(), false))
            }
            _ => self.resolve().await.map(|k| (format!("Bearer {k}"), true)),
        }
    }
}

#[cfg(target_os = "macos")]
fn read_os_secret(service: &str) -> Option<String> {
    let out = std::process::Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-w"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let trimmed = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

#[cfg(not(target_os = "macos"))]
fn read_os_secret(_service: &str) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn recognizes_local_keychain_sentinel_variants() {
        assert!(is_sentinel_token(LOCAL_KEYCHAIN_SENTINEL));
        assert!(is_sentinel_token("Bearer local-keychain-proxy"));
        assert!(is_sentinel_token("bearer   local-keychain-proxy "));
        assert!(!is_sentinel_token(""));
        assert!(!is_sentinel_token("Bearer vck_real_key"));
        assert!(!is_sentinel_token("Basic local-keychain-proxy"));
    }

    #[tokio::test]
    async fn bearer_header_replaces_sentinel_with_resolved_key() {
        let keys = KeyResolver::with_static("real-keychain-secret");
        assert_eq!(
            keys.bearer_header(Some("Bearer local-keychain-proxy"))
                .await,
            Some(("Bearer real-keychain-secret".into(), true))
        );
        assert_eq!(
            keys.bearer_header(Some("local-keychain-proxy")).await,
            Some(("Bearer real-keychain-secret".into(), true))
        );
        assert_eq!(
            keys.bearer_header(None).await,
            Some(("Bearer real-keychain-secret".into(), true))
        );
        assert_eq!(
            keys.bearer_header(Some("Bearer explicit-override")).await,
            Some(("Bearer explicit-override".into(), false))
        );
    }

    #[tokio::test]
    async fn invalidate_forces_fresh_secret_lookup() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let keys = KeyResolver::with_loader(move || {
            let n = calls_clone.fetch_add(1, Ordering::SeqCst);
            Some(format!("secret-v{n}"))
        });

        assert_eq!(keys.resolve().await.as_deref(), Some("secret-v0"));
        assert_eq!(keys.resolve().await.as_deref(), Some("secret-v0"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        keys.invalidate().await;
        assert_eq!(keys.resolve().await.as_deref(), Some("secret-v1"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
