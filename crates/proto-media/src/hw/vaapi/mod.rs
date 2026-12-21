//! VA-API H.264 hardware encoder (Stage 1, revising D-09's FFmpeg plan).
//!
//! This module implements the hardware side of the crate's video
//! contract on top of libva's slice-level H.264 encode entrypoints,
//! loaded at runtime (see [`ffi`]). The design follows the battle-tested
//! FFmpeg `vaapi_encode` flow:
//!
//! - Two libraries are dlopen'ed separately: the core `libva.so.2`
//!   ([`VaapiLibrary`]) and the DRM backend `libva-drm.so.2`
//!   ([`DrmLibrary`], which exports `vaGetDisplayDRM` on standard
//!   Linux). Each handle lives as long as its function pointers are in
//!   use; the encoder keeps both for its lifetime.
//! - One encode **context** per connection, created from a config whose
//!   profile is constrained-baseline preferred. The WebRTC layer
//!   advertises `profile-level-id=42e01f` (Baseline family, **level
//!   3.1** — see `cracamole-web/src/rtc.rs`), so the sequence parameters
//!   request level 3.1, geometries above its MaxFS (3600 macroblocks;
//!   720p = 80x45 exactly) are rejected before any driver state is
//!   created, and every access unit's SPS is validated against the same
//!   envelope ([`sps`]). Main/High profiles are never selected — a
//!   higher-profile bitstream would break the negotiated session.
//! - Per frame: write the converted frame into the input surface (via a
//!   derived-image buffer mapped for CPU access; the surface fourcc decides
//!   the layout — planar I420 or two-plane NV12, anything else is rejected
//!   at construction), submit sequence/picture/slice parameter buffers
//!   (plus the rate-control misc parameter on IDRs), then
//!   `vaBeginPicture(input)` → `vaRenderPicture` → `vaEndPicture` →
//!   `vaSyncSurface`, read the coded access unit from the
//!   `VAEncCodedBufferType` segment list, and validate the SPS fields.
//! - Low-latency by construction: presentation order equals decode order,
//!   one reference (the immediately preceding picture), no B-frames, no
//!   reordering, and every encoded AU is read synchronously before the next
//!   frame starts — there is no queue. All of this runs on the dedicated
//!   isolated worker thread the selection layer (`crate::hw`) owns per
//!   connection: driver state never touches a session task, and a hung
//!   driver call stalls only that worker (bounded by the process-wide
//!   worker cap).
//! - Every failure (missing library, no usable render node, permission
//!   denied, unsupported geometry, driver rejection, garbage output, SPS
//!   envelope violation) is a `Result::Err` with a diagnostic reason; the
//!   selection layer falls back to the statically linked software encoder,
//!   and the pipeline's existing first-frame guard retries any mid-stream
//!   failure as an independently decodable software IDR.
//! - **Per-device verification**: the probe walks the DRM node candidates
//!   and only accepts a node whose *full* encode path works — open,
//!   initialize, capability query, encoder construction, a real test encode
//!   and the decode-back gate. The winning node and the access mode that
//!   opened it are bound into the [`VaapiSpec`]; per-connection encoders
//!   reopen exactly that node (never re-enumerate), so a decode-only node
//!   that initializes successfully can never mask a later encode-capable
//!   node, and a connection can never drift onto a different device.
//!
//! The RGBA→YUV conversion is BT.601 video-range integer arithmetic done
//! on the CPU (the same stage the software encoder performs internally);
//! the driver-facing surfaces stay `VA_RT_FORMAT_YUV420` (the most
//! universally supported VAAPI encode input), and the derived-image fourcc
//! selects between a planar-I420 and a two-plane NV12 write (NV12 is the
//! common Intel/AMD internal layout; NV21 and other fourccs are rejected
//! with a diagnostic rather than misinterpreted). Linux-only: the
//! selection layer exposes a `None` stub elsewhere.

use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use openh264::formats::YUVSource as _;

use crate::pipeline::valid_access_unit;
use crate::EncodedFrame;

pub(crate) mod ffi;
mod sps;

#[cfg(test)]
mod tests;

use self::sps::validate_access_unit_sps;

use self::ffi::{
    misc_parameter_buffer, pic_fields_value, seq_fields_value, DrmLibrary, VACodedBufferSegment,
    VAConfigAttrib, VADisplay, VAEncMiscParameterRateControl, VAEncPictureParameterBufferH264,
    VAEncSequenceParameterBufferH264, VAEncSliceParameterBufferH264, VAEntrypoint, VAImage,
    VAPictureH264, VAProfile, VaapiLibrary, VA_CONFIG_ATTRIB_RATE_CONTROL,
    VA_CONFIG_ATTRIB_RT_FORMAT, VA_ENC_CODED_BUFFER_TYPE, VA_ENC_MISC_PARAMETER_BUFFER_TYPE,
    VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL, VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE,
    VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE, VA_ENC_SLICE_PARAMETER_BUFFER_TYPE,
    VA_ENTRYPOINT_ENC_SLICE, VA_ENTRYPOINT_ENC_SLICE_LP, VA_INVALID_ID, VA_PROFILE_H264_BASELINE,
    VA_PROFILE_H264_CONSTRAINED_BASELINE, VA_PROGRESSIVE, VA_RC_CBR, VA_RC_CQP, VA_RC_VBR,
    VA_RC_VBR_CONSTRAINED, VA_RT_FORMAT_YUV420, VA_STATUS_SUCCESS,
};

/// Probe geometry: even (I420-legal) and macroblock-misaligned
/// (130 = 8×16 + 2), so the probe also exercises the SPS cropping path and
/// the decode check verifies the cropped output dimensions exactly.
pub const PROBE_WIDTH: u32 = 130;
pub const PROBE_HEIGHT: u32 = 130;

/// Periodic IDR ceiling in frames, mirroring the software encoder's
/// `INTRA_PERIOD_FRAMES` in `crate::encoder` (rare periodic IDRs;
/// reconnects and PLI/FIR use forced keyframes).
const INTRA_PERIOD_FRAMES: u64 = 300;

/// Frame-number / POC modulus: the generated SPS uses
/// `log2_max_frame_num_minus4 = 0` and `log2_max_pic_order_cnt_lsb_minus4
/// = 0`, giving 4-bit frame_num and POC lsb. Decode order equals display
/// order with a single reference, so the 16-value wrap is unambiguous to a
/// conforming decoder (the consecutive-picture lsb delta is +1).
const FRAME_NUM_MODULUS: u16 = 16;

/// Target bitrate, identical to the software encoder's default so both
/// backends pace the WebRTC sender the same way.
const TARGET_BITRATE_BPS: u32 = crate::encoder::DEFAULT_BITRATE_BPS;

/// H.264 level 3.1 (`level_idc = 31`): exactly the level the WebRTC layer
/// advertises (`profile-level-id=42e01f`, see `cracamole-web/src/rtc.rs`).
/// Browsers are never assumed to ignore the negotiation, so the hardware
/// path stays inside the advertised envelope: the sequence parameters
/// request level 3.1, [`geometry_within_h264_level`] rejects geometries
/// above level 3.1's MaxFS before any driver state is created, and
/// [`sps`] validates every produced access unit's SPS against the same
/// envelope. At the product's ~29.4 fps pacing (`VIDEO_INTERVAL` 34 ms in
/// both protocol sessions) 3600 macroblocks also satisfy level 3.1's
/// MaxMBPS (108000 = 3600 x 30).
const LEVEL_IDC: u8 = 31;

/// H.264 level 3.1 MaxFS: the hardware path is capped at 3600 macroblocks
/// (720p = 80x45 exactly; 1080p = 8160 is rejected → software).
const MAX_MACROBLOCKS_LEVEL_3_1: u64 = 3600;

/// Whether a geometry fits the hardware path's level 3.1 envelope: the
/// coded frame (macroblock-padded) stays within MaxFS. Overflow-free for
/// every `u32` geometry.
pub(crate) fn geometry_within_h264_level(width: u32, height: u32) -> bool {
    let mb_width = u64::from(width.div_ceil(16));
    let mb_height = u64::from(height.div_ceil(16));
    mb_width * mb_height <= MAX_MACROBLOCKS_LEVEL_3_1
}

/// Input-surface fourcc codes, mirrored from libva's `va/va.h`
/// (`VA_FOURCC_*`, little-endian four-character codes):
///
/// - I420 (`'I','4','2','0'`): three planes — Y, then U, then V.
/// - NV12 (`'N','V','1','2'`): two planes — Y, then U and V interleaved
///   in pairs with **U first** (the common Intel/AMD internal layout for
///   `VA_RT_FORMAT_YUV420` encode surfaces).
///
/// NV21 (`'N','V','2','1'`, V-first interleaving) and every other fourcc
/// are rejected with a diagnostic: a different three-plane format must
/// never be written as if it were I420, and an interleaved-V layout must
/// never be written as NV12.
pub(crate) const FOURCC_I420: u32 = 0x3032_3449;
pub(crate) const FOURCC_NV12: u32 = 0x3231_564E;

/// The input-surface layout the derived image's fourcc resolved to. The
/// per-frame conversion writes the matching plane layout; the choice is
/// made once at construction (after `vaDeriveImage`) and never changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputSurfaceFormat {
    /// Three planes: Y / U / V (I420).
    I420,
    /// Two planes: Y / interleaved UV, U first (NV12).
    Nv12,
}

/// Core libva soname tried at runtime when no override is injected:
/// libva.so.2, the current VA-API 2.x series. (The former libva.so.1
/// fallback is removed: its ABI was never demonstrated and no supported
/// distribution ships it alongside a working encoder.)
const LIBVA_SONAMES: [&str; 1] = ["libva.so.2"];

/// libva DRM backend soname: on standard Linux `vaGetDisplayDRM` lives in
/// `libva-drm.so.2`, not in the core library (the symbol is defined in
/// `va/drm/va_drm.c`, built into the DRM backend).
const LIBVA_DRM_SONAMES: [&str; 1] = ["libva-drm.so.2"];

/// Coded-buffer sizing mirrors FFmpeg's conservative bound
/// (`3 * w * h + 64 KiB`): the largest plausible compressed AU plus header
/// slack.
fn coded_buffer_size(width: u32, height: u32) -> Result<u32, String> {
    let raw = (width as u64)
        .checked_mul(height as u64)
        .and_then(|v| v.checked_mul(3))
        .and_then(|v| v.checked_add(1 << 16))
        .ok_or_else(|| format!("geometry {width}x{height} overflows the coded-buffer bound"))?;
    u32::try_from(raw).map_err(|_| format!("coded buffer {raw} bytes exceeds u32"))
}

// ---------------------------------------------------------------------------
// Runtime selection (pure functions, unit-testable without any driver).
// ---------------------------------------------------------------------------

/// Chooses the H.264 profile to encode with.
///
/// Preference: constrained-baseline (matches the negotiated WebRTC
/// `42e01f`), then plain baseline. Main/High are deliberately never
/// selected: their SPS `profile_idc` would violate the negotiated session
/// profile, so a driver that only offers them is rejected (software
/// fallback) instead of producing an incompatible bitstream.
pub fn select_profile(profiles: &[VAProfile]) -> Option<VAProfile> {
    if profiles.contains(&VA_PROFILE_H264_CONSTRAINED_BASELINE) {
        Some(VA_PROFILE_H264_CONSTRAINED_BASELINE)
    } else if profiles.contains(&VA_PROFILE_H264_BASELINE) {
        Some(VA_PROFILE_H264_BASELINE)
    } else {
        None
    }
}

/// Chooses the encode entrypoint: slice-level preferred, low-power slice
/// entrypoint accepted as a fallback.
pub fn select_entrypoint(entrypoints: &[VAEntrypoint]) -> Option<VAEntrypoint> {
    if entrypoints.contains(&VA_ENTRYPOINT_ENC_SLICE) {
        Some(VA_ENTRYPOINT_ENC_SLICE)
    } else if entrypoints.contains(&VA_ENTRYPOINT_ENC_SLICE_LP) {
        Some(VA_ENTRYPOINT_ENC_SLICE_LP)
    } else {
        None
    }
}

/// Rate-control preference for the config attribute: VBR first (bitrate
/// target like the software encoder), then CBR, constrained VBR; CQP is
/// accepted only when nothing else is advertised (constant quality keeps
/// the stream decodable but makes the bitrate unpredictable, which the
/// WebRTC sender prefers to avoid — recorded in the probe log).
pub fn select_rate_control(supported: Option<u32>) -> u32 {
    const PREFERENCE: [(u32, &str); 4] = [
        (VA_RC_VBR, "vbr"),
        (VA_RC_CBR, "cbr"),
        (VA_RC_VBR_CONSTRAINED, "vbr-constrained"),
        (VA_RC_CQP, "cqp"),
    ];
    match supported {
        Some(mask) => PREFERENCE
            .iter()
            .find(|(bit, _)| mask & bit != 0)
            .map_or(VA_RC_VBR, |(bit, _)| *bit),
        None => VA_RC_VBR,
    }
}

/// The driver-independent facts a successful probe established; cached per
/// process and reused by every per-connection encoder construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaapiSpec {
    /// The DRM node that passed the full per-device verification (probe
    /// phase). Per-connection encoders reopen exactly this node — they
    /// never re-enumerate, so a connection can never drift onto a
    /// different (e.g. decode-only) device.
    pub node: PathBuf,
    /// The access mode that opened [`VaapiSpec::node`]: `true` = the
    /// device opened read-write (the normal case for a render node the
    /// user may write to), `false` = read-only was the mode that worked.
    /// Reopening uses the same mode.
    pub node_writable: bool,
    /// Selected H.264 profile (baseline family only).
    pub profile: VAProfile,
    /// Selected encode entrypoint.
    pub entrypoint: VAEntrypoint,
    /// Selected rate-control mode bit (`VA_RC_*`).
    pub rc_mode: u32,
    /// Whether the rate-control choice came from a driver advertisement
    /// (false: defaulted to VBR because the query was empty/failed).
    pub rc_advertised: bool,
    /// libva client major version (diagnostics).
    pub libva_major: i32,
    /// libva client minor version (diagnostics).
    pub libva_minor: i32,
}

// ---------------------------------------------------------------------------
// Environment seams (production defaults vs. injected test doubles).
// ---------------------------------------------------------------------------

/// Loads the core libva library: an injected absolute path wins (tests),
/// otherwise the standard soname is tried. The DRM display factory is a
/// separate library — see [`load_drm_library`].
fn load_library(library: Option<&Path>) -> Result<VaapiLibrary, String> {
    if let Some(path) = library {
        return VaapiLibrary::load(path.as_os_str());
    }
    let mut reasons = Vec::new();
    for soname in LIBVA_SONAMES {
        match VaapiLibrary::load(std::ffi::OsStr::new(soname)) {
            Ok(lib) => return Ok(lib),
            Err(reason) => reasons.push(reason),
        }
    }
    Err(format!("libva not available ({})", reasons.join("; ")))
}

/// Loads the libva DRM backend (`vaGetDisplayDRM`): an injected absolute
/// path wins (tests), otherwise the standard soname is tried. On standard
/// Linux this symbol is NOT in the core `libva.so.2`, so the two
/// libraries are loaded and held separately.
fn load_drm_library(drm_library: Option<&Path>) -> Result<DrmLibrary, String> {
    if let Some(path) = drm_library {
        return DrmLibrary::load(path.as_os_str());
    }
    let mut reasons = Vec::new();
    for soname in LIBVA_DRM_SONAMES {
        match DrmLibrary::load(std::ffi::OsStr::new(soname)) {
            Ok(lib) => return Ok(lib),
            Err(reason) => reasons.push(reason),
        }
    }
    Err(format!(
        "libva DRM backend not available ({})",
        reasons.join("; ")
    ))
}

/// Enumerates DRM nodes, render nodes first (the modern headless path),
/// then primary nodes; each group sorted by name for determinism.
fn enumerate_drm_nodes() -> Vec<PathBuf> {
    let mut nodes = Vec::new();
    let Ok(entries) = std::fs::read_dir("/dev/dri") else {
        return nodes;
    };
    let mut renders: Vec<PathBuf> = Vec::new();
    let mut cards: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_name().to_string_lossy().as_ref() {
            name if name.starts_with("renderD") => renders.push(path),
            name if name.starts_with("card") => cards.push(path),
            _ => {}
        }
    }
    renders.sort();
    cards.sort();
    nodes.extend(renders);
    nodes.extend(cards);
    nodes
}

/// Opens the first usable DRM node and derives an initialized VA display
/// from it. Returns the fd owner, the display, and the libva client
/// version reported by `vaInitialize`.
///
/// Tries each node read-write then read-only (encoding normally needs the
/// render node writable; a read-only fd still derives a display and lets
/// the driver decide). A null display or a failed `vaInitialize` moves on
/// to the next node; an uninitialized display is never terminated.
/// Opens one DRM node in one access mode and initializes the VA display
/// on it. The per-device probe and the bound per-connection construction
/// both go through here; the candidate walk lives in [`probe`].
///
/// `writable` selects the open mode: `true` tries read-write first (the
/// normal render-node case), `false` read-only. The returned `File` keeps
/// the fd (and thus the display) alive; the caller must `vaTerminate` the
/// display before dropping it (the encoder's `Drop` does exactly that).
fn open_node(
    drm: &DrmLibrary,
    lib: &VaapiLibrary,
    path: &Path,
    writable: bool,
) -> Result<(File, VADisplay, i32, i32), String> {
    let opened = OpenOptions::new().read(true).write(writable).open(path);
    let file = opened.map_err(|error| format!("{}: {error}", path.display()))?;
    // SAFETY: the fd comes from the File we own; vaGetDisplayDRM
    // only reads the fd to identify the DRM node.
    let display = unsafe { (drm.va_get_display_drm)(file.as_raw_fd()) };
    if display.is_null() {
        return Err(format!("{}: not a usable DRM node", path.display()));
    }
    let mut major = 0;
    let mut minor = 0;
    // SAFETY: display valid; out-params valid.
    let status = unsafe { (lib.va_initialize)(display, &mut major, &mut minor) };
    if status != VA_STATUS_SUCCESS {
        // Standard libva cleanup for a display whose vaInitialize failed:
        // vaTerminate tears down whatever the driver opened and destroys
        // the display context (va.c: vaTerminate → vaDestroy), so the
        // failed candidate leaks nothing before the file closes.
        unsafe { (lib.va_terminate)(display) };
        return Err(format!(
            "{}: vaInitialize failed: {}",
            path.display(),
            lib.status_str(status)
        ));
    }
    Ok((file, display, major, minor))
}

/// Best-effort cleanup helpers; driver failures during teardown are logged
/// by the caller's Drop and otherwise ignored (nothing can be done about
/// them, and leaking is preferable to panicking in Drop).
fn destroy_config(lib: &VaapiLibrary, display: VADisplay, config: u32) {
    if config != VA_INVALID_ID {
        // SAFETY: config id belongs to this display.
        unsafe { (lib.va_destroy_config)(display, config) };
    }
}

fn destroy_surfaces(lib: &VaapiLibrary, display: VADisplay, surfaces: &mut [u32; 3]) {
    // SAFETY: surface ids belong to this display; array has room for 3.
    unsafe { (lib.va_destroy_surfaces)(display, surfaces.as_mut_ptr(), surfaces.len() as i32) };
}

fn destroy_context(lib: &VaapiLibrary, display: VADisplay, context: u32) {
    if context != VA_INVALID_ID {
        // SAFETY: context id belongs to this display.
        unsafe { (lib.va_destroy_context)(display, context) };
    }
}

fn destroy_coded_buffer(lib: &VaapiLibrary, display: VADisplay, coded_buf: u32) {
    if coded_buf != VA_INVALID_ID {
        // SAFETY: buffer id belongs to this display/context.
        unsafe { (lib.va_destroy_buffer)(display, coded_buf) };
    }
}

fn destroy_image(lib: &VaapiLibrary, display: VADisplay, image: &VAImage) {
    if image.image_id != VA_INVALID_ID {
        // SAFETY: image id belongs to this display.
        unsafe { (lib.va_destroy_image)(display, image.image_id) };
    }
}

/// Validates the driver-reported plane layout of a derived I420 image
/// before any CPU write: three planes, matching geometry, and every
/// plane's `[offset, offset + pitch * plane_height)` window inside
/// `data_size`. Anything else is rejected (software fallback) — driver
/// values are never trusted blindly.
/// Validates the derived image of the input surface against the encode
/// geometry and resolves its layout. The fourcc decides everything: an
/// I420 image must be three planes (Y/U/V), an NV12 image must be two
/// planes (Y + interleaved UV), and **any other fourcc is rejected** — a
/// different three-plane format is never written as if it were I420, and
/// NV21's V-first interleaving is never written as NV12. Geometry, plane
/// pitches and plane extents are then checked against the mapped buffer
/// bound (the same arithmetic [`plane_window`] re-checks per write).
fn validate_image_layout(
    image: &VAImage,
    width: u32,
    height: u32,
) -> Result<InputSurfaceFormat, String> {
    if u32::from(image.width) != width || u32::from(image.height) != height {
        return Err(format!(
            "derived image geometry {}x{} does not match {width}x{height}",
            image.width, image.height
        ));
    }
    let format = match image.format.fourcc {
        FOURCC_I420 if image.num_planes == 3 => InputSurfaceFormat::I420,
        FOURCC_NV12 if image.num_planes == 2 => InputSurfaceFormat::Nv12,
        FOURCC_I420 => {
            return Err(format!(
                "I420-derived image has {} planes, expected 3",
                image.num_planes
            ));
        }
        FOURCC_NV12 => {
            return Err(format!(
                "NV12-derived image has {} planes, expected 2",
                image.num_planes
            ));
        }
        other => {
            return Err(format!(
                "unsupported input surface fourcc {other:#010x} \
                 (supported: I420 {FOURCC_I420:#010x}, NV12 {FOURCC_NV12:#010x})"
            ));
        }
    };
    let chroma_width = (width / 2) as usize;
    let chroma_height = (height / 2) as usize;
    let data_size = image.data_size as usize;
    // Plane 0 (Y): `height` rows of at least `width` bytes.
    check_plane_window(image, 0, height as usize, width as usize, data_size)?;
    match format {
        InputSurfaceFormat::I420 => {
            // Planes 1/2 (U, V): `chroma_height` rows of at least
            // `chroma_width` bytes each.
            check_plane_window(image, 1, chroma_height, chroma_width, data_size)?;
            check_plane_window(image, 2, chroma_height, chroma_width, data_size)?;
        }
        InputSurfaceFormat::Nv12 => {
            // Plane 1 (interleaved UV): `chroma_height` rows of at least
            // `2 * chroma_width` bytes (U and V pairs).
            check_plane_window(image, 1, chroma_height, 2 * chroma_width, data_size)?;
        }
    }
    Ok(format)
}

/// One plane's minimum window check: the driver-reported pitch covers the
/// required minimum and `offset + pitch * rows` stays inside `data_size`
/// (overflow-safe).
fn check_plane_window(
    image: &VAImage,
    plane: usize,
    rows: usize,
    min_pitch: usize,
    data_size: usize,
) -> Result<(), String> {
    let pitch = image.pitches[plane] as usize;
    let offset = image.offsets[plane] as usize;
    if pitch < min_pitch {
        return Err(format!(
            "image plane {plane} pitch {pitch} < required {min_pitch}"
        ));
    }
    let end = offset
        .checked_add(pitch * rows)
        .ok_or_else(|| format!("image plane {plane} offset+extent overflow"))?;
    if end > data_size {
        return Err(format!(
            "image plane {plane} extends past data_size ({end} > {data_size})"
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Probe: query the driver, then prove the full encode path works.
// ---------------------------------------------------------------------------

/// Deterministic probe pattern: a 32px checkerboard of bright (235) and
/// dark (16) grey. The thresholds in [`verify_probe_frame`] hold under
/// both full-range and video-range conversions (bright ≈ 218–235 luma,
/// dark ≈ 16–30), so lossy encoding cannot flip the verdict.
///
/// `pub(crate)`: the mock-driver tests regenerate this exact pattern so
/// their canned "driver output" decodes back to it.
pub(crate) fn probe_pattern(width: u32, height: u32) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    let mut rgba = vec![0u8; width * height * 4];
    for y in 0..height {
        for x in 0..width {
            let grey = if (x / 32 + y / 32) % 2 == 0 { 235 } else { 16 };
            let i = (y * width + x) * 4;
            rgba[i] = grey;
            rgba[i + 1] = grey;
            rgba[i + 2] = grey;
            rgba[i + 3] = 255;
        }
    }
    rgba
}

/// Mean luma of an interior rectangle of a decoded image, used by the
/// probe's decode-back verification.
fn region_mean_luma(
    image: &openh264::decoder::DecodedYUV<'_>,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> u32 {
    let (stride, _, _) = image.strides();
    let y = image.y();
    let mut sum = 0u64;
    let mut count = 0u64;
    for row in y0..y1 {
        for x in x0..x1 {
            sum += u64::from(y[row * stride + x]);
            count += 1;
        }
    }
    sum.checked_div(count).unwrap_or(0) as u32
}

/// Verifies one encoded probe frame: Annex-B access-unit structure
/// (SPS+PPS+IDR, exactly one AU — the pipeline's own guard), then a real
/// decode back through OpenH264 checking dimensions and the checkerboard's
/// luma polarity. A driver that produces structurally valid but
/// semantically broken output fails here and falls back to software.
fn verify_probe_frame(au: &[u8], keyframe: bool, width: u32, height: u32) -> Result<(), String> {
    let frame = EncodedFrame {
        data: au.to_vec(),
        keyframe,
    };
    if !valid_access_unit(&frame, true) {
        return Err("probe access unit failed the SPS/PPS+IDR structure check".into());
    }
    let mut decoder = openh264::decoder::Decoder::new()
        .map_err(|e| format!("probe decoder setup failed: {e:?}"))?;
    let image = decoder
        .decode(au)
        .map_err(|e| format!("probe decode failed: {e:?}"))?
        .ok_or("probe frame did not decode to an image")?;
    if image.dimensions() != (width as usize, height as usize) {
        return Err(format!(
            "probe decoded dimensions {:?} != {width}x{height} (SPS cropping suspect)",
            image.dimensions()
        ));
    }
    // Checkerboard cells: (0,0) is bright, (1,0) is dark. Interiors of the
    // first 32px cells, away from edges.
    let bright = region_mean_luma(&image, 8, 8, 24, 24);
    let dark = region_mean_luma(&image, 40, 8, 56, 24);
    if bright <= 100 || dark >= 60 {
        return Err(format!(
            "probe luma check failed (bright {bright} must exceed 100, dark {dark} must stay below 60)"
        ));
    }
    Ok(())
}

/// Runs the full probe synchronously (the caller bounds it in a worker
/// thread — see `crate::hw`). Every DRM node candidate — and every access
/// mode that opens it — gets its **complete** encode path verified on
/// that device:
///
/// 1. Open the node, `vaGetDisplayDRM`, `vaInitialize`.
/// 2. Query profiles/entrypoints/attributes (buffers sized by the
///    driver-declared `vaMaxNumProfiles`/`vaMaxNumEntrypoints` contract);
///    select a baseline-family profile, a slice-encode entrypoint and a
///    rate-control mode.
/// 3. Build a real [`VaapiH264Encoder`] at the probe geometry **on this
///    display**, encode the checkerboard as a forced IDR, and verify the
///    AU structure plus a decode-back through OpenH264.
///
/// The first device that passes every step wins: its node path and the
/// access mode that opened it are bound into the returned [`VaapiSpec`].
/// A node that initializes successfully but cannot encode (e.g. a
/// decode-only device) is skipped — it can never mask a later
/// encode-capable node, and the walk continues instead of caching a
/// process-wide failure.
///
/// # Errors
///
/// A diagnostic reason per rejected candidate (joined); the selection
/// layer maps any `Err` to the software encoder for the whole process.
pub fn probe(
    library: Option<&Path>,
    drm_library: Option<&Path>,
    nodes: Option<&[PathBuf]>,
) -> Result<VaapiSpec, String> {
    let lib = load_library(library)?;
    let drm = load_drm_library(drm_library)?;

    let candidates: Vec<PathBuf> = match nodes {
        Some(list) => list.to_vec(),
        None => enumerate_drm_nodes(),
    };
    if candidates.is_empty() {
        return Err("no DRM device node found (/dev/dri missing or empty)".into());
    }

    let mut reasons = Vec::new();
    for path in &candidates {
        // Read-write first (the normal render-node case), then read-only.
        for writable in [true, false] {
            match probe_device(&lib, &drm, path, writable) {
                Ok(spec) => {
                    tracing::info!(
                        node = %path.display(),
                        writable,
                        profile = spec.profile,
                        entrypoint = spec.entrypoint,
                        rc_mode = spec.rc_mode,
                        rc_advertised = spec.rc_advertised,
                        libva = format!("{}.{}", spec.libva_major, spec.libva_minor),
                        "VA-API H.264 hardware encoder probe succeeded; hardware encoding enabled"
                    );
                    return Ok(spec);
                }
                Err(reason) => {
                    let mode = if writable { "read-write" } else { "read-only" };
                    reasons.push(format!("{} ({mode}): {reason}", path.display()));
                }
            }
        }
    }
    Err(format!(
        "no DRM node offers a fully verified H.264 encode path ({})",
        reasons.join("; ")
    ))
}

/// Verifies one device's complete encode path in one access mode. On
/// success the returned spec is bound to `(path, writable)`. On failure
/// every resource this attempt allocated is released (the query-failure
/// path terminates the display; the encoder's error paths and `Drop` own
/// everything past construction), so the candidate walk can move on.
fn probe_device(
    lib: &VaapiLibrary,
    drm: &DrmLibrary,
    path: &Path,
    writable: bool,
) -> Result<VaapiSpec, String> {
    let (file, display, major, minor) = open_node(drm, lib, path, writable)?;

    let caps = match query_encode_capabilities(lib, display) {
        Ok(caps) => caps,
        Err(reason) => {
            // SAFETY: the display was successfully initialized by
            // open_node; this terminate pairs with that initialize before
            // the file closes.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }
    };

    let spec = VaapiSpec {
        node: path.to_path_buf(),
        node_writable: writable,
        profile: caps.profile,
        entrypoint: caps.entrypoint,
        rc_mode: caps.rc_mode,
        rc_advertised: caps.rc_advertised,
        libva_major: major,
        libva_minor: minor,
    };

    // Prove the full per-connection path at the probe geometry, bound to
    // this display. The encoder owns the file + display: every failure
    // path and the success path alike tear it down (`Drop`).
    let mut encoder =
        VaapiH264Encoder::from_display(drm, lib, file, display, &spec, PROBE_WIDTH, PROBE_HEIGHT)?;
    let pattern = probe_pattern(PROBE_WIDTH, PROBE_HEIGHT);
    let result = encoder
        .encode_inner(&pattern, true)
        .map_err(|e| format!("probe encode failed: {e}"))
        .and_then(|frame| {
            verify_probe_frame(&frame.data, frame.keyframe, PROBE_WIDTH, PROBE_HEIGHT)
        });
    drop(encoder);
    result?;
    Ok(spec)
}

/// The driver facts a per-connection config needs, queried under the
/// libva allocation contract: the profile/entrypoint buffers are sized by
/// `vaMaxNumProfiles`/`vaMaxNumEntrypoints` **before** the queries, and
/// the returned counts are only a defensive re-check — never the sizing
/// source.
struct EncodeCapabilities {
    profile: VAProfile,
    entrypoint: VAEntrypoint,
    rc_mode: u32,
    rc_advertised: bool,
}

/// Sanity bounds on the driver-declared list sizes: real drivers declare
/// a few dozen at most; a broken driver claiming more is rejected instead
/// of being trusted with an unbounded allocation.
const MAX_PROFILES_QUERY: i32 = 1024;
const MAX_ENTRYPOINTS_QUERY: i32 = 256;

fn query_encode_capabilities(
    lib: &VaapiLibrary,
    display: VADisplay,
) -> Result<EncodeCapabilities, String> {
    let max_profiles = unsafe { (lib.va_max_num_profiles)(display) };
    if !(1..=MAX_PROFILES_QUERY).contains(&max_profiles) {
        return Err(format!(
            "vaMaxNumProfiles reported implausible {max_profiles}"
        ));
    }
    let mut profiles = vec![0i32; max_profiles as usize];
    let mut num_profiles = profiles.len() as i32;
    // SAFETY: the buffer is sized by the driver-declared contract (va.h:
    // the caller must provide at least vaMaxNumProfiles entries);
    // num_profiles is in/out per va.h.
    let status = unsafe {
        (lib.va_query_config_profiles)(display, profiles.as_mut_ptr(), &mut num_profiles)
    };
    if status != VA_STATUS_SUCCESS || num_profiles < 0 || num_profiles as usize > profiles.len() {
        return Err(format!("vaQueryConfigProfiles: {}", lib.status_str(status)));
    }
    let profile = select_profile(&profiles[..num_profiles as usize]).ok_or_else(|| {
        format!(
            "driver advertises no H.264 baseline-family encode profile ({} profiles)",
            num_profiles
        )
    })?;

    let max_entrypoints = unsafe { (lib.va_max_num_entrypoints)(display) };
    if !(1..=MAX_ENTRYPOINTS_QUERY).contains(&max_entrypoints) {
        return Err(format!(
            "vaMaxNumEntrypoints reported implausible {max_entrypoints}"
        ));
    }
    let mut entrypoints = vec![0i32; max_entrypoints as usize];
    let mut num_entrypoints = entrypoints.len() as i32;
    // SAFETY: the buffer is sized by the driver-declared contract;
    // num_entrypoints is in/out per va.h.
    let status = unsafe {
        (lib.va_query_config_entrypoints)(
            display,
            profile,
            entrypoints.as_mut_ptr(),
            &mut num_entrypoints,
        )
    };
    if status != VA_STATUS_SUCCESS
        || num_entrypoints < 0
        || num_entrypoints as usize > entrypoints.len()
    {
        return Err(format!(
            "vaQueryConfigEntrypoints: {}",
            lib.status_str(status)
        ));
    }
    let entrypoint = select_entrypoint(&entrypoints[..num_entrypoints as usize])
        .ok_or("driver offers no slice-level H.264 encode entrypoint")?;

    // Attribute query is best-effort: an empty/failed query defaults to
    // VBR and the create-config call validates the choice.
    let mut attribs = [
        VAConfigAttrib {
            kind: VA_CONFIG_ATTRIB_RT_FORMAT,
            value: 0,
        },
        VAConfigAttrib {
            kind: VA_CONFIG_ATTRIB_RATE_CONTROL,
            value: 0,
        },
    ];
    // SAFETY: attrib list has room for 2 entries; driver fills values.
    let attr_status = unsafe {
        (lib.va_get_config_attributes)(display, profile, entrypoint, attribs.as_mut_ptr(), 2)
    };
    let rt_format_ok = attr_status == VA_STATUS_SUCCESS
        && (attribs[0].value & VA_RT_FORMAT_YUV420 != 0 || attribs[0].value == 0);
    let rc_mask = if attr_status == VA_STATUS_SUCCESS && attribs[1].value != 0 {
        Some(attribs[1].value)
    } else {
        None
    };
    if !rt_format_ok {
        return Err(format!(
            "driver does not advertise VA_RT_FORMAT_YUV420 encode surfaces (mask {:#x})",
            attribs[0].value
        ));
    }
    let rc_mode = select_rate_control(rc_mask);
    Ok(EncodeCapabilities {
        profile,
        entrypoint,
        rc_mode,
        rc_advertised: rc_mask.is_some(),
    })
}

// ---------------------------------------------------------------------------
// The per-connection encoder.
// ---------------------------------------------------------------------------

/// Per-connection VA-API H.264 encoder.
///
/// Owns a private DRM fd + VA display + config/context/surfaces, so
/// connections never share driver state. Instances are created, used and
/// dropped exclusively on the dedicated isolated worker thread the
/// selection layer (`crate::hw`) owns per connection — driver state never
/// crosses into a session task. Cancellation and resize simply drop this
/// value on that worker (the `Drop` impl releases everything in
/// dependency order: coded buffer → image → context → surfaces → config →
/// terminate); a hung teardown stalls only that worker, which the
/// process-wide worker cap bounds.
pub struct VaapiH264Encoder {
    lib: VaapiLibrary,
    /// The DRM backend handle (`vaGetDisplayDRM`): kept alive for the
    /// encoder's lifetime so the display derived from it stays valid.
    /// Intentionally never read (its only purpose is the dlopen
    /// reference).
    #[allow(dead_code)]
    drm: DrmLibrary,
    /// Keeps the DRM fd (and thus the VA display) alive for the encoder's
    /// lifetime; `Drop` terminates the display before this field closes.
    /// Intentionally never read.
    #[allow(dead_code)]
    drm_file: File,
    display: VADisplay,
    config: u32,
    context: u32,
    /// `surfaces[0]` is the input surface; `surfaces[1..3]` are the two
    /// alternating reconstruction surfaces registered as context targets.
    surfaces: [u32; 3],
    coded_buf: u32,
    coded_buf_size: u32,
    /// Derived image of the input surface: plane layout validated at
    /// construction; its buffer is mapped per frame.
    image: VAImage,
    /// The input-surface layout the derived image's fourcc resolved to
    /// (I420: Y/U/V planes; NV12: Y + interleaved UV). Fixed at
    /// construction; the per-frame conversion writes the matching layout.
    input_format: InputSurfaceFormat,
    width: u32,
    height: u32,
    mb_width: u32,
    mb_height: u32,
    crop_right: u32,
    crop_bottom: u32,
    /// Per-frame bookkeeping.
    frame_counter: u64,
    frame_num: u16,
    idr_counter: u16,
    /// Reference state for P frames: previous picture's reconstruction
    /// surface + frame_num + POC, or `None` after an IDR / at start.
    reference: Option<(u32, u16, u16)>,
    /// Current reconstruction surface parity (0/1 → `surfaces[1+parity]`).
    recon_parity: bool,
    /// Reused chroma row scratch: the top and bottom source row of the
    /// current row pair (each `width` bytes of per-pixel U/V) for the 2x2
    /// box averaging.
    chroma_top_u: Vec<u8>,
    chroma_top_v: Vec<u8>,
    chroma_bottom_u: Vec<u8>,
    chroma_bottom_v: Vec<u8>,
    /// Reused averaged chroma row scratch (`chroma_width` bytes of U and
    /// V per row pair), written to the surface as I420 planes or NV12
    /// interleaved pairs depending on [`VaapiH264Encoder::input_format`].
    chroma_avg_u: Vec<u8>,
    chroma_avg_v: Vec<u8>,
}

impl VaapiH264Encoder {
    /// Builds the per-connection encoder bound to the device the probe
    /// verified: it reopens exactly [`VaapiSpec::node`] in exactly
    /// [`VaapiSpec::node_writable`] access mode — never re-enumerating —
    /// and constructs at `width`x`height` (both positive even numbers,
    /// within the level 3.1 envelope) using the probed [`VaapiSpec`].
    ///
    /// `library`/`drm_library` override the dlopen targets (tests inject
    /// absolute mock paths; production passes `None` for the standard
    /// sonames).
    ///
    /// # Errors
    ///
    /// A diagnostic `String` reason for every failure class: unsupported
    /// geometry, library load, node open/permission (the bound node
    /// vanished or its permissions changed), display, initialize, config,
    /// surfaces, context, coded buffer, derived-image layout. Every
    /// failure path cleans up the resources allocated so far; none of
    /// this can panic on driver behavior.
    pub fn new_for_device(
        library: Option<&Path>,
        drm_library: Option<&Path>,
        node: &Path,
        writable: bool,
        spec: &VaapiSpec,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(format!("invalid geometry {width}x{height}"));
        }
        // Level 3.1 envelope gate: reject oversized geometries before any
        // driver state is created (the WebRTC session advertises 42e01f).
        if !geometry_within_h264_level(width, height) {
            return Err(format!(
                "geometry {width}x{height} exceeds H.264 level 3.1 MaxFS \
                 (3600 macroblocks); the session advertises 42e01f"
            ));
        }
        let lib = load_library(library)?;
        let drm = load_drm_library(drm_library)?;
        let (drm_file, display, _, _) = open_node(&drm, &lib, node, writable)?;
        Self::from_display(&drm, &lib, drm_file, display, spec, width, height)
    }

    /// Completes construction on an already-opened, initialized display:
    /// the probe's test encoder ([`probe_device`]) and the per-connection
    /// [`VaapiH264Encoder::new_for_device`] both land here. Takes
    /// ownership of the DRM file and the display; the library handles are
    /// cloned (the dlopen references are process-wide, so the clones stay
    /// valid for the encoder's lifetime).
    ///
    /// # Errors
    ///
    /// A diagnostic reason per stage (config, surfaces, context, coded
    /// buffer, derived image, fourcc/layout). Every failure path tears
    /// down the resources allocated so far and terminates the display; on
    /// success the encoder's `Drop` owns the teardown.
    fn from_display(
        drm: &DrmLibrary,
        lib: &VaapiLibrary,
        drm_file: File,
        display: VADisplay,
        spec: &VaapiSpec,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let lib = lib.clone();
        let drm = drm.clone();
        let mut config = VA_INVALID_ID;
        let mut rc_attrib = VAConfigAttrib {
            kind: VA_CONFIG_ATTRIB_RATE_CONTROL,
            value: spec.rc_mode,
        };
        // SAFETY: config out-param and attrib array valid for the call;
        // profile/entrypoint/rc came from the probed spec.
        let status = unsafe {
            (lib.va_create_config)(
                display,
                spec.profile,
                spec.entrypoint,
                &mut rc_attrib,
                1,
                &mut config,
            )
        };
        if status != VA_STATUS_SUCCESS {
            let reason = format!("vaCreateConfig: {}", lib.status_str(status));
            // SAFETY: the display was initialized by the caller
            // (open_node); this terminate pairs with that initialize.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }

        // Three surfaces: input (index 0) + two alternating reconstruction
        // targets. The probe validated that the driver advertises
        // VA_RT_FORMAT_YUV420.
        let mut surfaces = [VA_INVALID_ID; 3];
        // SAFETY: room for 3 ids; attrib list NULL/0 per va.h.
        let status = unsafe {
            (lib.va_create_surfaces)(
                display,
                VA_RT_FORMAT_YUV420,
                width,
                height,
                surfaces.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                0,
            )
        };
        if status != VA_STATUS_SUCCESS {
            let reason = format!("vaCreateSurfaces: {}", lib.status_str(status));
            destroy_config(&lib, display, config);
            // SAFETY: display initialized.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }

        let mut context = VA_INVALID_ID;
        // SAFETY: recon array holds 2 surface ids; context out-param valid.
        let status = unsafe {
            (lib.va_create_context)(
                display,
                config,
                width as i32,
                height as i32,
                VA_PROGRESSIVE,
                surfaces[1..3].as_mut_ptr(),
                2,
                &mut context,
            )
        };
        if status != VA_STATUS_SUCCESS {
            let reason = format!("vaCreateContext: {}", lib.status_str(status));
            destroy_surfaces(&lib, display, &mut surfaces);
            destroy_config(&lib, display, config);
            // SAFETY: display initialized.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }

        let coded_buf_size = match coded_buffer_size(width, height) {
            Ok(size) => size,
            Err(reason) => {
                destroy_context(&lib, display, context);
                destroy_surfaces(&lib, display, &mut surfaces);
                destroy_config(&lib, display, config);
                // SAFETY: display initialized.
                unsafe { (lib.va_terminate)(display) };
                return Err(reason);
            }
        };
        let mut coded_buf = VA_INVALID_ID;
        // SAFETY: coded buffer created with data=NULL (required before
        // vaMapBuffer per va.h) and a bounded size.
        let status = unsafe {
            (lib.va_create_buffer)(
                display,
                context,
                VA_ENC_CODED_BUFFER_TYPE,
                coded_buf_size,
                1,
                std::ptr::null_mut(),
                &mut coded_buf,
            )
        };
        if status != VA_STATUS_SUCCESS {
            let reason = format!("vaCreateBuffer(coded): {}", lib.status_str(status));
            destroy_context(&lib, display, context);
            destroy_surfaces(&lib, display, &mut surfaces);
            destroy_config(&lib, display, config);
            // SAFETY: display initialized.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }

        // Derive the input surface's CPU-accessible image and validate the
        // driver-reported plane layout before any write.
        let mut image: VAImage = unsafe { std::mem::zeroed() };
        // SAFETY: image out-param zero-initialized; surface id valid.
        let status = unsafe { (lib.va_derive_image)(display, surfaces[0], &mut image) };
        if status != VA_STATUS_SUCCESS {
            let reason = format!("vaDeriveImage: {}", lib.status_str(status));
            destroy_coded_buffer(&lib, display, coded_buf);
            destroy_context(&lib, display, context);
            destroy_surfaces(&lib, display, &mut surfaces);
            destroy_config(&lib, display, config);
            // SAFETY: display initialized.
            unsafe { (lib.va_terminate)(display) };
            return Err(reason);
        }
        let input_format = match validate_image_layout(&image, width, height) {
            Ok(format) => format,
            Err(reason) => {
                destroy_image(&lib, display, &image);
                destroy_coded_buffer(&lib, display, coded_buf);
                destroy_context(&lib, display, context);
                destroy_surfaces(&lib, display, &mut surfaces);
                destroy_config(&lib, display, config);
                // SAFETY: display initialized.
                unsafe { (lib.va_terminate)(display) };
                return Err(reason);
            }
        };

        let mb_width = width.div_ceil(16);
        let mb_height = height.div_ceil(16);
        // H.264 4:2:0 crop offsets are in chroma (2-luma-pixel) units; both
        // dimensions are even, so the padded remainder is even too.
        let crop_right = (mb_width * 16 - width) / 2;
        let crop_bottom = (mb_height * 16 - height) / 2;

        Ok(Self {
            lib,
            drm,
            drm_file,
            display,
            config,
            context,
            surfaces,
            coded_buf,
            coded_buf_size,
            image,
            input_format,
            width,
            height,
            mb_width,
            mb_height,
            crop_right,
            crop_bottom,
            frame_counter: 0,
            frame_num: 0,
            idr_counter: 0,
            reference: None,
            recon_parity: false,
            chroma_top_u: vec![0; width as usize],
            chroma_top_v: vec![0; width as usize],
            chroma_bottom_u: vec![0; width as usize],
            chroma_bottom_v: vec![0; width as usize],
            chroma_avg_u: vec![0; (width / 2) as usize],
            chroma_avg_v: vec![0; (width / 2) as usize],
        })
    }

    fn recon_surface(&self) -> u32 {
        self.surfaces[1 + usize::from(self.recon_parity)]
    }

    /// Encodes one RGBA frame into a single H.264 Annex-B access unit.
    ///
    /// Parameter buffers are created, submitted and destroyed within the
    /// call (the driver copies parameter data at `vaCreateBuffer`), so a
    /// failed frame leaves no dangling ids.
    ///
    /// `pub(crate)`: the selection layer's isolated worker thread
    /// (`crate::hw`) owns this encoder and calls it directly; the frame
    /// result crosses back through a channel, the encoder never does.
    pub(crate) fn encode_inner(
        &mut self,
        rgba: &[u8],
        force_keyframe: bool,
    ) -> Result<EncodedFrame, String> {
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|v| v.checked_mul(4))
            .ok_or_else(|| "geometry overflow".to_string())?;
        if rgba.len() != expected {
            return Err(format!(
                "frame buffer is {} bytes, expected {expected}",
                rgba.len()
            ));
        }

        self.frame_counter += 1;
        let is_idr = force_keyframe || self.frame_counter.is_multiple_of(INTRA_PERIOD_FRAMES);
        if is_idr {
            self.frame_num = 0;
            self.idr_counter = self.idr_counter.wrapping_add(1);
            self.reference = None;
        } else {
            self.frame_num = self.frame_num.wrapping_add(1) % FRAME_NUM_MODULUS;
        }
        let poc = self.frame_num;

        // Write the converted frame into the input surface (the layout
        // the derived image's fourcc resolved to: I420 or NV12).
        self.write_input(rgba)?;

        // Build, submit and read the access unit.
        let mut param_ids: Vec<u32> = Vec::with_capacity(4);
        let result = self
            .submit_and_read(is_idr, poc, &mut param_ids)
            .and_then(|frame| {
                // Receiver-envelope gate on the driver's actual SPS output
                // (profile/constraint/level; see `sps`). A P-frame AU
                // without an SPS passes; the pipeline's structure gate
                // owns AU shape.
                validate_access_unit_sps(&frame.data)
                    .map_err(|reason| format!("SPS validation failed: {reason}"))?;
                Ok(frame)
            });
        for id in &param_ids {
            // SAFETY: ids were created by this encoder on this display and
            // the submit window is over.
            unsafe { (self.lib.va_destroy_buffer)(self.display, *id) };
        }

        if result.is_ok() {
            // Reference chaining only advances on success: a failed frame
            // must not become the next P frame's reference. An IDR is also
            // a reference: the next P frame references the IDR's own
            // reconstruction (an empty reference list would be an invalid
            // bitstream), so every successful frame records its recon.
            self.reference = Some((self.recon_surface(), self.frame_num, poc));
            self.recon_parity = !self.recon_parity;
        }
        result
    }

    /// Creates the parameter buffers, submits the picture and reads the
    /// coded access unit. Created buffer ids are appended to `param_ids`
    /// so the caller can destroy them on every exit path.
    fn submit_and_read(
        &mut self,
        is_idr: bool,
        poc: u16,
        param_ids: &mut Vec<u32>,
    ) -> Result<EncodedFrame, String> {
        let lib = &self.lib;
        let display = self.display;

        // Sequence parameter + rate-control misc parameter (IDR only,
        // mirroring FFmpeg re-sending both with each IDR; the driver
        // regenerates SPS/PPS from these fields).
        if is_idr {
            let seq = VAEncSequenceParameterBufferH264 {
                seq_parameter_set_id: 0,
                level_idc: LEVEL_IDC,
                intra_period: INTRA_PERIOD_FRAMES as u32,
                intra_idr_period: INTRA_PERIOD_FRAMES as u32,
                ip_period: 1,
                bits_per_second: TARGET_BITRATE_BPS,
                max_num_ref_frames: 1,
                picture_width_in_mbs: self.mb_width as u16,
                picture_height_in_mbs: self.mb_height as u16,
                seq_fields: seq_fields_value(
                    /* chroma_format_idc */ 1, /* frame_mbs_only_flag */ 1,
                    /* mb_adaptive_frame_field_flag */ 0,
                    /* seq_scaling_matrix_present_flag */ 0,
                    /* direct_8x8_inference_flag */ 1, /* log2_max_frame_num_minus4 */ 0,
                    /* pic_order_cnt_type */ 0,
                    /* log2_max_pic_order_cnt_lsb_minus4 */ 0,
                    /* delta_pic_order_always_zero_flag */ 0,
                ),
                bit_depth_luma_minus8: 0,
                bit_depth_chroma_minus8: 0,
                num_ref_frames_in_pic_order_cnt_cycle: 0,
                offset_for_non_ref_pic: 0,
                offset_for_top_to_bottom_field: 0,
                offset_for_ref_frame: [0; 256],
                frame_cropping_flag: u8::from(self.crop_right != 0 || self.crop_bottom != 0),
                frame_crop_left_offset: 0,
                frame_crop_right_offset: self.crop_right,
                frame_crop_top_offset: 0,
                frame_crop_bottom_offset: self.crop_bottom,
                vui_parameters_present_flag: 0,
                vui_fields: 0,
                aspect_ratio_idc: 0,
                sar_width: 0,
                sar_height: 0,
                num_units_in_tick: 0,
                time_scale: 0,
                va_reserved: [0; 4],
            };
            // SAFETY: the driver copies sizeof(struct) bytes from the stack
            // value at vaCreateBuffer; all semantic fields are set (struct
            // padding is not part of the C value and is ignored by drivers,
            // exactly as in FFmpeg's equivalent path).
            let id = self.create_param_buffer(
                VA_ENC_SEQUENCE_PARAMETER_BUFFER_TYPE,
                std::mem::size_of::<VAEncSequenceParameterBufferH264>() as u32,
                &seq as *const _ as *mut std::ffi::c_void,
            )?;
            param_ids.push(id);

            let rc = VAEncMiscParameterRateControl {
                bits_per_second: TARGET_BITRATE_BPS,
                target_percentage: 100,
                window_size: 1000,
                initial_qp: 0,
                min_qp: 0,
                basic_unit_size: 0,
                rc_flags: 0,
                icq_quality_factor: 0,
                max_qp: 0,
                quality_factor: 0,
                target_frame_size: 0,
                va_reserved: [0; 4],
            };
            // repr(C) all-u32 struct: byte-transparent, and vaCreateBuffer
            // copies the bytes.
            let rc_bytes: &[u8] = unsafe {
                std::slice::from_raw_parts(
                    &rc as *const VAEncMiscParameterRateControl as *const u8,
                    std::mem::size_of::<VAEncMiscParameterRateControl>(),
                )
            };
            let payload = misc_parameter_buffer(VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL, rc_bytes);
            let id = self.create_param_buffer(
                VA_ENC_MISC_PARAMETER_BUFFER_TYPE,
                payload.len() as u32,
                payload.as_ptr() as *mut std::ffi::c_void,
            )?;
            param_ids.push(id);
        }

        // Picture parameter.
        let mut reference_frames = [VAPictureH264::invalid(); 16];
        let mut ref_pic_list0 = [VAPictureH264::invalid(); 32];
        if !is_idr {
            if let Some((ref_surface, ref_frame_num, ref_poc)) = self.reference {
                let entry = VAPictureH264::short_term_ref(
                    ref_surface,
                    ref_frame_num as u32,
                    ref_poc as i32,
                );
                reference_frames[0] = entry;
                ref_pic_list0[0] = entry;
            }
        }
        let pic = VAEncPictureParameterBufferH264 {
            curr_pic: VAPictureH264 {
                picture_id: self.recon_surface(),
                frame_idx: self.frame_num as u32,
                flags: 0,
                top_field_order_cnt: poc as i32,
                bottom_field_order_cnt: poc as i32,
                va_reserved: [0; 4],
            },
            reference_frames,
            coded_buf: self.coded_buf,
            pic_parameter_set_id: 0,
            seq_parameter_set_id: 0,
            last_picture: 0,
            frame_num: self.frame_num,
            pic_init_qp: 26,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            chroma_qp_index_offset: 0,
            second_chroma_qp_index_offset: 0,
            pic_fields: pic_fields_value(
                /* idr_pic_flag */ u32::from(is_idr),
                /* reference_pic_flag */ 1,
                /* entropy_coding_mode_flag */ 0, // CAVLC (baseline)
                /* weighted_pred_flag */ 0,
                /* weighted_bipred_idc */ 0,
                /* constrained_intra_pred_flag */ 0,
                /* transform_8x8_mode_flag */ 0, // baseline forbids 8x8
                /* deblocking_filter_control_present_flag */ 1,
                /* redundant_pic_cnt_present_flag */ 0,
                /* pic_order_present_flag */ 0,
                /* pic_scaling_matrix_present_flag */ 0,
            ),
            va_reserved: [0; 4],
        };
        // SAFETY: driver copies sizeof(struct) bytes at vaCreateBuffer.
        let pic_id = self.create_param_buffer(
            VA_ENC_PICTURE_PARAMETER_BUFFER_TYPE,
            std::mem::size_of::<VAEncPictureParameterBufferH264>() as u32,
            &pic as *const _ as *mut std::ffi::c_void,
        )?;
        param_ids.push(pic_id);

        // Slice parameter (single full-frame slice).
        let slice = VAEncSliceParameterBufferH264 {
            macroblock_address: 0,
            num_macroblocks: self.mb_width * self.mb_height,
            macroblock_info: VA_INVALID_ID,
            slice_type: if is_idr { 2 } else { 0 }, // I / P, no switching
            pic_parameter_set_id: 0,
            idr_pic_id: self.idr_counter,
            pic_order_cnt_lsb: poc,
            delta_pic_order_cnt_bottom: 0,
            delta_pic_order_cnt: [0; 2],
            direct_spatial_mv_pred_flag: 0,
            num_ref_idx_active_override_flag: 0,
            num_ref_idx_l0_active_minus1: 0,
            num_ref_idx_l1_active_minus1: 0,
            ref_pic_list0,
            ref_pic_list1: [VAPictureH264::invalid(); 32],
            luma_log2_weight_denom: 0,
            chroma_log2_weight_denom: 0,
            luma_weight_l0_flag: 0,
            luma_weight_l0: [0; 32],
            luma_offset_l0: [0; 32],
            chroma_weight_l0_flag: 0,
            chroma_weight_l0: [[0; 2]; 32],
            chroma_offset_l0: [[0; 2]; 32],
            luma_weight_l1_flag: 0,
            luma_weight_l1: [0; 32],
            luma_offset_l1: [0; 32],
            chroma_weight_l1_flag: 0,
            chroma_weight_l1: [[0; 2]; 32],
            chroma_offset_l1: [[0; 2]; 32],
            cabac_init_idc: 0,
            slice_qp_delta: 0,
            disable_deblocking_filter_idc: 0,
            slice_alpha_c0_offset_div2: 0,
            slice_beta_offset_div2: 0,
            va_reserved: [0; 4],
        };
        // SAFETY: driver copies sizeof(struct) bytes at vaCreateBuffer.
        let slice_id = self.create_param_buffer(
            VA_ENC_SLICE_PARAMETER_BUFFER_TYPE,
            std::mem::size_of::<VAEncSliceParameterBufferH264>() as u32,
            &slice as *const _ as *mut std::ffi::c_void,
        )?;
        param_ids.push(slice_id);

        // Submit: begin → render → end → sync (all on the input surface,
        // mirroring FFmpeg's vaapi_encode flow).
        // SAFETY: display/context/surface ids belong to this encoder; the
        // render array holds the ids created above.
        let status = unsafe { (lib.va_begin_picture)(display, self.context, self.surfaces[0]) };
        if status != VA_STATUS_SUCCESS {
            return Err(format!("vaBeginPicture: {}", lib.status_str(status)));
        }
        // SAFETY: param_ids alive until EndPicture completes.
        let status = unsafe {
            (lib.va_render_picture)(
                display,
                self.context,
                param_ids.as_mut_ptr(),
                param_ids.len() as i32,
            )
        };
        if status != VA_STATUS_SUCCESS {
            return Err(format!("vaRenderPicture: {}", lib.status_str(status)));
        }
        // SAFETY: end/sync on this encoder's context/surface.
        let status = unsafe { (lib.va_end_picture)(display, self.context) };
        if status != VA_STATUS_SUCCESS {
            return Err(format!("vaEndPicture: {}", lib.status_str(status)));
        }
        let status = unsafe { (lib.va_sync_surface)(display, self.surfaces[0]) };
        if status != VA_STATUS_SUCCESS {
            return Err(format!("vaSyncSurface: {}", lib.status_str(status)));
        }

        let data = self.read_coded_buffer()?;
        Ok(EncodedFrame {
            data,
            keyframe: is_idr,
        })
    }

    fn create_param_buffer(
        &self,
        typ: i32,
        size: u32,
        data: *mut std::ffi::c_void,
    ) -> Result<u32, String> {
        let mut id = VA_INVALID_ID;
        // SAFETY: size/data describe one parameter struct; the driver
        // copies `size` bytes from `data` into server-side storage.
        let status = unsafe {
            (self.lib.va_create_buffer)(self.display, self.context, typ, size, 1, data, &mut id)
        };
        if status != VA_STATUS_SUCCESS {
            return Err(format!(
                "vaCreateBuffer(type {typ}): {}",
                self.lib.status_str(status)
            ));
        }
        if id == VA_INVALID_ID {
            return Err(format!("vaCreateBuffer(type {typ}) returned an invalid id"));
        }
        Ok(id)
    }

    /// Maps the coded buffer and concatenates its segment list into one
    /// Annex-B access unit, with defensive bounds on the driver-provided
    /// linked list (iteration cap + cumulative size cap + null checks).
    fn read_coded_buffer(&self) -> Result<Vec<u8>, String> {
        let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: coded_buf belongs to this context; map/unmap paired below
        // on every exit path.
        let status = unsafe { (self.lib.va_map_buffer)(self.display, self.coded_buf, &mut ptr) };
        if status != VA_STATUS_SUCCESS {
            return Err(format!(
                "vaMapBuffer(coded): {}",
                self.lib.status_str(status)
            ));
        }
        if ptr.is_null() {
            // SAFETY: paired unmap for the successful map.
            unsafe { (self.lib.va_unmap_buffer)(self.display, self.coded_buf) };
            return Err("vaMapBuffer(coded) returned a null segment list".into());
        }

        let mut output = Vec::new();
        let mut cursor = ptr as *const VACodedBufferSegment;
        // Defensive bound: a corrupt segment list must not loop forever or
        // allocate without limit; 4096 segments far exceeds any real AU.
        const MAX_SEGMENTS: usize = 4096;
        let mut segments = 0;
        let failure = loop {
            if segments >= MAX_SEGMENTS {
                break Some(format!(
                    "coded buffer segment list exceeds {MAX_SEGMENTS} entries"
                ));
            }
            if cursor.is_null() {
                break None;
            }
            // SAFETY: cursor walks the driver-provided list one node at a
            // time; nodes are only read, and the walk is bounded by
            // MAX_SEGMENTS and the cumulative size check below.
            let segment = unsafe { &*cursor };
            if segment.failure_status() {
                break Some(format!(
                    "driver reported a bad coded buffer (status {:#x})",
                    segment.status
                ));
            }
            let size = segment.size as usize;
            if size == 0 {
                break Some("coded buffer segment with zero size".into());
            }
            if output.len() + size > self.coded_buf_size as usize {
                break Some(format!(
                    "coded segments exceed the buffer bound ({} + {} > {})",
                    output.len(),
                    size,
                    self.coded_buf_size
                ));
            }
            if segment.buf.is_null() {
                break Some("coded buffer segment with a null data pointer".into());
            }
            // SAFETY: size bytes at buf lie inside the mapped coded buffer
            // (checked against coded_buf_size above) and the segment is
            // alive until unmap.
            output.extend_from_slice(unsafe {
                std::slice::from_raw_parts(segment.buf as *const u8, size)
            });
            segments += 1;
            cursor = segment.next as *const VACodedBufferSegment;
        };

        // SAFETY: paired unmap on every exit path.
        unsafe { (self.lib.va_unmap_buffer)(self.display, self.coded_buf) };

        if let Some(reason) = failure {
            return Err(reason);
        }
        if output.is_empty() {
            return Err("encoder produced an empty access unit".into());
        }
        Ok(output)
    }

    /// Maps the derived image buffer, converts RGBA→YUV (BT.601 video
    /// range) into the surface layout the fourcc resolved to (I420
    /// planes or NV12 interleaved UV), honoring driver pitches/offsets,
    /// and unmaps on every exit path. Pitch padding is zeroed for
    /// determinism.
    fn write_input(&mut self, rgba: &[u8]) -> Result<(), String> {
        let mut mapped: *mut std::ffi::c_void = std::ptr::null_mut();
        // SAFETY: image.buf belongs to the derived image of our input
        // surface; the layout was validated at construction.
        let status = unsafe { (self.lib.va_map_buffer)(self.display, self.image.buf, &mut mapped) };
        if status != VA_STATUS_SUCCESS {
            return Err(format!(
                "vaMapBuffer(image): {}",
                self.lib.status_str(status)
            ));
        }
        if mapped.is_null() {
            return Err("vaMapBuffer(image) returned null".into());
        }
        let result = self.write_input_mapped(rgba, mapped as *mut u8);
        // SAFETY: paired unmap for the successful map; runs on every exit.
        unsafe { (self.lib.va_unmap_buffer)(self.display, self.image.buf) };
        result
    }

    /// The conversion itself, against the mapped image buffer. Plane
    /// windows are computed as plain `(offset, len)` pairs validated
    /// against `data_size`; every row write borrows `base` mutably only
    /// for that write, and the chroma write per row is a single scoped
    /// borrow so no two mutable borrows of `base` coexist.
    fn write_input_mapped(&mut self, rgba: &[u8], mapped: *mut u8) -> Result<(), String> {
        let width = self.width as usize;
        let height = self.height as usize;
        let chroma_width = width / 2;
        let chroma_height = height / 2;
        let data_size = self.image.data_size as usize;

        let y_plane = plane_window(&self.image, 0, height, data_size)?;
        let y_pitch = self.image.pitches[0] as usize;
        // Chroma windows per the validated layout: I420 keeps U and V in
        // separate planes; NV12 interleaves them (U first) in one plane.
        let chroma = match self.input_format {
            InputSurfaceFormat::I420 => ChromaWindows::Planar {
                u: plane_window(&self.image, 1, chroma_height, data_size)?,
                v: plane_window(&self.image, 2, chroma_height, data_size)?,
                pitch: self.image.pitches[1] as usize,
            },
            InputSurfaceFormat::Nv12 => ChromaWindows::Interleaved {
                uv: plane_window(&self.image, 1, chroma_height, data_size)?,
                pitch: self.image.pitches[1] as usize,
            },
        };

        // SAFETY: the mapped pointer addresses data_size bytes (the
        // vaMapBuffer contract) and every window above was validated inside
        // it; row writes take short-lived mutable borrows of those ranges.
        let base = unsafe { std::slice::from_raw_parts_mut(mapped, data_size) };

        // Luma rows + per-pixel chroma into the top/bottom row scratch of
        // the current pair, then the 2x2 box average into the chroma row
        // scratch, then the per-format chroma write.
        for row_pair in 0..chroma_height {
            for dy in 0..2 {
                let y = row_pair * 2 + dy;
                let src = &rgba[y * width * 4..(y + 1) * width * 4];
                let row_start = y_plane.0 + y * y_pitch;
                {
                    let y_row = &mut base[row_start..row_start + width];
                    let (u_row, v_row) = if dy == 0 {
                        (
                            &mut self.chroma_top_u[..width],
                            &mut self.chroma_top_v[..width],
                        )
                    } else {
                        (
                            &mut self.chroma_bottom_u[..width],
                            &mut self.chroma_bottom_v[..width],
                        )
                    };
                    for (x, pixel) in src.as_chunks::<4>().0.iter().enumerate() {
                        let (r, g, b) = (pixel[0] as i32, pixel[1] as i32, pixel[2] as i32);
                        y_row[x] =
                            ((((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255)) as u8;
                        let (u, v) = rgba_to_uv(r, g, b);
                        u_row[x] = u;
                        v_row[x] = v;
                    }
                }
                // Zero the pitch padding for determinism.
                for byte in &mut base[row_start + width..row_start + y_pitch] {
                    *byte = 0;
                }
            }
            // 2x2 average of the pair's top and bottom chroma rows.
            for cx in 0..chroma_width {
                let u0 = u32::from(self.chroma_top_u[2 * cx]);
                let u1 = u32::from(self.chroma_top_u[2 * cx + 1]);
                let u2 = u32::from(self.chroma_bottom_u[2 * cx]);
                let u3 = u32::from(self.chroma_bottom_u[2 * cx + 1]);
                self.chroma_avg_u[cx] = ((u0 + u1 + u2 + u3 + 2) >> 2) as u8;
                let v0 = u32::from(self.chroma_top_v[2 * cx]);
                let v1 = u32::from(self.chroma_top_v[2 * cx + 1]);
                let v2 = u32::from(self.chroma_bottom_v[2 * cx]);
                let v3 = u32::from(self.chroma_bottom_v[2 * cx + 1]);
                self.chroma_avg_v[cx] = ((v0 + v1 + v2 + v3 + 2) >> 2) as u8;
            }
            match &chroma {
                ChromaWindows::Planar { u, v, pitch } => {
                    let u_start = u.0 + row_pair * pitch;
                    let v_start = v.0 + row_pair * pitch;
                    {
                        let u_row = &mut base[u_start..u_start + chroma_width];
                        u_row.copy_from_slice(&self.chroma_avg_u[..chroma_width]);
                    }
                    {
                        let v_row = &mut base[v_start..v_start + chroma_width];
                        v_row.copy_from_slice(&self.chroma_avg_v[..chroma_width]);
                    }
                    for byte in &mut base[u_start + chroma_width..u_start + pitch] {
                        *byte = 0;
                    }
                    for byte in &mut base[v_start + chroma_width..v_start + pitch] {
                        *byte = 0;
                    }
                }
                ChromaWindows::Interleaved { uv, pitch } => {
                    // NV12: U and V in pairs, U first (NV21's V-first
                    // order is rejected at construction, never written).
                    let uv_start = uv.0 + row_pair * pitch;
                    {
                        let uv_row = &mut base[uv_start..uv_start + 2 * chroma_width];
                        for cx in 0..chroma_width {
                            uv_row[2 * cx] = self.chroma_avg_u[cx];
                            uv_row[2 * cx + 1] = self.chroma_avg_v[cx];
                        }
                    }
                    for byte in &mut base[uv_start + 2 * chroma_width..uv_start + pitch] {
                        *byte = 0;
                    }
                }
            }
        }
        Ok(())
    }
}

/// The validated chroma-plane windows of one input-surface layout: I420
/// keeps U and V in separate planes, NV12 interleaves them (U first) in a
/// single plane. `pitch` is the chroma plane's byte stride.
enum ChromaWindows {
    Planar {
        u: (usize, usize),
        v: (usize, usize),
        pitch: usize,
    },
    Interleaved {
        uv: (usize, usize),
        pitch: usize,
    },
}

/// The validated `(offset, len)` window of one image plane inside the
/// mapped data; re-checks the driver-reported offset/pitch against
/// `data_size` (the same arithmetic [`validate_image_layout`] applied at
/// construction).
fn plane_window(
    image: &VAImage,
    index: usize,
    plane_height: usize,
    data_size: usize,
) -> Result<(usize, usize), String> {
    let pitch = image.pitches[index] as usize;
    let offset = image.offsets[index] as usize;
    let len = pitch
        .checked_mul(plane_height)
        .ok_or_else(|| format!("image plane {index} extent overflow"))?;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| format!("image plane {index} offset overflow"))?;
    if end > data_size {
        return Err(format!(
            "image plane {index} extends past data_size ({end} > {data_size})"
        ));
    }
    Ok((offset, len))
}

/// BT.601 video-range chroma from 8-bit RGB (the same coefficient family
/// as the software path's conversion; outputs land in 16..=240).
fn rgba_to_uv(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255);
    let v = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255);
    (u as u8, v as u8)
}

// `VaapiH264Encoder` is deliberately NOT a `VideoEncoder`: the selection
// layer (`crate::hw`) owns it exclusively on its isolated worker thread
// and exchanges only frames and results across the thread boundary, so
// the raw `VADisplay` and driver handles never leave that thread and no
// `unsafe impl Send` is needed or given.

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        // Dependency order: coded buffer → derived image → context →
        // surfaces (only after their context is gone, per va.h) → config →
        // terminate. The DRM fd closes with `drm_file`. Teardown failures
        // are ignored: there is nothing actionable in Drop, and leaking is
        // preferable to panicking.
        destroy_coded_buffer(&self.lib, self.display, self.coded_buf);
        destroy_image(&self.lib, self.display, &self.image);
        destroy_context(&self.lib, self.display, self.context);
        let mut surfaces = self.surfaces;
        destroy_surfaces(&self.lib, self.display, &mut surfaces);
        destroy_config(&self.lib, self.display, self.config);
        // SAFETY: the display was successfully initialized by new() (which
        // only returns Ok after initialize) and has not been terminated
        // before.
        unsafe { (self.lib.va_terminate)(self.display) };
    }
}
