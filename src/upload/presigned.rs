//! Pre-signed URL upload implementation
//!
//! Supports streaming uploads to minimize RAM usage for large video files.

use anyhow::{Context, Result};
use reqwest::{Body, Client};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio_util::io::ReaderStream;
use tracing::{debug, error, info, warn};

use std::sync::Arc;
use tokio::sync::Mutex;

use super::refusal::{self, UploadRefused};
use crate::auth::AuthManager;
use crate::config::Config;
use crate::data::CompletedChunk;

/// Request to Lambda endpoint for pre-signed URLs
#[derive(Debug, Serialize)]
struct PresignRequest {
    #[serde(rename = "fileName")]
    file_name: String,
    version: String,
    #[serde(rename = "userId")]
    user_id: String,
}

/// Response from Lambda endpoint with pre-signed URLs
#[derive(Debug, Deserialize)]
struct PresignResponse {
    #[serde(rename = "uploadUrl")]
    upload_url: String,
    key: String,
    #[serde(rename = "contentType")]
    content_type: String,
}

/// What a request is sent with.
struct Login {
    /// None if signed out.
    token: Option<String>,
    /// Which sign-in it belongs to, see [`refusal::current_sign_in`].
    sign_in: u64,
}

/// Uploader for completed chunks
///
/// Uses streaming uploads to avoid loading entire video files into RAM.
#[derive(Clone)]
pub struct Uploader {
    client: Client,
    auth: Option<Arc<Mutex<AuthManager>>>,
}

impl Uploader {
    /// Create a new uploader
    pub fn new(config: &Config, auth: Option<Arc<Mutex<AuthManager>>>) -> Self {
        let _ = config;
        Self {
            client: Client::builder()
                .connect_timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_else(|_| Client::new()),
            auth,
        }
    }

    /// Get the current login. An error means "signed in, but the token
    /// could not be refreshed right now": sending the request without a token would get a
    /// misleading "sign in" back.
    async fn login(&self) -> Result<Login> {
        let Some(auth) = &self.auth else {
            return Ok(Login {
                token: None,
                sign_in: refusal::current_sign_in(),
            });
        };
        let mut mgr = auth.lock().await;
        Ok(Login {
            token: mgr.get_valid_token().await?,
            sign_in: refusal::current_sign_in(),
        })
    }

    fn compile_time_endpoint() -> Option<&'static str> {
        option_env!("CROWD_CAST_API_GATEWAY_URL")
    }

    fn user_id_path() -> Option<std::path::PathBuf> {
        directories::ProjectDirs::from("dev", "crowd-cast", "agent")
            .map(|p| p.data_dir().join("user_id"))
    }

    fn compute_user_id() -> String {
        if let Some(path) = Self::user_id_path() {
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let id = contents.trim().to_string();
                if !id.is_empty() {
                    return id;
                }
            }

            let id = uuid::Uuid::new_v4().to_string();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::write(&path, &id) {
                warn!("Failed to persist user ID to {:?}: {}", path, e);
            }
            return id;
        }

        uuid::Uuid::new_v4().to_string()
    }

    async fn request_presigned_url(
        &self,
        endpoint: &str,
        file_name: &str,
        version: &str,
        user_id: &str,
        login: &Login,
    ) -> Result<PresignResponse> {
        let presign_request = PresignRequest {
            file_name: file_name.to_string(),
            version: version.to_string(),
            user_id: user_id.to_string(),
        };

        let mut req = self
            .client
            .post(endpoint)
            .json(&presign_request)
            .timeout(std::time::Duration::from_secs(30));

        if let Some(token) = &login.token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let response = req
            .send()
            .await
            .context("Failed to request pre-signed URL")?;
        let status = response.status();
        let body = response
            .text()
            .await
            .context("Failed to read pre-signed URL response")?;
        // Keep the status and (a slice of) the body in the error: a gateway or Lambda rejection
        // used to surface only as "missing field `uploadUrl`", which hid the real cause.
        let preview = || body.chars().take(300).collect::<String>();
        if let Some(mut refused) = UploadRefused::from_response(status.as_u16(), &body) {
            refused.sign_in = login.sign_in;
            refused.had_token = login.token.is_some();
            if let (Some(auth), Some(token)) = (&self.auth, &login.token) {
                if refused.is_signed_out() {
                    auth.lock().await.distrust_token(token);
                }
            }
            return Err(refused.into());
        }
        if !status.is_success() {
            anyhow::bail!(
                "Pre-signed URL request returned HTTP {} — {}",
                status,
                preview()
            );
        }
        let presign_response: PresignResponse = serde_json::from_str(&body).with_context(|| {
            format!(
                "Failed to parse pre-signed URL response (HTTP {}): {}",
                status,
                preview()
            )
        })?;

        Ok(presign_response)
    }

    /// Upload a completed chunk using streaming for video files
    ///
    /// This method streams video files directly from disk to the network,
    /// avoiding the need to load the entire file into RAM. This is critical
    /// for segments that can be several hundred MB.
    pub async fn upload(&self, chunk: &CompletedChunk) -> Result<()> {
        let endpoint = Self::compile_time_endpoint()
            .context("Lambda endpoint not configured at compile time")?;

        info!(
            "Uploading chunk {} for session {}",
            chunk.chunk_id, chunk.session_id
        );

        // The backend keys the upload prefix off this version (`uploads/<version>/...`). Explicit
        // binary choice, NOT a fallback: a test build (CROWD_CAST_UPLOAD_TEST set) uploads to a
        // segregated, deletable `uploads/TEST_VERSION/` prefix; every other build uploads to the
        // version that RECORDED the segment, not the one uploading it. The timing job picks its
        // rules by this prefix, and segments wait across updates. Independent of the
        // auto-updater's version.
        let version = if option_env!("CROWD_CAST_UPLOAD_TEST").is_some() {
            "TEST_VERSION"
        } else {
            chunk.recorder_version.as_str()
        };
        let user_id = Self::compute_user_id();
        let login = self.login().await?;

        // 1. Get pre-signed URL for video (if path is available)
        let mut video_presign: Option<PresignResponse> = None;
        let mut video_file_name: Option<String> = None;

        if let Some(ref video_path) = chunk.video_path {
            let video_file = video_path
                .file_name()
                .and_then(|name| name.to_str())
                .context("Failed to get video filename")?;
            let file_name = format!("recordings/{}", video_file);
            let presign_response = self
                .request_presigned_url(endpoint, &file_name, version, &user_id, &login)
                .await?;
            debug!(
                "Got pre-signed URL for video chunk {} (key: {})",
                chunk.chunk_id, presign_response.key
            );
            video_presign = Some(presign_response);
            video_file_name = Some(file_name);
        }

        // 2. Get pre-signed URL for keylogs
        let keylog_file_name = format!("keylogs/input_{}.msgpack", chunk.chunk_id);
        let keylog_presign = self
            .request_presigned_url(
                endpoint,
                &keylog_file_name,
                version,
                &user_id,
                &login,
            )
            .await?;
        // The server accepts this account; a transfer that fails now is another matter.
        refusal::record_accepted(login.sign_in);
        debug!(
            "Got pre-signed URL for keylogs chunk {} (key: {})",
            chunk.chunk_id, keylog_presign.key
        );

        // 3. Upload video file using streaming (if path is available)
        if let Some(ref video_path) = chunk.video_path {
            let presign = video_presign
                .as_ref()
                .context("Missing video pre-signed URL")?;

            // Get file size for Content-Length header
            let metadata = tokio::fs::metadata(video_path)
                .await
                .with_context(|| format!("Failed to get video file metadata: {:?}", video_path))?;
            let file_size = metadata.len();

            // Open file and create streaming body
            let file = File::open(video_path)
                .await
                .with_context(|| format!("Failed to open video file: {:?}", video_path))?;

            // Use ReaderStream to stream the file without loading it all into RAM
            let stream = ReaderStream::new(file);
            let body = Body::wrap_stream(stream);

            let content_type = if presign.content_type.is_empty() {
                "video/mp4"
            } else {
                presign.content_type.as_str()
            };

            let response = self
                .client
                .put(&presign.upload_url)
                .header("Content-Type", content_type)
                .header("Content-Length", file_size)
                .timeout(video_upload_timeout(file_size))
                .body(body)
                .send()
                .await
                .context("Failed to send video upload request")?;

            if !response.status().is_success() {
                let status = response.status();
                let body_text = response.text().await.unwrap_or_default();
                let preview = &body_text[..body_text.len().min(500)];
                error!(
                    "Video upload failed for chunk {}: HTTP {} — {}",
                    chunk.chunk_id, status, preview
                );
                anyhow::bail!("Video upload returned HTTP {}", status);
            }

            info!(
                "Uploaded video for chunk {} ({:.2} MB)",
                chunk.chunk_id,
                file_size as f64 / (1024.0 * 1024.0)
            );
        }

        // 4. Upload input log (small enough to fit in RAM)
        let input_bytes =
            rmp_serde::to_vec(&chunk.events).context("Failed to serialize input events")?;

        let keylog_content_type = if keylog_presign.content_type.is_empty() {
            "application/msgpack"
        } else {
            keylog_presign.content_type.as_str()
        };

        let response = self
            .client
            .put(&keylog_presign.upload_url)
            .header("Content-Type", keylog_content_type)
            .timeout(std::time::Duration::from_secs(30))
            .body(input_bytes)
            .send()
            .await
            .context("Failed to send keylog upload request")?;

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            let preview = &body_text[..body_text.len().min(500)];
            error!(
                "Keylog upload failed for chunk {}: HTTP {} — {}",
                chunk.chunk_id, status, preview
            );
            anyhow::bail!("Keylog upload returned HTTP {}", status);
        }

        info!(
            "Uploaded input log for chunk {} ({} events)",
            chunk.chunk_id,
            chunk.events.len()
        );

        if let Some(file_name) = video_file_name {
            debug!("Uploaded video file: {}", file_name);
        }
        debug!("Uploaded keylog file: {}", keylog_file_name);

        Ok(())
    }

    /// Check if uploader is configured
    pub fn is_configured(&self) -> bool {
        Self::compile_time_endpoint().is_some()
    }

    /// Upload an app log file under the `logs/` sub-prefix
    /// (`uploads/<version>/<user>/logs/<remote_name>`), so participant
    /// issues can be debugged without manually collecting log files.
    ///
    /// Returns the number of bytes uploaded — the caller records it and
    /// re-ships the file when its size changes (see `LogShipper`).
    pub async fn upload_log_file(
        &self,
        local_path: &std::path::Path,
        remote_name: &str,
    ) -> Result<u64> {
        let endpoint = Self::compile_time_endpoint()
            .context("Lambda endpoint not configured at compile time")?;

        // Same explicit version choice as chunk uploads: test builds go to
        // the segregated TEST_VERSION prefix, everything else to the crate
        // version.
        let version = if option_env!("CROWD_CAST_UPLOAD_TEST").is_some() {
            "TEST_VERSION"
        } else {
            env!("CARGO_PKG_VERSION")
        };
        let user_id = Self::compute_user_id();
        let login = self.login().await?;

        let file_name = format!("logs/{}", remote_name);
        let presign = self
            .request_presigned_url(endpoint, &file_name, version, &user_id, &login)
            .await?;
        debug!("Got pre-signed URL for log file (key: {})", presign.key);

        // Log files are a few MB at most — no need for the streaming path.
        let bytes = tokio::fs::read(local_path)
            .await
            .with_context(|| format!("Failed to read log file: {:?}", local_path))?;
        let uploaded_len = bytes.len() as u64;

        let content_type = if presign.content_type.is_empty() {
            "text/plain"
        } else {
            presign.content_type.as_str()
        };

        let response = self
            .client
            .put(&presign.upload_url)
            .header("Content-Type", content_type)
            .timeout(std::time::Duration::from_secs(60))
            .body(bytes)
            .send()
            .await
            .context("Failed to send log upload request")?;

        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            let preview = &body_text[..body_text.len().min(500)];
            warn!("Log upload failed for {}: HTTP {} — {}", remote_name, status, preview);
            anyhow::bail!("Log upload returned HTTP {}", status);
        }

        Ok(uploaded_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_presign_request_serialization() {
        let request = PresignRequest {
            file_name: "recordings/test.mp4".to_string(),
            version: "0.0.1".to_string(),
            user_id: "test-user".to_string(),
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("recordings/test.mp4"));
        assert!(json.contains("0.0.1"));
        assert!(json.contains("test-user"));
    }
}

/// Whole-request timeout for a video PUT.
///
/// Windows scales it with the file size (PDOOM-1473): a fixed 600 s killed every upload that
/// was still making progress on a slow uplink (a ~100 MB segment at ~30 KB/s needs ~1 h), and
/// each retry restarted from zero, so nothing ever finished. The floor keeps the old 600 s for
/// small files; the assumed minimum rate (8 KiB/s) means only a genuinely stalled transfer
/// times out; the ceiling bounds how long a dead connection can hold an upload slot.
/// Other platforms keep the fixed 600 s.
fn video_upload_timeout(file_size: u64) -> std::time::Duration {
    #[cfg(target_os = "windows")]
    {
        const FLOOR_SECS: u64 = 600;
        const CEILING_SECS: u64 = 6 * 60 * 60;
        const MIN_RATE_BYTES_PER_SEC: u64 = 8 * 1024;
        let secs = (file_size / MIN_RATE_BYTES_PER_SEC).clamp(FLOOR_SECS, CEILING_SECS);
        std::time::Duration::from_secs(secs)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = file_size;
        std::time::Duration::from_secs(600)
    }
}

#[cfg(all(test, target_os = "windows"))]
mod upload_timeout_tests {
    use super::video_upload_timeout;

    #[test]
    fn video_upload_timeout_scales_with_size_within_bounds() {
        // Small files keep the old 600 s floor.
        assert_eq!(video_upload_timeout(1024).as_secs(), 600);
        // A ~100 MB segment gets enough time at 8 KiB/s (~3.5 h).
        assert_eq!(video_upload_timeout(100 * 1024 * 1024).as_secs(), 12_800);
        // Huge files are capped at 6 h.
        assert_eq!(video_upload_timeout(u64::MAX).as_secs(), 6 * 60 * 60);
    }
}
