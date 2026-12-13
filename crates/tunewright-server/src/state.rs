use crate::config::Config;
use crate::users::{Role, UserManager};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const SESSION_TTL_SECS: u64 = 86400; // 24 hours

const MAX_CONCURRENT_HASHES: usize = 4;

const MAX_LOGIN_GATES: usize = 1000;

const MAX_SESSIONS_PER_USER: usize = 20;

const MAX_CONCURRENT_THUMBNAILS: usize = 4;

#[derive(Debug, Clone)]
pub struct Session {
    pub user_id: String,
    pub username: String,
    pub role: Role,
    pub created_at: Instant,
}

pub fn is_allowed_cover_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == "coverartarchive.org"
        || host == "archive.org"
        || host.ends_with(".archive.org")
        || host == "mzstatic.com"
        || host.ends_with(".mzstatic.com")
}

pub fn is_allowed_lookup_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == "musicbrainz.org"
        || host.ends_with(".musicbrainz.org")
        || host == "itunes.apple.com"
        || is_allowed_cover_host(host)
}

pub fn is_allowed_lookup_host_safe(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() || (host.starts_with('[') && host.ends_with(']')) {
        return false;
    }
    is_allowed_lookup_host(host)
}

pub fn is_allowed_cover_host_safe(host: &str) -> bool {
    if host.is_empty() {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() || (host.starts_with('[') && host.ends_with(']')) {
        return false;
    }
    is_allowed_cover_host(host)
}

#[derive(Debug, Clone)]
pub struct AppState {
    pub config: Config,
    /// The data directory, canonicalized at startup in `main`;
    /// `scanner::resolve_safe_path` requires an already-canonical root.
    pub data_root: PathBuf,
    pub users: UserManager,
    pub sessions: Arc<Mutex<HashMap<String, Session>>>,
    pub musicbrainz_next_allowed: Arc<Mutex<Instant>>,
    pub failed_logins: Arc<Mutex<HashMap<String, (u32, Instant)>>>,
    pub password_hash_limit: Arc<tokio::sync::Semaphore>,
    pub thumbnail_limit: Arc<tokio::sync::Semaphore>,
    pub login_gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// Shared HTTP client for external lookups; reuses the connection pool
    /// across MusicBrainz/Apple Music requests (it is internally `Arc`-backed).
    pub http_client: reqwest::Client,
    /// Shared dedicated client for cover art requests, with restricted redirects.
    pub coverart_client: reqwest::Client,
    pub mcp_auth: crate::mcp_auth::McpAuthManager,
}

impl AppState {
    pub fn new(config: Config, users: UserManager) -> Self {
        // reqwest's rustls-no-provider feature panics on Client::build unless a
        // crypto provider is installed process-wide first; idempotent, so safe
        // for tests that construct AppState without going through main.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let data_root = config.data_dir.clone();
        let http_client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let host = attempt.url().host_str().unwrap_or("");
                if attempt.previous().len() > 5 {
                    attempt.stop()
                } else if attempt.url().scheme() == "https" && is_allowed_lookup_host_safe(host) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("failed to build HTTP client");

        let coverart_client = reqwest::Client::builder()
            .user_agent(concat!(
                "Mozilla/5.0 (compatible; Tunewright/",
                env!("CARGO_PKG_VERSION"),
                "; +https://github.com/krabhi4/tunewright)"
            ))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let host = attempt.url().host_str().unwrap_or("");
                if attempt.previous().len() > 5 {
                    attempt.stop()
                } else if attempt.url().scheme() == "https" && is_allowed_cover_host_safe(host) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .timeout(std::time::Duration::from_secs(10))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("failed to build HTTP client");

        let state_dir = config
            .state_dir
            .clone()
            .unwrap_or_else(|| config.data_dir.clone());
        let mcp_auth = crate::mcp_auth::McpAuthManager::load(state_dir.join("mcp_auth.json"));

        Self {
            config,
            data_root,
            users,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            musicbrainz_next_allowed: Arc::new(Mutex::new(Instant::now())),
            failed_logins: Arc::new(Mutex::new(HashMap::new())),
            password_hash_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_HASHES)),
            thumbnail_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_THUMBNAILS)),
            login_gates: Arc::new(Mutex::new(HashMap::new())),
            http_client,
            coverart_client,
            mcp_auth,
        }
    }

    pub fn login_gate(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut gates = self.login_gates.lock().unwrap_or_else(|e| e.into_inner());
        if !gates.contains_key(key) && gates.len() >= MAX_LOGIN_GATES {
            gates.retain(|_, g| Arc::strong_count(g) > 1);
        }
        gates.entry(key.to_string()).or_default().clone()
    }

    pub fn add_session(&self, token: String, session: Session) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.retain(|_, s| s.created_at.elapsed().as_secs() < SESSION_TTL_SECS);
        let mut own: Vec<_> = sessions
            .iter()
            .filter(|(_, s)| s.user_id == session.user_id)
            .map(|(t, s)| (s.created_at, t.clone()))
            .collect();
        if own.len() >= MAX_SESSIONS_PER_USER {
            own.sort();
            for (_, t) in &own[..=own.len() - MAX_SESSIONS_PER_USER] {
                sessions.remove(t);
            }
        }
        sessions.insert(token, session);
    }

    pub fn get_session(&self, token: &str) -> Option<Session> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(token)
            .cloned()?;
        if session.created_at.elapsed().as_secs() < SESSION_TTL_SECS
            && self.users.has_user_id(&session.user_id)
        {
            return Some(session);
        }
        self.remove_session(token);
        None
    }

    pub fn remove_session(&self, token: &str) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions.remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::users::UserManager;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    #[tokio::test]
    async fn test_http_client_timeout() {
        // Start a local TCP listener that accepts connection but never responds
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        // Spawn a thread to accept the connection but hang
        thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                // Just sleep and do nothing, keeping connection open
                thread::sleep(Duration::from_secs(12));
            }
        });

        // Initialize state
        let config = Config {
            data_dir: std::env::temp_dir(),
            state_dir: None,
            static_dir: std::env::temp_dir(),
            port: 8080,
            host: "127.0.0.1".to_string(),
            cookie_secure: false,
            trust_proxy: false,
            setup_token: None,
            public_url: None,
        };
        let users =
            UserManager::load(std::env::temp_dir().join(format!("users_{}.json", rand_num())));
        let state = AppState::new(config, users);

        let url = format!("http://127.0.0.1:{}", port);
        let start = Instant::now();
        let result = state.http_client.get(&url).send().await;

        assert!(result.is_err(), "Expected request to fail due to timeout");
        let elapsed = start.elapsed();
        // Since timeout is 10s, it should fail around 10s, and definitely before 12s.
        assert!(
            elapsed >= Duration::from_secs(9),
            "Elapsed time too short: {:?}",
            elapsed
        );
        assert!(
            elapsed < Duration::from_secs(12),
            "Elapsed time too long: {:?}",
            elapsed
        );
    }

    fn rand_num() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        nanos
            .wrapping_mul(1000)
            .wrapping_add(COUNTER.fetch_add(1, Ordering::Relaxed))
            .wrapping_add(std::process::id() as u64)
    }

    #[test]
    fn test_cover_host_allowlist() {
        assert!(is_allowed_cover_host_safe("coverartarchive.org"));
        assert!(is_allowed_cover_host_safe("ia800201.us.archive.org"));
        assert!(is_allowed_cover_host_safe("mzstatic.com"));
        assert!(is_allowed_cover_host_safe("is1-ssl.mzstatic.com"));
        // IP literals must be rejected
        assert!(!is_allowed_cover_host_safe("192.168.1.1"));
        assert!(!is_allowed_cover_host_safe("127.0.0.1"));
        assert!(!is_allowed_cover_host_safe("::1"));
        assert!(!is_allowed_cover_host_safe("[::1]"));
        assert!(!is_allowed_cover_host_safe(""));
        // Arbitrary domains not on allowlist
        assert!(!is_allowed_cover_host_safe("evil.com"));
        assert!(!is_allowed_cover_host_safe("archive.org.evil.com"));
    }
}
