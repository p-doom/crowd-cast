//! Windows: fall back to another video encoder when the first one fails to start
//! (#175, #159).
//!
//! The wrapper picks the first *listed* hardware encoder, but listed is not the same as
//! working: on some Intel laptops QSV HEVC is listed and then rejected by the driver at
//! start (`MFX_ERR_UNSUPPORTED`), so recording never started. When `obs_output_start`
//! fails we rebuild the output with the next option, in this order:
//!   1. today's pick, with today's settings (so working machines behave exactly as before),
//!      except that x264, the pick when no hardware encoder is listed, uses preset veryfast
//!      at the same CRF (PDOOM-1552);
//!   2. if that pick is QSV: the same encoder with lookahead off (`latency = "ultra-low"`,
//!      `bframes = 0`);
//!   3. the same vendor's H.264 hardware encoder, default settings;
//!   4. x264 `veryfast`, CBR at the configured bitrate.
//! Options whose encoder is not listed are skipped. The option that works is kept for the
//! rest of the process, and options that failed before it in the same attempt are skipped
//! from then on. When every option fails nothing is remembered and the caller sees the same
//! error as before.
//!
//! An option can also start fine and then fail to encode (PDOOM-1940): libobs logs
//! `encode failed` / `Error encoding with encoder` and stops the output, and stopping it
//! later tends to hang until the stop watchdog restarts the process. On a QSV-only laptop
//! whose QSV HEVC broke after a driver change, every restart picked QSV HEVC again: dozens of
//! restarts a day and no video. The libobs log hook (`obs_log`) reports those lines here; the
//! running output's option is then saved as broken for `FAILED_ENCODER_TTL_SECS` (7 days, so
//! a driver fix brings it back) in `failed_video_encoders` in the data dir. Every later start,
//! in this process or after a restart, skips it (never x264, the last resort), and the engine
//! restarts the process once for it (see `take_encode_failure`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{Context, Result};
use libobs_simple::output::simple::{hardware_encoder_candidates, HardwareCodec};
use libobs_wrapper::context::ObsContext;
use libobs_wrapper::encoders::{ObsContextEncoders, ObsVideoEncoderType};
use libobs_wrapper::utils::ObsString;
use tracing::{error, info, warn};

use super::obs_log;
use super::recording::{RecordingConfig, RecordingOutput, VideoCodecPreference};

pub(super) const X264_ID: &str = "obs_x264";
const QSV_H264_ID: &str = "obs_qsv11_v2";
/// Upper bound on encoder options tried per recording start.
const MAX_ATTEMPTS: usize = 4;
/// How long an option that failed to encode is skipped (PDOOM-1940).
pub(super) const FAILED_ENCODER_TTL_SECS: u64 = 7 * 24 * 3600;
/// The same, in days, for log lines.
pub const FAILED_ENCODER_TTL_DAYS: u64 = FAILED_ENCODER_TTL_SECS / (24 * 3600);
/// libobs-simple's name for the recording's video encoder. libobs and the encoder plugins put
/// it in their error lines, which tells a video encoder failure from an audio encoder one.
const VIDEO_ENCODER_NAME_QUOTED: &str = "'simple_video'";

/// One way to configure the recording's video encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EncoderOption {
    /// Today's builder path, untouched. `id` is what that path selects.
    Default { id: String },
    /// A QSV encoder with lookahead and B-frames off.
    QsvLookaheadOff { id: String },
    /// A hardware H.264 encoder with the builder's default settings.
    VendorH264 { id: String },
    /// x264 `veryfast`, CBR at the configured bitrate.
    X264VeryFast,
}

impl EncoderOption {
    /// Stable identity for the sticky/blame bookkeeping.
    pub(super) fn key(&self) -> String {
        match self {
            EncoderOption::Default { id } => format!("default:{}", id),
            EncoderOption::QsvLookaheadOff { id } => format!("qsv_lookahead_off:{}", id),
            EncoderOption::VendorH264 { id } => format!("h264:{}", id),
            EncoderOption::X264VeryFast => "x264_veryfast".to_string(),
        }
    }

    pub(super) fn encoder_id(&self) -> &str {
        match self {
            EncoderOption::Default { id }
            | EncoderOption::QsvLookaheadOff { id }
            | EncoderOption::VendorH264 { id } => id,
            EncoderOption::X264VeryFast => X264_ID,
        }
    }

    fn describe(&self) -> String {
        match self {
            EncoderOption::Default { id } if default_uses_x264_veryfast(id) => {
                format!("{} (veryfast)", id)
            }
            EncoderOption::Default { id } => format!("{} (default settings)", id),
            EncoderOption::QsvLookaheadOff { id } => {
                format!("{} (latency=ultra-low, bframes=0)", id)
            }
            EncoderOption::VendorH264 { id } => format!("{} (H.264 fallback)", id),
            EncoderOption::X264VeryFast => format!("{} (veryfast, CBR)", X264_ID),
        }
    }
}

/// `recording.video_encoder` from config.toml.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VideoEncoderOverride {
    Auto,
    X264,
    QsvH264,
}

/// Parse `recording.video_encoder`. Missing, "auto" and unknown values are `Auto`; the bool
/// is true for an unknown (non-empty) value so the caller can warn about it.
pub(super) fn parse_video_encoder_override(raw: Option<&str>) -> (VideoEncoderOverride, bool) {
    let Some(raw) = raw else {
        return (VideoEncoderOverride::Auto, false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => (VideoEncoderOverride::Auto, false),
        "x264" => (VideoEncoderOverride::X264, false),
        "qsv_h264" => (VideoEncoderOverride::QsvH264, false),
        _ => (VideoEncoderOverride::Auto, true),
    }
}

/// Today's pick: the first listed candidate, else x264 (mirrors the wrapper's selection).
pub(super) fn default_pick(candidates: &[String], available: &[String]) -> String {
    candidates
        .iter()
        .find(|c| available.contains(c))
        .cloned()
        .unwrap_or_else(|| X264_ID.to_string())
}

/// Whether the `Default` option is built as x264 at preset veryfast, same CRF, instead of
/// today's path (PDOOM-1552). With no hardware encoder listed, today's path falls back to x264
/// at the hardware preset's x264 equivalent ("medium" for Balanced), which cannot keep up in
/// real time at 1080p30 on those CPUs: 27.6% of x264 segment stops hung, and hung segments
/// held only 64-271 s of their 300 s. A hardware pick keeps today's path exactly.
pub(super) fn default_uses_x264_veryfast(default_id: &str) -> bool {
    default_id == X264_ID
}

fn is_qsv(id: &str) -> bool {
    id.starts_with("obs_qsv11")
}

/// The same vendor's H.264 encoder for a hardware encoder id, if it has one.
fn vendor_h264(id: &str) -> Option<&'static str> {
    match id {
        "obs_qsv11_hevc" | "obs_qsv11_av1" | "obs_qsv11_v2" | "obs_qsv11" => Some(QSV_H264_ID),
        "obs_qsv11_hevc_soft" | "obs_qsv11_av1_soft" | "obs_qsv11_soft_v2" | "obs_qsv11_soft" => {
            Some("obs_qsv11_soft_v2")
        }
        "obs_nvenc_hevc_tex" | "obs_nvenc_av1_tex" | "obs_nvenc_h264_tex" => {
            Some("obs_nvenc_h264_tex")
        }
        "obs_nvenc_hevc_soft" | "obs_nvenc_av1_soft" | "obs_nvenc_h264_soft" => {
            Some("obs_nvenc_h264_soft")
        }
        "jim_hevc_nvenc" | "jim_av1_nvenc" | "jim_nvenc" => Some("jim_nvenc"),
        "h265_texture_amf" | "av1_texture_amf" | "h264_texture_amf" => Some("h264_texture_amf"),
        _ => None,
    }
}

/// Build the ordered option chain for this machine (before sticky/blame state is applied).
pub(super) fn build_chain(
    default_id: &str,
    available: &[String],
    override_: VideoEncoderOverride,
) -> Vec<EncoderOption> {
    let listed = |id: &str| available.iter().any(|a| a == id);
    let mut chain = Vec::new();

    match override_ {
        VideoEncoderOverride::Auto => {}
        VideoEncoderOverride::X264 => chain.push(EncoderOption::X264VeryFast),
        VideoEncoderOverride::QsvH264 => {
            if listed(QSV_H264_ID) {
                chain.push(EncoderOption::VendorH264 {
                    id: QSV_H264_ID.to_string(),
                });
            }
        }
    }

    chain.push(EncoderOption::Default {
        id: default_id.to_string(),
    });
    if is_qsv(default_id) {
        chain.push(EncoderOption::QsvLookaheadOff {
            id: default_id.to_string(),
        });
    }
    if let Some(h264) = vendor_h264(default_id) {
        // Same id as today's pick means the same settings as option 1: nothing new to try.
        if h264 != default_id && listed(h264) {
            chain.push(EncoderOption::VendorH264 {
                id: h264.to_string(),
            });
        }
    }
    chain.push(EncoderOption::X264VeryFast);

    let mut seen = HashSet::new();
    chain.retain(|o| seen.insert(o.key()));
    chain
}

/// What earlier starts in this process taught us.
#[derive(Debug, Default)]
pub(super) struct FallbackState {
    /// The option that last started successfully; tried first.
    sticky: Option<String>,
    /// Options that failed in an attempt where a later option then worked.
    bad: HashSet<String>,
}

impl FallbackState {
    /// Apply what we learned: the sticky option first, known-bad options dropped, capped.
    pub(super) fn order(&self, chain: Vec<EncoderOption>) -> Vec<EncoderOption> {
        let mut ordered: Vec<EncoderOption> = chain
            .iter()
            .filter(|o| !self.bad.contains(&o.key()))
            .cloned()
            .collect();
        if ordered.is_empty() {
            // Only possible if the encoder list changed under us; start from scratch.
            ordered = chain;
        }
        if let Some(sticky) = &self.sticky {
            if let Some(pos) = ordered.iter().position(|o| &o.key() == sticky) {
                let o = ordered.remove(pos);
                ordered.insert(0, o);
            }
        }
        ordered.truncate(MAX_ATTEMPTS);
        ordered
    }

    /// Blame rule: options are only marked bad when a later option in the same attempt
    /// worked. A failure that hits every option (disk, path) never reaches here.
    pub(super) fn record_success(&mut self, failed_before: &[String], winner: &str) {
        for key in failed_before {
            if key != winner {
                self.bad.insert(key.clone());
            }
        }
        self.bad.remove(winner);
        self.sticky = Some(winner.to_string());
    }

    fn bad_keys(&self) -> Vec<String> {
        let mut v: Vec<String> = self.bad.iter().cloned().collect();
        v.sort();
        v
    }
}

static STATE: OnceLock<Mutex<FallbackState>> = OnceLock::new();
static OVERRIDE: OnceLock<VideoEncoderOverride> = OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, FallbackState> {
    STATE
        .get_or_init(|| Mutex::new(FallbackState::default()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// Called once at startup with `recording.video_encoder` from config.toml.
pub fn set_video_encoder_override(raw: Option<&str>) {
    let (parsed, unknown) = parse_video_encoder_override(raw);
    if unknown {
        warn!(
            "Unknown recording.video_encoder {:?} in config.toml; using \"auto\" (valid: auto, x264, qsv_h264)",
            raw.unwrap_or_default()
        );
    } else if parsed != VideoEncoderOverride::Auto {
        info!("recording.video_encoder override: {:?}", parsed);
    }
    let _ = OVERRIDE.set(parsed);
}

/// Whether a failure stamped `ts` still counts at `now`. Also drops a stamp more than a TTL in
/// the future, so a clock that jumped back cannot pin an option as broken (PDOOM-1940).
fn failure_fresh(ts: u64, now: u64) -> bool {
    now.saturating_sub(ts) <= FAILED_ENCODER_TTL_SECS
        && ts.saturating_sub(now) <= FAILED_ENCODER_TTL_SECS
}

/// Options that failed to encode after their output started, with when (unix seconds).
/// Stored as `option_key<TAB>unix_secs` lines so a restarted process skips them too
/// (PDOOM-1940). All I/O fails soft: an unreadable file reads as empty (today's chain).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct FailedEncoders {
    entries: HashMap<String, u64>,
}

impl FailedEncoders {
    /// Parse the file body, dropping malformed lines and failures that no longer count at `now`.
    pub(super) fn parse(body: &str, now: u64) -> Self {
        let mut entries = HashMap::new();
        for line in body.lines() {
            let mut parts = line.splitn(2, '\t');
            let (Some(key), Some(ts)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(ts) = ts.trim().parse::<u64>() else {
                continue;
            };
            if key.is_empty() || !failure_fresh(ts, now) {
                continue;
            }
            entries.insert(key.to_string(), ts);
        }
        Self { entries }
    }

    pub(super) fn serialize(&self) -> String {
        let mut lines: Vec<String> = self
            .entries
            .iter()
            .map(|(key, ts)| format!("{}\t{}\n", key, ts))
            .collect();
        lines.sort();
        lines.concat()
    }

    /// Whether `key` failed to encode within the TTL at `now`.
    pub(super) fn has(&self, key: &str, now: u64) -> bool {
        self.entries.get(key).is_some_and(|ts| failure_fresh(*ts, now))
    }

    /// Record that `key` failed at `now`. Returns true only when it had no failure that still
    /// counts: the engine restarts only then, so at most once per option per TTL.
    pub(super) fn insert(&mut self, key: &str, now: u64) -> bool {
        if self.has(key, now) {
            return false;
        }
        self.entries.insert(key.to_string(), now);
        true
    }
}

/// Drop the options that failed to encode within the TTL, except x264 `veryfast`, the last
/// resort, which is always kept (PDOOM-1940). Returns the kept chain and the dropped keys.
pub(super) fn without_failed_encoders(
    chain: Vec<EncoderOption>,
    failed: &FailedEncoders,
    now: u64,
) -> (Vec<EncoderOption>, Vec<String>) {
    let mut dropped = Vec::new();
    let kept = chain
        .into_iter()
        .filter(|o| {
            if *o != EncoderOption::X264VeryFast && failed.has(&o.key(), now) {
                dropped.push(o.key());
                false
            } else {
                true
            }
        })
        .collect();
    (kept, dropped)
}

/// Whether a libobs log line says the recording's video encoder failed to encode: the
/// encoder plugin's own line (QSV: `[qsv encoder: 'simple_video'] encode failed`) or libobs'
/// line before it stops the output (`Error encoding with encoder 'simple_video'`).
pub(super) fn is_encode_failure_line(msg: &str) -> bool {
    msg.contains(VIDEO_ENCODER_NAME_QUOTED)
        && (msg.contains("encode failed") || msg.contains("Error encoding with encoder"))
}

/// The running recording output's option, from its successful start until its stop.
#[derive(Debug)]
struct ActiveOutput {
    option: EncoderOption,
    /// libobs logs more than one line per failure; only the first one counts.
    failure_noted: bool,
}

/// Pure core of the encode-failure hook: blame the running output's option, once per output.
/// Returns that option and whether this is its first failure within the TTL.
fn attribute_encode_failure(
    active: &mut Option<ActiveOutput>,
    failed: &mut FailedEncoders,
    now: u64,
) -> Option<(EncoderOption, bool)> {
    let active = active.as_mut()?;
    if active.failure_noted {
        return None;
    }
    active.failure_noted = true;
    let newly = failed.insert(&active.option.key(), now);
    Some((active.option.clone(), newly))
}

/// A video encoder that failed to encode after its recording output started (PDOOM-1940).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodeFailure {
    /// The failed option's encoder id, e.g. `obs_qsv11_hevc`.
    pub encoder_id: String,
    /// True when this option had no failure within the TTL and its failure is now on disk,
    /// read back: a restarted process will start with the next option. False when a restart
    /// would pick the same option again (x264 failing a second time, or a failed save).
    pub restart_helps: bool,
}

/// Encode-failure bookkeeping shared by the libobs log hook and the recording start/stop.
#[derive(Debug)]
struct EncodeWatch {
    active: Option<ActiveOutput>,
    /// Loaded from disk on first use.
    failed: Option<FailedEncoders>,
    /// The latest failure the engine has not handled yet.
    pending: Option<EncodeFailure>,
}

static WATCH: Mutex<EncodeWatch> = Mutex::new(EncodeWatch {
    active: None,
    failed: None,
    pending: None,
});

// Never held across a libobs call: the log hook takes it under the wrapper's logger mutex.
fn watch() -> MutexGuard<'static, EncodeWatch> {
    WATCH.lock().unwrap_or_else(|p| p.into_inner())
}

fn failed_encoders_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("dev", "crowd-cast", "agent")
        .map(|p| p.data_dir().join("failed_video_encoders"))
}

fn load_failed_encoders_at(path: &Path, now: u64) -> FailedEncoders {
    match std::fs::read_to_string(path) {
        Ok(body) => FailedEncoders::parse(&body, now),
        Err(_) => FailedEncoders::default(),
    }
}

fn store_failed_encoders_at(path: &Path, failed: &FailedEncoders) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, failed.serialize())
}

fn failed_or_load(failed: &mut Option<FailedEncoders>) -> &mut FailedEncoders {
    failed.get_or_insert_with(|| {
        failed_encoders_path()
            .map(|p| load_failed_encoders_at(&p, super::dead_windows::unix_now_secs()))
            .unwrap_or_default()
    })
}

/// Save `failed` and read it back: Ok only when a restarted process would see `key`. A
/// restart that forgot the failure would pick the same encoder again, so the engine restarts
/// only on Ok.
fn persist_failure(failed: &FailedEncoders, key: &str, now: u64) -> Result<(), String> {
    let path = failed_encoders_path().ok_or("no data directory")?;
    store_failed_encoders_at(&path, failed).map_err(|e| e.to_string())?;
    if load_failed_encoders_at(&path, now).has(key, now) {
        Ok(())
    } else {
        Err("not readable back".to_string())
    }
}

/// Called by the libobs log hook on an `is_encode_failure_line` line. Runs on an OBS thread
/// under the wrapper's logger mutex: no libobs calls, no panics, and at most one small file
/// write per started output. Saving here, not in the engine, means the failure is on disk
/// even when the engine is stuck in a hung stop and the stop watchdog restarts the process.
pub(super) fn on_encode_failure_logged() {
    let now = super::dead_windows::unix_now_secs();
    let mut guard = watch();
    let EncodeWatch {
        active,
        failed,
        pending,
    } = &mut *guard;
    let failed = failed_or_load(failed);
    let Some((option, newly)) = attribute_encode_failure(active, failed, now) else {
        return;
    };
    let restart_helps = if newly {
        match persist_failure(failed, &option.key(), now) {
            Ok(()) => {
                error!(
                    "Video encoder {} failed to encode after the recording started; remembering it as broken for {} days",
                    option.describe(),
                    FAILED_ENCODER_TTL_DAYS
                );
                true
            }
            Err(e) => {
                error!(
                    "Video encoder {} failed to encode after the recording started; could not save that ({}), so it is skipped only until this process exits",
                    option.describe(),
                    e
                );
                false
            }
        }
    } else {
        error!(
            "Video encoder {} failed to encode again; it was already remembered as broken",
            option.describe()
        );
        false
    };
    *pending = Some(EncodeFailure {
        encoder_id: option.encoder_id().to_string(),
        restart_helps,
    });
}

/// A recording output started with `option`: encode failures from now on are its encoder's.
fn note_output_started(option: &EncoderOption) {
    let mut w = watch();
    w.active = Some(ActiveOutput {
        option: option.clone(),
        failure_noted: false,
    });
    // This output's option was picked with every saved failure already skipped, so an older
    // failure no longer calls for a restart.
    w.pending = None;
}

/// Held across a recording output's stop; on drop (also when the stop fails) encode failures
/// are no longer that output's (PDOOM-1940).
pub(super) struct StoppingOutput(());

impl Drop for StoppingOutput {
    fn drop(&mut self) {
        watch().active = None;
    }
}

pub(super) fn stopping_output() -> StoppingOutput {
    StoppingOutput(())
}

/// The engine's side (PDOOM-1940): the latest encode failure it has not handled yet.
pub fn take_encode_failure() -> Option<EncodeFailure> {
    watch().pending.take()
}

fn hardware_codec(pref: VideoCodecPreference) -> HardwareCodec {
    match pref {
        VideoCodecPreference::HevcPreferred => HardwareCodec::HEVC,
        VideoCodecPreference::H264Preferred => HardwareCodec::H264,
        VideoCodecPreference::Av1Preferred => HardwareCodec::AV1,
    }
}

fn type_id(t: ObsVideoEncoderType) -> String {
    ObsString::from(t).to_string()
}

/// Debug builds only: `CROWD_CAST_DEBUG_FAIL_ENCODERS=obs_qsv11_hevc,...` makes options with
/// those encoder ids (or option keys, e.g. `default:obs_qsv11_hevc`) fail to start, so the
/// fallback path can be exercised on any machine. Compiled out of release builds.
#[cfg(debug_assertions)]
fn debug_forced_failure(option: &EncoderOption) -> bool {
    let Ok(list) = std::env::var("CROWD_CAST_DEBUG_FAIL_ENCODERS") else {
        return false;
    };
    let key = option.key();
    list.split(',')
        .map(str::trim)
        .any(|x| !x.is_empty() && (x == option.encoder_id() || x == key))
}

/// Build and start one option. Errors carry the same context as the pre-fallback path
/// ("Failed to create recording output" / "Failed to start recording"). A built output
/// that fails to start is released, not left in the OBS context.
fn attempt(
    context: &ObsContext,
    output_path: &Path,
    config: &RecordingConfig,
    option: &EncoderOption,
) -> Result<RecordingOutput> {
    let _window = obs_log::encoder_start_window();
    let mut recording =
        RecordingOutput::new_for_encoder_option(context.clone(), output_path.to_path_buf(), config, option)
            .context("Failed to create recording output")?;

    #[cfg(debug_assertions)]
    if debug_forced_failure(option) {
        recording.release_unstarted(context);
        return Err(anyhow::anyhow!(
            "Failed to start recording: simulated by CROWD_CAST_DEBUG_FAIL_ENCODERS"
        ))
        .context("Failed to start recording");
    }

    match recording.start() {
        Ok(()) => Ok(recording),
        Err(e) => {
            recording.release_unstarted(context);
            Err(e).context("Failed to start recording")
        }
    }
}

/// Windows replacement for `RecordingOutput::new` + `start`, with the encoder fallback chain.
pub(super) fn start_recording_output(
    context: &ObsContext,
    output_path: &Path,
    config: &RecordingConfig,
) -> Result<RecordingOutput> {
    let available: Vec<String> = match context.available_video_encoders() {
        Ok(list) => list
            .into_iter()
            .map(|b| type_id(b.get_encoder_id().clone()))
            .collect(),
        Err(e) => {
            // Cannot plan a chain; do exactly what we did before.
            warn!("Could not list video encoders ({}); starting without fallback", e);
            let mut recording =
                RecordingOutput::new(context.clone(), output_path.to_path_buf(), config)
                    .context("Failed to create recording output")?;
            recording.start().context("Failed to start recording")?;
            return Ok(recording);
        }
    };

    let candidates: Vec<String> = hardware_encoder_candidates(hardware_codec(config.codec_preference))
        .into_iter()
        .map(type_id)
        .collect();
    let default_id = default_pick(&candidates, &available);
    let override_ = OVERRIDE.get().copied().unwrap_or(VideoEncoderOverride::Auto);
    let chain = build_chain(&default_id, &available, override_);
    // Skip options that failed to encode recently, in this process or before a restart
    // (PDOOM-1940). With no failure on record (every working machine) the chain is unchanged.
    let (chain, broken) = {
        let mut w = watch();
        without_failed_encoders(
            chain,
            failed_or_load(&mut w.failed),
            super::dead_windows::unix_now_secs(),
        )
    };
    if !broken.is_empty() {
        if chain == [EncoderOption::X264VeryFast] {
            warn!(
                "Every video encoder option but x264 failed to encode within the last {} days ({:?}); recording with x264 (software)",
                FAILED_ENCODER_TTL_DAYS,
                broken
            );
        } else {
            info!(
                "Skipping video encoder option(s) that failed to encode within the last {} days: {:?}",
                FAILED_ENCODER_TTL_DAYS,
                broken
            );
        }
    }
    let (ordered, skipped) = {
        let st = state();
        (st.order(chain), st.bad_keys())
    };

    let started = Instant::now();
    let total = ordered.len();
    let mut failures: Vec<(EncoderOption, anyhow::Error)> = Vec::new();

    for option in ordered {
        match attempt(context, output_path, config, &option) {
            Ok(recording) => {
                note_output_started(&option);
                let failed_keys: Vec<String> = failures.iter().map(|(o, _)| o.key()).collect();
                state().record_success(&failed_keys, &option.key());
                let elapsed_ms = started.elapsed().as_millis();
                if failures.is_empty() && skipped.is_empty() {
                    info!(
                        "Video encoder started: {} in {} ms",
                        option.describe(),
                        elapsed_ms
                    );
                } else if failures.is_empty() {
                    info!(
                        "Video encoder started: {} in {} ms (kept from an earlier fallback; skipping {:?})",
                        option.describe(),
                        elapsed_ms,
                        skipped
                    );
                } else {
                    let why: Vec<String> = failures
                        .iter()
                        .map(|(o, e)| format!("{}: {:#}", o.describe(), e))
                        .collect();
                    warn!(
                        "Video encoder started: {} after {} failed option(s) in {} ms; fell back from [{}]",
                        option.describe(),
                        failures.len(),
                        elapsed_ms,
                        why.join("; ")
                    );
                }
                return Ok(recording);
            }
            Err(e) => {
                warn!(
                    "Video encoder {} failed to start: {:#}",
                    option.describe(),
                    e
                );
                failures.push((option, e));
            }
        }
    }

    error!(
        "Recording could not start with any of {} video encoder option(s) in {} ms",
        total,
        started.elapsed().as_millis()
    );
    // Same error as the pre-fallback path: the first option's.
    match failures.into_iter().next() {
        Some((_, e)) => Err(e),
        None => Err(anyhow::anyhow!("Failed to start recording")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn hevc_candidates() -> Vec<String> {
        hardware_encoder_candidates(HardwareCodec::HEVC)
            .into_iter()
            .map(type_id)
            .collect()
    }

    fn keys(chain: &[EncoderOption]) -> Vec<String> {
        chain.iter().map(|o| o.key()).collect()
    }

    #[test]
    fn qsv_only_box() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_qsv11_av1", "obs_x264"]);
        let d = default_pick(&hevc_candidates(), &avail);
        assert_eq!(d, "obs_qsv11_hevc");
        let chain = build_chain(&d, &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&[
                "default:obs_qsv11_hevc",
                "qsv_lookahead_off:obs_qsv11_hevc",
                "h264:obs_qsv11_v2",
                "x264_veryfast"
            ])
        );
    }

    #[test]
    fn nvenc_box() {
        let avail = ids(&["obs_nvenc_hevc_tex", "obs_nvenc_h264_tex", "obs_x264"]);
        let d = default_pick(&hevc_candidates(), &avail);
        assert_eq!(d, "obs_nvenc_hevc_tex");
        let chain = build_chain(&d, &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&["default:obs_nvenc_hevc_tex", "h264:obs_nvenc_h264_tex", "x264_veryfast"])
        );
    }

    #[test]
    fn amf_box() {
        let avail = ids(&["h265_texture_amf", "h264_texture_amf", "obs_x264"]);
        let d = default_pick(&hevc_candidates(), &avail);
        assert_eq!(d, "h265_texture_amf");
        let chain = build_chain(&d, &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&["default:h265_texture_amf", "h264:h264_texture_amf", "x264_veryfast"])
        );
    }

    #[test]
    fn hybrid_box_uses_the_default_vendor_only() {
        // NVIDIA dGPU + Intel iGPU: today's pick is NVENC; QSV is not part of its chain.
        let avail = ids(&[
            "obs_nvenc_hevc_tex",
            "obs_nvenc_h264_tex",
            "obs_qsv11_hevc",
            "obs_qsv11_v2",
            "obs_x264",
        ]);
        let d = default_pick(&hevc_candidates(), &avail);
        assert_eq!(d, "obs_nvenc_hevc_tex");
        let chain = build_chain(&d, &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&["default:obs_nvenc_hevc_tex", "h264:obs_nvenc_h264_tex", "x264_veryfast"])
        );
    }

    #[test]
    fn no_hardware_box() {
        let avail = ids(&["obs_x264", "ffmpeg_openh264"]);
        let d = default_pick(&hevc_candidates(), &avail);
        assert_eq!(d, "obs_x264");
        let chain = build_chain(&d, &avail, VideoEncoderOverride::Auto);
        assert_eq!(keys(&chain), ids(&["default:obs_x264", "x264_veryfast"]));
    }

    #[test]
    fn only_a_box_without_hardware_encoders_gets_x264_veryfast() {
        let hardware_boxes = [
            ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]),
            ids(&["obs_nvenc_hevc_tex", "obs_nvenc_h264_tex", "obs_x264"]),
            ids(&["h265_texture_amf", "h264_texture_amf", "obs_x264"]),
            // Only a vendor's software path listed: still not x264, so today's path.
            ids(&["obs_qsv11_hevc_soft", "obs_x264"]),
        ];
        for avail in &hardware_boxes {
            let d = default_pick(&hevc_candidates(), avail);
            assert!(!default_uses_x264_veryfast(&d), "{} keeps today's path", d);
        }
        let d = default_pick(&hevc_candidates(), &ids(&["obs_x264", "ffmpeg_openh264"]));
        assert!(default_uses_x264_veryfast(&d));
        assert_eq!(
            EncoderOption::Default { id: d }.describe(),
            "obs_x264 (veryfast)"
        );
    }

    #[test]
    fn unlisted_vendor_h264_is_skipped() {
        let avail = ids(&["obs_qsv11_hevc", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&[
                "default:obs_qsv11_hevc",
                "qsv_lookahead_off:obs_qsv11_hevc",
                "x264_veryfast"
            ])
        );
    }

    #[test]
    fn h264_default_does_not_repeat_itself() {
        let avail = ids(&["obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_v2", &avail, VideoEncoderOverride::Auto);
        assert_eq!(
            keys(&chain),
            ids(&["default:obs_qsv11_v2", "qsv_lookahead_off:obs_qsv11_v2", "x264_veryfast"])
        );
    }

    #[test]
    fn override_goes_first_then_the_usual_chain() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let x = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::X264);
        assert_eq!(x[0], EncoderOption::X264VeryFast);
        assert_eq!(x.len(), 4, "x264 is not repeated at the end");
        let q = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::QsvH264);
        assert_eq!(
            keys(&q),
            ids(&[
                "h264:obs_qsv11_v2",
                "default:obs_qsv11_hevc",
                "qsv_lookahead_off:obs_qsv11_hevc",
                "x264_veryfast"
            ])
        );
        // qsv_h264 on a machine without QSV is ignored.
        let avail = ids(&["obs_nvenc_hevc_tex", "obs_x264"]);
        let q = build_chain("obs_nvenc_hevc_tex", &avail, VideoEncoderOverride::QsvH264);
        assert_eq!(keys(&q), ids(&["default:obs_nvenc_hevc_tex", "x264_veryfast"]));
    }

    #[test]
    fn chain_is_capped() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::QsvH264);
        assert!(chain.len() > MAX_ATTEMPTS - 1);
        let st = FallbackState::default();
        assert!(st.order(chain).len() <= MAX_ATTEMPTS);
    }

    #[test]
    fn fresh_state_keeps_chain_order() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);
        let st = FallbackState::default();
        assert_eq!(st.order(chain.clone()), chain);
    }

    #[test]
    fn blame_rule_marks_only_options_before_a_later_success() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);
        let mut st = FallbackState::default();

        // Options 1 and 2 failed, option 3 worked.
        st.record_success(
            &ids(&["default:obs_qsv11_hevc", "qsv_lookahead_off:obs_qsv11_hevc"]),
            "h264:obs_qsv11_v2",
        );
        assert_eq!(
            keys(&st.order(chain.clone())),
            ids(&["h264:obs_qsv11_v2", "x264_veryfast"]),
            "segment rotations go straight to the working option"
        );

        // Later the sticky one fails and x264 works: it is blamed, x264 becomes sticky.
        st.record_success(&ids(&["h264:obs_qsv11_v2"]), "x264_veryfast");
        assert_eq!(keys(&st.order(chain.clone())), ids(&["x264_veryfast"]));
    }

    #[test]
    fn total_failure_changes_nothing() {
        // A failure that hits every option never calls record_success, so the state stays
        // fresh and the next start tries today's pick first again.
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);
        let st = FallbackState::default();
        assert_eq!(st.order(chain.clone())[0].key(), "default:obs_qsv11_hevc");
    }

    #[test]
    fn first_option_success_is_sticky_and_blames_nothing() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);
        let mut st = FallbackState::default();
        st.record_success(&[], "default:obs_qsv11_hevc");
        assert_eq!(st.order(chain.clone()), chain);
        assert!(st.bad_keys().is_empty());
    }

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn failed_encoders_round_trip_through_a_file_and_expire_after_7_days() {
        let mut f = FailedEncoders::default();
        assert!(f.insert("default:obs_qsv11_hevc", NOW));
        assert!(f.insert("qsv_lookahead_off:obs_qsv11_hevc", NOW + 60));

        // A scratch file, never the agent's data dir.
        let path = std::env::temp_dir().join(format!(
            "crowd-cast-test-failed-video-encoders-{}",
            std::process::id()
        ));
        store_failed_encoders_at(&path, &f).unwrap();
        let back = load_failed_encoders_at(&path, NOW + 120);
        assert_eq!(back, f);
        assert!(back.has("default:obs_qsv11_hevc", NOW + FAILED_ENCODER_TTL_SECS));
        assert!(!back.has("default:obs_qsv11_hevc", NOW + FAILED_ENCODER_TTL_SECS + 1));
        // Past the TTL, expired lines are dropped at load.
        let later = load_failed_encoders_at(&path, NOW + 61 + FAILED_ENCODER_TTL_SECS);
        assert!(later.entries.is_empty());
        std::fs::remove_file(&path).unwrap();
        // A missing file reads as no failures.
        assert_eq!(load_failed_encoders_at(&path, NOW), FailedEncoders::default());
    }

    #[test]
    fn failed_encoders_parse_drops_malformed_expired_and_far_future_lines() {
        let body = format!(
            "default:obs_qsv11_hevc\t{}\ngarbage\n\t{}\nh264:obs_qsv11_v2\tnot-a-number\nold\t{}\nfuture\t{}\n",
            NOW,
            NOW,
            NOW - FAILED_ENCODER_TTL_SECS - 1,
            NOW + FAILED_ENCODER_TTL_SECS + 1
        );
        let f = FailedEncoders::parse(&body, NOW);
        let mut expected = FailedEncoders::default();
        expected.insert("default:obs_qsv11_hevc", NOW);
        assert_eq!(f, expected);
    }

    #[test]
    fn failed_options_are_skipped_but_x264_never_is() {
        let avail = ids(&["obs_qsv11_hevc", "obs_qsv11_v2", "obs_x264"]);
        let chain = build_chain("obs_qsv11_hevc", &avail, VideoEncoderOverride::Auto);

        // Nothing on record: the chain is exactly today's.
        let (kept, dropped) = without_failed_encoders(chain.clone(), &FailedEncoders::default(), NOW);
        assert_eq!(kept, chain);
        assert!(dropped.is_empty());

        // The field case: QSV HEVC failed to encode, so the next start tries lookahead off.
        let mut f = FailedEncoders::default();
        f.insert("default:obs_qsv11_hevc", NOW);
        let (kept, dropped) = without_failed_encoders(chain.clone(), &f, NOW);
        assert_eq!(
            keys(&kept),
            ids(&["qsv_lookahead_off:obs_qsv11_hevc", "h264:obs_qsv11_v2", "x264_veryfast"])
        );
        assert_eq!(dropped, ids(&["default:obs_qsv11_hevc"]));

        // Everything failed, x264 included: x264 is still kept as the last resort.
        for k in keys(&chain) {
            f.insert(&k, NOW);
        }
        let (kept, _) = without_failed_encoders(chain.clone(), &f, NOW);
        assert_eq!(kept, vec![EncoderOption::X264VeryFast]);

        // After 7 days the hardware encoder is tried again.
        let (kept, dropped) =
            without_failed_encoders(chain.clone(), &f, NOW + FAILED_ENCODER_TTL_SECS + 1);
        assert_eq!(kept, chain);
        assert!(dropped.is_empty());
    }

    #[test]
    fn encode_failure_restarts_at_most_once_per_option() {
        let hevc = EncoderOption::Default {
            id: "obs_qsv11_hevc".to_string(),
        };
        let started = |option: &EncoderOption| {
            Some(ActiveOutput {
                option: option.clone(),
                failure_noted: false,
            })
        };
        let mut f = FailedEncoders::default();

        // No running output (between a stop and the next start): nothing is blamed.
        assert_eq!(attribute_encode_failure(&mut None, &mut f, NOW), None);
        assert_eq!(f, FailedEncoders::default());

        // First failure of an option: blamed and new, so the engine restarts.
        let mut active = started(&hevc);
        assert_eq!(
            attribute_encode_failure(&mut active, &mut f, NOW),
            Some((hevc.clone(), true))
        );
        // The second line libobs logs for the same failure is ignored.
        assert_eq!(attribute_encode_failure(&mut active, &mut f, NOW), None);

        // The same option failing again (another output, within 7 days): not new, no restart.
        let mut active = started(&hevc);
        assert_eq!(
            attribute_encode_failure(&mut active, &mut f, NOW + 3600),
            Some((hevc.clone(), false))
        );

        // A different option is new.
        let x264 = EncoderOption::X264VeryFast;
        let mut active = started(&x264);
        assert_eq!(
            attribute_encode_failure(&mut active, &mut f, NOW + 3600),
            Some((x264, true))
        );

        // Once the 7 days are over, a failure counts as new again.
        let mut active = started(&hevc);
        assert_eq!(
            attribute_encode_failure(&mut active, &mut f, NOW + FAILED_ENCODER_TTL_SECS + 1),
            Some((hevc, true))
        );
    }

    #[test]
    fn encode_failure_lines_are_matched_for_the_video_encoder_only() {
        assert!(is_encode_failure_line("[qsv encoder: 'simple_video'] encode failed"));
        assert!(is_encode_failure_line("Error encoding with encoder 'simple_video'"));
        assert!(!is_encode_failure_line("Error encoding with encoder 'simple_audio'"));
        assert!(!is_encode_failure_line("[qsv encoder: 'simple_video'] settings:"));
        assert!(!is_encode_failure_line("Output 'recording': stopping"));
    }

    #[test]
    fn config_override_parsing() {
        use VideoEncoderOverride::*;
        assert_eq!(parse_video_encoder_override(None), (Auto, false));
        assert_eq!(parse_video_encoder_override(Some("auto")), (Auto, false));
        assert_eq!(parse_video_encoder_override(Some("")), (Auto, false));
        assert_eq!(parse_video_encoder_override(Some("x264")), (X264, false));
        assert_eq!(parse_video_encoder_override(Some(" X264 ")), (X264, false));
        assert_eq!(parse_video_encoder_override(Some("qsv_h264")), (QsvH264, false));
        assert_eq!(parse_video_encoder_override(Some("nvenc")), (Auto, true));
    }

    #[test]
    fn config_field_round_trips_and_defaults_to_none() {
        let cfg: crate::config::Config = toml::from_str("").unwrap();
        assert_eq!(cfg.recording.video_encoder, None);
        // Not written when unset, so existing config files are saved unchanged.
        let out = toml::to_string_pretty(&cfg).unwrap();
        assert!(!out.contains("video_encoder"));

        let cfg: crate::config::Config =
            toml::from_str("[recording]\nvideo_encoder = \"x264\"\n").unwrap();
        assert_eq!(cfg.recording.video_encoder.as_deref(), Some("x264"));
        // An unknown value still parses (and is treated as auto).
        let cfg: crate::config::Config =
            toml::from_str("[recording]\nvideo_encoder = \"bogus\"\n").unwrap();
        assert_eq!(
            parse_video_encoder_override(cfg.recording.video_encoder.as_deref()).0,
            VideoEncoderOverride::Auto
        );
    }
}
