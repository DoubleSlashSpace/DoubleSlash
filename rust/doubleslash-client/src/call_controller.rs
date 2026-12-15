//! Call controller — audio call lifecycle state machine.
//!
//! Coordinates:
//! - Audio engine (CPAL + Opus via doubleslash-opus)
//! - QUIC peer audio sessions
//! - Metrics & voice activity
//!
//! All public methods are synchronous (send over channels); the async driver
//! lives in `run()`. The Qt/QML UI layer signals will be wired in Phase 3
//! via cxx-qt callbacks stored in the `CallController`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::connection_manager::ConnectionCommand;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Stream;
use doubleslash_opus::{
    Application as OpusApp, OpusDecoder, OpusEncoder, DECODER_COMPLEXITY_DEFAULT,
};
use ringbuf::{
    traits::{Consumer, Observer, Producer, Split},
    HeapRb,
};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

// ---------------------------------------------------------------------------
// Audio constants
// ---------------------------------------------------------------------------

pub const SAMPLE_RATE: u32 = 48_000;
/// 20 ms Opus frames.
pub const SAMPLES_PER_FRAME: usize = (SAMPLE_RATE as usize) * 20 / 1000; // 960
/// 5 ms fade window.
pub const FADE_SAMPLES: usize = (SAMPLE_RATE as usize) * 5 / 1000; // 240
pub const DEFAULT_OUTGOING_BITRATE_BPS: u32 = 128_000;
const MIN_OUTGOING_BITRATE_BPS: u32 = 16_000;
const MAX_OUTGOING_BITRATE_BPS: u32 = 192_000;

/// Adaptive jitter-buffer bounds (in 20 ms Opus frames): 2 frames = 40 ms,
/// 12 frames = 240 ms.
const MIN_JITTER_DEPTH: usize = 2;
const MAX_JITTER_DEPTH: usize = 12;
/// Grow the jitter buffer when more than this fraction of recent playout frames
/// were underruns; shrink only when below the low threshold for several ticks.
const JITTER_GROW_RATIO: f64 = 0.05;
const JITTER_SHRINK_RATIO: f64 = 0.005;
const JITTER_SHRINK_STREAK: u32 = 5;
/// Longest run of empty playout slots still counted as underruns once a peer's
/// audio resumes.
///
/// A started peer's queue running dry is either a frame arriving late or the
/// sender going quiet — push-to-talk released, muted — and the two look
/// identical at the slot. Counting every one as an underrun made each
/// push-to-talk release read as ~27 underruns: the listener cut its own bitrate
/// and grew its jitter buffer after every sentence someone else finished, and
/// never recovered while the conversation went on. A gap the deepest buffer
/// could have covered is late audio; anything longer is a speaker who stopped.
const MAX_UNDERRUN_GAP_FRAMES: u32 = MAX_JITTER_DEPTH as u32;
/// How many recent sender seqs to remember per room peer when suppressing the
/// duplicate frames multi-homing delivers. 256 frames is ~5 s at 50 fps —
/// comfortably longer than the deepest jitter queue, so a late duplicate is
/// still recognised after its original has been played out.
const ROOM_AUDIO_SEQ_WINDOW: usize = 256;

/// One playout tick of voice: each peer with its next frame, or `None` where
/// Opus should conceal.
type VoiceSlots = Vec<(String, Option<Vec<u8>>)>;

/// Preserve the first 40 ms of concealment for network jitter, then fade
/// predictions over 60 ms if a release was abrupt or its tail was lost.
/// Keep decoding throughout so the next real packet has normal Opus state.
fn fade_voice_concealment(pcm: &mut [i16; SAMPLES_PER_FRAME], dry_slots: u32) {
    match dry_slots {
        0..=2 => {}
        3..=5 => {
            let length = 3 * SAMPLES_PER_FRAME;
            let offset = (dry_slots as usize - 3) * SAMPLES_PER_FRAME;
            for (i, sample) in pcm.iter_mut().enumerate() {
                let remaining = length - offset - i - 1;
                *sample = (i32::from(*sample) * remaining as i32 / length as i32) as i16;
            }
        }
        _ => pcm.fill(0),
    }
}

/// Room ABR: only treat underruns above this window ratio as congestion. Higher
/// than the jitter shrink threshold so sporadic PLC across several speakers
/// does not pin the loss EMA in the mid band.
const ROOM_ABR_UNDERRUN_SIGNAL_PCT: f32 = 1.0;

// ---------------------------------------------------------------------------
// Audio pipeline
// ---------------------------------------------------------------------------

/// Live CPAL streams + Opus codec. Dropped when a call ends.
///
/// `cpal::Stream` is `Send` but `!Sync`; we assert `Send` here because the
/// pipeline is always owned and accessed from a single tokio task.
/// Upper bound on per-peer volume, matching the existing input/output gain
/// range (100 = unity, so this allows a 2x boost for quiet participants).
const MAX_PEER_VOLUME_PCT: u32 = 200;

/// One listener's local playback preferences for one peer.
///
/// "Local" is the whole point: this never leaves the machine and the muted peer
/// is not told, unlike the self-mute that rides the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeerMix {
    /// Muted for this listener only.
    muted: bool,
    /// Playback volume percentage; 100 is unity.
    volume_pct: u32,
}

impl Default for PeerMix {
    fn default() -> Self {
        Self {
            muted: false,
            volume_pct: 100,
        }
    }
}

struct AudioPipeline {
    /// Keep streams alive — dropped here when the call ends.
    _capture_stream: Stream,
    _playback_stream: Stream,
    /// Push decoded PCM frames into the CPAL playback ring buffer.
    playback_prod: ringbuf::HeapProd<i16>,
    /// Mute flag shared with the capture callback.
    muted: Arc<AtomicBool>,
    /// Noise gate strength (0=off, 1=mild, 2=moderate, 3=aggressive, 4=max).
    /// Shared with the capture callback so it can be updated mid-call.
    noise_strength: Arc<AtomicU32>,
    /// Outgoing Opus bitrate in bits per second. Shared with the capture callback.
    outgoing_bitrate_bps: Arc<AtomicU32>,
    /// Input gain 0–200 (100 = unity). Shared with the capture callback.
    input_gain: Arc<AtomicU32>,
    /// Output gain 0–200 (100 = unity). Applied in push_inbound.
    output_gain: Arc<AtomicU32>,
    /// Per-peer Opus decoders (lazily created on first inbound frame).
    decoders: HashMap<String, OpusDecoder>,
    /// Complexity installed on every decoder, 0–10. 5 turns Deep PLC on.
    decoder_complexity: i32,
    /// Listener-local playback preferences per peer ("mute for me", volume).
    ///
    /// A plain field rather than an `Arc<Mutex<_>>` because the pipeline is
    /// owned exclusively by the CallController task — unlike the atomics above,
    /// which exist only because the cpal capture callback runs on a device
    /// thread. Absent entries mean "no preference".
    peer_mix: HashMap<String, PeerMix>,
    /// Per-peer level and mute for *content* audio, separate from voice.
    ///
    /// Separate because that is the point of the split: a listener needs to be
    /// able to turn down a loud game without losing the person talking over it.
    content_mix: HashMap<String, PeerMix>,
    /// Peers whose video this listener currently has open — expanded in the
    /// region or popped out. Content audio from anyone else is silent; see
    /// [`resolve_mix_gain`].
    content_viewers: HashSet<String>,
    /// Far-end (played) 48 kHz mono reference fed to the capture-side echo
    /// canceller. `None` unless the `aec` feature is active. The mixed playback
    /// frame is tee'd here in `mix_and_play`; the capture closure pops it.
    aec_ref_prod: Option<ringbuf::HeapProd<f32>>,
    /// V12: Expected packet-loss percentage shared with the capture callback so
    /// `set_packet_loss_perc` can be called on each Opus frame when the value
    /// changes without locking the encoder.
    fec_loss_pct: Arc<AtomicU32>,
    /// V9: Exponential moving average of playback ring fill ratio (0.0–1.0).
    /// Used to detect and correct sustained positive clock drift (timer fires
    /// faster than the device drains).
    ring_fill_ema: f32,
    /// V10: PRNG seed for comfort-noise generation; advanced per CNG sample.
    cng_seed: u32,
    /// Console-default endpoint ids recorded when this pipeline opened, for
    /// the sides that were following the OS default. Compared on a default
    /// change so a no-op notification does not tear the streams down.
    opened_defaults: crate::audio_devices::DefaultEndpointIds,
}

/// TTS inject ring, owned by the capture callback.
struct SpeakCapture {
    cons: ringbuf::HeapCons<i16>,
    agent_voice: Arc<AtomicBool>,
    agent_speaking: Arc<AtomicBool>,
}

/// Capture-side echo-cancellation state, owned by the capture callback closure.
/// Present only when the `aec` feature is active.
struct AecState {
    canceller: crate::aec::EchoCanceller,
    /// Consumer of the far-end reference produced by playback (`aec_ref_prod`).
    ref_cons: ringbuf::HeapCons<f32>,
    /// Reused scratch buffer for one frame of reference samples.
    ref_buf: Vec<f32>,
}

// CPAL Stream is Send but !Sync; OpusDecoder wraps a raw pointer and is
// also !Sync. The pipeline is exclusively owned and accessed from the single
// CallController tokio task, so both Send and Sync are safe to assert here.
unsafe impl Send for AudioPipeline {}
unsafe impl Sync for AudioPipeline {}

/// Look up a CPAL device by name, falling back to the host default when the
/// name is empty or no device matches.  `kind` is "input" or "output" — used
/// only for the diagnostic log line.
fn resolve_cpal_device(
    host: &cpal::Host,
    name: Option<&str>,
    kind: &str,
) -> anyhow::Result<cpal::Device> {
    let trimmed = crate::audio_devices::owned_device_selection(name.map(|s| s.to_string()));
    if let Some(target) = trimmed {
        let iter_res = if kind == "input" {
            host.input_devices().map(|it| it.collect::<Vec<_>>())
        } else {
            host.output_devices().map(|it| it.collect::<Vec<_>>())
        };
        if let Ok(devs) = iter_res {
            for d in devs {
                if let Ok(n) = d.name() {
                    if n == target {
                        info!("Audio {kind} device: matched '{}' by name", target);
                        return Ok(d);
                    }
                }
            }
            warn!(
                "Audio {kind} device '{}' not found — falling back to system default",
                target
            );
        }
    }
    let dev = if kind == "input" {
        host.default_input_device()
    } else {
        host.default_output_device()
    };
    dev.ok_or_else(|| anyhow::anyhow!("No default audio {kind} device"))
}

fn apply_encoder_bitrate(
    encoder: &mut OpusEncoder,
    bitrate_bps: &Arc<AtomicU32>,
    current_bitrate_bps: &mut u32,
) {
    let desired = bitrate_bps
        .load(Ordering::Relaxed)
        .clamp(MIN_OUTGOING_BITRATE_BPS, MAX_OUTGOING_BITRATE_BPS);
    if desired == *current_bitrate_bps {
        return;
    }
    match encoder.set_bitrate(desired as i32) {
        Ok(()) => {
            *current_bitrate_bps = desired;
            debug!("Applied outgoing Opus bitrate: {desired} bps");
        }
        Err(e) => warn!("Failed to apply outgoing Opus bitrate {desired}: {e}"),
    }
}

/// V12: Update the Opus encoder's packet-loss hint from the shared atomic.
/// Called once per capture callback alongside `apply_encoder_bitrate`.
fn apply_encoder_fec_loss(
    encoder: &mut OpusEncoder,
    loss_arc: &Arc<AtomicU32>,
    current_pct: &mut u8,
) {
    let desired = loss_arc.load(Ordering::Relaxed).clamp(0, 50) as u8;
    if desired == *current_pct {
        return;
    }
    match encoder.set_packet_loss_perc(desired) {
        Ok(()) => {
            *current_pct = desired;
            debug!("Applied FEC packet-loss hint: {desired}%");
        }
        Err(e) => warn!("Failed to apply FEC packet-loss hint {desired}%: {e}"),
    }
}

impl AudioPipeline {
    /// Open CPAL I/O devices and start audio capture + playback.
    ///
    /// `input_device_name` / `output_device_name` are the user's selected
    /// device names from the settings page.  An empty / `None` value falls
    /// back to the host's default device.
    ///
    /// Returns `(pipeline, encoded_rx, speaking_rx)` where `encoded_rx` yields
    /// outbound Opus frames and `speaking_rx` yields speaking-state booleans
    /// derived from an inline RMS energy VAD on each 20 ms capture frame.
    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn start(
        start_muted: bool,
        input_device_name: Option<&str>,
        output_device_name: Option<&str>,
        initial_input_vol: u32,
        initial_output_vol: u32,
        initial_noise_idx: u32,
        outgoing_bitrate_bps: u32,
        decoder_complexity: i32,
        agent_voice: Arc<AtomicBool>,
        agent_speaking: Arc<AtomicBool>,
    ) -> anyhow::Result<(
        Self,
        mpsc::Receiver<Vec<u8>>,
        tokio::sync::mpsc::UnboundedReceiver<bool>,
        tokio::sync::mpsc::UnboundedReceiver<f32>,
        ringbuf::HeapProd<i16>,
    )> {
        let host = cpal::default_host();

        let follow_input =
            crate::audio_devices::owned_device_selection(input_device_name.map(|s| s.to_string()))
                .is_none();
        let follow_output =
            crate::audio_devices::owned_device_selection(output_device_name.map(|s| s.to_string()))
                .is_none();
        let defaults = crate::audio_devices::query_default_endpoint_ids();
        let opened_defaults = crate::audio_devices::DefaultEndpointIds {
            input: if follow_input { defaults.input } else { None },
            output: if follow_output { defaults.output } else { None },
        };

        let input_dev = resolve_cpal_device(&host, input_device_name, "input")?;
        let output_dev = resolve_cpal_device(&host, output_device_name, "output")?;

        // Query device default configs. On Windows (WASAPI shared mode) and
        // most CoreAudio devices, build_*_stream will refuse any config that
        // doesn't match the device default — so we must adopt the device's
        // native sample-rate and channel-count and resample / mix in software.
        let input_default = input_dev
            .default_input_config()
            .map_err(|e| anyhow::anyhow!("Query default input config: {e}"))?;
        let output_default = output_dev
            .default_output_config()
            .map_err(|e| anyhow::anyhow!("Query default output config: {e}"))?;
        let in_sr = input_default.sample_rate().0;
        let in_ch = input_default.channels() as usize;
        let out_sr = output_default.sample_rate().0;
        let out_ch = output_default.channels() as usize;
        let in_sample_fmt = input_default.sample_format();
        let out_sample_fmt = output_default.sample_format();
        info!(
            "Audio devices: input={}Hz x{} ({:?}), output={}Hz x{} ({:?})",
            in_sr, in_ch, in_sample_fmt, out_sr, out_ch, out_sample_fmt
        );
        let input_cfg = cpal::StreamConfig {
            channels: input_default.channels(),
            sample_rate: input_default.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        let output_cfg = cpal::StreamConfig {
            channels: output_default.channels(),
            sample_rate: output_default.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };

        // -- Capture side -----------------------------------------------
        let muted = Arc::new(AtomicBool::new(start_muted));
        let muted_cap = Arc::clone(&muted);

        let noise_strength_arc = Arc::new(AtomicU32::new(initial_noise_idx.min(4)));
        let noise_strength_cap = Arc::clone(&noise_strength_arc);
        let input_gain_arc = Arc::new(AtomicU32::new(initial_input_vol.min(200)));
        let input_gain_cap = Arc::clone(&input_gain_arc);
        let output_gain_arc = Arc::new(AtomicU32::new(initial_output_vol.min(200)));
        let mut noise_floor_rms: f32 = 100.0;
        let outgoing_bitrate_bps =
            outgoing_bitrate_bps.clamp(MIN_OUTGOING_BITRATE_BPS, MAX_OUTGOING_BITRATE_BPS);
        let bitrate_arc = Arc::new(AtomicU32::new(outgoing_bitrate_bps));

        let mut encoder = OpusEncoder::new(48_000, 1, OpusApp::Voip)
            .map_err(|e| anyhow::anyhow!("Opus encoder init: {e}"))?;
        encoder
            .set_bitrate(outgoing_bitrate_bps as i32)
            .map_err(|e| anyhow::anyhow!("Set bitrate: {e}"))?;
        encoder
            .set_inband_fec(true)
            .map_err(|e| anyhow::anyhow!("Set inband FEC: {e}"))?;
        encoder
            .set_packet_loss_perc(10)
            .map_err(|e| anyhow::anyhow!("Set packet loss perc: {e}"))?;
        encoder
            .set_dtx(true)
            .map_err(|e| anyhow::anyhow!("Set DTX: {e}"))?;
        // Enable DRED: 10 × 10 ms frames = 100 ms redundancy depth.
        // Non-fatal: OPUS_UNIMPLEMENTED is returned if the weights were not
        // loaded (dnn feature disabled) or this libopus build lacks DRED.
        if let Err(e) = encoder.set_dred_duration_ms(100) {
            warn!("DRED duration not set (DRED may be unavailable): {e}");
        }

        let (encoded_tx, encoded_rx) = mpsc::channel::<Vec<u8>>(128);
        let mut output = VoiceOutput::new(encoded_tx, in_sr);
        let (speaking_tx, speaking_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
        let (level_tx, level_rx) = tokio::sync::mpsc::unbounded_channel::<f32>();
        let mut capture_accum: Vec<i16> = Vec::with_capacity(SAMPLES_PER_FRAME * 2);
        let speak_rb = HeapRb::<i16>::new(SAMPLE_RATE as usize * 12);
        let (speak_prod, speak_cons) = speak_rb.split();
        let mut speak = SpeakCapture {
            cons: speak_cons,
            agent_voice,
            agent_speaking,
        };

        // Inline VAD parameters (RMS on i16 PCM)
        const VAD_THRESHOLD: f32 = 500.0; // ~-36 dBFS relative to 32767
        const VAD_ATTACK_FRAMES: u32 = 2; // 40 ms onset
        const VAD_RELEASE_FRAMES: u32 = 15; // 300 ms hold-off
        let mut vad_speaking = false;
        let mut vad_above_count = 0u32;
        let mut vad_below_count = 0u32;

        // Resampler state for in_sr → 48 kHz mono (linear interpolation).
        let mut resamp_prev: f32 = 0.0;
        let mut resamp_phase: f64 = 0.0; // fractional source-sample position [0,1)
        let resamp_ratio: f64 = in_sr as f64 / SAMPLE_RATE as f64;

        // V12: Packet-loss hint shared between the capture callback (encoder)
        // and the call controller (receives transport stats).
        let fec_loss_arc = Arc::new(AtomicU32::new(10));

        // Echo cancellation (off unless built with the `aec` feature). The
        // far-end reference ring decouples the playback and capture callbacks;
        // the capture-side canceller models the speaker→mic echo path and
        // subtracts it from each captured frame before encoding.
        let (aec_ref_prod, mut aec_state): (Option<ringbuf::HeapProd<f32>>, Option<AecState>) =
            if cfg!(feature = "aec") {
                let ring: HeapRb<f32> = HeapRb::new(SAMPLES_PER_FRAME * 8);
                let (prod, cons) = ring.split();
                (
                    Some(prod),
                    Some(AecState {
                        canceller: crate::aec::EchoCanceller::new(crate::aec::DEFAULT_TAPS),
                        ref_cons: cons,
                        ref_buf: Vec::with_capacity(SAMPLES_PER_FRAME),
                    }),
                )
            } else {
                (None, None)
            };

        let capture_stream = match in_sample_fmt {
            cpal::SampleFormat::F32 => {
                let bitrate_cap = Arc::clone(&bitrate_arc);
                let fec_loss_cap = Arc::clone(&fec_loss_arc);
                let mut encoder_bitrate_bps = outgoing_bitrate_bps;
                let mut encoder_fec_loss_pct: u8 = 10;
                input_dev
                    .build_input_stream(
                        &input_cfg,
                        move |data: &[f32], _info: &cpal::InputCallbackInfo| {
                            apply_encoder_bitrate(
                                &mut encoder,
                                &bitrate_cap,
                                &mut encoder_bitrate_bps,
                            );
                            apply_encoder_fec_loss(
                                &mut encoder,
                                &fec_loss_cap,
                                &mut encoder_fec_loss_pct,
                            );
                            let ns = noise_strength_cap.load(Ordering::Relaxed);
                            let ig = input_gain_cap.load(Ordering::Relaxed) as f32 / 100.0;
                            capture_callback_f32(
                                data,
                                in_ch,
                                &muted_cap,
                                &mut capture_accum,
                                &mut resamp_prev,
                                &mut resamp_phase,
                                resamp_ratio,
                                &mut vad_speaking,
                                &mut vad_above_count,
                                &mut vad_below_count,
                                VAD_THRESHOLD,
                                VAD_ATTACK_FRAMES,
                                VAD_RELEASE_FRAMES,
                                &speaking_tx,
                                &level_tx,
                                &mut encoder,
                                &mut output,
                                &mut noise_floor_rms,
                                ns,
                                ig,
                                aec_state.as_mut(),
                                &mut speak,
                            );
                        },
                        |err| warn!("Capture stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build capture stream (f32): {e}"))?
            }
            cpal::SampleFormat::I16 => {
                let bitrate_cap = Arc::clone(&bitrate_arc);
                let fec_loss_cap = Arc::clone(&fec_loss_arc);
                let mut encoder_bitrate_bps = outgoing_bitrate_bps;
                let mut encoder_fec_loss_pct: u8 = 10;
                input_dev
                    .build_input_stream(
                        &input_cfg,
                        move |data: &[i16], _info: &cpal::InputCallbackInfo| {
                            apply_encoder_bitrate(
                                &mut encoder,
                                &bitrate_cap,
                                &mut encoder_bitrate_bps,
                            );
                            apply_encoder_fec_loss(
                                &mut encoder,
                                &fec_loss_cap,
                                &mut encoder_fec_loss_pct,
                            );
                            let ns = noise_strength_cap.load(Ordering::Relaxed);
                            let ig = input_gain_cap.load(Ordering::Relaxed) as f32 / 100.0;
                            capture_callback_i16(
                                data,
                                in_ch,
                                &muted_cap,
                                &mut capture_accum,
                                &mut resamp_prev,
                                &mut resamp_phase,
                                resamp_ratio,
                                &mut vad_speaking,
                                &mut vad_above_count,
                                &mut vad_below_count,
                                VAD_THRESHOLD,
                                VAD_ATTACK_FRAMES,
                                VAD_RELEASE_FRAMES,
                                &speaking_tx,
                                &level_tx,
                                &mut encoder,
                                &mut output,
                                &mut noise_floor_rms,
                                ns,
                                ig,
                                aec_state.as_mut(),
                                &mut speak,
                            );
                        },
                        |err| warn!("Capture stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build capture stream (i16): {e}"))?
            }
            cpal::SampleFormat::U16 => {
                let bitrate_cap = Arc::clone(&bitrate_arc);
                let fec_loss_cap = Arc::clone(&fec_loss_arc);
                let mut encoder_bitrate_bps = outgoing_bitrate_bps;
                let mut encoder_fec_loss_pct: u8 = 10;
                input_dev
                    .build_input_stream(
                        &input_cfg,
                        move |data: &[u16], _info: &cpal::InputCallbackInfo| {
                            apply_encoder_bitrate(
                                &mut encoder,
                                &bitrate_cap,
                                &mut encoder_bitrate_bps,
                            );
                            apply_encoder_fec_loss(
                                &mut encoder,
                                &fec_loss_cap,
                                &mut encoder_fec_loss_pct,
                            );
                            let ns = noise_strength_cap.load(Ordering::Relaxed);
                            let ig = input_gain_cap.load(Ordering::Relaxed) as f32 / 100.0;
                            capture_callback_u16(
                                data,
                                in_ch,
                                &muted_cap,
                                &mut capture_accum,
                                &mut resamp_prev,
                                &mut resamp_phase,
                                resamp_ratio,
                                &mut vad_speaking,
                                &mut vad_above_count,
                                &mut vad_below_count,
                                VAD_THRESHOLD,
                                VAD_ATTACK_FRAMES,
                                VAD_RELEASE_FRAMES,
                                &speaking_tx,
                                &level_tx,
                                &mut encoder,
                                &mut output,
                                &mut noise_floor_rms,
                                ns,
                                ig,
                                aec_state.as_mut(),
                                &mut speak,
                            );
                        },
                        |err| warn!("Capture stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build capture stream (u16): {e}"))?
            }
            other => {
                return Err(anyhow::anyhow!(
                    "Unsupported input sample format: {other:?}"
                ))
            }
        };
        capture_stream
            .play()
            .map_err(|e| anyhow::anyhow!("Start capture: {e}"))?;

        // -- Playback side -----------------------------------------------
        const RING_FRAMES: usize = 50; // ~1 s of audio at 48 kHz / 960 spp
        let ring: HeapRb<i16> = HeapRb::new(RING_FRAMES * SAMPLES_PER_FRAME);
        let (playback_prod, mut playback_cons) = ring.split();

        // Resampler state for 48 kHz mono → out_sr (linear interpolation).
        let mut pb_prev: f32 = 0.0;
        let mut pb_next: f32 = 0.0;
        let mut pb_phase: f64 = 1.0; // start by pulling a fresh source sample
        let pb_ratio: f64 = SAMPLE_RATE as f64 / out_sr as f64;

        let build_output_with = |sample_fmt: cpal::SampleFormat| -> anyhow::Result<Stream> {
            match sample_fmt {
                cpal::SampleFormat::F32 => output_dev
                    .build_output_stream(
                        &output_cfg,
                        move |data: &mut [f32], _info: &cpal::OutputCallbackInfo| {
                            playback_callback_f32(
                                data,
                                out_ch,
                                &mut playback_cons,
                                &mut pb_prev,
                                &mut pb_next,
                                &mut pb_phase,
                                pb_ratio,
                            );
                        },
                        |err| warn!("Playback stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build playback stream (f32): {e}")),
                cpal::SampleFormat::I16 => output_dev
                    .build_output_stream(
                        &output_cfg,
                        move |data: &mut [i16], _info: &cpal::OutputCallbackInfo| {
                            playback_callback_i16(
                                data,
                                out_ch,
                                &mut playback_cons,
                                &mut pb_prev,
                                &mut pb_next,
                                &mut pb_phase,
                                pb_ratio,
                            );
                        },
                        |err| warn!("Playback stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build playback stream (i16): {e}")),
                cpal::SampleFormat::U16 => output_dev
                    .build_output_stream(
                        &output_cfg,
                        move |data: &mut [u16], _info: &cpal::OutputCallbackInfo| {
                            playback_callback_u16(
                                data,
                                out_ch,
                                &mut playback_cons,
                                &mut pb_prev,
                                &mut pb_next,
                                &mut pb_phase,
                                pb_ratio,
                            );
                        },
                        |err| warn!("Playback stream error: {err}"),
                        None,
                    )
                    .map_err(|e| anyhow::anyhow!("Build playback stream (u16): {e}")),
                other => Err(anyhow::anyhow!(
                    "Unsupported output sample format: {other:?}"
                )),
            }
        };
        let playback_stream = build_output_with(out_sample_fmt)?;
        playback_stream
            .play()
            .map_err(|e| anyhow::anyhow!("Start playback: {e}"))?;

        Ok((
            AudioPipeline {
                _capture_stream: capture_stream,
                _playback_stream: playback_stream,
                playback_prod,
                muted,
                noise_strength: noise_strength_arc,
                outgoing_bitrate_bps: bitrate_arc,
                input_gain: input_gain_arc,
                output_gain: output_gain_arc,
                decoders: HashMap::new(),
                decoder_complexity: decoder_complexity.clamp(0, 10),
                peer_mix: HashMap::new(),
                content_mix: HashMap::new(),
                content_viewers: HashSet::new(),
                aec_ref_prod,
                fec_loss_pct: fec_loss_arc,
                ring_fill_ema: 0.0,
                cng_seed: 0xDEAD_BEEF,
                opened_defaults,
            },
            encoded_rx,
            speaking_rx,
            level_rx,
            speak_prod,
        ))
    }

    /// Decode one inbound Opus frame (or run PLC when `opus_data` is `None`)
    /// for `peer_id`, **without** touching the playback ring. Returns the
    /// decoded PCM, the sample count, and the normalised RMS level (0.0–1.0).
    ///
    /// Separating decode from playout lets [`Self::mix_and_play`] sum several
    /// peers into one frame before a single push — pushing each peer's PCM
    /// directly would concatenate (not overlay) simultaneous speakers.
    ///
    /// Pass `opus_data = None` to trigger Opus PLC (packet loss concealment)
    /// for a missing frame without corrupting the decoder state.
    fn decode_peer(
        &mut self,
        peer_id: &str,
        opus_data: Option<&[u8]>,
        dry_slots: u32,
    ) -> Option<([i16; SAMPLES_PER_FRAME], usize, f32)> {
        if !self.decoders.contains_key(peer_id) {
            let Ok(dec) = OpusDecoder::with_complexity(48_000, 1, self.decoder_complexity) else {
                tracing::error!("Opus decoder init failed for peer {peer_id}");
                return None;
            };
            self.decoders.insert(peer_id.to_owned(), dec);
        }
        let decoder = self.decoders.get_mut(peer_id)?;
        let mut pcm = [0i16; SAMPLES_PER_FRAME];
        match decoder.decode(opus_data, &mut pcm, false) {
            Ok(n) => {
                // V10: Comfort-noise generation after extended DTX silence.
                // Opus PLC fades to near-silence after ~400 ms. Once the output
                // is effectively silent (-66 dBFS RMS), add low-level white
                // noise so the listener perceives a live connection rather than
                // digital black. Only applied to PLC frames (opus_data == None).
                if opus_data.is_none() && n > 0 {
                    let sum_sq: f64 = pcm[..n].iter().map(|&s| (s as f64).powi(2)).sum::<f64>();
                    if sum_sq / (n as f64) < (20.0_f64).powi(2) {
                        // RMS < 20 ≈ −64 dBFS: Opus has fully faded to silence.
                        // Inject noise at ≈−66 dBFS (±16 peak i16).
                        for s in &mut pcm[..n] {
                            self.cng_seed ^= self.cng_seed << 13;
                            self.cng_seed ^= self.cng_seed >> 17;
                            self.cng_seed ^= self.cng_seed << 5;
                            *s = s.saturating_add((self.cng_seed as i32 >> 27) as i16);
                        }
                    }
                }

                if dry_slots > 0 {
                    fade_voice_concealment(&mut pcm, dry_slots);
                }
                // Compute RMS from decoded PCM (i16 → normalised float),
                // then apply the same dB-scale used for the local mic capture
                // so remote levels have comparable visual weight on the ring.
                let sum_sq: f64 = pcm[..n].iter().map(|&s| (s as f64 / 32768.0).powi(2)).sum();
                let rms = (sum_sq / n.max(1) as f64).sqrt() as f32;
                let level_norm: f32 = if rms < 1e-6 {
                    0.0
                } else {
                    let db = 20.0_f32 * rms.log10();
                    ((db + 60.0) / 60.0).clamp(0.0, 1.0)
                };
                Some((pcm, n, level_norm))
            }
            Err(e) => {
                warn!("Opus decode error from {peer_id}: {e}");
                None
            }
        }
    }

    /// Decode a single inbound frame and push it straight to playback. Used by
    /// the mic-test loopback, where there is exactly one source. Returns the
    /// normalised RMS level. Multi-party room playout uses [`Self::mix_and_play`].
    fn push_inbound(&mut self, peer_id: &str, opus_data: Option<&[u8]>) -> f32 {
        let Some((pcm, n, level)) = self.decode_peer(peer_id, opus_data, 0) else {
            return 0.0;
        };
        // Apply output gain and push the whole frame atomically. Drop the
        // entire frame if the ring is too full to avoid corrupting partial
        // frames with individual-sample drops.
        let gain = self.output_gain.load(Ordering::Relaxed) as f32 / 100.0;
        if self.playback_prod.vacant_len() >= n {
            for &s in &pcm[..n] {
                let gained = (s as f32 * gain).clamp(-32768.0, 32767.0) as i16;
                let _ = self.playback_prod.try_push(gained);
            }
        } else {
            debug!("Playback ring full — dropping frame from {peer_id}");
        }
        level
    }

    /// Decode every active peer's frame for this 20 ms tick, **sum** them into
    /// one mix buffer, clamp, and push a single mixed frame to the playback
    /// ring. Returns each peer's normalised level for UI metering.
    ///
    /// This is the multi-party playout path. Pushing each peer's PCM separately
    /// would concatenate (not overlay) simultaneous speakers — the ring would
    /// fill at N× the drain rate, time-compressing audio and then dropping
    /// frames. Accumulation uses `i32` so summed peaks can't wrap before the
    /// final clamp. (A soft limiter would be gentler than the hard clamp when
    /// many loud speakers overlap; clamp matches the prior single-source
    /// behaviour and is a safe first step.)
    #[allow(clippy::type_complexity)]
    fn mix_and_play(
        &mut self,
        frames: &[(String, Option<Vec<u8>>)],
        voice_gaps: &HashMap<String, u32>,
        mut listen: Option<&mut crate::agent_voice::UtteranceCollector>,
    ) -> (Vec<(String, f32)>, Vec<(String, Vec<i16>)>) {
        let mut decoded: Vec<(usize, [i16; SAMPLES_PER_FRAME])> = Vec::with_capacity(frames.len());
        let mut levels = Vec::with_capacity(frames.len());
        let mut finished = Vec::new();
        for (peer_id, opus) in frames {
            let dry_slots = if opus.is_none() && !is_content_decoder_key(peer_id) {
                voice_gaps.get(peer_id).copied().unwrap_or_default()
            } else {
                0
            };
            let Some((pcm, n, level)) = self.decode_peer(peer_id, opus.as_deref(), dry_slots)
            else {
                continue;
            };
            if let Some(col) = listen.as_deref_mut() {
                if opus.is_some() && !is_content_decoder_key(peer_id) {
                    if let Some(utt) = col.push(peer_id, &pcm[..n]) {
                        finished.push((peer_id.clone(), utt));
                    }
                }
            }
            decoded.push((n, pcm));
            levels.push((peer_id.clone(), level));
        }
        if !decoded.is_empty() {
            let gain = self.output_gain.load(Ordering::Relaxed) as f32 / 100.0;
            let slices: Vec<(&[i16], f32)> = decoded
                .iter()
                .zip(levels.iter())
                .map(|((n, pcm), (peer_id, _))| (&pcm[..*n], self.peer_gain(peer_id)))
                .collect();
            let mixed = mix_pcm_frames(&slices, gain);

            // V9: Track ring fill ratio via EMA to detect sustained positive
            // clock drift (tokio 20 ms timer fires faster than the CPAL device
            // drains, causing the ring to fill steadily).
            let ring_fill = self.playback_prod.occupied_len();
            let capacity = self.playback_prod.capacity().get();
            self.ring_fill_ema =
                self.ring_fill_ema * 0.985 + (ring_fill as f32 / capacity as f32) * 0.015;
            // When the EMA exceeds 65 % of capacity, skip this push to allow
            // the device callback to drain the backlog. A single skipped frame
            // (20 ms gap) is far less disruptive than an unpredictable hard
            // drop once the ring overflows completely.
            if self.ring_fill_ema > 0.65 {
                debug!(
                    "Playout drift: ring EMA {:.0}% full — skipping push",
                    self.ring_fill_ema * 100.0
                );
                return (levels, finished);
            }

            // Tee the far-end (what's about to play) into the echo canceller's
            // reference ring so the capture side can subtract it from the mic.
            // No-op unless the `aec` feature created the ring.
            if let Some(prod) = &mut self.aec_ref_prod {
                for &s in &mixed {
                    let _ = prod.try_push(s as f32 / 32_768.0);
                }
            }
            // Push the whole mixed frame atomically, or drop it, to avoid
            // emitting a partial frame when the ring is nearly full.
            if self.playback_prod.vacant_len() >= mixed.len() {
                for &s in &mixed {
                    let _ = self.playback_prod.try_push(s);
                }
            } else {
                debug!(
                    "Playback ring full — dropping mixed frame ({} peers)",
                    levels.len()
                );
            }
        }
        (levels, finished)
    }

    /// Free a peer's Opus decoder when they leave the call/room. Without this
    /// the `decoders` map grows for every distinct peer ever heard — an
    /// unbounded leak in long-lived, high-churn public rooms.
    fn drop_decoder(&mut self, peer_id: &str) {
        self.decoders.remove(peer_id);
    }

    /// Playback gain for one peer, from the listener's local preferences.
    ///
    /// Absent means "no preference": full volume, unmuted. Muting yields 0.0
    /// rather than skipping the decode — see [`Self::set_peer_muted`].
    fn peer_gain(&self, peer_id: &str) -> f32 {
        resolve_mix_gain(
            peer_id,
            &self.peer_mix,
            &self.content_mix,
            &self.content_viewers,
        )
    }

    /// Replace the set of peers whose video this listener has open.
    ///
    /// A whole set rather than per-peer toggles: the UI knows which tiles are
    /// open and can say so idempotently, whereas a stream of add/remove events
    /// leaves audio playing forever if one removal is ever missed.
    fn set_content_viewers(&mut self, peers: &[String]) {
        self.content_viewers = peers.iter().cloned().collect();
    }

    /// Mute or unmute one peer's *content* audio, leaving their voice alone.
    fn set_content_muted(&mut self, peer_id: &str, muted: bool) {
        self.content_mix
            .entry(peer_id.to_owned())
            .or_default()
            .muted = muted;
    }

    /// Set one peer's content-audio level (0–200, 100 = unity).
    fn set_content_volume(&mut self, peer_id: &str, pct: u32) {
        self.content_mix
            .entry(peer_id.to_owned())
            .or_default()
            .volume_pct = pct.min(200);
    }

    /// Mute or unmute one peer **for this listener only**.
    ///
    /// The peer is still decoded while muted. Skipping `decode_peer` would
    /// desynchronise the Opus decoder's internal state and produce audible
    /// artifacts on unmute, and would break packet-loss concealment continuity.
    /// The true audio level is still reported, so the UI can distinguish
    /// "silent" from "speaking but muted by me".
    fn set_peer_muted(&mut self, peer_id: &str, muted: bool) {
        self.peer_mix.entry(peer_id.to_owned()).or_default().muted = muted;
    }

    /// Set one peer's playback volume for this listener, as a percentage.
    fn set_peer_volume(&mut self, peer_id: &str, pct: u32) {
        self.peer_mix
            .entry(peer_id.to_owned())
            .or_default()
            .volume_pct = pct.min(MAX_PEER_VOLUME_PCT);
    }

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    fn set_noise_strength(&self, strength_idx: u32) {
        self.noise_strength
            .store(strength_idx.min(4), Ordering::Relaxed);
    }

    fn set_outgoing_bitrate(&self, bps: u32) {
        self.outgoing_bitrate_bps.store(
            bps.clamp(MIN_OUTGOING_BITRATE_BPS, MAX_OUTGOING_BITRATE_BPS),
            Ordering::Relaxed,
        );
    }

    /// Install `complexity` (clamped to 0–10) on this pipeline and every
    /// decoder it already holds. New peers pick it up when they are created.
    fn set_decoder_complexity(&mut self, complexity: i32) {
        let complexity = complexity.clamp(0, 10);
        self.decoder_complexity = complexity;
        for dec in self.decoders.values_mut() {
            if let Err(e) = dec.set_complexity(complexity) {
                warn!("Failed to set decoder complexity {complexity}: {e}");
            }
        }
    }

    /// V12: Update the FEC packet-loss hint (0–50 %) fed to the Opus encoder.
    fn set_fec_loss_pct(&self, pct: u8) {
        self.fec_loss_pct
            .store(pct.clamp(0, 50) as u32, Ordering::Relaxed);
    }

    fn set_input_gain(&self, pct: u32) {
        self.input_gain.store(pct.min(200), Ordering::Relaxed);
    }

    fn set_output_gain(&self, pct: u32) {
        self.output_gain.store(pct.min(200), Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// State types
// ---------------------------------------------------------------------------

/// Overall call lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallState {
    Idle,
    /// Audio input is active for a mic test but no call is in progress.
    MicTest,
    Connecting,
    InCall,
    Disconnecting,
}

impl CallState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::MicTest => "mic_test",
            Self::Connecting => "connecting",
            Self::InCall => "in_call",
            Self::Disconnecting => "disconnecting",
        }
    }
}

/// Per-peer audio connection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerAudioState {
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl PeerAudioState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }
}

// ---------------------------------------------------------------------------
// Commands / Events
// ---------------------------------------------------------------------------

/// Gain for one mixer slot, resolving voice and content slots alike.
///
/// Content slots carry a namespaced key, so a naive lookup finds nothing and
/// returns unity — which is the bug this exists to prevent: the tile's control
/// had no effect at all because it wrote to a map nothing read.
///
/// **The two streams are independent.** Muting a peer silences their *voice*
/// and leaves what they are sharing audible; muting a tile's shared audio
/// silences the stream and leaves the person talking over it audible. That is
/// the whole reason they are separate streams: someone narrating a game must
/// stay mutable apart from the game.
///
/// **Content audio also requires the video to be open.** It is one half of a
/// picture, not a broadcast: a peer who never opened the tile has no way to see
/// what is making the noise, no control to turn it down that they would think
/// to look for, and no reason to expect a room to start playing someone's game.
/// Absence from `content_viewers` therefore silences the stream outright, and
/// the per-peer level only applies once the tile it belongs to is on screen.
fn resolve_mix_gain(
    slot: &str,
    peer_mix: &std::collections::HashMap<String, PeerMix>,
    content_mix: &std::collections::HashMap<String, PeerMix>,
    content_viewers: &HashSet<String>,
) -> f32 {
    let level = |m: Option<&PeerMix>| match m {
        Some(m) if m.muted => 0.0,
        Some(m) => m.volume_pct as f32 / 100.0,
        None => 1.0,
    };
    match slot.strip_prefix(CONTENT_DECODER_PREFIX) {
        Some(peer) if !content_viewers.contains(peer) => 0.0,
        Some(peer) => level(content_mix.get(peer)),
        None => level(peer_mix.get(slot)),
    }
}

/// Prefix marking a decoder slot as content audio rather than voice.
///
/// A control character, so it cannot appear in a base64url peer id and the two
/// namespaces can never collide however peer ids change.
const CONTENT_DECODER_PREFIX: &str = "\u{1}content:";

/// Decoder-map key for a peer's content-audio stream.
fn content_decoder_key(peer_id: &str) -> String {
    format!("{CONTENT_DECODER_PREFIX}{peer_id}")
}

/// Whether a decoder-map key names a content stream rather than a peer.
fn is_content_decoder_key(key: &str) -> bool {
    key.starts_with(CONTENT_DECODER_PREFIX)
}

/// Commands sent from the application layer into the call controller.
#[derive(Debug)]
pub enum CallCommand {
    /// Start audio capture and enter Connecting state.
    StartAudio { voice_activation: bool },
    /// Stop audio and close all peer connections.
    StopAudio,
    /// Connect or ensure a QUIC audio session for a peer.
    InitiatePeer {
        peer_id: String,
        host: Option<String>,
        port: Option<u16>,
    },
    /// Close a specific peer connection.
    RemovePeer { peer_id: String },
    /// Mute / unmute local microphone.
    SetMuted(bool),
    /// Enable / disable noise suppression.
    SetNoiseSuppression(bool),
    /// Set noise gate strength (0=off, 1=mild, 2=moderate, 3=aggressive, 4=max).
    SetNoiseStrength(u32),
    /// Set input microphone gain (0–200, 100=unity).
    SetInputGain(u32),
    /// Set output speaker gain (0–200, 100=unity).
    SetOutputGain(u32),
    /// Set outgoing Opus bitrate in bits per second. Treated as the *ceiling*:
    /// adaptive control may reduce the live rate below it under packet loss.
    SetOutgoingBitrate(u32),
    /// Mute one peer **for this listener only**. Purely local: the peer is not
    /// notified and keeps transmitting, unlike self-mute which rides the wire.
    SetPeerMuted { peer_id: String, muted: bool },
    /// Set one peer's playback volume for this listener (0–200, 100 = unity).
    SetPeerVolume { peer_id: String, pct: u32 },
    /// Mute one peer's shared application audio, leaving their voice audible.
    SetContentMuted { peer_id: String, muted: bool },
    /// Set one peer's shared application audio level (0–200, 100 = unity).
    SetContentVolume { peer_id: String, pct: u32 },
    /// Replace the set of peers whose video this listener has open. Only these
    /// peers' shared audio is audible — see [`resolve_mix_gain`].
    SetContentViewers { peer_ids: Vec<String> },
    /// Network-quality feedback from the transport layer for one peer/path,
    /// used to drive adaptive outgoing bitrate. `loss_pct` is 0–100.
    UpdateNetworkQuality { loss_pct: f32, rtt_ms: f32 },
    /// Inbound direct-peer audio frame (Opus bytes from a 1:1 QUIC session).
    DirectAudioInbound { peer_id: String, opus_data: Vec<u8> },
    /// Switch PTT ↔ voice-activation.
    SetVoiceActivation(bool),
    /// Inbound room audio frame (Opus bytes from a room member).
    RoomAudioInbound {
        peer_id: String,
        seq: Option<u64>,
        opus_data: Vec<u8>,
    },
    /// A verified, unsealed content-audio frame: system or application audio
    /// that accompanies a peer's video.
    ///
    /// Mixed into the same output as voice but decoded separately and never
    /// through the voice jitter queues — the two are different streams with
    /// independent sequence spaces, and sharing decoder state would corrupt
    /// both.
    ContentAudioInbound {
        peer_id: String,
        seq: u32,
        pts_us: u64,
        opus: Vec<u8>,
    },
    /// Hand over the shared hold/drop state the video receiver reads, so each
    /// played content frame can anchor the timeline video is synchronised
    /// against. Sent once, when the video receiver is created.
    SetVideoPlayout(crate::video::receiver::SharedPlayout),
    /// Update the jitter buffer depth (in Opus frames, 1–20). Takes effect
    /// immediately on the next playout cycle.
    SetJitterDepth(usize),
    /// Decoder complexity, 0–10. Applied to live decoders and to ones created
    /// afterwards. 5 is Deep PLC. 6 adds LACE. 7 and above add NOLACE.
    SetDecoderComplexity(i32),
    /// Enter SFU room audio mode: outbound frames are sent via the supernode
    /// rather than directly to individual QUIC peers.
    SetRoomMode {
        supernode_id: String,
        room_id: String,
    },
    /// Leave SFU room audio mode; revert to direct peer audio.
    ClearRoomMode,
    /// Update the preferred capture / playback device names. Empty string
    /// (or `"Default"`) means follow the OS default. Applied immediately when
    /// a pipeline is already running.
    SetAudioDevices {
        input: Option<String>,
        output: Option<String>,
    },
    /// Prefer injected TTS over the microphone (agent / test-bot voice).
    SetAgentVoice(bool),
    /// 48 kHz mono PCM to play through the live capture encoder (TTS).
    EnqueueSpeakPcm { pcm: Vec<i16> },
    /// When true, emit [`CallEvent::RemoteUtterance`] after a remote speaker
    /// finishes a turn (for Ollama STT).
    SetListenUtterances(bool),
    /// The OS console default input and/or output device changed. Reopens a
    /// live pipeline only for the sides that are following the default.
    OsDefaultDeviceChanged { input: bool, output: bool },
    /// Start a microphone test (capture + level events, no peer sending).
    StartMicTest,
    /// Stop the microphone test.
    StopMicTest,
    /// Play a short speaker test tone.
    TestSpeaker,
    /// Drop a speaker-test tone that is still playing.
    StopSpeakerTest,
    /// Shutdown the controller task.
    Shutdown,
}

/// Events emitted by the call controller to the application layer.
#[derive(Debug, Clone)]
pub enum CallEvent {
    StateChanged(CallState),
    PeerAudioStateChanged {
        peer_id: String,
        state: PeerAudioState,
    },
    CallError(String),
    CaptureError(String),
    /// Per-peer metrics snapshot (JSON value for flexibility).
    MetricsUpdated(serde_json::Value),
    LocalSpeakingChanged(bool),
    LocalLevelChanged(f32),
    RemoteSpeakingChanged {
        peer_id: String,
        speaking: bool,
    },
    RemoteLevelChanged {
        peer_id: String,
        level: f32,
    },
    /// Console-default endpoints changed. The UI reopens system loopback when
    /// the output default moved; voice follow is handled inside the controller.
    OsDefaultDeviceChanged {
        input: bool,
        output: bool,
    },
    /// A remote speaker finished a voiced turn (decoded 48 kHz mono).
    RemoteUtterance {
        peer_id: String,
        pcm_48k: Vec<i16>,
    },
}

// ---------------------------------------------------------------------------
// Per-peer audio session (stub — full impl requires doubleslash-audio)
// ---------------------------------------------------------------------------

struct PeerAudioSession {
    peer_id: String,
    state: PeerAudioState,
    /// Jitter buffer depth (frames).
    jitter_depth: usize,
}

impl PeerAudioSession {
    fn new(peer_id: impl Into<String>) -> Self {
        Self {
            peer_id: peer_id.into(),
            state: PeerAudioState::Connecting,
            jitter_depth: 3,
        }
    }
}

// ---------------------------------------------------------------------------
// CallController
// ---------------------------------------------------------------------------

/// Owns the call lifecycle and audio peer sessions.
///
/// Create with [`CallController::split`], spawn the returned future, and
/// communicate via the channels.
pub struct CallController {
    state: CallState,
    muted: bool,
    voice_activation: bool,
    peers: HashMap<String, PeerAudioSession>,

    event_tx: mpsc::Sender<CallEvent>,
    cmd_rx: mpsc::Receiver<CallCommand>,

    /// Connection manager command channel for sending audio datagrams.
    cm_cmd_tx: Option<mpsc::Sender<ConnectionCommand>>,

    /// True when audio should be sent to the SFU supernode rather than
    /// directly to individual QUIC peers.
    room_mode: bool,

    /// Live audio pipeline (None when idle).
    audio: Option<AudioPipeline>,
    /// Outbound encoded Opus frames from the capture callback (None when idle).
    encoded_rx: Option<mpsc::Receiver<Vec<u8>>>,
    /// Speaking-state events from the inline VAD in the capture callback.
    speaking_rx: Option<tokio::sync::mpsc::UnboundedReceiver<bool>>,
    /// Normalized audio level events (0.0–1.0) emitted each Opus frame.
    level_rx: Option<tokio::sync::mpsc::UnboundedReceiver<f32>>,
    /// Cached local speaking state (used to suppress redundant events and for
    /// immediate false-emission on mute).
    local_speaking: bool,
    /// User-selected capture device name (empty = system default).
    input_device: Option<String>,
    /// User-selected playback device name (empty = system default).
    output_device: Option<String>,
    /// Last observed OS console-default endpoint ids. `None` until the
    /// controller's first query so a startup snapshot is not mistaken for a
    /// change.
    last_os_defaults: Option<crate::audio_devices::DefaultEndpointIds>,

    /// Timestamp of the last audio frame received from each remote room peer.
    /// Used to derive speaking state: peer is "speaking" while frames arrive
    /// and transitions to silent after PEER_SILENCE_TIMEOUT with no frames.
    room_peer_last_audio: HashMap<String, std::time::Instant>,

    /// Timestamp of the last `RemoteLevelChanged` event emitted per peer.
    /// Throttles level updates to ≤10 Hz (100 ms) to keep the model reset
    /// rate manageable.
    room_peer_last_level: HashMap<String, std::time::Instant>,

    /// Per-peer incoming Opus frame queues for jitter buffering.
    /// Frames are pushed on arrival and popped on the 20 ms playout tick.
    peer_jitter_queues: HashMap<String, VecDeque<Vec<u8>>>,
    /// First packet arrival, present only until initial buffering completes.
    peer_buffering_since: HashMap<String, std::time::Instant>,
    /// Empty playout slots per peer since its queue ran dry, not yet known to be
    /// underruns. Settled when the peer's audio resumes, discarded when the peer
    /// went quiet instead (see [`MAX_UNDERRUN_GAP_FRAMES`]).
    peer_dry_slots: HashMap<String, u32>,
    /// Recent frame seqs per room peer, for dropping the duplicate copies
    /// multi-homing delivers. See `handle_room_audio`.
    peer_recent_seqs: HashMap<String, VecDeque<u64>>,
    /// Duplicates suppressed since the last report, for the periodic log.
    room_audio_dupes: u64,
    /// Jitter buffer depth in Opus frames (1 frame = 20 ms). Adapts to network
    /// conditions (see [`Self::adapt_jitter_buffer`]) unless overridden by
    /// `CallCommand::SetJitterDepth`.
    jitter_depth: usize,
    /// Reorder buffers for content audio, ticked from the same playout loop as
    /// voice so the two cannot drift apart.
    content_playout: crate::content_playout::ContentPlayout,
    /// Shared hold/drop state the video receiver reads. Each played content
    /// frame anchors the timeline video is synchronised against.
    video_playout: Option<crate::video::receiver::SharedPlayout>,
    /// When true, [`Self::adapt_jitter_buffer`] tunes `jitter_depth` from
    /// observed underruns. Set false once the user pins a depth manually.
    jitter_adaptive: bool,
    /// Playout frames served since the last jitter adaptation tick.
    playout_frames: u64,
    /// Of those, how many were packet-loss-concealment fills for an empty queue
    /// (i.e. buffer underruns) — the signal the adaptive controller reacts to.
    playout_underruns: u64,
    /// Consecutive low-underrun adaptation ticks; gates buffer shrinking so it
    /// only happens after sustained good conditions (avoids oscillation).
    jitter_low_streak: u32,
    /// Input gain 0–200 (100=unity). Sent to AudioPipeline on start.
    input_vol: u32,
    /// Output gain 0–200 (100=unity). Sent to AudioPipeline on start.
    output_vol: u32,
    /// Listener-local per-peer mute/volume, kept here rather than only on the
    /// pipeline so preferences survive a pipeline restart between calls. The
    /// pipeline is rebuilt whenever audio starts; this is replayed into it.
    peer_prefs: HashMap<String, PeerMix>,
    /// The same, for *content* audio, and for the same reason.
    content_prefs: HashMap<String, PeerMix>,
    /// Peers whose video the listener has open. Held here as well as on the
    /// pipeline because the UI pushes it whenever tiles change, which can be
    /// before a call's pipeline exists — dropping it then would leave a tile
    /// open and its audio silent until the user touched it again.
    content_viewers: HashSet<String>,
    /// Noise gate strength index 0–4. Sent to AudioPipeline on start.
    noise_strength_idx: u32,
    /// Decoder complexity 0–10, applied to every voice and content decoder.
    /// 5 turns Deep PLC on. Sent to AudioPipeline on start and on change.
    decoder_complexity: i32,
    /// Live outgoing Opus bitrate in bits per second (direct + room audio).
    /// Adaptive control may lower this below [`Self::bitrate_ceiling_bps`].
    outgoing_bitrate_bps: u32,
    /// User-configured bitrate ceiling; adaptive control never exceeds it.
    bitrate_ceiling_bps: u32,
    /// Exponentially-smoothed packet loss percentage (0–100) from transport
    /// stats, the signal driving adaptive bitrate.
    net_loss_ema: f32,
    /// Remaining adaptation ticks to skip after entering room mode.
    /// Jitter-buffer underruns during the initial buffering phase are not
    /// genuine congestion signals; suppressing ABR for the first few ticks
    /// prevents the bitrate from spiraling down during call setup.
    abr_warmup_ticks: u8,
    /// Producer half of the TTS inject ring (consumer lives in capture).
    speak_prod: Option<ringbuf::HeapProd<i16>>,
    /// Capture prefers the TTS ring over the microphone when true.
    agent_voice: Arc<AtomicBool>,
    /// True while the capture callback is currently reading TTS samples.
    agent_speaking: Arc<AtomicBool>,
    /// Collect remote turns for Ollama STT.
    listen_utterances: bool,
    utterances: crate::agent_voice::UtteranceCollector,
    /// Generation of the speaker-test tone. Each start and each stop moves it.
    /// The tone keeps the generation it captured and drops its stream when the
    /// value no longer matches, which is how leaving Settings cuts the beep off.
    speaker_test_gen: Arc<AtomicU64>,
}

impl CallController {
    /// Create a controller and split it into channels + a runnable future.
    ///
    /// Returns `(cmd_tx, event_rx, task_future)`. Spawn the future with
    /// `tokio::spawn`.
    pub fn split(
        cm_cmd_tx: Option<mpsc::Sender<ConnectionCommand>>,
    ) -> (
        mpsc::Sender<CallCommand>,
        mpsc::Receiver<CallEvent>,
        impl std::future::Future<Output = ()>,
    ) {
        let (ctrl, cmd_tx, event_rx) = Self::new(cm_cmd_tx);
        (cmd_tx, event_rx, ctrl.run())
    }

    /// The controller and its channels, before it is running.
    fn new(
        cm_cmd_tx: Option<mpsc::Sender<ConnectionCommand>>,
    ) -> (Self, mpsc::Sender<CallCommand>, mpsc::Receiver<CallEvent>) {
        let (event_tx, event_rx) = mpsc::channel::<CallEvent>(256);
        let (cmd_tx, cmd_rx) = mpsc::channel::<CallCommand>(64);
        let ctrl = Self {
            state: CallState::Idle,
            muted: true,
            voice_activation: false,
            peers: HashMap::new(),
            event_tx,
            cmd_rx,
            cm_cmd_tx,
            room_mode: false,
            audio: None,
            encoded_rx: None,
            speaking_rx: None,
            level_rx: None,
            local_speaking: false,
            input_device: None,
            output_device: None,
            last_os_defaults: None,
            room_peer_last_audio: HashMap::new(),
            room_peer_last_level: HashMap::new(),
            peer_jitter_queues: HashMap::new(),
            peer_buffering_since: HashMap::new(),
            peer_dry_slots: HashMap::new(),
            peer_recent_seqs: HashMap::new(),
            room_audio_dupes: 0,
            jitter_depth: 3,
            content_playout: crate::content_playout::ContentPlayout::new(),
            video_playout: None,
            jitter_adaptive: true,
            playout_frames: 0,
            playout_underruns: 0,
            jitter_low_streak: 0,
            input_vol: 100,
            output_vol: 100,
            peer_prefs: HashMap::new(),
            content_prefs: HashMap::new(),
            content_viewers: HashSet::new(),
            noise_strength_idx: 2,
            decoder_complexity: DECODER_COMPLEXITY_DEFAULT,
            outgoing_bitrate_bps: DEFAULT_OUTGOING_BITRATE_BPS,
            bitrate_ceiling_bps: DEFAULT_OUTGOING_BITRATE_BPS,
            net_loss_ema: 0.0,
            abr_warmup_ticks: 0,
            speak_prod: None,
            agent_voice: Arc::new(AtomicBool::new(false)),
            agent_speaking: Arc::new(AtomicBool::new(false)),
            listen_utterances: false,
            utterances: crate::agent_voice::UtteranceCollector::new(),
            speaker_test_gen: Arc::new(AtomicU64::new(0)),
        };
        (ctrl, cmd_tx, event_rx)
    }

    // -- Internal helpers ---------------------------------------------------

    fn set_state(&mut self, new_state: CallState) {
        if self.state != new_state {
            info!("Call state: {:?} → {:?}", self.state, new_state);
            self.state = new_state.clone();
            let _ = self.event_tx.try_send(CallEvent::StateChanged(new_state));
        }
    }

    fn emit_peer_state(&self, peer_id: &str, state: PeerAudioState) {
        let _ = self.event_tx.try_send(CallEvent::PeerAudioStateChanged {
            peer_id: peer_id.to_string(),
            state,
        });
    }

    // -- Command handlers ---------------------------------------------------

    fn handle_start_audio(&mut self, voice_activation: bool) {
        if self.state != CallState::Idle {
            return;
        }
        self.voice_activation = voice_activation;
        self.muted = !voice_activation; // PTT starts muted; VAD starts open

        // Transition first so UI updates immediately.
        self.set_state(CallState::Connecting);

        if self.install_pipeline(self.muted) {
            let mode = if voice_activation { "VAD" } else { "PTT" };
            info!("Audio pipeline started (mode={mode})");
        }
    }

    /// Open capture/playback, replaying listener mix preferences.
    ///
    /// On failure the call stays up (remote playback / relay-only) and a
    /// `CaptureError` is emitted. Returns whether streams are live.
    fn install_pipeline(&mut self, start_muted: bool) -> bool {
        match AudioPipeline::start(
            start_muted,
            self.input_device.as_deref(),
            self.output_device.as_deref(),
            self.input_vol,
            self.output_vol,
            self.noise_strength_idx,
            self.outgoing_bitrate_bps,
            self.decoder_complexity,
            Arc::clone(&self.agent_voice),
            Arc::clone(&self.agent_speaking),
        ) {
            Ok((mut pipeline, encoded_rx, speaking_rx, level_rx, speak_prod)) => {
                // Replay listener preferences into the fresh pipeline, or a
                // peer muted before this call would come back audible.
                for (peer_id, prefs) in &self.peer_prefs {
                    pipeline.set_peer_muted(peer_id, prefs.muted);
                    pipeline.set_peer_volume(peer_id, prefs.volume_pct);
                }
                for (peer_id, prefs) in &self.content_prefs {
                    pipeline.set_content_muted(peer_id, prefs.muted);
                    pipeline.set_content_volume(peer_id, prefs.volume_pct);
                }
                // Which tiles are open is UI state that outlives any one
                // pipeline; a fresh one starts silent for everyone until it is
                // told, which would mute a share the listener is already
                // watching.
                let viewers: Vec<String> = self.content_viewers.iter().cloned().collect();
                pipeline.set_content_viewers(&viewers);
                self.last_os_defaults = Some(crate::audio_devices::query_default_endpoint_ids());
                self.audio = Some(pipeline);
                self.encoded_rx = Some(encoded_rx);
                self.speaking_rx = Some(speaking_rx);
                self.level_rx = Some(level_rx);
                self.speak_prod = Some(speak_prod);
                true
            }
            Err(e) => {
                error!("Failed to start audio pipeline: {e}");
                self.audio = None;
                self.encoded_rx = None;
                self.speaking_rx = None;
                self.level_rx = None;
                self.speak_prod = None;
                // Emit error advisory; call continues (relay-only / remote playback).
                let _ = self
                    .event_tx
                    .try_send(CallEvent::CaptureError(e.to_string()));
                false
            }
        }
    }

    /// Tear down and reopen live streams without leaving the call.
    ///
    /// Used when the user picks a different device or the OS default moves
    /// while Settings is still "Default". Jitter queues and peer sessions stay.
    fn restart_live_pipeline(&mut self) {
        if self.audio.is_none() {
            return;
        }
        self.audio = None;
        self.encoded_rx = None;
        self.speaking_rx = None;
        self.level_rx = None;
        if self.install_pipeline(self.muted) {
            info!(
                "Audio pipeline reopened (input={:?}, output={:?})",
                self.input_device, self.output_device
            );
        }
    }

    fn handle_os_default_change(&mut self, input: bool, output: bool) {
        let now = crate::audio_devices::query_default_endpoint_ids();
        let prev = self.last_os_defaults.clone().unwrap_or_else(|| now.clone());
        let input_changed = input && now.input != prev.input;
        let output_changed = output && now.output != prev.output;
        self.last_os_defaults = Some(now.clone());
        if !input_changed && !output_changed {
            return;
        }
        let follow_input = self.input_device.is_none();
        let follow_output = self.output_device.is_none();
        let should_reopen = self.audio.as_ref().is_some_and(|p| {
            let input_moved = follow_input && now.input != p.opened_defaults.input;
            let output_moved = follow_output && now.output != p.opened_defaults.output;
            crate::audio_devices::should_reopen_for_os_default(
                follow_input,
                follow_output,
                input_moved,
                output_moved,
            )
        });
        if should_reopen {
            info!(
                "OS default audio device changed (input={input_changed}, output={output_changed}); reopening followed sides"
            );
            self.restart_live_pipeline();
        }
        let _ = self.event_tx.try_send(CallEvent::OsDefaultDeviceChanged {
            input: input_changed,
            output: output_changed,
        });
    }

    fn handle_stop_audio(&mut self) {
        self.set_state(CallState::Disconnecting);
        let peer_ids: Vec<String> = self.peers.keys().cloned().collect();
        for pid in peer_ids {
            self.emit_peer_state(&pid, PeerAudioState::Closed);
        }
        self.peers.clear();
        // Room speakers need not be in peers. Discard their buffered speech
        // and sequence windows before a new call can reuse the same IDs.
        self.peer_jitter_queues.clear();
        self.peer_buffering_since.clear();
        self.peer_dry_slots.clear();
        self.peer_recent_seqs.clear();
        self.room_peer_last_level.clear();
        for (peer_id, _) in self.room_peer_last_audio.drain() {
            let _ = self.event_tx.try_send(CallEvent::RemoteSpeakingChanged {
                peer_id,
                speaking: false,
            });
        }
        // Content timelines belong to the session that produced them. Carrying
        // one into the next call would anchor the next share's video against a
        // clock from the last one.
        self.content_playout.clear();
        // Drop the pipeline — CPAL streams stop when their handle is dropped.
        self.audio = None;
        self.encoded_rx = None;
        self.speaking_rx = None;
        self.level_rx = None;
        self.speak_prod = None;
        if self.local_speaking {
            self.local_speaking = false;
            let _ = self
                .event_tx
                .try_send(CallEvent::LocalSpeakingChanged(false));
        }
        let _ = self.event_tx.try_send(CallEvent::LocalLevelChanged(0.0));
        self.set_state(CallState::Idle);
        info!("Call ended, audio pipeline stopped");
    }

    fn handle_initiate_peer(&mut self, peer_id: String, host: Option<String>, port: Option<u16>) {
        if !matches!(self.state, CallState::Connecting | CallState::InCall) {
            return;
        }
        self.peers
            .entry(peer_id.clone())
            .or_insert_with(|| PeerAudioSession::new(&peer_id));
        self.emit_peer_state(&peer_id, PeerAudioState::Connecting);
        if let (Some(h), Some(p)) = (&host, port) {
            info!(
                "Initiating QUIC audio to {}:{} for peer {}",
                h,
                p,
                &peer_id[..12.min(peer_id.len())]
            );
            // Establish QUIC peer connection via the connection manager.
            if let Some(ref tx) = self.cm_cmd_tx {
                let _ = tx.try_send(ConnectionCommand::ConnectDirect {
                    peer_id: peer_id.clone(),
                    host: h.clone(),
                    port: p,
                });
            }
        } else {
            debug!(
                "Ensuring session bookkeeping for peer {}",
                &peer_id[..12.min(peer_id.len())]
            );
        }
    }

    fn handle_remove_peer(&mut self, peer_id: &str) {
        // Clear any buffered audio + decoder state for this peer.
        self.peer_jitter_queues.remove(peer_id);
        self.peer_buffering_since.remove(peer_id);
        self.room_peer_last_level.remove(peer_id);
        self.room_peer_last_audio.remove(peer_id);
        self.peer_dry_slots.remove(peer_id);
        self.peer_recent_seqs.remove(peer_id);
        // Including their content timeline: a peer who rejoins starts a new
        // session clock, and the old one would steer their video against it.
        self.content_playout.forget(peer_id);
        if let Some(ref mut pipeline) = self.audio {
            pipeline.drop_decoder(peer_id);
        }
        if self.peers.remove(peer_id).is_some() {
            self.emit_peer_state(peer_id, PeerAudioState::Closed);
            // Tell the connection manager to drop this peer's QUIC session.
            if let Some(ref tx) = self.cm_cmd_tx {
                // Reuse SendAudioFrame channel tag: send a zero-length frame as
                // a "close" hint. A dedicated DisconnectPeer command is cleaner
                // but requires a CM-side handler; for now we just stop forwarding
                // audio and let QUIC idle-timeout clean up.
                let _ = tx.try_send(ConnectionCommand::SendAudioFrame {
                    peer_id: peer_id.to_owned(),
                    opus_data: Vec::new(), // zero-length = close hint
                });
            }
        }
    }

    fn handle_room_audio(&mut self, peer_id: String, seq: Option<u64>, opus_data: Vec<u8>) {
        use std::time::{Duration, Instant};
        const PEER_SILENCE_TIMEOUT: Duration = Duration::from_millis(600);

        // Late frames after hangup must not prime the next call or mic test.
        if !matches!(self.state, CallState::Connecting | CallState::InCall) {
            return;
        }

        // A client joins the room on *every* supernode it is multi-homed to,
        // and each of those members delivers the room's audio to its own local
        // participants. The same frame therefore arrives once per attached
        // member. Room audio is deliberately exempt from the signaling replay
        // guard, so nothing upstream removes those copies, and queueing them
        // all plays each 20 ms of speech several times over and pushes real
        // frames out of the jitter queue when it hits its cap — audible as
        // garbled audio while the network reports no loss at all.
        //
        // Drop repeats by sender sequence. Frames without a seq cannot be
        // checked, so they pass through as before.
        if let Some(seq) = seq {
            let seen = self.peer_recent_seqs.entry(peer_id.clone()).or_default();
            if seen.contains(&seq) {
                self.room_audio_dupes += 1;
                // One line per ~10 s of duplicates at 50 fps, not per frame.
                if self.room_audio_dupes.is_multiple_of(500) {
                    debug!(
                        "[room.audio] suppressed {} duplicate frames (multi-home fan-out)",
                        self.room_audio_dupes
                    );
                }
                return;
            }
            seen.push_back(seq);
            // Deeper than the jitter queue can hold, so a duplicate is still
            // recognised after the original has been played out and dropped.
            while seen.len() > ROOM_AUDIO_SEQ_WINDOW {
                seen.pop_front();
            }
        }

        let now = Instant::now();
        let was_silent = self
            .room_peer_last_audio
            .get(&peer_id)
            .map(|t| now.duration_since(*t) > PEER_SILENCE_TIMEOUT)
            .unwrap_or(true);
        self.room_peer_last_audio.insert(peer_id.clone(), now);
        if was_silent {
            let _ = self.event_tx.try_send(CallEvent::RemoteSpeakingChanged {
                peer_id: peer_id.clone(),
                speaking: true,
            });
        }

        // The slots this peer's queue sat empty were late audio rather than a
        // pause if it is back soon enough. See `MAX_UNDERRUN_GAP_FRAMES`.
        if let Some(dry) = self.peer_dry_slots.remove(&peer_id) {
            if dry <= MAX_UNDERRUN_GAP_FRAMES {
                self.playout_frames += u64::from(dry);
                self.playout_underruns += u64::from(dry);
            }
        }

        // Enqueue for jitter-buffered playout; decode happens on the 20 ms
        // playout tick so irregular network arrivals don't cause clicks/pops.
        let queue = self
            .peer_jitter_queues
            .entry(peer_id)
            .or_insert_with_key(|id| {
                self.peer_buffering_since.insert(id.clone(), now);
                VecDeque::new()
            });
        queue.push_back(opus_data);
        // Cap queue at 8× depth to bound memory under extreme bursts.
        let max_depth = (self.jitter_depth * 8).max(16);
        while queue.len() > max_depth {
            queue.pop_front();
        }
    }

    /// Take one 20 ms slot from every room peer's voice queue, as of `now`.
    ///
    /// Returns what to decode — `None` asks Opus for concealment — and the
    /// peers that went silent, whose decoders the caller frees. Needs no audio
    /// device, so the underrun accounting can be tested on its own.
    ///
    /// - Buffer until full or one target depth of time has elapsed.
    /// - Once playout has started, an empty queue triggers Opus PLC so the
    ///   decoder state stays coherent during brief packet-loss gaps. The slot is
    ///   held in `peer_dry_slots`, not yet counted as an underrun.
    /// - If the peer goes fully silent (last packet > PEER_SILENCE_TIMEOUT ago)
    ///   and the queue is empty, we clean up its playout state.
    fn advance_voice_queues(&mut self, now: std::time::Instant) -> (VoiceSlots, Vec<String>) {
        use std::time::Duration;
        const PEER_SILENCE_TIMEOUT: Duration = Duration::from_millis(600);

        // Two-pass to avoid simultaneous mutable borrow of peer_jitter_queues
        // while also needing to remove entries from it.
        let peer_ids: Vec<String> = self.peer_jitter_queues.keys().cloned().collect();
        let mut to_remove: Vec<String> = Vec::new();
        // (peer_id, Some(frame) | None-for-PLC)
        let mut to_decode: Vec<(String, Option<Vec<u8>>)> = Vec::new();

        for peer_id in peer_ids {
            let recently_active = self
                .room_peer_last_audio
                .get(&peer_id)
                .map(|t| now.duration_since(*t) < PEER_SILENCE_TIMEOUT)
                .unwrap_or(false);

            let queue_len = self
                .peer_jitter_queues
                .get(&peer_id)
                .map(|q| q.len())
                .unwrap_or(0);

            if let Some(first) = self.peer_buffering_since.get(&peer_id) {
                // A short reply may end before the queue fills. Don't save
                // its packets until the next time this peer speaks.
                if queue_len < self.jitter_depth
                    && now.duration_since(*first)
                        < Duration::from_millis(20 * self.jitter_depth as u64)
                {
                    continue;
                }
                self.peer_buffering_since.remove(&peer_id);
            }

            if queue_len == 0 && !recently_active {
                // Peer has gone silent and we have nothing left to play.
                to_remove.push(peer_id);
                continue;
            }

            // Pop the next queued frame (None → PLC for this slot). A None here
            // means a started, still-active peer's queue ran dry — an underrun,
            // which the adaptive controller uses to grow the buffer.
            let frame = self
                .peer_jitter_queues
                .get_mut(&peer_id)
                .and_then(|q| q.pop_front());
            if frame.is_some() {
                self.playout_frames += 1;
            } else {
                // Late audio or a speaker who stopped. Which one is known only
                // once this peer's next frame does, or does not, arrive.
                *self.peer_dry_slots.entry(peer_id.clone()).or_default() += 1;
            }
            to_decode.push((peer_id, frame));
        }

        for peer_id in &to_remove {
            self.peer_jitter_queues.remove(peer_id);
            self.room_peer_last_level.remove(peer_id);
            // It went quiet, so what ran dry before that was the pause.
            self.peer_dry_slots.remove(peer_id);
            self.peer_recent_seqs.remove(peer_id);
        }
        (to_decode, to_remove)
    }

    /// Advance every room peer's jitter buffer by one 20 ms Opus frame (see
    /// [`Self::advance_voice_queues`]), then decode and mix. Called from the
    /// 20 ms `playout_tick` in `run()`.
    fn tick_playout(&mut self) {
        use std::time::Duration;
        const LEVEL_UPDATE_INTERVAL: Duration = Duration::from_millis(100);

        if self.audio.is_none() {
            return;
        }
        let (mut to_decode, to_remove) = self.advance_voice_queues(std::time::Instant::now());

        // Free the peer's decoder so silent/departed room peers don't
        // accumulate decoder state for the lifetime of the call.
        if let Some(ref mut pipeline) = self.audio {
            for peer_id in &to_remove {
                pipeline.drop_decoder(peer_id);
            }
        }

        // Content audio rides this same tick. Two independent 20 ms loops would
        // drift against each other, and that drift would surface as A/V sync
        // error that no arithmetic elsewhere could explain.
        let now = std::time::Instant::now();
        for (peer_id, action) in self.content_playout.tick() {
            let (played_pts, opus) = match action {
                crate::content_playout::TickAction::Play(frame) => (frame.pts_us, Some(frame.opus)),
                // Concealed: nothing to decode, but still anchor. A timeline
                // that stopped on loss would strand held video frames.
                crate::content_playout::TickAction::Conceal { pts_us } => (pts_us, None),
                crate::content_playout::TickAction::Idle => continue,
            };

            // Anchor whether or not there is audio to play: this is the
            // timeline video is held against, and it must keep advancing.
            if let Some(ref playout) = self.video_playout {
                playout.lock().note_audio_played(&peer_id, played_pts, now);
            }
            if let Some(opus) = opus {
                // Namespaced key: content and voice are different streams from
                // the same peer, and sharing decoder state would corrupt both.
                //
                // Decoded even when nobody is watching this peer, exactly as a
                // muted peer's voice is: the gain is resolved at the mixer, and
                // skipping the decode would desynchronise the Opus decoder so
                // that opening the tile started with artifacts. It also keeps
                // the anchor above advancing, so a tile opened mid-stream is in
                // sync from its first frame rather than after the next one.
                to_decode.push((content_decoder_key(&peer_id), Some(opus)));
            }
        }

        // Decode + mix every active peer's frame into a single playback frame.
        // Summing (not concatenating) is what lets simultaneous speakers be
        // heard overlaid without overrunning the ring.
        let listen = if self.listen_utterances && !self.agent_speaking.load(Ordering::Relaxed) {
            Some(&mut self.utterances)
        } else {
            None
        };
        let (levels, finished) = if let Some(ref mut pipeline) = self.audio {
            pipeline.mix_and_play(&to_decode, &self.peer_dry_slots, listen)
        } else {
            return;
        };
        for (peer_id, pcm_48k) in finished {
            let _ = self
                .event_tx
                .try_send(CallEvent::RemoteUtterance { peer_id, pcm_48k });
        }

        // Content entries are an internal mixing detail; surfacing them would
        // put a phantom participant in the UI's level display.
        let levels: Vec<(String, f32)> = levels
            .into_iter()
            .filter(|(id, _)| !is_content_decoder_key(id))
            .collect();

        for (peer_id, level) in levels {
            // Throttle level events to ≤10 Hz per peer.
            let should_emit = self
                .room_peer_last_level
                .get(&peer_id)
                .map(|t| now.duration_since(*t) >= LEVEL_UPDATE_INTERVAL)
                .unwrap_or(true);
            if should_emit && level > 0.0 {
                self.room_peer_last_level.insert(peer_id.clone(), now);
                let _ = self
                    .event_tx
                    .try_send(CallEvent::RemoteLevelChanged { peer_id, level });
            }
        }
    }

    /// Periodically retune the jitter-buffer depth from observed underruns.
    /// Called on the 2 s metrics tick. Grows quickly when the buffer starves
    /// (audible dropouts) and shrinks slowly after sustained smooth playout
    /// (to claw back latency), staying within [`MIN_JITTER_DEPTH`]..=
    /// [`MAX_JITTER_DEPTH`]. No-op when adaptation is disabled (user pinned a
    /// depth), audio is idle, or no frames played this window.
    ///
    /// Does **not** reset the window counters — the caller does that once, after
    /// [`Self::adapt_room_bitrate`] has also consumed them.
    fn adapt_jitter_buffer(&mut self) {
        if !self.jitter_adaptive || self.audio.is_none() || self.playout_frames == 0 {
            return;
        }
        let (depth, streak) = next_jitter_depth(
            self.jitter_depth,
            self.jitter_low_streak,
            self.playout_frames,
            self.playout_underruns,
        );
        if depth != self.jitter_depth {
            debug!(
                "Jitter buffer depth → {} frames ({} ms) — underruns {}/{}",
                depth,
                depth * 20,
                self.playout_underruns,
                self.playout_frames
            );
        }
        self.jitter_depth = depth;
        self.jitter_low_streak = streak;
    }

    /// Adapt the outgoing bitrate for room/relay calls from the jitter-buffer
    /// underrun proxy, on the 2 s metrics tick alongside
    /// [`Self::adapt_jitter_buffer`].
    ///
    /// V11: Room/relay calls don't produce per-peer QUIC transport stats, so
    /// `UpdateNetworkQuality` is never sent on that path and the ABR loop would
    /// otherwise sit idle. Underruns are a direct symptom of the same network
    /// degradation that would normally drive bitrate reduction.
    ///
    /// Deliberately **independent of `jitter_adaptive`**: pinning the jitter
    /// depth must not freeze the bitrate (and thus block recovery). Gated only
    /// on room mode, live audio, and a window with playout this tick.
    ///
    /// Also refreshes the encoder's FEC loss hint from the same EMA. Direct
    /// calls do that from `UpdateNetworkQuality`, which room audio never
    /// receives, so without this the hint stays at its initial 10%.
    fn adapt_room_bitrate(&mut self) {
        if !self.room_mode || self.audio.is_none() || self.playout_frames == 0 {
            return;
        }
        // Skip ABR during the warmup window — underruns while the jitter buffer
        // is still filling are expected and are not congestion.
        if self.abr_warmup_ticks > 0 {
            self.abr_warmup_ticks -= 1;
            return;
        }
        self.net_loss_ema = update_room_loss_ema(
            self.net_loss_ema,
            self.playout_underruns,
            self.playout_frames,
        );
        let new_bps = next_room_bitrate(
            self.outgoing_bitrate_bps,
            self.bitrate_ceiling_bps,
            self.net_loss_ema,
        );
        if let Some(p) = &self.audio {
            if new_bps != self.outgoing_bitrate_bps {
                self.outgoing_bitrate_bps = new_bps;
                p.set_outgoing_bitrate(new_bps);
                debug!(
                    "Room ABR → {} bps (relay loss proxy EMA {:.1}%)",
                    new_bps, self.net_loss_ema
                );
            }
            p.set_fec_loss_pct(fec_hint_pct(self.net_loss_ema));
        }
    }

    /// Store the decoder complexity and apply it to a live pipeline.
    fn apply_decoder_complexity(&mut self, value: i32) {
        let value = value.clamp(0, 10);
        self.decoder_complexity = value;
        if let Some(p) = &mut self.audio {
            p.set_decoder_complexity(value);
        }
    }

    fn handle_start_mic_test(&mut self) {
        if self.state != CallState::Idle {
            return;
        }
        self.set_state(CallState::MicTest);
        if self.install_pipeline(false) {
            info!("Mic test started");
        } else {
            self.set_state(CallState::Idle);
        }
    }

    /// Capture a generation and play the tone on a blocking thread.
    ///
    /// A newer generation — another click, or leaving the Audio settings —
    /// makes this tone drop its stream.
    fn begin_speaker_test(&mut self) {
        let generation = self
            .speaker_test_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let gate = Arc::clone(&self.speaker_test_gen);
        tokio::task::spawn_blocking(move || play_speaker_test_beep(generation, gate));
    }

    fn stop_speaker_test(&mut self) {
        let _ = self.speaker_test_gen.fetch_add(1, Ordering::Release);
    }

    fn handle_stop_mic_test(&mut self) {
        if self.state != CallState::MicTest {
            return;
        }
        self.audio = None;
        self.encoded_rx = None;
        self.speaking_rx = None;
        self.level_rx = None;
        if self.local_speaking {
            self.local_speaking = false;
            let _ = self
                .event_tx
                .try_send(CallEvent::LocalSpeakingChanged(false));
        }
        let _ = self.event_tx.try_send(CallEvent::LocalLevelChanged(0.0));
        self.set_state(CallState::Idle);
        info!("Mic test stopped");
    }

    // -- Main event loop ----------------------------------------------------

    async fn run(mut self) {
        info!("CallController started");
        let mut metrics_tick = tokio::time::interval(Duration::from_secs(2));
        let mut speaking_tick = tokio::time::interval(Duration::from_millis(600));
        // 20 ms playout tick — one Opus frame per peer per tick.
        let mut playout_tick = tokio::time::interval(Duration::from_millis(20));
        // Backup for hosts without a default-device callback, and a safety net
        // if the Windows notification is missed. Skipped while idle.
        let mut default_tick = tokio::time::interval(Duration::from_secs(1));
        // Discard the first (immediate) tick so silence-detection only fires
        // after real intervals.
        speaking_tick.reset();
        playout_tick.reset();
        default_tick.reset();
        self.last_os_defaults = Some(crate::audio_devices::query_default_endpoint_ids());
        let (watch_tx, mut watch_rx) = tokio::sync::mpsc::unbounded_channel();
        let _default_watch = crate::audio_devices::spawn_default_device_watch(watch_tx);

        loop {
            tokio::select! {
                _ = playout_tick.tick() => {
                    self.tick_playout();
                }
                Some(change) = watch_rx.recv() => {
                    self.handle_os_default_change(change.input, change.output);
                }
                _ = default_tick.tick() => {
                    if self.audio.is_some()
                        && (self.input_device.is_none() || self.output_device.is_none())
                    {
                        self.handle_os_default_change(true, true);
                    }
                }
                _ = speaking_tick.tick() => {
                    // Expire speaking state for room peers that have gone silent.
                    if !self.room_peer_last_audio.is_empty() {
                        use std::time::{Duration, Instant};
                        const PEER_SILENCE_TIMEOUT: Duration = Duration::from_millis(600);
                        let now = Instant::now();
                        let silent: Vec<String> = self
                            .room_peer_last_audio
                            .iter()
                            .filter(|(_, t)| now.duration_since(**t) > PEER_SILENCE_TIMEOUT)
                            .map(|(id, _)| id.clone())
                            .collect();
                        for peer_id in silent {
                            self.room_peer_last_audio.remove(&peer_id);
                            let _ = self.event_tx.try_send(CallEvent::RemoteSpeakingChanged {
                                peer_id,
                                speaking: false,
                            });
                        }
                    }
                }
                _ = metrics_tick.tick() => {
                    // Retune the jitter buffer and the room bitrate from this
                    // window's underruns (covers room audio, which isn't tracked
                    // in `peers`), then clear the window counters once. Room ABR
                    // is independent of jitter-depth adaptation so it keeps
                    // recovering even when the user has pinned the jitter depth.
                    self.adapt_jitter_buffer();
                    self.adapt_room_bitrate();
                    self.playout_frames = 0;
                    self.playout_underruns = 0;
                    // Emit per-peer audio metrics snapshot.
                    if self.state != CallState::Idle && !self.peers.is_empty() {
                        let peers: Vec<serde_json::Value> = self.peers.values().map(|s| {
                            serde_json::json!({
                                "peer_id": s.peer_id,
                                "state": s.state.as_str(),
                                "jitter_depth": s.jitter_depth,
                            })
                        }).collect();
                        let payload = serde_json::json!({ "peers": peers });
                        let _ = self.event_tx.try_send(CallEvent::MetricsUpdated(payload));
                    }
                }
                // Poll outbound Opus frames when the audio pipeline is active.
                frame = async {
                    match &mut self.encoded_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(bytes) = frame {
                        self.broadcast_audio_frame(bytes).await;
                    }
                }
                // Poll VAD speaking-state events from the capture callback.
                speaking = async {
                    match &mut self.speaking_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(s) = speaking {
                        if s != self.local_speaking {
                            self.local_speaking = s;
                            let _ = self.event_tx
                                .try_send(CallEvent::LocalSpeakingChanged(s));
                        }
                    }
                }
                // Poll audio level events from the capture callback.
                level = async {
                    match &mut self.level_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(lvl) = level {
                        let _ = self.event_tx.try_send(CallEvent::LocalLevelChanged(lvl));
                    }
                }
                Some(cmd) = self.cmd_rx.recv() => {
                    match cmd {
                        CallCommand::Shutdown => {
                            info!("CallController shutting down");
                            self.handle_stop_audio();
                            break;
                        }
                        CallCommand::StartAudio { voice_activation } => {
                            self.handle_start_audio(voice_activation);
                        }
                        CallCommand::StopAudio => {
                            self.handle_stop_audio();
                        }
                        CallCommand::InitiatePeer { peer_id, host, port } => {
                            self.handle_initiate_peer(peer_id, host, port);
                        }
                        CallCommand::RemovePeer { peer_id } => {
                            self.handle_remove_peer(&peer_id);
                        }
                        CallCommand::SetMuted(m) => {
                            self.muted = m;
                            if let Some(p) = &self.audio {
                                p.set_muted(m);
                            }
                            // When muted, clear speaking immediately without
                            // waiting for the VAD release countdown.
                            if m && self.local_speaking {
                                self.local_speaking = false;
                                let _ = self.event_tx
                                    .try_send(CallEvent::LocalSpeakingChanged(false));
                            }
                            debug!("Mute set to {}", m);
                        }
                        CallCommand::SetNoiseSuppression(enabled) => {
                            if !enabled {
                                self.noise_strength_idx = 0;
                            } else if self.noise_strength_idx == 0 {
                                self.noise_strength_idx = 2; // default to moderate
                            }
                            if let Some(p) = &self.audio {
                                p.set_noise_strength(self.noise_strength_idx);
                            }
                        }
                        CallCommand::SetNoiseStrength(idx) => {
                            self.noise_strength_idx = idx.min(4);
                            if let Some(p) = &self.audio {
                                p.set_noise_strength(self.noise_strength_idx);
                            }
                        }
                        CallCommand::SetInputGain(pct) => {
                            self.input_vol = pct.min(200);
                            if let Some(p) = &self.audio {
                                p.set_input_gain(self.input_vol);
                            }
                        }
                        CallCommand::SetOutputGain(pct) => {
                            self.output_vol = pct.min(200);
                            if let Some(p) = &self.audio {
                                p.set_output_gain(self.output_vol);
                            }
                        }
                        CallCommand::SetPeerMuted { peer_id, muted } => {
                            self.peer_prefs
                                .entry(peer_id.clone())
                                .or_default()
                                .muted = muted;
                            if let Some(p) = &mut self.audio {
                                p.set_peer_muted(&peer_id, muted);
                            }
                        }
                        CallCommand::SetPeerVolume { peer_id, pct } => {
                            let pct = pct.min(MAX_PEER_VOLUME_PCT);
                            self.peer_prefs
                                .entry(peer_id.clone())
                                .or_default()
                                .volume_pct = pct;
                            if let Some(p) = &mut self.audio {
                                p.set_peer_volume(&peer_id, pct);
                            }
                        }
                        CallCommand::SetContentMuted { peer_id, muted } => {
                            self.content_prefs
                                .entry(peer_id.clone())
                                .or_default()
                                .muted = muted;
                            if let Some(p) = &mut self.audio {
                                p.set_content_muted(&peer_id, muted);
                            }
                        }
                        CallCommand::SetContentVolume { peer_id, pct } => {
                            let pct = pct.min(MAX_PEER_VOLUME_PCT);
                            self.content_prefs
                                .entry(peer_id.clone())
                                .or_default()
                                .volume_pct = pct;
                            if let Some(p) = &mut self.audio {
                                p.set_content_volume(&peer_id, pct);
                            }
                        }
                        CallCommand::SetContentViewers { peer_ids } => {
                            self.content_viewers = peer_ids.iter().cloned().collect();
                            if let Some(p) = &mut self.audio {
                                p.set_content_viewers(&peer_ids);
                            }
                        }
                        CallCommand::SetOutgoingBitrate(bps) => {
                            // User setting is the ceiling; reset the live rate to
                            // it and let adaptation back off from there.
                            let clamped = bps.clamp(
                                MIN_OUTGOING_BITRATE_BPS,
                                MAX_OUTGOING_BITRATE_BPS,
                            );
                            self.bitrate_ceiling_bps = clamped;
                            self.outgoing_bitrate_bps = clamped;
                            if let Some(p) = &self.audio {
                                p.set_outgoing_bitrate(self.outgoing_bitrate_bps);
                            }
                            debug!(
                                "Outgoing Opus bitrate ceiling set to {} bps",
                                self.outgoing_bitrate_bps
                            );
                        }
                        CallCommand::UpdateNetworkQuality { loss_pct, rtt_ms: _ } => {
                            // Smooth the loss signal and re-evaluate the adaptive
                            // bitrate under the user's ceiling.
                            self.net_loss_ema = self.net_loss_ema * 0.6 + loss_pct.max(0.0) * 0.4;
                            let new = next_bitrate(
                                self.outgoing_bitrate_bps,
                                self.bitrate_ceiling_bps,
                                self.net_loss_ema,
                            );
                            if new != self.outgoing_bitrate_bps {
                                self.outgoing_bitrate_bps = new;
                                if let Some(p) = &self.audio {
                                    p.set_outgoing_bitrate(new);
                                }
                                debug!(
                                    "Adaptive bitrate → {} bps (loss EMA {:.1}%)",
                                    new, self.net_loss_ema
                                );
                            }
                            // V12: Also update the FEC packet-loss hint so the
                            // encoder packs more in-band redundancy as measured
                            // loss rises, without a separate control path.
                            if let Some(p) = &self.audio {
                                p.set_fec_loss_pct(fec_hint_pct(self.net_loss_ema));
                            }
                        }
                        CallCommand::DirectAudioInbound { peer_id, opus_data } => {
                            // Treat direct 1:1 audio through the same jitter-buffered
                            // path as room audio so it benefits from playout smoothing.
                            // No seq: a direct QUIC session has exactly one delivery
                            // path, so there are no multi-home duplicates to suppress.
                            self.handle_room_audio(peer_id, None, opus_data);
                        }
                        CallCommand::SetVoiceActivation(enabled) => {
                            self.voice_activation = enabled;
                            if self.state != CallState::Idle && enabled {
                                self.muted = false;
                                if let Some(p) = &self.audio {
                                    p.set_muted(false);
                                }
                            }
                            debug!("Voice-activation mode: {}", enabled);
                        }
                        CallCommand::RoomAudioInbound {
                            peer_id,
                            seq,
                            opus_data,
                        } => {
                            self.handle_room_audio(peer_id, seq, opus_data);
                        }
                        CallCommand::SetVideoPlayout(playout) => {
                            self.video_playout = Some(playout);
                        }
                        CallCommand::ContentAudioInbound {
                            peer_id,
                            seq,
                            pts_us,
                            opus,
                        } => {
                            // Straight into its own reorder buffer. Never the
                            // voice jitter queues: separate sequence spaces.
                            self.content_playout.accept(
                                &peer_id,
                                crate::content_playout::PendingFrame { seq, pts_us, opus },
                            );
                        }
                        CallCommand::SetDecoderComplexity(value) => {
                            self.apply_decoder_complexity(value);
                        }
                        CallCommand::SetJitterDepth(depth) => {
                            // Explicit user setting pins the depth and disables
                            // automatic adaptation.
                            self.jitter_depth = depth.clamp(MIN_JITTER_DEPTH, 20);
                            self.jitter_adaptive = false;
                            debug!("Jitter buffer depth pinned to {} frames ({} ms); adaptation off", self.jitter_depth, self.jitter_depth * 20);
                        }
                        CallCommand::SetRoomMode { supernode_id, room_id } => {
                            self.room_mode = true;
                            // Reset the loss EMA and suppress ABR for the first
                            // 6 ticks (12 s) so initial jitter-buffer underruns
                            // during call setup are not mistaken for congestion.
                            self.net_loss_ema = 0.0;
                            self.abr_warmup_ticks = 6;
                            debug!("Call controller: entered room audio mode (supernode={}, room={})", supernode_id, room_id);
                        }
                        CallCommand::ClearRoomMode => {
                            self.room_mode = false;
                            debug!("Call controller: cleared room audio mode");
                        }
                        CallCommand::SetAudioDevices { input, output } => {
                            let input =
                                crate::audio_devices::owned_device_selection(input);
                            let output =
                                crate::audio_devices::owned_device_selection(output);
                            let changed = input != self.input_device
                                || output != self.output_device;
                            self.input_device = input;
                            self.output_device = output;
                            debug!(
                                "Audio devices updated: input={:?}, output={:?}",
                                self.input_device, self.output_device
                            );
                            if changed && self.audio.is_some() {
                                self.restart_live_pipeline();
                            }
                        }
                        CallCommand::SetAgentVoice(on) => {
                            self.agent_voice.store(on, Ordering::Relaxed);
                            info!("Agent voice inject {}", if on { "on" } else { "off" });
                        }
                        CallCommand::EnqueueSpeakPcm { pcm } => {
                            let Some(prod) = self.speak_prod.as_mut() else {
                                warn!("EnqueueSpeakPcm: audio pipeline is not running");
                                continue;
                            };
                            let mut n = 0usize;
                            for s in pcm {
                                if prod.try_push(s).is_err() {
                                    break;
                                }
                                n += 1;
                            }
                            debug!("Queued {n} TTS samples for capture inject");
                        }
                        CallCommand::SetListenUtterances(on) => {
                            self.listen_utterances = on;
                            if !on {
                                self.utterances = crate::agent_voice::UtteranceCollector::new();
                            }
                        }
                        CallCommand::OsDefaultDeviceChanged { input, output } => {
                            self.handle_os_default_change(input, output);
                        }
                        CallCommand::StartMicTest => {
                            self.handle_start_mic_test();
                        }
                        CallCommand::StopMicTest => {
                            self.handle_stop_mic_test();
                        }
                        CallCommand::TestSpeaker => {
                            self.begin_speaker_test();
                        }
                        CallCommand::StopSpeakerTest => {
                            self.stop_speaker_test();
                        }
                    }
                }
                else => break,
            }
        }
        info!("CallController stopped");
    }

    /// Broadcast an Opus frame to all connected peers via QUIC datagrams, or
    /// to the SFU supernode when in room mode.
    /// In MicTest state, loops the frame back through the local decoder so
    /// the user hears their own voice through the playback device.
    async fn broadcast_audio_frame(&mut self, frame: Vec<u8>) {
        if self.state == CallState::MicTest {
            if let Some(pipeline) = &mut self.audio {
                pipeline.push_inbound("__mic_test__", Some(&frame));
            }
            return;
        }
        if let Some(ref tx) = self.cm_cmd_tx {
            if self.room_mode {
                // SFU room mode: route audio through the supernode's WebSocket
                // broadcast so every room member receives it without requiring
                // direct QUIC connectivity between peers.
                let _ = tx.try_send(ConnectionCommand::SendRoomAudio { opus_data: frame });
            } else {
                // Direct call mode: send to each QUIC-connected peer.
                for peer_id in self.peers.keys() {
                    let _ = tx.try_send(ConnectionCommand::SendAudioFrame {
                        peer_id: peer_id.clone(),
                        opus_data: frame.clone(),
                    });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Capture / playback callback helpers
// ---------------------------------------------------------------------------
//
// CPAL stream callbacks must accept whatever sample-format the device's
// default config exposes. To support F32 / I16 / U16 inputs and outputs
// without duplicating the entire VAD + Opus + resampler logic, the per-format
// callbacks normalise to f32 mono, run a shared linear resampler down/up to
// 48 kHz, and delegate to a shared inner core.

/// Pure jitter-depth decision for [`CallController::adapt_jitter_buffer`].
/// Given the current `depth`, the consecutive low-underrun `low_streak`, and
/// this window's `frames`/`underruns`, returns `(new_depth, new_low_streak)`.
///
/// Grows by one frame immediately when underruns exceed [`JITTER_GROW_RATIO`];
/// shrinks by one only after [`JITTER_SHRINK_STREAK`] consecutive windows below
/// [`JITTER_SHRINK_RATIO`] (hysteresis against oscillation). Stays within
/// [`MIN_JITTER_DEPTH`]..=[`MAX_JITTER_DEPTH`].
fn next_jitter_depth(depth: usize, low_streak: u32, frames: u64, underruns: u64) -> (usize, u32) {
    if frames == 0 {
        return (depth, low_streak);
    }
    let ratio = underruns as f64 / frames as f64;
    if ratio > JITTER_GROW_RATIO && depth < MAX_JITTER_DEPTH {
        (depth + 1, 0)
    } else if ratio < JITTER_SHRINK_RATIO {
        let streak = low_streak + 1;
        if streak >= JITTER_SHRINK_STREAK && depth > MIN_JITTER_DEPTH {
            (depth - 1, 0)
        } else {
            (depth, streak)
        }
    } else {
        (depth, 0)
    }
}

/// Pure adaptive-bitrate decision. Given the live `current` rate, the user's
/// `ceiling`, and a smoothed `loss_pct` (0–100), returns the next bitrate in
/// bps, clamped to [`MIN_OUTGOING_BITRATE_BPS`]..=`ceiling`.
///
/// AIMD-style: multiplicative back-off (−20%) above ~10% loss, hold in the
/// 4–10% band, gentle additive-ish recovery (+8%) below 4%. Keeps the call
/// audible on a degrading link instead of letting a fixed high bitrate drown
/// in loss.
fn next_bitrate(current: u32, ceiling: u32, loss_pct: f32) -> u32 {
    let target = if loss_pct > 10.0 {
        (current as f32 * 0.8) as u32
    } else if loss_pct > 4.0 {
        current
    } else {
        (current as f32 * 1.08) as u32 + 1_000
    };
    target.clamp(
        MIN_OUTGOING_BITRATE_BPS,
        ceiling.max(MIN_OUTGOING_BITRATE_BPS),
    )
}

/// Packet-loss percentage handed to the Opus encoder, 0–50.
///
/// Direct calls and room ABR both derive it from the smoothed loss EMA.
fn fec_hint_pct(loss_ema: f32) -> u8 {
    loss_ema.round().clamp(0.0, 50.0) as u8
}

/// Update the smoothed loss EMA for room/relay calls from jitter-buffer
/// underruns. A zero-underrun window decays quickly so recovery is not blocked
/// after a transient spike; only sustained underrun ratios feed congestion.
fn update_room_loss_ema(current_ema: f32, playout_underruns: u64, playout_frames: u64) -> f32 {
    if playout_frames == 0 {
        return current_ema;
    }
    if playout_underruns == 0 {
        return (current_ema * 0.50).max(0.0);
    }
    let underrun_pct = playout_underruns as f32 * 100.0 / playout_frames as f32;
    if underrun_pct > ROOM_ABR_UNDERRUN_SIGNAL_PCT {
        current_ema * 0.7 + underrun_pct * 0.3
    } else {
        (current_ema * 0.65).max(0.0)
    }
}

/// Room/relay ABR decision. Like [`next_bitrate`] but recovers slowly in the
/// 4–10% mid band instead of holding indefinitely — the underrun proxy often
/// lingers there after the jitter buffer has already absorbed the spike.
fn next_room_bitrate(current: u32, ceiling: u32, loss_pct: f32) -> u32 {
    let target = if loss_pct > 10.0 {
        (current as f32 * 0.8) as u32
    } else if loss_pct > 4.0 {
        (current as f32 * 1.04) as u32 + 500
    } else {
        (current as f32 * 1.10) as u32 + 1_000
    };
    target.clamp(
        MIN_OUTGOING_BITRATE_BPS,
        ceiling.max(MIN_OUTGOING_BITRATE_BPS),
    )
}

/// Soft-knee limiter for the mix bus: linear below `KNEE`, then a smooth
/// tanh-shaped saturation that asymptotes to full scale. Keeps normal
/// single/few-speaker levels at unity while taming clipping when several loud
/// speakers overlap — gentler than a hard clamp, which produces harsh
/// distortion on peaks. The knee sits near full scale (~-2.5 dBFS) so only
/// near-clipping peaks are touched.
fn soft_clip_sample(x: f32) -> i16 {
    const LIM: f32 = 32767.0;
    const KNEE: f32 = 24576.0;
    let a = x.abs();
    let y = if a <= KNEE {
        x
    } else {
        let range = LIM - KNEE;
        let over = a - KNEE;
        (KNEE + range * (over / range).tanh()) * x.signum()
    };
    y.clamp(-LIM, LIM) as i16
}

/// Sum decoded mono PCM frames sample-wise, apply per-peer then master gain,
/// and soft-limit to the i16 range. This is the core of multi-party playout:
/// overlaying simultaneous speakers into one frame (rather than concatenating
/// them, which would time-compress the audio and overrun the playback ring).
///
/// Each input carries its own gain so a listener can mute or attenuate one
/// participant without affecting the others. Accumulation is `f32` rather than
/// `i32` because those gains are fractional — summing in integers first would
/// quantise every attenuated peer to whole sample steps. `f32` has ample
/// headroom for the summed peaks that `i32` was protecting against, and the
/// soft limiter still handles overflow at the end.
///
/// The output length is the longest input frame; shorter inputs (e.g. a
/// truncated final frame) contribute only their available samples. Pure (no
/// I/O) so the mix math is unit-testable without audio hardware.
fn mix_pcm_frames(frames: &[(&[i16], f32)], master_gain: f32) -> Vec<i16> {
    let len = frames.iter().map(|(f, _)| f.len()).max().unwrap_or(0);
    let mut mix = vec![0f32; len];
    for (f, peer_gain) in frames {
        for (m, &s) in mix.iter_mut().zip(f.iter()) {
            *m += s as f32 * peer_gain;
        }
    }
    mix.iter()
        .map(|&m| soft_clip_sample(m * master_gain))
        .collect()
}

/// Adaptive noise gate applied on a per-20ms-frame basis.
///
/// Tracks a slow-moving noise floor via exponential moving average and applies
/// a smooth gain ramp when signal energy drops below a strength-dependent
/// multiple of that floor.  Higher `strength_idx` = more aggressive gating.
///
/// * 0 — off (no processing)
/// * 1 — mild (4× floor)
/// * 2 — moderate (8× floor)
/// * 3 — aggressive (16× floor)
/// * 4 — max (32× floor)
fn apply_noise_gate(frame: &mut [i16], noise_floor: &mut f32, strength_idx: u32) {
    if strength_idx == 0 || frame.is_empty() {
        return;
    }
    let rms = {
        let sq_sum: f64 = frame.iter().map(|&s| (s as f64).powi(2)).sum();
        (sq_sum / frame.len() as f64).sqrt() as f32
    };
    // Update noise floor: fast attack (floor rises quickly) / slow release.
    if rms < *noise_floor {
        *noise_floor = *noise_floor * (1.0 - 0.05) + rms * 0.05;
    } else {
        *noise_floor = *noise_floor * (1.0 - 0.001) + rms * 0.001;
    }
    // Clamp floor so it doesn’t collapse to zero in total silence.
    *noise_floor = noise_floor.max(1.0);
    let multiplier: f32 = match strength_idx {
        1 => 4.0,
        2 => 8.0,
        3 => 16.0,
        _ => 32.0,
    };
    let threshold = *noise_floor * multiplier;
    if rms < threshold {
        // Smooth gain ramp: approaches 0.05 at the floor, 1.0 at threshold.
        let gate_gain = (rms / threshold).sqrt().clamp(0.05, 1.0);
        for s in frame.iter_mut() {
            *s = (*s as f32 * gate_gain) as i16;
        }
    }
}

/// Pace the end of a transmission with the input clock. A sudden stop
/// otherwise makes the receiver conceal loss using the last voiced frame.
struct VoiceOutput {
    tx: mpsc::Sender<Vec<u8>>,
    input_rate: u32,
    muted_samples: usize,
    silence_left: u8,
}

impl VoiceOutput {
    fn new(tx: mpsc::Sender<Vec<u8>>, input_rate: u32) -> Self {
        Self {
            tx,
            input_rate,
            muted_samples: 0,
            silence_left: 0,
        }
    }

    fn encode(&self, encoder: &mut OpusEncoder, frame: &[i16]) -> bool {
        let mut buf = [0u8; 4096];
        match encoder.encode(frame, &mut buf) {
            Ok(n) if n > 0 => self.tx.try_send(buf[..n].to_vec()).is_ok(),
            Ok(_) => false,
            Err(e) => {
                warn!("Opus encode error: {e}");
                false
            }
        }
    }

    fn send_frame(&mut self, encoder: &mut OpusEncoder, frame: &[i16]) {
        if self.encode(encoder, frame) {
            self.muted_samples = 0;
            self.silence_left = 3;
        }
    }

    fn on_mute(&mut self, encoder: &mut OpusEncoder, samples: usize) {
        if self.silence_left == 0 {
            return;
        }
        // Count input time only. Never feed muted microphone data to Opus.
        self.muted_samples += samples;
        let interval = self.input_rate as usize * SAMPLES_PER_FRAME / SAMPLE_RATE as usize;
        while self.silence_left > 0 && self.muted_samples >= interval {
            self.muted_samples -= interval;
            self.silence_left -= 1;
            self.encode(encoder, &[0; SAMPLES_PER_FRAME]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_capture_mono_f32(
    mono_in: &[f32],
    capture_accum: &mut Vec<i16>,
    resamp_prev: &mut f32,
    resamp_phase: &mut f64,
    resamp_ratio: f64,
    vad_speaking: &mut bool,
    vad_above_count: &mut u32,
    vad_below_count: &mut u32,
    vad_threshold: f32,
    vad_attack_frames: u32,
    vad_release_frames: u32,
    speaking_tx: &tokio::sync::mpsc::UnboundedSender<bool>,
    level_tx: &tokio::sync::mpsc::UnboundedSender<f32>,
    encoder: &mut OpusEncoder,
    output: &mut VoiceOutput,
    noise_floor: &mut f32,
    noise_strength_idx: u32,
    input_gain: f32,
    mut aec: Option<&mut AecState>,
    speak: &mut SpeakCapture,
) {
    // Linear-interpolation resampler: input rate → 48 kHz.
    for &src in mono_in {
        while *resamp_phase < 1.0 {
            let interp = *resamp_prev * (1.0 - *resamp_phase as f32) + src * (*resamp_phase as f32);
            // Apply input gain and clamp to [-1, 1] before quantising.
            capture_accum.push(((interp * input_gain).clamp(-1.0, 1.0) * 32_767.0) as i16);
            *resamp_phase += resamp_ratio;
        }
        *resamp_phase -= 1.0;
        *resamp_prev = src;
    }

    // Drain complete 20 ms frames at 48 kHz.
    while capture_accum.len() >= SAMPLES_PER_FRAME {
        let mut frame: Vec<i16> = capture_accum.drain(..SAMPLES_PER_FRAME).collect();

        // Acoustic echo cancellation on the 48 kHz mono frame, before the gate
        // and encode. Pop the matching far-end reference (silence when the ring
        // hasn't been fed) and subtract the modelled echo.
        if let Some(a) = aec.as_deref_mut() {
            a.ref_buf.clear();
            for _ in 0..SAMPLES_PER_FRAME {
                a.ref_buf.push(a.ref_cons.try_pop().unwrap_or(0.0));
            }
            a.canceller.process_frame(&mut frame, &a.ref_buf);
        }

        let agent = speak.agent_voice.load(Ordering::Relaxed);
        if agent {
            overlay_speak_frame(&mut frame, speak);
        } else {
            // Noise gate before VAD/encode so the gate doesn't trip on background noise.
            apply_noise_gate(&mut frame, noise_floor, noise_strength_idx);
            overlay_speak_frame(&mut frame, speak);
        }

        // RMS energy → VAD + level meter.
        let rms_sq: f64 =
            frame.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>() / frame.len() as f64;
        let rms = rms_sq.sqrt() as f32;
        let level_norm: f32 = if rms < 1.0 {
            0.0
        } else {
            let db = 20.0 * (rms / 32_767.0_f32).log10();
            ((db + 60.0) / 60.0).clamp(0.0, 1.0)
        };
        let _ = level_tx.send(level_norm);
        if rms >= vad_threshold {
            *vad_above_count = vad_above_count.saturating_add(1);
            *vad_below_count = 0;
            if !*vad_speaking && *vad_above_count >= vad_attack_frames {
                *vad_speaking = true;
                let _ = speaking_tx.send(true);
            }
        } else {
            *vad_below_count = vad_below_count.saturating_add(1);
            *vad_above_count = 0;
            if *vad_speaking && *vad_below_count >= vad_release_frames {
                *vad_speaking = false;
                let _ = speaking_tx.send(false);
            }
        }

        output.send_frame(encoder, &frame);
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_callback_f32(
    data: &[f32],
    in_ch: usize,
    muted: &Arc<AtomicBool>,
    capture_accum: &mut Vec<i16>,
    resamp_prev: &mut f32,
    resamp_phase: &mut f64,
    resamp_ratio: f64,
    vad_speaking: &mut bool,
    vad_above_count: &mut u32,
    vad_below_count: &mut u32,
    vad_threshold: f32,
    vad_attack_frames: u32,
    vad_release_frames: u32,
    speaking_tx: &tokio::sync::mpsc::UnboundedSender<bool>,
    level_tx: &tokio::sync::mpsc::UnboundedSender<f32>,
    encoder: &mut OpusEncoder,
    output: &mut VoiceOutput,
    noise_floor: &mut f32,
    noise_strength_idx: u32,
    input_gain: f32,
    aec: Option<&mut AecState>,
    speak: &mut SpeakCapture,
) {
    let agent = speak.agent_voice.load(Ordering::Relaxed);
    if muted.load(Ordering::Relaxed) && !agent {
        capture_accum.clear();
        *resamp_prev = 0.0;
        *resamp_phase = 0.0;
        *vad_speaking = false;
        *vad_below_count = 0;
        *vad_above_count = 0;
        output.on_mute(encoder, data.len() / in_ch.max(1));
        return;
    }
    // Downmix to mono by averaging interleaved channels.
    let frames = data.len() / in_ch.max(1);
    let mut mono = Vec::with_capacity(frames);
    if agent {
        mono.resize(frames, 0.0);
    } else if in_ch <= 1 {
        mono.extend_from_slice(data);
    } else {
        let inv = 1.0 / in_ch as f32;
        for f in 0..frames {
            let base = f * in_ch;
            let sum: f32 = data[base..base + in_ch].iter().copied().sum();
            mono.push(sum * inv);
        }
    }
    process_capture_mono_f32(
        &mono,
        capture_accum,
        resamp_prev,
        resamp_phase,
        resamp_ratio,
        vad_speaking,
        vad_above_count,
        vad_below_count,
        vad_threshold,
        vad_attack_frames,
        vad_release_frames,
        speaking_tx,
        level_tx,
        encoder,
        output,
        noise_floor,
        noise_strength_idx,
        input_gain,
        aec,
        speak,
    );
}

fn overlay_speak_frame(frame: &mut [i16], speak: &mut SpeakCapture) {
    let agent = speak.agent_voice.load(Ordering::Relaxed);
    let mut any = false;
    for s in frame.iter_mut() {
        match speak.cons.try_pop() {
            Some(v) => {
                *s = v;
                any = true;
            }
            None if agent => *s = 0,
            None => break,
        }
    }
    speak.agent_speaking.store(any, Ordering::Relaxed);
}

#[allow(clippy::too_many_arguments)]
fn capture_callback_i16(
    data: &[i16],
    in_ch: usize,
    muted: &Arc<AtomicBool>,
    capture_accum: &mut Vec<i16>,
    resamp_prev: &mut f32,
    resamp_phase: &mut f64,
    resamp_ratio: f64,
    vad_speaking: &mut bool,
    vad_above_count: &mut u32,
    vad_below_count: &mut u32,
    vad_threshold: f32,
    vad_attack_frames: u32,
    vad_release_frames: u32,
    speaking_tx: &tokio::sync::mpsc::UnboundedSender<bool>,
    level_tx: &tokio::sync::mpsc::UnboundedSender<f32>,
    encoder: &mut OpusEncoder,
    output: &mut VoiceOutput,
    noise_floor: &mut f32,
    noise_strength_idx: u32,
    input_gain: f32,
    aec: Option<&mut AecState>,
    speak: &mut SpeakCapture,
) {
    let buf: Vec<f32> = data.iter().map(|&s| s as f32 / 32_768.0).collect();
    capture_callback_f32(
        &buf,
        in_ch,
        muted,
        capture_accum,
        resamp_prev,
        resamp_phase,
        resamp_ratio,
        vad_speaking,
        vad_above_count,
        vad_below_count,
        vad_threshold,
        vad_attack_frames,
        vad_release_frames,
        speaking_tx,
        level_tx,
        encoder,
        output,
        noise_floor,
        noise_strength_idx,
        input_gain,
        aec,
        speak,
    );
}

#[allow(clippy::too_many_arguments)]
fn capture_callback_u16(
    data: &[u16],
    in_ch: usize,
    muted: &Arc<AtomicBool>,
    capture_accum: &mut Vec<i16>,
    resamp_prev: &mut f32,
    resamp_phase: &mut f64,
    resamp_ratio: f64,
    vad_speaking: &mut bool,
    vad_above_count: &mut u32,
    vad_below_count: &mut u32,
    vad_threshold: f32,
    vad_attack_frames: u32,
    vad_release_frames: u32,
    speaking_tx: &tokio::sync::mpsc::UnboundedSender<bool>,
    level_tx: &tokio::sync::mpsc::UnboundedSender<f32>,
    encoder: &mut OpusEncoder,
    output: &mut VoiceOutput,
    noise_floor: &mut f32,
    noise_strength_idx: u32,
    input_gain: f32,
    aec: Option<&mut AecState>,
    speak: &mut SpeakCapture,
) {
    let buf: Vec<f32> = data
        .iter()
        .map(|&s| (s as f32 - 32_768.0) / 32_768.0)
        .collect();
    capture_callback_f32(
        &buf,
        in_ch,
        muted,
        capture_accum,
        resamp_prev,
        resamp_phase,
        resamp_ratio,
        vad_speaking,
        vad_above_count,
        vad_below_count,
        vad_threshold,
        vad_attack_frames,
        vad_release_frames,
        speaking_tx,
        level_tx,
        encoder,
        output,
        noise_floor,
        noise_strength_idx,
        input_gain,
        aec,
        speak,
    );
}

/// Pull one 48 kHz mono i16 sample from the ring (0 on underrun).
fn pb_pull_source(playback_cons: &mut ringbuf::HeapCons<i16>) -> f32 {
    let s = playback_cons.try_pop().unwrap_or(0);
    s as f32 / 32_767.0
}

/// Generate `out_ch` interleaved f32 samples at `out_sr` from a 48 kHz mono
/// source ring using linear interpolation.
fn playback_callback_f32(
    data: &mut [f32],
    out_ch: usize,
    playback_cons: &mut ringbuf::HeapCons<i16>,
    pb_prev: &mut f32,
    pb_next: &mut f32,
    pb_phase: &mut f64,
    pb_ratio: f64,
) {
    let och = out_ch.max(1);
    let frames = data.len() / och;
    for f in 0..frames {
        while *pb_phase >= 1.0 {
            *pb_prev = *pb_next;
            *pb_next = pb_pull_source(playback_cons);
            *pb_phase -= 1.0;
        }
        let interp = *pb_prev * (1.0 - *pb_phase as f32) + *pb_next * (*pb_phase as f32);
        let base = f * och;
        for c in 0..och {
            data[base + c] = interp;
        }
        *pb_phase += pb_ratio;
    }
}

fn playback_callback_i16(
    data: &mut [i16],
    out_ch: usize,
    playback_cons: &mut ringbuf::HeapCons<i16>,
    pb_prev: &mut f32,
    pb_next: &mut f32,
    pb_phase: &mut f64,
    pb_ratio: f64,
) {
    let och = out_ch.max(1);
    let frames = data.len() / och;
    for f in 0..frames {
        while *pb_phase >= 1.0 {
            *pb_prev = *pb_next;
            *pb_next = pb_pull_source(playback_cons);
            *pb_phase -= 1.0;
        }
        let interp = *pb_prev * (1.0 - *pb_phase as f32) + *pb_next * (*pb_phase as f32);
        let s = (interp.clamp(-1.0, 1.0) * 32_767.0) as i16;
        let base = f * och;
        for c in 0..och {
            data[base + c] = s;
        }
        *pb_phase += pb_ratio;
    }
}

fn playback_callback_u16(
    data: &mut [u16],
    out_ch: usize,
    playback_cons: &mut ringbuf::HeapCons<i16>,
    pb_prev: &mut f32,
    pb_next: &mut f32,
    pb_phase: &mut f64,
    pb_ratio: f64,
) {
    let och = out_ch.max(1);
    let frames = data.len() / och;
    for f in 0..frames {
        while *pb_phase >= 1.0 {
            *pb_prev = *pb_next;
            *pb_next = pb_pull_source(playback_cons);
            *pb_phase -= 1.0;
        }
        let interp = *pb_prev * (1.0 - *pb_phase as f32) + *pb_next * (*pb_phase as f32);
        let s = ((interp.clamp(-1.0, 1.0) * 32_767.0) as i32 + 32_768) as u16;
        let base = f * och;
        for c in 0..och {
            data[base + c] = s;
        }
        *pb_phase += pb_ratio;
    }
}

// ---------------------------------------------------------------------------
// Speaker test
// ---------------------------------------------------------------------------

/// True while `generation` is still the tone the controller asked to play.
fn speaker_test_current(generation: u64, gate: &AtomicU64) -> bool {
    gate.load(Ordering::Acquire) == generation
}

/// Play a 440 Hz sine-wave beep for ~1.2 s on the default output device,
/// honouring the device's native sample-rate / channel-count / sample-format.
/// Runs on a blocking thread (via `tokio::task::spawn_blocking`).
///
/// `gate` moving off `generation` drops the stream early. Settings does that
/// when the Audio section is no longer on screen, so the tone cannot keep
/// playing after the button is gone.
fn play_speaker_test_beep(generation: u64, gate: Arc<AtomicU64>) {
    if !speaker_test_current(generation, &gate) {
        return;
    }
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let Some(output_dev) = host.default_output_device() else {
        warn!("Speaker test: no default output device");
        return;
    };
    let default_cfg = match output_dev.default_output_config() {
        Ok(c) => c,
        Err(e) => {
            warn!("Speaker test: could not query default output config: {e}");
            return;
        }
    };
    let sample_rate = default_cfg.sample_rate().0 as f32;
    let channels = default_cfg.channels() as usize;
    let sample_fmt = default_cfg.sample_format();
    let cfg = cpal::StreamConfig {
        channels: default_cfg.channels(),
        sample_rate: default_cfg.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };
    const BEEP_HZ: f32 = 440.0;
    const AMPLITUDE: f32 = 0.4;
    const DURATION_SECS: f32 = 1.2;
    let total_samples = (sample_rate * DURATION_SECS) as usize;

    fn next_sine(idx: usize, sr: f32) -> f32 {
        let t = idx as f32 / sr;
        (2.0 * std::f32::consts::PI * BEEP_HZ * t).sin() * AMPLITUDE
    }

    let err_cb = |e| warn!("Speaker test stream error: {e}");
    let stream_result: Result<cpal::Stream, cpal::BuildStreamError> = match sample_fmt {
        cpal::SampleFormat::F32 => {
            let mut sample_count = 0usize;
            output_dev.build_output_stream(
                &cfg,
                move |data: &mut [f32], _| {
                    let frames = data.len() / channels.max(1);
                    for f in 0..frames {
                        let v = if sample_count < total_samples {
                            let s = next_sine(sample_count, sample_rate);
                            sample_count += 1;
                            s
                        } else {
                            0.0
                        };
                        let base = f * channels.max(1);
                        for c in 0..channels.max(1) {
                            data[base + c] = v;
                        }
                    }
                },
                err_cb,
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let mut sample_count = 0usize;
            output_dev.build_output_stream(
                &cfg,
                move |data: &mut [i16], _| {
                    let frames = data.len() / channels.max(1);
                    for f in 0..frames {
                        let v = if sample_count < total_samples {
                            let s = next_sine(sample_count, sample_rate);
                            sample_count += 1;
                            (s.clamp(-1.0, 1.0) * 32_767.0) as i16
                        } else {
                            0
                        };
                        let base = f * channels.max(1);
                        for c in 0..channels.max(1) {
                            data[base + c] = v;
                        }
                    }
                },
                err_cb,
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let mut sample_count = 0usize;
            output_dev.build_output_stream(
                &cfg,
                move |data: &mut [u16], _| {
                    let frames = data.len() / channels.max(1);
                    for f in 0..frames {
                        let v = if sample_count < total_samples {
                            let s = next_sine(sample_count, sample_rate);
                            sample_count += 1;
                            ((s.clamp(-1.0, 1.0) * 32_767.0) as i32 + 32_768) as u16
                        } else {
                            32_768
                        };
                        let base = f * channels.max(1);
                        for c in 0..channels.max(1) {
                            data[base + c] = v;
                        }
                    }
                },
                err_cb,
                None,
            )
        }
        other => {
            warn!("Speaker test: unsupported sample format {other:?}");
            return;
        }
    };
    let stream = match stream_result {
        Ok(s) => s,
        Err(e) => {
            warn!("Speaker test: could not build output stream: {e}");
            return;
        }
    };
    if !speaker_test_current(generation, &gate) {
        return;
    }
    if let Err(e) = stream.play() {
        warn!("Speaker test: could not start stream: {e}");
        return;
    }
    // Short slices so a stop cuts the tone off instead of waiting out the beep.
    // 28 × 50 ms keeps the previous 1.4 s hold.
    for _ in 0..28 {
        if !speaker_test_current(generation, &gate) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // stream dropped here, CPAL stops playback
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mute_paces_three_zero_frames_only_after_transmission() -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(8);
        let mut output = VoiceOutput::new(tx, 44_100);
        let mut encoder = OpusEncoder::new(SAMPLE_RATE, 1, OpusApp::Voip)?;
        let mut reference = OpusEncoder::new(SAMPLE_RATE, 1, OpusApp::Voip)?;
        let mut buf = [0; 4096];
        output.on_mute(&mut encoder, 44_100);
        assert!(rx.is_empty());

        for _ in 0..2 {
            let voice = [5000; SAMPLES_PER_FRAME];
            output.send_frame(&mut encoder, &voice);
            let n = reference.encode(&voice, &mut buf)?;
            assert_eq!(rx.try_recv()?, &buf[..n]);
            for _ in 0..3 {
                output.on_mute(&mut encoder, 441);
                assert!(rx.is_empty());
                output.on_mute(&mut encoder, 441);
                let n = reference.encode(&[0; SAMPLES_PER_FRAME], &mut buf)?;
                assert_eq!(rx.try_recv()?, &buf[..n]);
            }
            output.on_mute(&mut encoder, 44_100);
            assert!(rx.is_empty());
        }
        Ok(())
    }

    #[test]
    fn rapid_rekey_restarts_the_silence_clock() -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(8);
        let mut output = VoiceOutput::new(tx, SAMPLE_RATE);
        let mut encoder = OpusEncoder::new(SAMPLE_RATE, 1, OpusApp::Voip)?;
        for _ in 0..2 {
            output.send_frame(&mut encoder, &[5000; SAMPLES_PER_FRAME]);
            rx.try_recv()?;
            output.on_mute(&mut encoder, SAMPLES_PER_FRAME / 2);
            assert!(rx.is_empty());
        }
        output.on_mute(&mut encoder, 5 * SAMPLES_PER_FRAME);
        assert_eq!(rx.len(), 3);
        Ok(())
    }

    fn mix(muted: bool, pct: u32) -> PeerMix {
        PeerMix {
            muted,
            volume_pct: pct,
        }
    }

    /// Peers whose tile is open. Most gain tests are about the *controls*, so
    /// they start from "the listener is watching" and vary one thing.
    fn watching(peers: &[&str]) -> HashSet<String> {
        peers.iter().map(|p| (*p).to_owned()).collect()
    }

    /// The two controls are independent: "mute for me" on the voice rail is
    /// about the *person*, not about what they are sharing. Muting someone
    /// narrating a game must not also silence the game.
    #[test]
    fn muting_a_peers_voice_leaves_their_shared_audio_playing() {
        let mut peers = std::collections::HashMap::new();
        peers.insert("alice".to_owned(), mix(true, 100));
        let content = std::collections::HashMap::new();
        let open = watching(&["alice"]);

        assert_eq!(resolve_mix_gain("alice", &peers, &content, &open), 0.0);
        assert_eq!(
            resolve_mix_gain(&content_decoder_key("alice"), &peers, &content, &open),
            1.0,
            "muting a peer's voice must not silence what they are sharing"
        );
    }

    /// And the converse: silencing a shared stream leaves the person audible.
    #[test]
    fn muting_shared_audio_leaves_the_peers_voice_audible() {
        let peers = std::collections::HashMap::new();
        let mut content = std::collections::HashMap::new();
        content.insert("alice".to_owned(), mix(true, 100));
        let open = watching(&["alice"]);

        assert_eq!(resolve_mix_gain("alice", &peers, &content, &open), 1.0);
        assert_eq!(
            resolve_mix_gain(&content_decoder_key("alice"), &peers, &content, &open),
            0.0
        );
    }

    /// The reason the two streams are split at all: turn the game down without
    /// losing the person talking over it.
    #[test]
    fn content_can_be_ducked_while_voice_stays_up() {
        let peers = std::collections::HashMap::new();
        let mut content = std::collections::HashMap::new();
        content.insert("alice".to_owned(), mix(false, 20));
        let open = watching(&["alice"]);

        assert_eq!(resolve_mix_gain("alice", &peers, &content, &open), 1.0);
        assert!(
            (resolve_mix_gain(&content_decoder_key("alice"), &peers, &content, &open) - 0.2).abs()
                < 1e-6
        );
    }

    #[test]
    fn content_can_be_muted_alone() {
        let peers = std::collections::HashMap::new();
        let mut content = std::collections::HashMap::new();
        content.insert("alice".to_owned(), mix(true, 100));
        let open = watching(&["alice"]);

        assert_eq!(resolve_mix_gain("alice", &peers, &content, &open), 1.0);
        assert_eq!(
            resolve_mix_gain(&content_decoder_key("alice"), &peers, &content, &open),
            0.0
        );
    }

    #[test]
    fn unknown_slots_play_at_unity() {
        let peers = std::collections::HashMap::new();
        let content = std::collections::HashMap::new();
        let open = watching(&["nobody"]);
        assert_eq!(resolve_mix_gain("nobody", &peers, &content, &open), 1.0);
        assert_eq!(
            resolve_mix_gain(&content_decoder_key("nobody"), &peers, &content, &open),
            1.0
        );
    }

    /// The defect this gate exists to fix: a peer sharing a game was audible to
    /// everyone in the room, including people who never opened the video and had
    /// no on-screen control to turn it off.
    #[test]
    fn shared_audio_is_silent_for_a_listener_who_has_not_opened_the_video() {
        let peers = std::collections::HashMap::new();
        let content = std::collections::HashMap::new();
        let nobody_watching = HashSet::new();

        assert_eq!(
            resolve_mix_gain(
                &content_decoder_key("alice"),
                &peers,
                &content,
                &nobody_watching
            ),
            0.0,
            "shared audio must not play to a listener who is not watching"
        );
        // Their voice is unaffected: not watching a share is not muting a person.
        assert_eq!(
            resolve_mix_gain("alice", &peers, &content, &nobody_watching),
            1.0
        );
    }

    /// The gate is per peer, not global: opening one share must not unmute
    /// another peer's.
    #[test]
    fn opening_one_peers_video_does_not_unmute_anothers_audio() {
        let peers = std::collections::HashMap::new();
        let content = std::collections::HashMap::new();
        let open = watching(&["alice"]);

        assert_eq!(
            resolve_mix_gain(&content_decoder_key("alice"), &peers, &content, &open),
            1.0
        );
        assert_eq!(
            resolve_mix_gain(&content_decoder_key("bob"), &peers, &content, &open),
            0.0
        );
    }

    /// Watching is a precondition, not an override: a tile the listener muted
    /// stays muted while it is open.
    #[test]
    fn watching_does_not_override_an_explicit_mute() {
        let peers = std::collections::HashMap::new();
        let mut content = std::collections::HashMap::new();
        content.insert("alice".to_owned(), mix(true, 100));

        assert_eq!(
            resolve_mix_gain(
                &content_decoder_key("alice"),
                &peers,
                &content,
                &watching(&["alice"])
            ),
            0.0
        );
    }

    /// Leaving Settings bumps the generation the tone captured, so a beep that
    /// already started is no longer current and drops its stream.
    #[test]
    fn speaker_test_stops_when_generation_moves() {
        let gate = AtomicU64::new(0);
        let started = gate.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        assert!(speaker_test_current(started, &gate));
        gate.fetch_add(1, Ordering::Release);
        assert!(
            !speaker_test_current(started, &gate),
            "a stop must make the in-flight tone drop its stream"
        );
    }

    /// Drain the event channel until a `StateChanged` event arrives.
    /// Skips advisory events (e.g. `CaptureError` when no audio device is available in tests).
    async fn next_state(rx: &mut mpsc::Receiver<CallEvent>) -> CallState {
        loop {
            if let CallEvent::StateChanged(s) = rx.recv().await.expect("event channel closed") {
                return s;
            }
        }
    }

    #[tokio::test]
    async fn state_transitions() {
        let (cmd_tx, mut event_rx, fut) = CallController::split(None);
        let handle = tokio::spawn(fut);

        // Start audio
        cmd_tx
            .send(CallCommand::StartAudio {
                voice_activation: false,
            })
            .await
            .unwrap();
        assert_eq!(next_state(&mut event_rx).await, CallState::Connecting);

        // Stop audio
        cmd_tx.send(CallCommand::StopAudio).await.unwrap();
        assert_eq!(next_state(&mut event_rx).await, CallState::Disconnecting);
        assert_eq!(next_state(&mut event_rx).await, CallState::Idle);

        cmd_tx.send(CallCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn ptt_starts_muted() {
        let (cmd_tx, mut event_rx, fut) = CallController::split(None);
        let handle = tokio::spawn(fut);

        cmd_tx
            .send(CallCommand::StartAudio {
                voice_activation: false,
            })
            .await
            .unwrap();
        // Drain until Connecting (skips CaptureError if no audio device)
        assert_eq!(next_state(&mut event_rx).await, CallState::Connecting);

        cmd_tx.send(CallCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn os_default_change_while_idle_does_not_start_audio() {
        let (cmd_tx, mut event_rx, fut) = CallController::split(None);
        let handle = tokio::spawn(fut);

        cmd_tx
            .send(CallCommand::OsDefaultDeviceChanged {
                input: true,
                output: true,
            })
            .await
            .unwrap();
        // Nothing should start: no StateChanged, and the only possible event is
        // the default-change advisory itself (or nothing if ids did not move).
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(ev, CallEvent::StateChanged(_)),
                "idle default-device notification must not start a call"
            );
        }

        cmd_tx.send(CallCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn default_sentinel_is_stored_as_follow_os() {
        let (cmd_tx, mut event_rx, fut) = CallController::split(None);
        let handle = tokio::spawn(fut);

        cmd_tx
            .send(CallCommand::SetAudioDevices {
                input: Some("Default".into()),
                output: Some("default".into()),
            })
            .await
            .unwrap();
        cmd_tx
            .send(CallCommand::StartAudio {
                voice_activation: false,
            })
            .await
            .unwrap();
        assert_eq!(next_state(&mut event_rx).await, CallState::Connecting);

        // A no-op OS notification must not kick us out of the call.
        cmd_tx
            .send(CallCommand::OsDefaultDeviceChanged {
                input: true,
                output: true,
            })
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    CallEvent::StateChanged(CallState::Idle)
                        | CallEvent::StateChanged(CallState::Disconnecting)
                ),
                "following the OS default must not end the call on a no-op notification"
            );
        }

        cmd_tx.send(CallCommand::Shutdown).await.unwrap();
        handle.await.unwrap();
    }

    // ── Multi-party mixing (mix_pcm_frames) ─────────────────────────────────

    #[test]
    fn mix_single_frame_is_passthrough_at_unity_gain() {
        let a = [100i16, -200, 300, -400];
        let out = mix_pcm_frames(&[(&a[..], 1.0)], 1.0);
        assert_eq!(out, a.to_vec());
    }

    #[test]
    fn mix_sums_simultaneous_speakers() {
        // Two speakers overlaid must be summed sample-wise, not concatenated.
        let a = [100i16, -200, 300, -400];
        let b = [50i16, 50, -50, -50];
        let out = mix_pcm_frames(&[(&a[..], 1.0), (&b[..], 1.0)], 1.0);
        assert_eq!(out, vec![150, -150, 250, -450]);
        // Crucially, the mixed frame is the same length as the inputs — not the
        // sum of their lengths (which is the concatenation bug being fixed).
        assert_eq!(out.len(), a.len());
    }

    #[test]
    fn mix_soft_limits_summed_peaks_without_wrapping() {
        // Three near-full-scale samples sum to ~90k; i16 would wrap. The f32
        // accumulator + soft limiter must saturate near full scale (sign kept),
        // never wrap, and stay in range.
        let a = [30000i16];
        let out = mix_pcm_frames(&[(&a[..], 1.0), (&a[..], 1.0), (&a[..], 1.0)], 1.0);
        assert_eq!(out.len(), 1);
        // Summing 3×30000 then saturating must land above a single input (proof
        // it didn't wrap to a small/negative value) and near +full scale. The
        // `<= i16::MAX` bound is guaranteed by the output type, so a positive
        // lower bound is the meaningful check.
        assert!(out[0] > 30000, "saturates near +full scale, got {}", out[0]);
        let neg = [-30000i16];
        let out_neg = mix_pcm_frames(&[(&neg[..], 1.0), (&neg[..], 1.0), (&neg[..], 1.0)], 1.0);
        assert!(
            out_neg[0] < -30000,
            "saturates near -full scale, got {}",
            out_neg[0]
        );
    }

    #[test]
    fn soft_clip_is_unity_below_knee() {
        // Normal levels (below the ~-2.5 dBFS knee) pass through unchanged so
        // the limiter doesn't quietly attenuate ordinary speech.
        for s in [0i16, 100, -100, 10_000, -10_000, 20_000, -20_000] {
            assert_eq!(soft_clip_sample(s as f32), s);
        }
    }

    #[test]
    fn mix_applies_output_gain() {
        let a = [1000i16, -1000];
        let out = mix_pcm_frames(&[(&a[..], 1.0)], 0.5);
        assert_eq!(out, vec![500, -500]);
    }

    #[test]
    fn mix_uses_longest_frame_length() {
        // A shorter (e.g. truncated) frame contributes only its samples; the
        // mix length follows the longest input.
        let long = [10i16, 20, 30, 40];
        let short = [1i16, 1];
        let out = mix_pcm_frames(&[(&long[..], 1.0), (&short[..], 1.0)], 1.0);
        assert_eq!(out, vec![11, 21, 30, 40]);
    }

    #[test]
    fn mix_empty_input_is_empty() {
        let out = mix_pcm_frames(&[], 1.0);
        assert!(out.is_empty());
    }

    // -- Per-peer local mute / volume ----------------------------------------

    #[test]
    fn mix_applies_per_peer_gain_independently() {
        // The point of the feature: attenuating one speaker must leave the
        // other untouched, which a single master gain cannot express.
        let a = [1000i16, 1000];
        let b = [1000i16, 1000];
        let out = mix_pcm_frames(&[(&a[..], 0.5), (&b[..], 1.0)], 1.0);
        assert_eq!(out, vec![1500, 1500]);
    }

    #[test]
    fn mix_peer_gain_zero_silences_only_that_peer() {
        let muted = [5000i16, -5000];
        let audible = [1000i16, -1000];
        let out = mix_pcm_frames(&[(&muted[..], 0.0), (&audible[..], 1.0)], 1.0);
        assert_eq!(
            out,
            vec![1000, -1000],
            "a locally muted peer must contribute nothing while others continue"
        );
    }

    #[test]
    fn mix_per_peer_and_master_gain_compose() {
        let a = [1000i16];
        let out = mix_pcm_frames(&[(&a[..], 0.5)], 0.5);
        assert_eq!(out, vec![250], "peer gain then master gain");
    }

    #[test]
    fn mix_fractional_peer_gain_is_not_quantised_before_summing() {
        // Regression guard for the f32 accumulator. With integer accumulation
        // each peer's contribution would round to a whole sample first, so
        // four peers at 0.5 gain would drift from the exact result.
        let s = [3i16];
        let out = mix_pcm_frames(
            &[(&s[..], 0.5), (&s[..], 0.5), (&s[..], 0.5), (&s[..], 0.5)],
            1.0,
        );
        assert_eq!(out, vec![6], "4 x (3 x 0.5) must be 6, not 4 x round(1.5)");
    }

    #[test]
    fn peer_mix_defaults_to_unity_and_unmuted() {
        let d = PeerMix::default();
        assert!(!d.muted);
        assert_eq!(d.volume_pct, 100);
    }

    // ── Adaptive jitter buffer (next_jitter_depth) ──────────────────────────

    #[test]
    fn jitter_grows_immediately_on_high_underruns() {
        // 10% underruns (> grow ratio) → depth +1, streak reset.
        let (depth, streak) = next_jitter_depth(3, 4, 1000, 100);
        assert_eq!(depth, 4);
        assert_eq!(streak, 0);
    }

    #[test]
    fn jitter_does_not_grow_past_max() {
        let (depth, _) = next_jitter_depth(MAX_JITTER_DEPTH, 0, 1000, 500);
        assert_eq!(depth, MAX_JITTER_DEPTH);
    }

    #[test]
    fn jitter_shrinks_only_after_sustained_low_underruns() {
        // Below shrink ratio but streak not yet met → hold depth, bump streak.
        let (depth, streak) = next_jitter_depth(6, 2, 1000, 0);
        assert_eq!(depth, 6, "must not shrink before the streak threshold");
        assert_eq!(streak, 3);
        // One more low window brings the streak to the threshold → shrink.
        let (depth, streak) = next_jitter_depth(6, JITTER_SHRINK_STREAK - 1, 1000, 0);
        assert_eq!(depth, 5);
        assert_eq!(streak, 0);
    }

    #[test]
    fn jitter_does_not_shrink_past_min() {
        let (depth, _) = next_jitter_depth(MIN_JITTER_DEPTH, JITTER_SHRINK_STREAK, 1000, 0);
        assert_eq!(depth, MIN_JITTER_DEPTH);
    }

    #[test]
    fn jitter_steady_in_normal_band_resets_streak() {
        // Underruns between shrink and grow ratios → no change, streak reset.
        let (depth, streak) = next_jitter_depth(5, 3, 1000, 20); // 2%
        assert_eq!(depth, 5);
        assert_eq!(streak, 0);
    }

    #[test]
    fn jitter_no_frames_is_noop() {
        let (depth, streak) = next_jitter_depth(7, 2, 0, 0);
        assert_eq!((depth, streak), (7, 2));
    }

    // ── Underrun accounting (advance_voice_queues) ──────────────────────────

    const SLOT: std::time::Duration = std::time::Duration::from_millis(20);

    fn voice_receiver() -> CallController {
        let (mut ctrl, _cmd_tx, _event_rx) = CallController::new(None);
        ctrl.state = CallState::InCall;
        ctrl
    }

    #[test]
    fn hangup_discards_queued_and_late_speech_before_reconnect() {
        let mut ctrl = voice_receiver();
        ctrl.handle_room_audio("alice".into(), Some(7), vec![1]);
        ctrl.handle_stop_audio();
        assert!(ctrl.peer_buffering_since.is_empty());
        assert!(ctrl.room_peer_last_audio.is_empty());
        ctrl.handle_room_audio("alice".into(), None, vec![2]);
        ctrl.state = CallState::MicTest;
        ctrl.handle_room_audio("alice".into(), Some(8), vec![3]);
        assert!(ctrl.peer_jitter_queues.is_empty());
        ctrl.state = CallState::Connecting;
        ctrl.handle_room_audio("alice".into(), Some(7), vec![4]);
        assert_eq!(ctrl.peer_jitter_queues["alice"], [vec![4]]);
    }

    /// A controller with `peer` already playing: a full jitter buffer queued and
    /// played out. Returns it with the instant slots are counted from.
    fn playing_peer(peer: &str) -> (CallController, std::time::Instant) {
        let mut ctrl = voice_receiver();
        let t0 = std::time::Instant::now();
        for _ in 0..ctrl.jitter_depth {
            ctrl.handle_room_audio(peer.to_owned(), None, vec![0xF8]);
        }
        for slot in 1..=ctrl.jitter_depth as u32 {
            ctrl.advance_voice_queues(t0 + SLOT * slot);
        }
        (ctrl, t0)
    }

    /// The bug this dedup exists for. A client joins the room on every
    /// supernode it is multi-homed to and each member delivers the room's
    /// audio to its own participants, so the same frame arrives once per
    /// member. Queueing every copy replayed each 20 ms of speech and pushed
    /// real frames out of the jitter queue — garbled audio with no packet loss.
    #[test]
    fn multi_home_duplicate_frames_are_dropped() {
        let mut ctrl = voice_receiver();
        // Same frame delivered by four members, then the next frame.
        for _ in 0..4 {
            ctrl.handle_room_audio("alice".to_owned(), Some(7), vec![0xF8]);
        }
        ctrl.handle_room_audio("alice".to_owned(), Some(8), vec![0xF9]);
        let queued = ctrl.peer_jitter_queues.get("alice").map(|q| q.len());
        assert_eq!(queued, Some(2), "one frame per distinct seq");
        assert_eq!(ctrl.room_audio_dupes, 3);
    }

    /// Frames without a seq cannot be checked, so they must still play. Direct
    /// 1:1 audio takes this path and has no duplicates to suppress anyway.
    #[test]
    fn frames_without_a_seq_are_not_deduped() {
        let mut ctrl = voice_receiver();
        for _ in 0..3 {
            ctrl.handle_room_audio("alice".to_owned(), None, vec![0xF8]);
        }
        assert_eq!(
            ctrl.peer_jitter_queues.get("alice").map(|q| q.len()),
            Some(3)
        );
        assert_eq!(ctrl.room_audio_dupes, 0);
    }

    /// A seq older than the window is no longer remembered — it must not be
    /// mistaken for a duplicate if it legitimately recurs after a wrap.
    #[test]
    fn the_seq_window_is_bounded() {
        let mut ctrl = voice_receiver();
        for seq in 0..(ROOM_AUDIO_SEQ_WINDOW as u64 + 10) {
            ctrl.handle_room_audio("alice".to_owned(), Some(seq), vec![0xF8]);
        }
        let seen = ctrl.peer_recent_seqs.get("alice").expect("window");
        assert_eq!(seen.len(), ROOM_AUDIO_SEQ_WINDOW);
        assert_eq!(
            ctrl.room_audio_dupes, 0,
            "distinct seqs are never duplicates"
        );
    }

    #[test]
    fn voice_concealment_fades_smoothly_and_real_audio_resumes_at_full_gain() {
        for amplitude in [i16::MAX, i16::MIN] {
            let mut previous = amplitude.unsigned_abs();
            for slot in 1..=7 {
                let mut pcm = [amplitude; SAMPLES_PER_FRAME];
                fade_voice_concealment(&mut pcm, slot);
                if slot <= 2 {
                    assert_eq!(pcm, [amplitude; SAMPLES_PER_FRAME]);
                }
                for sample in pcm {
                    let level = sample.unsigned_abs();
                    assert!(level <= previous && previous - level <= 12);
                    previous = level;
                }
                if slot >= 5 {
                    assert_eq!(previous, 0);
                }
            }
            let mut resumed = [amplitude; SAMPLES_PER_FRAME];
            fade_voice_concealment(&mut resumed, 0);
            assert_eq!(resumed, [amplitude; SAMPLES_PER_FRAME]);
        }
    }

    #[test]
    fn short_voice_burst_plays_by_prebuffer_deadline_and_expires() {
        for seq in [None, Some(1)] {
            let mut ctrl = voice_receiver();
            ctrl.jitter_depth = 8;
            ctrl.handle_room_audio("alice".to_owned(), seq, vec![1]);
            let start = ctrl.room_peer_last_audio["alice"];
            assert!(ctrl.advance_voice_queues(start + SLOT * 7).0.is_empty());
            let (frames, _) = ctrl.advance_voice_queues(start + SLOT * 8);
            assert_eq!(frames, vec![("alice".to_owned(), Some(vec![1]))]);
            let (_, expired) = ctrl.advance_voice_queues(start + SLOT * 31);
            assert_eq!(expired, ["alice"]);
            assert!(!ctrl.peer_jitter_queues.contains_key("alice"));
        }
    }

    /// The bug this accounting exists for. A speaker releasing push-to-talk
    /// left ~27 empty slots before timing out as silent, every one was counted
    /// as an underrun, and each listener cut its own bitrate after every
    /// sentence someone else finished.
    #[test]
    fn a_push_to_talk_release_is_not_an_underrun() {
        let (mut ctrl, t0) = playing_peer("alice");
        let depth = ctrl.jitter_depth as u32;
        let mut slot = depth;
        while ctrl.peer_jitter_queues.contains_key("alice") {
            slot += 1;
            assert!(slot < 100, "the peer never timed out as silent");
            ctrl.advance_voice_queues(t0 + SLOT * slot);
        }
        assert!(slot > depth + 20, "precondition: a long run of empty slots");
        assert_eq!(ctrl.playout_underruns, 0);
        assert_eq!(ctrl.playout_frames, u64::from(depth));
    }

    /// Audio that resumes within what a jitter buffer could absorb was late, and
    /// still has to grow the buffer and back the bitrate off.
    #[test]
    fn a_brief_stall_still_counts_as_underruns() {
        let (mut ctrl, t0) = playing_peer("alice");
        let depth = ctrl.jitter_depth as u32;
        for slot in depth + 1..=depth + 3 {
            ctrl.advance_voice_queues(t0 + SLOT * slot);
        }
        assert_eq!(
            ctrl.playout_underruns, 0,
            "not known to be late until the audio is back"
        );

        ctrl.handle_room_audio("alice".to_owned(), None, vec![0xF8]);
        assert_eq!(ctrl.playout_underruns, 3);
        assert_eq!(ctrl.playout_frames, u64::from(depth) + 3);
    }

    /// Resuming after longer than the deepest buffer is a speaker pressing
    /// push-to-talk again, not a network stall.
    #[test]
    fn a_gap_longer_than_the_deepest_buffer_is_a_pause() {
        let (mut ctrl, t0) = playing_peer("alice");
        let depth = ctrl.jitter_depth as u32;
        for slot in depth + 1..=depth + MAX_UNDERRUN_GAP_FRAMES + 1 {
            ctrl.advance_voice_queues(t0 + SLOT * slot);
        }
        assert!(
            ctrl.peer_jitter_queues.contains_key("alice"),
            "precondition: not yet timed out as silent"
        );

        ctrl.handle_room_audio("alice".to_owned(), None, vec![0xF8]);
        assert_eq!(ctrl.playout_underruns, 0);
    }

    // ── Adaptive bitrate (next_bitrate) ─────────────────────────────────────

    #[test]
    fn bitrate_backs_off_under_heavy_loss() {
        let ceiling = 128_000;
        let out = next_bitrate(128_000, ceiling, 15.0);
        assert!(out < 128_000, "should back off above 10% loss, got {out}");
        assert_eq!(out, (128_000f32 * 0.8) as u32);
    }

    #[test]
    fn bitrate_holds_in_mid_loss_band() {
        assert_eq!(next_bitrate(96_000, 128_000, 6.0), 96_000);
    }

    #[test]
    fn bitrate_recovers_toward_ceiling_when_clean() {
        let out = next_bitrate(64_000, 128_000, 0.5);
        assert!(out > 64_000, "should ramp up when loss is low, got {out}");
        assert!(out <= 128_000, "must not exceed ceiling");
    }

    #[test]
    fn bitrate_never_exceeds_ceiling_or_floor() {
        // Recovery is capped at the ceiling.
        assert_eq!(next_bitrate(127_000, 128_000, 0.0), 128_000);
        // Back-off is floored at the minimum.
        assert_eq!(
            next_bitrate(MIN_OUTGOING_BITRATE_BPS, 128_000, 50.0),
            MIN_OUTGOING_BITRATE_BPS
        );
    }

    // ── Room ABR (update_room_loss_ema / next_room_bitrate) ─────────────────

    #[test]
    fn room_loss_ema_decays_fast_on_zero_underruns() {
        let ema = update_room_loss_ema(12.0, 0, 400);
        assert!(
            ema < 6.5,
            "zero-underrun window should halve EMA, got {ema}"
        );
    }

    #[test]
    fn room_loss_ema_ignores_sporadic_underruns() {
        // 2 PLC fills in a 400-frame window = 0.5% — below the 1% signal gate.
        let ema = update_room_loss_ema(8.0, 2, 400);
        assert!(
            ema < 8.0,
            "sporadic underruns should decay, not hold, got {ema}"
        );
    }

    #[test]
    fn room_loss_ema_rises_on_sustained_underruns() {
        let ema = update_room_loss_ema(2.0, 20, 400);
        assert!(ema > 2.0, "5% underrun window should raise EMA, got {ema}");
    }

    #[test]
    fn room_bitrate_recovers_in_mid_loss_band() {
        let out = next_room_bitrate(64_000, 128_000, 6.0);
        assert!(
            out > 64_000,
            "room ABR should ramp in 4-10% band, got {out}"
        );
        assert!(out <= 128_000);
    }

    #[test]
    fn room_bitrate_still_backs_off_under_heavy_loss() {
        let out = next_room_bitrate(128_000, 128_000, 15.0);
        assert_eq!(out, (128_000f32 * 0.8) as u32);
    }

    #[test]
    fn fec_hint_follows_the_loss_ema_and_caps_at_50() {
        assert_eq!(fec_hint_pct(0.0), 0);
        assert_eq!(fec_hint_pct(10.4), 10);
        assert_eq!(fec_hint_pct(10.5), 11);
        assert_eq!(fec_hint_pct(80.0), 50);
        assert_eq!(fec_hint_pct(-4.0), 0);
    }

    #[test]
    fn decoder_complexity_defaults_to_deep_plc_and_clamps() {
        let (mut ctrl, _tx, _rx) = CallController::new(None);
        assert_eq!(ctrl.decoder_complexity, DECODER_COMPLEXITY_DEFAULT);
        ctrl.apply_decoder_complexity(11);
        assert_eq!(ctrl.decoder_complexity, 10);
        ctrl.apply_decoder_complexity(-2);
        assert_eq!(ctrl.decoder_complexity, 0);
    }
}
