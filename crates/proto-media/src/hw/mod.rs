//! Runtime selection between the hardware (VA-API) and software (OpenH264)
//! H.264 encoders for the production RDP/VNC media paths (Linux only).
//!
//! Selection contract:
//!
//! - A hardware encoder is chosen only after a **real probe**: the libva
//!   core and DRM backend libraries load, a DRM node opens and
//!   initializes, the driver advertises a baseline-family H.264 encode
//!   profile and a slice entrypoint, and a full encoder round-trip at the
//!   probe geometry produces an access unit that passes the pipeline's
//!   SPS/PPS+IDR structure check, the SPS receiver-envelope validation
//!   (level 3.1, Baseline family — see `vaapi::sps`) **and** decodes back
//!   through OpenH264 with the right dimensions and luma polarity.
//!   Detection strings are never treated as proof of encodability.
//! - The factory is **lazy and non-blocking**: it validates the geometry
//!   against the H.264 level 3.1 envelope, consults the per-process probe
//!   cache, reserves a worker slot and spawns an isolated worker thread.
//!   It never probes, never builds driver state and never waits. The
//!   probe and the per-connection encoder construction happen on the
//!   first frame, on that worker.
//! - **Driver state lives only on the worker.** [`HwVideoEncoder`], the
//!   handle the session task owns, is a thin proxy: it copies each frame
//!   into the worker's queue and awaits the response under a bounded
//!   timeout. The probe (when the cache is cold), the encoder
//!   construction, every FFI encode call and the encoder's teardown
//!   (`Drop`, including a hung `vaDestroy*`) run on the worker thread —
//!   a hung driver call can never block a session task, and dropping the
//!   proxy never runs driver cleanup on the calling thread.
//! - **Budgets**: the first frame awaits one single startup budget
//!   ([`HARDWARE_TIMEOUT`], covering probe + construction + first encode);
//!   every later frame awaits [`FRAME_TIMEOUT`]. A timeout marks the
//!   proxy dead and errors the frame, and the pipeline's existing guard
//!   retries that frame as a software IDR and stays on software.
//! - **Process-wide worker cap** ([`MAX_HW_WORKERS`]): a hung worker
//!   holds its slot forever, so the number of startable/hung workers is
//!   bounded per process — never one unbounded thread per session or
//!   resize. When the cap is reached the factory returns `None` and new
//!   connections encode in software immediately.
//! - The probe result is cached **per process** (success or failure): a
//!   healthy system probes once, a broken (non-hung) system stalls once
//!   and every later connection short-circuits to software without
//!   spawning a worker. The cached spec binds the **verified DRM node and
//!   its access mode**: per-connection construction reopens exactly that
//!   device (never re-enumerating), and the probe verifies the full encode
//!   path per device, so a node that initializes but cannot encode (e.g.
//!   decode-only) is skipped instead of caching a process-wide failure.
//! - Geometries above the level 3.1 envelope (3600 macroblocks; 1080p =
//!   8160) are rejected before any worker is spawned: the WebRTC layer
//!   advertises `profile-level-id=42e01f`, so the hardware path stays
//!   inside the negotiated receiver limits and oversized desktops encode
//!   in software.
//! - `CRACAMOLE_FORCE_SOFTWARE_VIDEO` (values `1`/`true`/`yes`/`on`,
//!   case-insensitive; unset, `0` or any other value means auto) skips
//!   the probe entirely and pins the software encoder — the predictable
//!   forced-software mode.
//! - The default single-binary deployment is unchanged: libva and
//!   libva-drm are dlopen'ed at runtime, so no mandatory external runtime
//!   dependency is added.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::OnceLock;
use std::time::Duration;

use crate::{EncodedFrame, MediaError, VideoEncoder};

use vaapi::VaapiSpec;

mod vaapi;

#[cfg(test)]
mod mock_tests;

/// Environment switch pinning the software encoder (see module docs).
pub const FORCE_SOFTWARE_VIDEO_ENV: &str = "CRACAMOLE_FORCE_SOFTWARE_VIDEO";

/// The single startup budget: the first frame awaits probe + encoder
/// construction + first encode on the worker under this wall-clock bound.
pub const HARDWARE_TIMEOUT: Duration = Duration::from_secs(3);

/// The per-frame budget for every frame after the first: a hung driver
/// call (e.g. `vaSyncSurface`) errors the frame after this bound and the
/// pipeline falls back to software.
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Process-wide cap on live hardware-encoder workers. A worker that
/// hangs inside a driver call holds its slot forever; the cap bounds
/// total exposure (startable + hung) per process. Reserves are released
/// when a worker retires normally.
pub(crate) const MAX_HW_WORKERS: usize = 4;

/// Pure parse of the forced-software switch: only the explicit truthy
/// values force software; unset, `0` and anything else mean auto-select.
pub fn force_software_from(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) => matches!(v.as_str(), "1" | "true" | "yes" | "on"),
        None => false,
    }
}

fn force_software_from_env() -> bool {
    force_software_from(std::env::var(FORCE_SOFTWARE_VIDEO_ENV).ok().as_deref())
}

/// Injection seam for the selection layer. Production uses the defaults
/// (scan `/dev/dri`, dlopen the standard libva sonames, read the env
/// switch); tests inject mock library paths / fake node files / a forced
/// flag / short budgets / a worker cap.
#[derive(Debug, Clone)]
pub(crate) struct HwEnv {
    /// Pin software without probing.
    pub force_software: bool,
    /// Absolute dlopen target override for the libva core (`None`: the
    /// standard soname).
    pub library: Option<PathBuf>,
    /// Absolute dlopen target override for the libva DRM backend
    /// (`None`: the standard soname).
    pub drm_library: Option<PathBuf>,
    /// DRM node candidate list override (`None`: enumerate `/dev/dri`).
    pub drm_nodes: Option<Vec<PathBuf>>,
    /// The single startup budget (first frame: probe + construction +
    /// first encode).
    pub start_timeout: Duration,
    /// The per-frame budget for later frames.
    pub frame_timeout: Duration,
}

impl Default for HwEnv {
    fn default() -> Self {
        Self {
            force_software: force_software_from_env(),
            library: None,
            drm_library: None,
            drm_nodes: None,
            start_timeout: HARDWARE_TIMEOUT,
            frame_timeout: FRAME_TIMEOUT,
        }
    }
}

/// The per-process probe cache: `Some(None)` = a probe already failed
/// (every later connection short-circuits to software without spawning a
/// worker), `Some(Some(_))` = the driver-independent facts of a success,
/// `None` = not probed yet. Workers publish their result with `set` (first
/// wins); a hung probe never publishes, which the worker cap bounds.
static PROBE_CACHE: OnceLock<Option<VaapiSpec>> = OnceLock::new();

/// Live worker threads (reserved before spawn, released when a worker
/// retires — including after its encoder teardown completes, so a hung
/// teardown holds the slot).
static LIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// The process-wide worker cap; tests tighten/loosen it via
/// [`set_worker_cap`], production keeps [`MAX_HW_WORKERS`].
static WORKER_CAP: AtomicUsize = AtomicUsize::new(MAX_HW_WORKERS);

fn reserve_worker_slot() -> bool {
    loop {
        let current = LIVE_WORKERS.load(Ordering::Acquire);
        if current >= WORKER_CAP.load(Ordering::Acquire) {
            return false;
        }
        if LIVE_WORKERS
            .compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
    }
}

fn release_worker_slot() {
    LIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
}

/// One frame request: the copied RGBA buffer, the keyframe flag and the
/// responder for the single result (or diagnostic reason).
struct EncodeCommand {
    rgba: Vec<u8>,
    force: bool,
    resp: tokio::sync::oneshot::Sender<Result<EncodedFrame, String>>,
}

/// The per-connection handle the session task owns: a thin proxy that
/// forwards frames to the isolated worker and awaits each response under
/// a bounded timeout. It holds no driver state whatsoever. Dropping it
/// drops the command sender, which disconnects the worker; the worker
/// then tears the encoder down **on its own thread** (a hung teardown
/// stalls only that worker, holding its slot).
struct HwVideoEncoder {
    tx: mpsc::Sender<EncodeCommand>,
    dimensions: (u32, u32),
    start_budget: Duration,
    frame_budget: Duration,
    /// Whether the first frame (which carries the one-time startup) has
    /// been dispatched.
    started: bool,
    /// Set after a timeout or worker loss: later calls fail fast instead
    /// of re-entering a dead worker. (The pipeline falls back to software
    /// after the first failure anyway.)
    dead: bool,
}

impl VideoEncoder for HwVideoEncoder {
    fn encode_async<'a>(
        &'a mut self,
        rgba: &'a [u8],
        force_keyframe: bool,
    ) -> Pin<Box<dyn Future<Output = Result<EncodedFrame, MediaError>> + Send + 'a>> {
        let budget = if self.started {
            self.frame_budget
        } else {
            self.start_budget
        };
        self.started = true;
        // The frame is copied into the worker's queue: driver state never
        // crosses the thread boundary, and the session task only awaits a
        // bounded response. At the gate's largest geometry (720p) the
        // copy is ~3.7 MB ≈ 0.4 ms — far inside the frame budget.
        let owned = rgba.to_vec();
        Box::pin(async move {
            if self.dead {
                return Err(MediaError::Backend("hardware encoder worker unavailable"));
            }
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            let command = EncodeCommand {
                rgba: owned,
                force: force_keyframe,
                resp: resp_tx,
            };
            if self.tx.send(command).is_err() {
                // The worker is gone (it only exits via disconnect after
                // a prior failure); never re-enter it.
                self.dead = true;
                return Err(MediaError::Backend("hardware encoder worker exited"));
            }
            match tokio::time::timeout(budget, resp_rx).await {
                Ok(Ok(result)) => result.map_err(|_reason| {
                    // The worker already logged the diagnostic reason.
                    MediaError::Backend("VA-API hardware encoder failed")
                }),
                Ok(Err(_disconnected)) => {
                    self.dead = true;
                    tracing::warn!("VA-API hardware worker exited before responding");
                    Err(MediaError::Backend("hardware encoder worker exited"))
                }
                Err(_elapsed) => {
                    self.dead = true;
                    tracing::warn!(
                        budget = ?budget,
                        "VA-API hardware frame exceeded its budget; falling back to software"
                    );
                    Err(MediaError::Backend("VA-API hardware encoder timed out"))
                }
            }
        })
    }

    fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }
}

/// The worker's startup inputs, moved into the thread.
struct WorkerStartup {
    library: Option<PathBuf>,
    drm_library: Option<PathBuf>,
    nodes: Option<Vec<PathBuf>>,
    width: u32,
    height: u32,
    spec_hint: Option<VaapiSpec>,
    cache_probe: bool,
}

/// The worker thread body: lazily starts (probe when the cache is cold,
/// then construct the encoder), then serves frames until the proxy
/// disconnects. Everything that can hang inside a driver call happens
/// here — on this thread, holding its slot.
fn run_worker(inputs: WorkerStartup, rx: mpsc::Receiver<EncodeCommand>) {
    let WorkerStartup {
        library,
        drm_library,
        nodes,
        width,
        height,
        spec_hint,
        cache_probe,
    } = inputs;
    let mut encoder: Option<vaapi::VaapiH264Encoder> = None;
    let mut startup_failure: Option<String> = None;
    // `recv` blocks until a command arrives or the last sender (the
    // proxy) drops — the disconnect ends the loop without any caller
    // waiting.
    while let Ok(command) = rx.recv() {
        if encoder.is_none() && startup_failure.is_none() {
            match startup(
                library.as_deref(),
                drm_library.as_deref(),
                nodes.as_deref(),
                spec_hint.as_ref(),
                cache_probe,
                width,
                height,
            ) {
                Ok(instance) => encoder = Some(instance),
                Err(reason) => {
                    tracing::warn!(
                        width,
                        height,
                        reason,
                        "VA-API hardware startup failed; using software openh264"
                    );
                    startup_failure = Some(reason);
                }
            }
        }
        let reply = match encoder.as_mut() {
            Some(instance) => match instance.encode_inner(&command.rgba, command.force) {
                Ok(frame) => Ok(frame),
                Err(reason) => {
                    tracing::warn!(width, height, reason, "VA-API encode failed");
                    Err(reason)
                }
            },
            None => Err(startup_failure
                .clone()
                .unwrap_or_else(|| "hardware encoder unavailable".to_string())),
        };
        let _ = command.resp.send(reply);
    }
    // Explicit teardown before the slot is released: a hung `Drop`
    // (cleanup fault) must keep holding the worker slot, so the encoder
    // drops — and any hang inside its `Drop` happens — before
    // `release_worker_slot`.
    drop(encoder);
    release_worker_slot();
}

/// One-time worker startup: probe (unless the cache already answered)
/// then construct the per-connection encoder at the real geometry. The
/// construction reopens exactly the node the probe bound into the spec
/// (and the access mode that opened it) — it never re-enumerates, so the
/// connection encodes on the device that passed the full verification.
fn startup(
    library: Option<&Path>,
    drm_library: Option<&Path>,
    nodes: Option<&[PathBuf]>,
    spec_hint: Option<&VaapiSpec>,
    cache_probe: bool,
    width: u32,
    height: u32,
) -> Result<vaapi::VaapiH264Encoder, String> {
    let spec = match spec_hint {
        Some(spec) => spec.clone(),
        None => match vaapi::probe(library, drm_library, nodes) {
            Ok(spec) => {
                if cache_probe {
                    // First writer wins; a concurrent probe's result is
                    // equally valid.
                    let _ = PROBE_CACHE.set(Some(spec.clone()));
                    tracing::debug!("VA-API probe result published to the process cache");
                }
                spec
            }
            Err(reason) => {
                if cache_probe {
                    let _ = PROBE_CACHE.set(None);
                }
                return Err(reason);
            }
        },
    };
    vaapi::VaapiH264Encoder::new_for_device(
        library,
        drm_library,
        &spec.node,
        spec.node_writable,
        &spec,
        width,
        height,
    )
}

/// Production entry point: the factory handed to
/// [`crate::VideoPipeline::with_preferred_encoder`] by the RDP and VNC
/// media paths. Non-blocking: validates the geometry, consults the probe
/// cache, reserves a worker slot and returns the proxy — or `None`
/// (software OpenH264) when forced off, over the level 3.1 envelope,
/// cached-failed, or cap-exhausted.
pub fn preferred_video_encoder(width: u32, height: u32) -> Option<Box<dyn VideoEncoder>> {
    select(&HwEnv::default(), width, height, true)
}

/// Uncached core used by tests: every call spawns a fresh worker that
/// probes and constructs with the injected environment. Production
/// callers go through [`preferred_video_encoder`], which caches the probe
/// per process.
#[cfg(test)]
pub(crate) fn preferred_video_encoder_with(
    env: &HwEnv,
    width: u32,
    height: u32,
) -> Option<Box<dyn VideoEncoder>> {
    select(env, width, height, false)
}

fn select(
    env: &HwEnv,
    width: u32,
    height: u32,
    cache_probe: bool,
) -> Option<Box<dyn VideoEncoder>> {
    if env.force_software {
        tracing::debug!(
            env = FORCE_SOFTWARE_VIDEO_ENV,
            "hardware video encoding forced off; using software openh264"
        );
        return None;
    }
    // Level 3.1 envelope gate: oversized geometries never reach a worker
    // (the session advertises `42e01f`; see `vaapi::LEVEL_IDC`).
    if !vaapi::geometry_within_h264_level(width, height) {
        tracing::warn!(
            width,
            height,
            "geometry exceeds H.264 level 3.1 MaxFS (3600 macroblocks); using software openh264"
        );
        return None;
    }
    let spec_hint = if cache_probe {
        match PROBE_CACHE.get() {
            Some(None) => {
                tracing::debug!(
                    "VA-API probe previously failed; using software openh264 without probing"
                );
                return None;
            }
            Some(Some(spec)) => Some(spec.clone()),
            // Cold cache: this worker probes and publishes.
            None => None,
        }
    } else {
        None
    };
    if !reserve_worker_slot() {
        tracing::warn!(
            cap = WORKER_CAP.load(Ordering::Acquire),
            width,
            height,
            "hardware video worker cap reached (hung or busy workers); using software openh264"
        );
        return None;
    }
    let library = env.library.clone();
    let drm_library = env.drm_library.clone();
    let nodes = env.drm_nodes.clone();
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("cracamole-hw-video".into())
        .spawn(move || {
            run_worker(
                WorkerStartup {
                    library,
                    drm_library,
                    nodes,
                    width,
                    height,
                    spec_hint,
                    cache_probe,
                },
                rx,
            );
        });
    match spawned {
        Ok(_) => Some(Box::new(HwVideoEncoder {
            tx,
            dimensions: (width, height),
            start_budget: env.start_timeout,
            frame_budget: env.frame_timeout,
            started: false,
            dead: false,
        })),
        Err(error) => {
            release_worker_slot();
            tracing::warn!(
                width,
                height,
                %error,
                "could not spawn the hardware video worker; using software openh264"
            );
            None
        }
    }
}

/// Number of live hardware-encoder workers (test hook: hang scenarios
/// assert slot accounting).
#[cfg(test)]
pub(crate) fn live_worker_count() -> usize {
    LIVE_WORKERS.load(Ordering::Acquire)
}

/// Override the process-wide worker cap (test hook: hang scenarios
/// tighten it to prove the cap short-circuits to software).
#[cfg(test)]
pub(crate) fn set_worker_cap(cap: usize) {
    WORKER_CAP.store(cap, Ordering::Release);
}
