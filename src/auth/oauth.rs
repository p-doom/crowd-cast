//! Google OAuth PKCE flow for desktop apps.
//!
//! Flow: open browser → Google consent → redirect to localhost → exchange code
//! for tokens → store in auth.json. Tokens are refreshed transparently before
//! expiry.
//!
//! [`sign_in`] never holds the `AuthManager` lock while it waits for the browser: uploads and
//! the tray need that lock, and a sign-in the user walked away from must not stall them.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// How long a sign-in waits for the browser before it gives up. Long enough to reset a password
/// or find the phone for a second factor. Restarts and updates wait that long too, so not longer.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Bound on each request to Google, so a dead connection cannot hold the auth lock forever.
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Set when the signed-in state changed; the tray takes it to refresh its account line.
static AUTH_CHANGED: AtomicBool = AtomicBool::new(false);
/// Sign-ins currently waiting for the browser or for Google.
static ACTIVE_SIGN_INS: AtomicUsize = AtomicUsize::new(0);
/// Number of the newest sign-in. An older one that is still waiting stops.
static NEWEST_SIGN_IN: AtomicU64 = AtomicU64::new(0);

/// Take the "signed-in state changed" flag.
pub fn take_auth_changed() -> bool {
    AUTH_CHANGED.swap(false, Ordering::SeqCst)
}

/// Raise the "signed-in state changed" flag.
pub fn mark_auth_changed() {
    AUTH_CHANGED.store(true, Ordering::SeqCst);
}

/// Whether a sign-in is running. The process must not restart itself meanwhile: the listener
/// for Google's redirect dies with it and the user stays signed out (PDOOM-2050).
pub fn sign_in_in_progress() -> bool {
    ACTIVE_SIGN_INS.load(Ordering::SeqCst) > 0
}

/// Set from the moment the user signs out until [`AuthManager::logout`] has run. A token refresh
/// that ends in between must not store the login again.
static SIGNING_OUT: AtomicBool = AtomicBool::new(false);

/// The user started another sign-in while this one was still waiting.
#[derive(Debug)]
pub struct SignInSuperseded;

impl std::fmt::Display for SignInSuperseded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a newer sign-in replaced this one")
    }
}

impl std::error::Error for SignInSuperseded {}

/// The user never finished in the browser.
#[derive(Debug)]
pub struct SignInTimedOut;

impl std::fmt::Display for SignInTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the sign-in was not finished in the browser")
    }
}

impl std::error::Error for SignInTimedOut {}

/// Marks a sign-in as running for as long as it lives.
struct SignInAttempt(u64);

impl SignInAttempt {
    fn begin() -> Self {
        ACTIVE_SIGN_INS.fetch_add(1, Ordering::SeqCst);
        Self(NEWEST_SIGN_IN.fetch_add(1, Ordering::SeqCst) + 1)
    }

    fn is_newest(&self) -> bool {
        NEWEST_SIGN_IN.load(Ordering::SeqCst) == self.0
    }
}

impl Drop for SignInAttempt {
    fn drop(&mut self) {
        ACTIVE_SIGN_INS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Stored auth state, persisted to auth.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthState {
    pub google_sub: String,
    pub email: String,
    pub name: String,
    pub id_token: String,
    pub refresh_token: String,
    /// ISO 8601 timestamp when the ID token expires.
    pub token_expiry: String,
}

/// Manages authentication state: token refresh and persistence.
pub struct AuthManager {
    /// Cached auth state (None if not logged in).
    state: Option<AuthState>,
    /// Whether the login is on disk too, so that it survives a restart.
    stored: bool,
    /// Google refused the saved login (revoked or expired for good); only a new sign-in helps.
    login_rejected: bool,
    /// Google OAuth client ID (compile-time).
    client_id: String,
    /// Google OAuth client secret (compile-time, not confidential for desktop apps).
    client_secret: String,
    /// Where the login is stored (None if there is no data directory).
    path: Option<PathBuf>,
    token_url: String,
    /// [`SIGNING_OUT`], except in tests.
    signing_out: &'static AtomicBool,
}

impl AuthManager {
    /// Create a new AuthManager, loading persisted state if available.
    pub fn new(client_id: &str, client_secret: &str) -> Self {
        Self::with_path(
            client_id,
            client_secret,
            Self::auth_path(),
            GOOGLE_TOKEN_URL,
        )
    }

    fn with_path(
        client_id: &str,
        client_secret: &str,
        path: Option<PathBuf>,
        token_url: &str,
    ) -> Self {
        let state = match path.as_deref().map(load_auth_state) {
            Some(Ok(state)) => state,
            Some(Err(e)) => {
                // Used to be dropped without a trace, leaving no clue why someone was signed out.
                warn!("The saved login could not be used, sign-in needed: {:#}", e);
                None
            }
            None => None,
        };

        if let Some(ref s) = state {
            info!("Loaded auth state for {}", s.email);
        }

        Self {
            stored: state.is_some(),
            state,
            login_rejected: false,
            client_id: client_id.to_string(),
            client_secret: client_secret.to_string(),
            path,
            token_url: token_url.to_string(),
            signing_out: &SIGNING_OUT,
        }
    }

    /// Path to auth.json in the data directory.
    fn auth_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "crowd-cast", "agent")
            .map(|p| p.data_dir().join("auth.json"))
    }

    /// Drop a login that a sign-out could not delete, for example because a virus scanner held the
    /// file. Otherwise the next start would be signed in, and record, against the user's wish.
    /// A login newer than the sign-out is a new sign-in and stays.
    pub fn drop_login_from_before(&mut self, signed_out_at: std::time::SystemTime) {
        let saved_at = self
            .path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok()?.modified().ok());
        if saved_at.is_some_and(|saved_at| saved_at < signed_out_at) {
            warn!("Found a login from before the last sign-out; deleting it");
            self.logout();
        }
    }

    /// Whether the user is signed in with a login Google still accepts, as far as we know.
    pub fn is_authenticated(&self) -> bool {
        self.state.is_some() && !self.login_rejected
    }

    /// Whether the login survives a restart. False if it could not be written to disk.
    pub fn is_stored(&self) -> bool {
        self.stored
    }

    /// Get the user's email for display. None when signed out or when the login was rejected.
    pub fn email(&self) -> Option<&str> {
        self.state
            .as_ref()
            .filter(|_| !self.login_rejected)
            .map(|s| s.email.as_str())
    }

    /// Get a valid ID token, refreshing if necessary.
    /// None if signed out, which includes a login Google no longer accepts. An error if the
    /// refresh failed for a reason that may pass, such as no internet.
    pub async fn get_valid_token(&mut self) -> Result<Option<String>> {
        if self.login_rejected {
            return Ok(None);
        }
        let Some(state) = self.state.as_ref() else {
            return Ok(None);
        };

        // Use the token unless it expires within 5 minutes. An unreadable expiry counts as
        // expired: a refresh repairs it.
        let buffer = chrono::Duration::minutes(5);
        if chrono::DateTime::parse_from_rfc3339(&state.token_expiry)
            .is_ok_and(|expiry| expiry > chrono::Utc::now() + buffer)
        {
            return Ok(Some(state.id_token.clone()));
        }

        // Token expired or expiring soon — refresh
        info!("ID token expiring soon, refreshing...");
        match self.refresh_token().await {
            Ok(()) => Ok(self.state.as_ref().map(|s| s.id_token.clone())),
            Err(e) if self.login_rejected => {
                warn!("Google no longer accepts the saved login: {:#}", e);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// The server did not accept this token although it has not expired by our clock, which may be
    /// wrong. Get a new one next time.
    pub fn distrust_token(&mut self, token: &str) {
        if let Some(state) = self.state.as_mut().filter(|s| s.id_token == token) {
            state.token_expiry = chrono::DateTime::UNIX_EPOCH.to_rfc3339();
        }
    }

    /// Take over a finished sign-in.
    fn complete_sign_in(&mut self, tokens: TokenResponse) -> Result<AuthState> {
        let claims = decode_id_token_claims(&tokens.id_token)?;
        // Google may leave the refresh token out for an account it already gave us one for.
        // Never fall back to the token of a different account.
        let refresh_token = tokens
            .refresh_token
            .or_else(|| {
                self.state
                    .as_ref()
                    .filter(|s| s.google_sub == claims.sub)
                    .map(|s| s.refresh_token.clone())
            })
            .filter(|t| !t.is_empty())
            .context("Google did not return a refresh token")?;

        let auth_state = AuthState {
            google_sub: claims.sub,
            email: claims.email,
            name: claims.name,
            id_token: tokens.id_token,
            refresh_token,
            token_expiry: expiry_after(tokens.expires_in),
        };
        info!("Logged in as {}", auth_state.email);
        self.set_state(auth_state.clone());
        mark_auth_changed();
        Ok(auth_state)
    }

    /// Use `state` from now on, and store it. A failed write is not fatal: the login works until
    /// the process ends, which beats uploading nothing.
    fn set_state(&mut self, state: AuthState) {
        let saved = self.save(&state);
        self.stored = saved.is_ok();
        if let Err(e) = saved {
            warn!(
                "Could not store the login, it will be lost on restart: {:#}",
                e
            );
        }
        self.state = Some(state);
        self.login_rejected = false;
        // Checked after the write, so that it does not matter which of the two came first.
        if self.signing_out.load(Ordering::SeqCst) {
            if let Some(path) = &self.path {
                delete_login_files(path);
            }
        }
    }

    /// Refresh the ID token using the stored refresh token.
    async fn refresh_token(&mut self) -> Result<()> {
        let state = self.state.as_ref().context("Not authenticated")?;

        let resp = reqwest::Client::new()
            .post(&self.token_url)
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", &state.refresh_token),
                ("client_id", &self.client_id),
                ("client_secret", &self.client_secret),
            ])
            .send()
            .await
            .context("Token refresh request failed")?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            if is_permanent_rejection(&body) {
                self.login_rejected = true;
                mark_auth_changed();
            }
            anyhow::bail!(
                "Token refresh failed: HTTP {} — {}",
                status,
                body.chars().take(200).collect::<String>()
            );
        }

        let token_resp: TokenResponse = resp
            .json()
            .await
            .context("Failed to parse refresh response")?;

        let mut new_state = state.clone();
        new_state.id_token = token_resp.id_token;
        new_state.token_expiry = expiry_after(token_resp.expires_in);
        if let Some(rt) = token_resp.refresh_token {
            new_state.refresh_token = rt;
        }

        self.set_state(new_state);

        debug!("Token refreshed successfully");
        Ok(())
    }

    /// Delete the saved login without waiting for the lock, which a token refresh can hold for a
    /// while. Call it before [`Self::logout`], so that quitting in between still signs out.
    pub fn delete_saved_login() {
        SIGNING_OUT.store(true, Ordering::SeqCst);
        if let Some(path) = Self::auth_path() {
            delete_login_files(&path);
        }
    }

    /// Log out: delete auth.json and clear state.
    pub fn logout(&mut self) {
        if let Some(path) = &self.path {
            delete_login_files(path);
        }
        self.state = None;
        self.stored = false;
        self.login_rejected = false;
        self.signing_out.store(false, Ordering::SeqCst);
        mark_auth_changed();
        info!("Logged out");
    }

    /// Save auth state to disk.
    fn save(&self, state: &AuthState) -> Result<()> {
        let path = self
            .path
            .as_deref()
            .context("Could not determine auth file path")?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        write_private_file_atomically(path, &serde_json::to_string_pretty(state)?)
            .with_context(|| format!("Failed to write auth state to {:?}", path))
    }
}

/// Read the saved login. `Ok(None)` when there is none.
fn load_auth_state(path: &Path) -> Result<Option<AuthState>> {
    let read = || match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        other => other.map(Some),
    };
    let Some(json) = retry_io(read).with_context(|| format!("Failed to read {:?}", path))? else {
        return Ok(None);
    };
    serde_json::from_str(&json)
        .map(Some)
        .with_context(|| format!("{:?} is damaged", path))
}

/// Where a new login is written before it replaces the old one.
fn temp_path(path: &Path) -> PathBuf {
    path.with_extension("json.tmp")
}

fn delete_login_files(path: &Path) {
    for file in [path.to_path_buf(), temp_path(path)] {
        let deleted = retry_io(|| match std::fs::remove_file(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        });
        if let Err(e) = deleted {
            warn!("Could not delete the saved login {:?}: {}", file, e);
        }
    }
}

/// Replace `path` in one step, so a crash or restart mid-write leaves the old file intact
/// instead of a truncated one that signs the user out. Owner-only on Unix from the start.
fn write_private_file_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;

    let tmp = temp_path(path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    // `mode` only applies to a new file; a leftover one keeps what it had.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    drop(file);
    retry_io(|| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp); // it holds the login
    })
}

/// Retry briefly: on Windows a virus scanner or backup can hold the file for a moment.
fn retry_io<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..4 {
        match op() {
            Ok(v) => return Ok(v),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    op()
}

fn expiry_after(expires_in_secs: u64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(expires_in_secs as i64)).to_rfc3339()
}

/// Google's answers when a saved login will never work again: revoked or expired, or damaged
/// (older versions stored an empty refresh token if Google sent none). Anything else (a 5xx, a
/// captive portal, a rate limit) may pass, so it must not count as signed out. That includes
/// `invalid_client` and `unauthorized_client`: they are about our Google setup, and once that is
/// repaired every saved login works again.
fn is_permanent_rejection(body: &str) -> bool {
    const PERMANENT: [&str; 2] = ["invalid_grant", "invalid_request"];
    serde_json::from_str::<serde_json::Value>(body).is_ok_and(|v| {
        v.get("error")
            .and_then(|e| e.as_str())
            .is_some_and(|e| PERMANENT.contains(&e))
    })
}

// ---------------------------------------------------------------------------
// Sign-in
// ---------------------------------------------------------------------------

/// Run the full OAuth PKCE sign-in: open the browser, wait for Google's redirect, exchange the
/// code for tokens and store them. Gives up after [`SIGN_IN_TIMEOUT`]. Starting another sign-in
/// ends this one with [`SignInSuperseded`], so a second click always gets a fresh browser tab.
pub async fn sign_in(auth: &Arc<Mutex<AuthManager>>) -> Result<AuthState> {
    let attempt = SignInAttempt::begin();
    match run_sign_in(auth, &attempt).await {
        // However it failed: the user is already busy with the newer one.
        Err(e) if !attempt.is_newest() && !e.is::<SignInSuperseded>() => {
            debug!("A replaced sign-in failed: {:#}", e);
            Err(SignInSuperseded.into())
        }
        result => result,
    }
}

async fn run_sign_in(
    auth: &Arc<Mutex<AuthManager>>,
    attempt: &SignInAttempt,
) -> Result<AuthState> {
    info!("Starting Google OAuth login flow...");

    let (client_id, client_secret, token_url) = {
        let mgr = auth.lock().await;
        (
            mgr.client_id.clone(),
            mgr.client_secret.clone(),
            mgr.token_url.clone(),
        )
    };

    let code_verifier = random_url_token();
    let state = random_url_token();

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Failed to bind localhost listener for OAuth callback")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{}", port);

    info!("Opening browser for Google sign-in...");
    open_browser(&authorization_url(
        &client_id,
        &redirect_uri,
        &generate_code_challenge(&code_verifier),
        &state,
    ))
    .context("Could not open the browser")?;

    info!("Waiting for OAuth callback on port {}...", port);
    let (mut browser, code) =
        wait_for_callback(&listener, &state, SIGN_IN_TIMEOUT, || attempt.is_newest()).await?;

    // Answer the browser only once we know how it went.
    let result = async {
        info!("Exchanging authorization code for tokens...");
        let tokens = exchange_code(
            &token_url,
            &client_id,
            &client_secret,
            &code?,
            &redirect_uri,
            &code_verifier,
        )
        .await?;
        if !attempt.is_newest() {
            return Err(SignInSuperseded.into());
        }
        let mut mgr = auth.lock().await;
        let state = mgr.complete_sign_in(tokens)?;
        // Still under the lock: whoever gets the new token must also see the new sign-in.
        crate::upload::refusal::record_signed_in();
        Ok(state)
    }
    .await;
    respond(&mut browser, &result_page(&result)).await;
    result
}

fn authorization_url(
    client_id: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> String {
    // `select_account`: always show the account chooser. Google otherwise takes the browser's
    // only signed-in account, which is often not the one linked to the participant.
    format!(
        "https://accounts.google.com/o/oauth2/v2/auth?\
         client_id={}&\
         redirect_uri={}&\
         response_type=code&\
         scope=openid%20email%20profile&\
         code_challenge={}&\
         code_challenge_method=S256&\
         state={}&\
         access_type=offline&\
         prompt=select_account%20consent",
        urlencoding::encode(client_id),
        urlencoding::encode(redirect_uri),
        urlencoding::encode(code_challenge),
        urlencoding::encode(state),
    )
}

fn open_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    std::process::Command::new("open").arg(url).spawn()?;
    #[cfg(target_os = "linux")]
    std::process::Command::new("xdg-open").arg(url).spawn()?;
    // NOTE: do NOT use `cmd /C start <url>` — cmd treats `&` as a command
    // separator and truncates the OAuth URL at the first query param, so
    // Google sees a request missing `response_type` etc. rundll32 takes
    // the full URL as a single argument with no shell parsing.
    #[cfg(target_os = "windows")]
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn()?;
    Ok(())
}

/// Wait for Google's redirect. Returns the browser connection, still waiting for its answer, and
/// the authorization code, or the error Google sent instead (the user pressed Cancel).
///
/// Browsers also open connections they never use and ask for /favicon.ico; those are answered
/// and ignored rather than ending the sign-in.
async fn wait_for_callback(
    listener: &TcpListener,
    state: &str,
    timeout: Duration,
    is_newest: impl Fn() -> bool,
) -> Result<(TcpStream, Result<String>)> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut newest_check = tokio::time::interval(Duration::from_millis(250));

    loop {
        tokio::select! {
            _ = &mut deadline => return Err(SignInTimedOut.into()),
            _ = newest_check.tick() => {
                if !is_newest() {
                    return Err(SignInSuperseded.into());
                }
            }
            accepted = listener.accept() => {
                let (mut stream, _) = accepted.context("Failed to accept OAuth callback")?;
                // Read each connection on its own task: an idle one must not hold up the real one.
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Some(target) = read_request_target(&mut stream).await {
                        let _ = tx.send((stream, target)).await;
                    }
                });
            }
            Some((mut stream, target)) = rx.recv() => {
                if extract_query_param(&target, "state").as_deref() != Some(state) {
                    respond_not_found(&mut stream).await;
                    continue;
                }
                let code = match extract_query_param(&target, "code") {
                    Some(code) => Ok(code),
                    None => Err(anyhow::anyhow!(
                        "Google did not confirm the sign-in ({})",
                        extract_query_param(&target, "error").unwrap_or_else(|| "no code".into())
                    )),
                };
                return Ok((stream, code));
            }
        }
    }
}

/// The path and query of an HTTP request, or None if the connection sends none.
///
/// Reads all headers: closing a socket with unread data resets the connection, and the browser
/// may then show an error instead of our page.
async fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    const MAX_REQUEST: usize = 64 * 1024;
    let mut request = Vec::new();
    let mut buf = [0u8; 4096];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < MAX_REQUEST {
        match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => request.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    if !request.contains(&b'\n') {
        return None;
    }
    let request = String::from_utf8_lossy(&request);
    let line = request.lines().next()?;
    line.split_whitespace().nth(1).map(str::to_string)
}

async fn respond(stream: &mut TcpStream, html: &str) {
    write_response(stream, "200 OK", html).await;
}

async fn respond_not_found(stream: &mut TcpStream) {
    write_response(stream, "404 Not Found", "").await;
}

async fn write_response(stream: &mut TcpStream, status: &str, html: &str) {
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        status,
        html.len(),
        html
    );
    // The browser may already be gone; the sign-in does not depend on it.
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await
    })
    .await;
}

/// The page the browser shows at the end: a black-and-white card matching pdoom.org's styling.
/// Must be fully self-contained (inline CSS, no external assets): it is served once over a
/// throwaway localhost socket.
fn result_page(result: &Result<AuthState>) -> String {
    let (mark, heading, text) = match result {
        // Not "your contributions are now linked to you": whether this account may upload is the
        // server's decision, and we have not asked it yet.
        Ok(state) => (
            "&#10003;",
            "Signed in to <span class=\"name\">crowd-cast</span>",
            format!(
                "You are signed in as {}. Recordings upload if this is the Google account linked \
                 to your participation.",
                escape_html(&state.email)
            ),
        ),
        Err(_) => (
            "!",
            "Sign-in did not work",
            "Please open the crowd-cast menu and choose &ldquo;Sign in with Google&rdquo; again."
                .to_string(),
        ),
    };
    RESULT_PAGE
        .replace("{mark}", mark)
        .replace("{heading}", heading)
        .replace("{text}", &text)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

const RESULT_PAGE: &str = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<title>crowd-cast</title>
<meta name="viewport" content="width=device-width, initial-scale=1">
<style>
  :root {
    --bg: #fff; --fg: #000; --muted: #999;
    --accent: #000; --accent-fg: #fff; --border: #eee;
  }
  @media (prefers-color-scheme: dark) {
    :root {
      --bg: #000; --fg: #fff; --muted: #999;
      --accent: #fff; --accent-fg: #000; --border: #333;
    }
  }
  body {
    margin: 0; background: var(--bg); color: var(--fg);
    font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
    display: flex; align-items: center; justify-content: center; min-height: 100vh;
  }
  .card {
    border: 1px solid var(--border); border-radius: 12px;
    padding: 44px 48px; max-width: 380px; text-align: center;
  }
  .check {
    width: 52px; height: 52px; border-radius: 50%; background: var(--accent);
    color: var(--accent-fg); font-size: 28px; line-height: 52px; margin: 0 auto 20px;
  }
  .name { font-family: 'SF Mono', SFMono-Regular, Menlo, Consolas, monospace; }
  h1 { font-size: 20px; margin: 0 0 8px; font-weight: 600; }
  p  { font-size: 14px; color: var(--muted); margin: 0 0 26px; line-height: 1.5; }
  .btn {
    display: block; background: var(--accent); color: var(--accent-fg);
    text-decoration: none; font-size: 14px; font-weight: 600;
    padding: 12px 0; border-radius: 8px; margin-bottom: 14px;
  }
  .links { font-size: 13px; }
  .links a { color: var(--muted); text-decoration: none; border-bottom: 1px solid var(--border); }
  .close { font-size: 12px; color: var(--muted); margin-top: 22px; margin-bottom: 0; }
</style>
</head>
<body>
  <div class="card">
    <div class="check">{mark}</div>
    <h1>{heading}</h1>
    <p>{text}</p>
    <a class="btn" href="https://pdoom.org/crowd_cast_dashboard.html">View contributions</a>
    <div class="links"><a href="https://pdoom.org/docs/crowd-cast/">Read the docs</a></div>
    <p class="close">You can close this tab and return to crowd-cast.</p>
  </div>
</body>
</html>"##;

/// Exchange the authorization code for tokens.
async fn exchange_code(
    token_url: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<TokenResponse> {
    let resp = reqwest::Client::new()
        .post(token_url)
        .timeout(TOKEN_REQUEST_TIMEOUT)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code_verifier", code_verifier),
        ])
        .send()
        .await
        .context("Token exchange request failed")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        anyhow::bail!(
            "Token exchange failed: HTTP {} — {}",
            status,
            body.chars().take(500).collect::<String>()
        );
    }

    resp.json::<TokenResponse>()
        .await
        .context("Failed to parse token exchange response")
}

// ---------------------------------------------------------------------------
// Token exchange response
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TokenResponse {
    id_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: u64,
}

// ---------------------------------------------------------------------------
// JWT claims (decoded without verification — Lambda verifies)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    sub: String,
    email: String,
    #[serde(default)]
    name: String,
}

fn decode_id_token_claims(id_token: &str) -> Result<IdTokenClaims> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() != 3 {
        anyhow::bail!("Invalid ID token format");
    }

    // Decode the payload (second part), base64url
    use base64::Engine;
    let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .context("Failed to base64-decode ID token payload")?;

    serde_json::from_slice::<IdTokenClaims>(&payload_bytes)
        .context("Failed to parse ID token claims")
}

// ---------------------------------------------------------------------------
// PKCE helpers
// ---------------------------------------------------------------------------

/// 32 random bytes, base64url: the PKCE verifier and the `state` value.
fn random_url_token() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..32).map(|_| rng.gen()).collect();
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes)
}

fn generate_code_challenge(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(verifier.as_bytes());
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash)
}

// ---------------------------------------------------------------------------
// URL query parsing
// ---------------------------------------------------------------------------

fn extract_query_param(path: &str, param: &str) -> Option<String> {
    let query = path.split('?').nth(1)?;
    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        if let (Some(key), Some(value)) = (kv.next(), kv.next()) {
            if key == param {
                return Some(urlencoding::decode(value).unwrap_or_default().into_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    /// A path in a fresh temp directory, removed when dropped.
    struct TempAuth(PathBuf);
    impl TempAuth {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("cc-auth-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> PathBuf {
            self.0.join("auth.json")
        }
        fn manager(&self, token_url: &str) -> AuthManager {
            AuthManager::with_path("id", "secret", Some(self.path()), token_url)
        }
    }
    impl Drop for TempAuth {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn id_token(sub: &str) -> String {
        use base64::Engine;
        let payload = format!(r#"{{"sub":"{sub}","email":"{sub}@example.com","name":"N"}}"#);
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        format!("header.{encoded}.signature")
    }

    fn tokens(sub: &str, refresh: Option<&str>) -> TokenResponse {
        TokenResponse {
            id_token: id_token(sub),
            refresh_token: refresh.map(str::to_string),
            expires_in: 3600,
        }
    }

    fn expire(mgr: &mut AuthManager) {
        mgr.state.as_mut().unwrap().token_expiry = "2020-01-01T00:00:00Z".to_string();
    }

    /// A token endpoint that gives every request the same answer.
    async fn fake_google(status: &'static str, body: String) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                write_response(&mut stream, status, &body).await;
            }
        });
        url
    }

    async fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    #[tokio::test]
    async fn callback_ignores_other_connections_and_returns_the_code() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Opened first and never used, as Chrome does.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let browser = tokio::spawn(async move {
            assert!(get(port, "/favicon.ico").await.starts_with("HTTP/1.1 404"));
            assert!(get(port, "/?code=evil&state=wrong")
                .await
                .starts_with("HTTP/1.1 404"));
            get(port, "/?state=s1&code=abc").await
        });
        let (mut stream, code) = wait_for_callback(&listener, "s1", MINUTE, || true)
            .await
            .unwrap();
        assert_eq!(code.unwrap(), "abc");
        respond(&mut stream, "done").await;
        assert!(browser.await.unwrap().ends_with("done"));
    }

    #[tokio::test]
    async fn callback_reports_a_cancelled_sign_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { get(port, "/?state=s1&error=access_denied").await });
        let (_, code) = wait_for_callback(&listener, "s1", MINUTE, || true)
            .await
            .unwrap();
        assert!(code.unwrap_err().to_string().contains("access_denied"));
    }

    #[tokio::test]
    async fn callback_reads_all_headers_before_answering() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut browser = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = format!("GET /?a=b HTTP/1.1\r\nCookie: {}\r\n\r\n", "x".repeat(9000));
        browser.write_all(request.as_bytes()).await.unwrap();
        let target = read_request_target(&mut stream).await;
        assert_eq!(target.as_deref(), Some("/?a=b"));
        assert!(stream.try_read(&mut [0u8; 1]).is_err(), "unread data left");
    }

    #[tokio::test]
    async fn abandoned_sign_in_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = wait_for_callback(&listener, "s1", Duration::from_millis(50), || true)
            .await
            .unwrap_err();
        assert!(err.is::<SignInTimedOut>());
    }

    #[tokio::test]
    async fn newer_sign_in_ends_the_older_one() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let err = wait_for_callback(&listener, "s1", MINUTE, || false)
            .await
            .unwrap_err();
        assert!(err.is::<SignInSuperseded>());
    }

    #[test]
    fn sign_in_is_in_progress_only_while_an_attempt_lives() {
        let first = SignInAttempt::begin();
        assert!(sign_in_in_progress());
        let second = SignInAttempt::begin();
        assert!(!first.is_newest());
        assert!(second.is_newest());
        drop(first);
        assert!(sign_in_in_progress());
        drop(second);
        assert!(!sign_in_in_progress());
    }

    #[test]
    fn login_survives_a_restart_and_sign_out_removes_it() {
        let dir = TempAuth::new();
        let mut mgr = dir.manager("unused");
        assert!(!mgr.is_authenticated());
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        assert!(!dir.path().with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut reloaded = dir.manager("unused");
        assert_eq!(reloaded.email(), Some("a@example.com"));
        reloaded.logout();
        assert!(!dir.path().exists());
        assert!(!dir.manager("unused").is_authenticated());
    }

    #[tokio::test]
    async fn a_token_the_server_refused_is_replaced() {
        let dir = TempAuth::new();
        let body = format!(r#"{{"id_token":"{}","expires_in":3600}}"#, id_token("new"));
        let mut mgr = dir.manager(&fake_google("200 OK", body).await);
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        mgr.distrust_token("some older token");
        assert_eq!(mgr.get_valid_token().await.unwrap(), Some(id_token("a")));
        mgr.distrust_token(&id_token("a"));
        assert_eq!(mgr.get_valid_token().await.unwrap(), Some(id_token("new")));
    }

    #[test]
    fn a_login_left_over_from_a_sign_out_is_dropped() {
        let dir = TempAuth::new();
        let mut mgr = dir.manager("unused");
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        let saved_at = std::fs::metadata(dir.path()).unwrap().modified().unwrap();
        let second = Duration::from_secs(1);
        // Signed in again after the sign-out, and restarted before the engine heard of it.
        mgr.drop_login_from_before(saved_at - second);
        assert!(mgr.is_authenticated());
        mgr.drop_login_from_before(saved_at + second);
        assert!(!mgr.is_authenticated());
        assert!(!dir.path().exists());
    }

    #[tokio::test]
    async fn a_refresh_during_a_sign_out_does_not_store_the_login_again() {
        let dir = TempAuth::new();
        let body = format!(r#"{{"id_token":"{}","expires_in":3600}}"#, id_token("a"));
        let mut mgr = dir.manager(&fake_google("200 OK", body).await);
        mgr.signing_out = Box::leak(Box::new(AtomicBool::new(false)));
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        assert!(dir.path().exists());

        mgr.signing_out.store(true, Ordering::SeqCst);
        delete_login_files(&dir.path());
        expire(&mut mgr);
        let _ = mgr.get_valid_token().await;
        assert!(!dir.path().exists());

        mgr.logout();
        mgr.complete_sign_in(tokens("a", Some("r2"))).unwrap();
        assert!(dir.path().exists());
    }

    #[test]
    fn a_failed_write_leaves_no_copy_of_the_login() {
        let dir = TempAuth::new();
        std::fs::create_dir_all(dir.path().join("in-the-way")).unwrap();
        assert!(write_private_file_atomically(&dir.path(), "secret").is_err());
        assert!(!temp_path(&dir.path()).exists());
    }

    #[test]
    fn only_permanent_answers_reject_the_login() {
        assert!(is_permanent_rejection(r#"{"error":"invalid_grant"}"#));
        assert!(is_permanent_rejection(r#"{"error":"invalid_request"}"#));
        assert!(!is_permanent_rejection(r#"{"error":"internal_failure"}"#));
        assert!(!is_permanent_rejection(r#"{"error":"invalid_client"}"#));
        assert!(!is_permanent_rejection(r#"{"error":"unauthorized_client"}"#));
        assert!(!is_permanent_rejection("<html>portal</html>"));
    }

    #[test]
    fn damaged_file_is_an_error_and_a_missing_one_is_not() {
        let dir = TempAuth::new();
        assert!(load_auth_state(&dir.path()).unwrap().is_none());
        std::fs::write(dir.path(), "{\"google_sub\": \"a").unwrap();
        assert!(load_auth_state(&dir.path()).is_err());
        assert!(!dir.manager("unused").is_authenticated());
    }

    #[test]
    fn refresh_token_is_never_taken_from_another_account() {
        let dir = TempAuth::new();
        let mut mgr = dir.manager("unused");
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        let again = mgr.complete_sign_in(tokens("a", None)).unwrap();
        assert_eq!(again.refresh_token, "r1");
        assert!(mgr.complete_sign_in(tokens("b", None)).is_err());
        assert_eq!(mgr.email(), Some("a@example.com"));
    }

    #[tokio::test]
    async fn rejected_login_counts_as_signed_out_until_the_next_sign_in() {
        let dir = TempAuth::new();
        let url = fake_google("400 Bad Request", r#"{"error":"invalid_grant"}"#.into()).await;
        let mut mgr = dir.manager(&url);
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        expire(&mut mgr);
        assert!(mgr.get_valid_token().await.unwrap().is_none());
        assert!(!mgr.is_authenticated());
        assert_eq!(mgr.email(), None);
        mgr.complete_sign_in(tokens("a", Some("r2"))).unwrap();
        assert!(mgr.get_valid_token().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn temporary_refresh_failure_keeps_the_login() {
        let dir = TempAuth::new();
        let url = fake_google("503 Service Unavailable", "busy".into()).await;
        let mut mgr = dir.manager(&url);
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        expire(&mut mgr);
        assert!(mgr.get_valid_token().await.is_err());
        assert!(mgr.is_authenticated());
    }

    #[tokio::test]
    async fn refresh_works_even_if_the_file_cannot_be_written() {
        let dir = TempAuth::new();
        let body = format!(r#"{{"id_token":"{}","expires_in":3600}}"#, id_token("a"));
        let mut mgr = dir.manager(&fake_google("200 OK", body).await);
        mgr.complete_sign_in(tokens("a", Some("r1"))).unwrap();
        mgr.state.as_mut().unwrap().token_expiry = "not a date".to_string();
        assert!(mgr.is_stored());
        mgr.path = Some(dir.0.join("missing-file").join("\0"));
        assert!(mgr.get_valid_token().await.unwrap().is_some());
        assert!(!mgr.is_stored());
    }

    #[test]
    fn result_page_is_filled_in() {
        let state = AuthState {
            google_sub: "1".into(),
            email: "a<b>@example.com".into(),
            name: String::new(),
            id_token: String::new(),
            refresh_token: String::new(),
            token_expiry: String::new(),
        };
        let ok = result_page(&Ok(state));
        assert!(ok.contains("a&lt;b&gt;@example.com"));
        let failed = result_page(&Err(anyhow::anyhow!("x")));
        assert!(failed.contains("Sign-in did not work"));
        for page in [ok, failed] {
            assert!(
                !page.contains("{mark}") && !page.contains("{heading}") && !page.contains("{text}")
            );
        }
    }

    #[test]
    fn authorization_url_asks_for_the_account_and_carries_the_state() {
        let url = authorization_url("id", "http://127.0.0.1:1", "ch", "st");
        assert!(url.contains("prompt=select_account%20consent"));
        assert!(url.contains("&state=st&"));
        assert!(!url.contains(' '));
    }

    #[test]
    fn test_pkce_challenge() {
        let verifier = "test_verifier_string_here";
        let challenge = generate_code_challenge(verifier);
        // Should be a base64url string, no padding
        assert!(!challenge.contains('='));
        assert!(!challenge.contains('+'));
        assert!(!challenge.contains('/'));
        assert!(!challenge.is_empty());
    }

    #[test]
    fn test_extract_query_param() {
        assert_eq!(
            extract_query_param("/?code=abc123&state=xyz", "code"),
            Some("abc123".to_string())
        );
        assert_eq!(
            extract_query_param("/?code=abc123&state=xyz", "state"),
            Some("xyz".to_string())
        );
        assert_eq!(extract_query_param("/?code=abc123", "missing"), None);
        assert_eq!(extract_query_param("/noquery", "code"), None);
    }

    #[test]
    fn test_decode_id_token_claims() {
        // Build a fake JWT with a known payload
        use base64::Engine;
        let payload = r#"{"sub":"12345","email":"test@example.com","name":"Test User"}"#;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
        let fake_jwt = format!("header.{}.signature", encoded);

        let claims = decode_id_token_claims(&fake_jwt).unwrap();
        assert_eq!(claims.sub, "12345");
        assert_eq!(claims.email, "test@example.com");
        assert_eq!(claims.name, "Test User");
    }
}
