//! Mock-driver integration tests for the hardware encoder path.
//!
//! This machine (and CI) has no GPU and no libva, so the only way to
//! exercise the real FFI machinery here is compiled test doubles:
//! `src/hw/mock_vaapi.c` (core) and `src/hw/mock_vaapi_drm.c` (DRM
//! backend) are built with the host C compiler at test time into TWO
//! separate shared objects — mirroring the real `libva.so.2` /
//! `libva-drm.so.2` split, where `vaGetDisplayDRM` lives in the DRM
//! backend — dlopen'ed like the real libraries, and driving every
//! selection decision, failure class, hang class and byte layout through
//! the production code path (factory → isolated worker → probe →
//! `VaapiH264Encoder::new` → `encode_inner`).
//!
//! What these tests prove (simulated hardware): the core/DRM symbol
//! split (a core-only loader fails; the old single-SO false green is
//! impossible), library/DRM-node absence, profile/entrypoint/rate-control
//! selection order, every injected driver failure and hang (initialize /
//! encode / cleanup) falling back within the bounded budgets while other
//! connections keep making progress, the process-wide worker cap, the
//! level 3.1 SPS receiver envelope on the driver's actual output, the
//! RGBA→I420 conversion (values + pitch padding + zeroed pad),
//! parameter-buffer assembly (order, SPS level/crop fields, P-frame
//! reference chaining, periodic IDR), the coded-buffer segment guards,
//! and the pipeline's mid-stream software-IDR fallback on the production
//! `VideoPipeline`.
//!
//! What they cannot prove: real driver behavior. The canned "driver
//! output" is a genuine OpenH264-encoded IDR of the probe pattern, so
//! the probe's decode-back gate runs for real against it — but
//! real-hardware acceptance (actual Intel/AMD/NVIDIA drivers in a GPU
//! host) requires the reproducible commands recorded in the dispatch
//! report. These results must always be reported as simulated, never as
//! hardware validation.
//!
//! The mock keeps process-global state, so every scenario runs strictly
//! sequentially inside the single orchestrator test below; the timeout
//! and hang scenarios run last and drain their (possibly hung) workers
//! before finishing — a hung worker is released by clearing its fault,
//! so no thread leaks into a later scenario. Pure-function tests live in
//! `vaapi/tests.rs` and need no mock.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libloading::Library;
use openh264::formats::YUVSource as _;

use crate::hw::vaapi::{self, ffi, PROBE_HEIGHT, PROBE_WIDTH};
use crate::hw::{
    force_software_from, live_worker_count, preferred_video_encoder_with, set_worker_cap, HwEnv,
    FORCE_SOFTWARE_VIDEO_ENV, MAX_HW_WORKERS,
};
use crate::{OpenH264Encoder, VideoPipeline};

// ---------------------------------------------------------------------------
// Mock control surface.
// ---------------------------------------------------------------------------

struct MockControl {
    _lib: Library,
    reset: unsafe extern "C" fn(),
    set_fault: unsafe extern "C" fn(i32),
    set_initialize_delay_ms: unsafe extern "C" fn(u32),
    set_canned: unsafe extern "C" fn(*const u8, u32) -> i32,
    set_coded_status: unsafe extern "C" fn(u32),
    set_input_pitch_pad: unsafe extern "C" fn(u32),
    set_input_fourcc: unsafe extern "C" fn(u32),
    set_profiles: unsafe extern "C" fn(*const i32, i32),
    set_entrypoints: unsafe extern "C" fn(*const i32, i32),
    set_rt_format: unsafe extern "C" fn(u32),
    set_rc_mask: unsafe extern "C" fn(u32),
    get_last_config: unsafe extern "C" fn(*mut i32, *mut i32, *mut u32),
    last_param: unsafe extern "C" fn(i32, *mut u32) -> *const u8,
    render_log: unsafe extern "C" fn(*mut i32, i32) -> i32,
    get_input_view: unsafe extern "C" fn(*mut *const u8, *mut u32),
    map_count: unsafe extern "C" fn() -> i32,
    unmap_count: unsafe extern "C" fn() -> i32,
    decode_init_count: unsafe extern "C" fn() -> i32,
    full_init_count: unsafe extern "C" fn() -> i32,
    surface_kind: unsafe extern "C" fn() -> i32,
}

/// Fault codes matching `mock_vaapi.c`.
const FAULT_INITIALIZE: i32 = 1;
const FAULT_CREATE_CONFIG: i32 = 2;
const FAULT_CREATE_SURFACES: i32 = 3;
const FAULT_CREATE_CONTEXT: i32 = 4;
const FAULT_CREATE_BUFFER: i32 = 5;
const FAULT_DERIVE_IMAGE: i32 = 6;
const FAULT_BEGIN: i32 = 7;
const FAULT_RENDER: i32 = 8;
const FAULT_END: i32 = 9;
const FAULT_SYNC: i32 = 10;
/// Hang injections: the mock call loops while the fault is set; clearing
/// the fault releases it deterministically.
const FAULT_HANG_INITIALIZE: i32 = 11;
const FAULT_HANG_ENCODE: i32 = 12;
const FAULT_HANG_CLEANUP: i32 = 13;

const BUF_SEQ: i32 = 22;
const BUF_PIC: i32 = 23;
const BUF_SLICE: i32 = 24;
const BUF_MISC: i32 = 27;

const PROFILE_BASELINE: i32 = 5;
const PROFILE_MAIN: i32 = 6;
const PROFILE_HIGH: i32 = 7;
const PROFILE_CONSTRAINED_BASELINE: i32 = 13;
const ENTRYPOINT_ENC_SLICE: i32 = 6;
const ENTRYPOINT_ENC_SLICE_LP: i32 = 8;

const VA_RC_VBR: u32 = 0x4;
const VA_RC_CBR: u32 = 0x2;
const VA_RC_CQP: u32 = 0x10;
const VA_RC_VBR_CONSTRAINED: u32 = 0x20;

static MOCK: OnceLock<Option<(PathBuf, PathBuf, MockControl)>> = OnceLock::new();

fn mock() -> Option<&'static (PathBuf, PathBuf, MockControl)> {
    MOCK.get_or_init(build_and_load_mock).as_ref()
}

/// Compiles `src/hw/mock_vaapi.c` (core) and `src/hw/mock_vaapi_drm.c`
/// (DRM backend) with the host C compiler into two separate shared
/// objects and dlopen's the core for the control surface. Returns `None`
/// when no usable C compiler exists (the orchestrator test then reports
/// the skip, mirroring the repo's missing-tool convention).
fn build_and_load_mock() -> Option<(PathBuf, PathBuf, MockControl)> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let core_source = manifest.join("src").join("hw").join("mock_vaapi.c");
    let drm_source = manifest.join("src").join("hw").join("mock_vaapi_drm.c");
    for source in [&core_source, &drm_source] {
        if !source.exists() {
            panic!("mock source missing at {}", source.display());
        }
    }
    let out_dir = std::env::temp_dir().join(format!("cracamole-mock-vaapi-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).ok()?;
    let core_so = out_dir.join("libva_mock.so");
    let drm_so = out_dir.join("libva_drm_mock.so");
    let compile = |source: &Path, so: &Path| {
        let compiled = std::process::Command::new("cc")
            .arg("-shared")
            .arg("-fPIC")
            .arg("-O1")
            .arg(source)
            .arg("-o")
            .arg(so)
            .status();
        match compiled {
            Ok(status) if status.success() => {}
            Ok(_) => panic!("cc failed to compile {}", source.display()),
            Err(error) => {
                eprintln!("skipping mock-driver tests: cannot run cc ({error})");
                return None;
            }
        }
        Some(())
    };
    compile(&core_source, &core_so)?;
    compile(&drm_source, &drm_so)?;
    // SAFETY: dlopen of a fixture we just compiled from source in this
    // repository; every symbol below is defined by that source.
    unsafe {
        let lib = Library::new(&core_so).ok()?;
        macro_rules! fn_sym {
            ($name:literal) => {{
                let symbol: libloading::Symbol<_> = lib
                    .get($name.as_bytes())
                    .unwrap_or_else(|e| panic!("mock control symbol {} missing: {e}", $name));
                *symbol
            }};
        }
        let control = MockControl {
            reset: fn_sym!("mock_reset"),
            set_fault: fn_sym!("mock_set_fault"),
            set_initialize_delay_ms: fn_sym!("mock_set_initialize_delay_ms"),
            set_canned: fn_sym!("mock_set_canned"),
            set_coded_status: fn_sym!("mock_set_coded_status"),
            set_input_pitch_pad: fn_sym!("mock_set_input_pitch_pad"),
            set_input_fourcc: fn_sym!("mock_set_input_fourcc"),
            set_profiles: fn_sym!("mock_set_profiles"),
            set_entrypoints: fn_sym!("mock_set_entrypoints"),
            set_rt_format: fn_sym!("mock_set_rt_format"),
            set_rc_mask: fn_sym!("mock_set_rc_mask"),
            get_last_config: fn_sym!("mock_get_last_config"),
            last_param: fn_sym!("mock_last_param"),
            render_log: fn_sym!("mock_render_log"),
            get_input_view: fn_sym!("mock_get_input_view"),
            map_count: fn_sym!("mock_map_count"),
            unmap_count: fn_sym!("mock_unmap_count"),
            decode_init_count: fn_sym!("mock_decode_init_count"),
            full_init_count: fn_sym!("mock_full_init_count"),
            surface_kind: fn_sym!("mock_surface_kind"),
            // Moved last: every symbol above borrows `lib` while it is
            // still owned here.
            _lib: lib,
        };
        Some((core_so, drm_so, control))
    }
}

// ---------------------------------------------------------------------------
// Helpers.
// ---------------------------------------------------------------------------

fn fake_drm_node(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, b"").expect("fake drm node");
    path
}

fn env_for(
    library: &Path,
    drm_library: &Path,
    nodes: Vec<PathBuf>,
    start_timeout: Duration,
    frame_timeout: Duration,
) -> HwEnv {
    HwEnv {
        force_software: false,
        library: Some(library.to_path_buf()),
        drm_library: Some(drm_library.to_path_buf()),
        drm_nodes: Some(nodes),
        start_timeout,
        frame_timeout,
    }
}

/// A genuine H.264 IDR of the probe pattern, encoded by the crate's own
/// software encoder. The mock hands these bytes out as "driver output",
/// so the probe's structure + decode-back verification and the SPS
/// receiver-envelope validation run against a real, decodable access
/// unit at the probe geometry. (Measured: profile 66, flags 0xC0,
/// level 20 — inside the 42e01f envelope.)
fn canned_probe_idr() -> Vec<u8> {
    let pattern = vaapi::probe_pattern(PROBE_WIDTH, PROBE_HEIGHT);
    let mut encoder = OpenH264Encoder::new(PROBE_WIDTH, PROBE_HEIGHT).expect("software encoder");
    let frame = encoder.encode(&pattern, true).expect("probe IDR encodes");
    assert!(frame.keyframe, "canned frame must be an IDR");
    assert!(
        frame.data.len() < (1 << 16),
        "canned IDR exceeds the mock bound"
    );
    frame.data
}

fn decode_dimensions(data: &[u8]) -> Option<(usize, usize)> {
    let mut decoder = openh264::decoder::Decoder::new().ok()?;
    let image = decoder.decode(data).ok()??;
    Some(image.dimensions())
}

fn param_bytes<'a>(control: &MockControl, typ: i32) -> &'a [u8] {
    let mut size = 0u32;
    // SAFETY: the pointer/size pair comes from the mock's staging area in
    // the same process; the mock guarantees stability until the next
    // reset/create of that type.
    let ptr = unsafe { (control.last_param)(typ, &mut size) };
    if ptr.is_null() || size == 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(ptr, size as usize) }
}

fn solid_rgba(width: usize, height: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width * height * 4);
    for _ in 0..(width * height) {
        rgba.extend_from_slice(&[r, g, b, 255]);
    }
    rgba
}

fn canned_pattern() -> Vec<u8> {
    vaapi::probe_pattern(PROBE_WIDTH, PROBE_HEIGHT)
}

/// Polls until every hardware worker retired (or the deadline expires).
/// Called between scenarios: the previous scenario's proxies are gone,
/// so each worker sees the disconnect, tears its encoder down on its own
/// thread and releases its slot.
async fn drain_workers() {
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_worker_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "worker leak: {} hardware worker(s) still live",
            live_worker_count()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------------
// Pure-function tests (no mock state; safe in parallel).
// ---------------------------------------------------------------------------

#[test]
fn forced_software_env_parsing() {
    // Only the explicit truthy values force software; unset, zero and
    // anything else mean auto-select (the documented contract).
    for value in ["1", "true", "TRUE", "True", "yes", "YES", "on", " 1 "] {
        assert!(
            force_software_from(Some(value)),
            "{value:?} must force software"
        );
    }
    for value in [
        None,
        Some("0"),
        Some(""),
        Some("false"),
        Some("no"),
        Some("off"),
        Some("garbage"),
        Some("2"),
    ] {
        assert!(!force_software_from(value), "{value:?} must stay auto");
    }
    // The env switch name is part of the documented contract.
    assert_eq!(FORCE_SOFTWARE_VIDEO_ENV, "CRACAMOLE_FORCE_SOFTWARE_VIDEO");
}

// ---------------------------------------------------------------------------
// Sequential mock scenarios.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mock_driver_end_to_end_scenarios() {
    let Some((core, drm, control)) = mock() else {
        eprintln!("mock libva unavailable (no C compiler); scenarios skipped");
        return;
    };
    let tmp = std::env::temp_dir().join(format!("cracamole-mock-scenarios-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("scenario temp dir");
    let node = fake_drm_node(&tmp, "renderD999");
    let canned = canned_probe_idr();
    let pattern = vaapi::probe_pattern(PROBE_WIDTH, PROBE_HEIGHT);
    let timeout = Duration::from_millis(2000);

    // Generous headroom for the fast-retiring workers of the normal
    // scenarios (each drains between scenarios); the cap-specific and
    // hang scenarios tighten it explicitly and restore it at the end.
    set_worker_cap(64);

    scenario_library_split(core, drm);
    scenario_no_backend(control, &tmp, &node, drm).await;
    drain_workers().await;
    scenario_selection_order(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_driver_faults(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_coded_buffer_guards(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_i420_conversion(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_nv12_conversion(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_wrong_fourcc(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_device_binding(control, &tmp, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_frame_chaining(control, &node, drm, &canned, &timeout, &pattern).await;
    drain_workers().await;
    scenario_periodic_idr(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    scenario_pipeline_fallback(control, &node, drm, &canned, &timeout, &pattern).await;
    drain_workers().await;
    scenario_forced_software(control, &node, drm, &canned, &timeout).await;
    drain_workers().await;
    // Last: the timeout and hang scenarios. Each releases its hung
    // workers before returning, so nothing leaks into process exit.
    scenario_bounded_timeout(control, &node, drm, &pattern).await;
    drain_workers().await;
    scenario_hang_encode(control, &node, drm, &canned, &pattern).await;
    drain_workers().await;
    scenario_hang_initialize(control, &node, drm).await;
    drain_workers().await;
    scenario_hang_cleanup(control, &node, drm, &canned).await;
    drain_workers().await;
    set_worker_cap(MAX_HW_WORKERS);
}

/// The core/DRM symbol split, asserted against the loaded fixtures and
/// the production loaders. This is the review's false-green guard: the
/// core stand-in does NOT export `vaGetDisplayDRM` (like the real
/// `libva.so.2` on standard Linux), so the old single-handle loader
/// (which resolved every symbol — including the DRM one — from one
/// library) cannot pass, and the two handles are never conflated.
fn scenario_library_split(core: &Path, drm: &Path) {
    // SAFETY: dlopen of fixtures compiled from source in this repository.
    let core_lib = unsafe { Library::new(core) }.expect("core mock dlopen");
    let drm_lib = unsafe { Library::new(drm) }.expect("drm mock dlopen");
    // The core exports its entry points but NOT the DRM symbol.
    assert!(unsafe { core_lib.get::<*const u8>(b"vaInitialize") }.is_ok());
    assert!(
        unsafe { core_lib.get::<*const u8>(b"vaGetDisplayDRM") }.is_err(),
        "the core stand-in must not export vaGetDisplayDRM (real libva.so.2 does not either)"
    );
    // The DRM backend exports exactly its own symbol.
    assert!(unsafe { drm_lib.get::<*const u8>(b"vaGetDisplayDRM") }.is_ok());
    assert!(
        unsafe { drm_lib.get::<*const u8>(b"vaInitialize") }.is_err(),
        "the DRM stand-in must not export core entry points"
    );
    drop(core_lib);
    drop(drm_lib);
    // The production loaders keep the libraries separate:
    assert!(ffi::VaapiLibrary::load(core.as_os_str()).is_ok());
    assert!(ffi::DrmLibrary::load(drm.as_os_str()).is_ok());
    assert!(
        ffi::DrmLibrary::load(core.as_os_str()).is_err(),
        "the core library must not load as the DRM backend"
    );
    assert!(
        ffi::VaapiLibrary::load(drm.as_os_str()).is_err(),
        "the DRM backend must not load as the core library"
    );
}

async fn scenario_no_backend(control: &MockControl, tmp: &Path, node: &Path, drm: &Path) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    let frame = solid_rgba(128, 128, 10, 20, 30);
    // The factory is lazy: it always hands out the proxy when the
    // environment is otherwise eligible; the failure surfaces on the
    // first frame, and the pipeline's guard then delivers software.
    let cases: [(PathBuf, Vec<PathBuf>, &str); 3] = [
        (
            tmp.join("libva-definitely-absent.so"),
            vec![node.to_path_buf()],
            "absent libva",
        ),
        (library.to_path_buf(), vec![], "missing /dev/dri"),
        (
            library.to_path_buf(),
            vec![tmp.join("not-a-node")],
            "unopenable node",
        ),
    ];
    // Create the directory-as-node case before the loop.
    std::fs::create_dir_all(tmp.join("not-a-node")).ok();
    for (lib, nodes, label) in cases {
        let env = env_for(
            &lib,
            drm,
            nodes,
            Duration::from_millis(500),
            Duration::from_millis(200),
        );
        let mut encoder =
            preferred_video_encoder_with(&env, 128, 128).expect("the lazy proxy is handed out");
        let result = encoder.encode_async(&frame, true).await;
        assert!(
            result.is_err(),
            "{label} must fail the first frame (the pipeline falls back)"
        );
        // The same environment through the production pipeline still
        // delivers a real software frame.
        let mut pipeline = VideoPipeline::with_preferred_encoder(128, 128, |w, h| {
            preferred_video_encoder_with(&env, w, h)
        })
        .expect("pipeline builds");
        let software = pipeline.encode_frame(&frame, 128, 128).await;
        assert!(
            software.is_ok(),
            "{label}: the pipeline must deliver a software IDR"
        );
        if let Ok(encoded) = software {
            assert!(encoded.keyframe);
            assert_eq!(
                decode_dimensions(&encoded.data),
                Some((128, 128)),
                "{label}: software fallback must decode at the real geometry"
            );
        }
    }
}

async fn scenario_selection_order(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let pattern = canned_pattern();

    // Constrained-baseline preferred over baseline/main/high.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    let first = encoder
        .encode_async(&pattern, true)
        .await
        .expect("mock success selects hardware");
    assert!(first.keyframe);
    assert_eq!(encoder.dimensions(), (PROBE_WIDTH, PROBE_HEIGHT));
    let (mut profile, mut entrypoint, mut rc) = (0, 0, 0);
    unsafe { (control.get_last_config)(&mut profile, &mut entrypoint, &mut rc) };
    assert_eq!(
        profile, PROFILE_CONSTRAINED_BASELINE,
        "constrained-baseline preferred"
    );
    assert_eq!(
        entrypoint, ENTRYPOINT_ENC_SLICE,
        "slice entrypoint preferred"
    );
    assert_eq!(rc, VA_RC_VBR, "VBR preferred from a VBR|CBR mask");

    // Baseline-only driver: plain baseline selected.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let profiles = [PROFILE_MAIN, PROFILE_HIGH, PROFILE_BASELINE];
    unsafe { (control.set_profiles)(profiles.as_ptr(), profiles.len() as i32) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(
        encoder.encode_async(&pattern, true).await.is_ok(),
        "baseline-only driver selects hardware"
    );
    let (mut profile, mut entrypoint, mut rc) = (0i32, 0i32, 0u32);
    unsafe { (control.get_last_config)(&mut profile, &mut entrypoint, &mut rc) };
    assert_eq!(profile, PROFILE_BASELINE, "baseline fallback");

    // Main/High-only driver: rejected (profile incompatibility with the
    // negotiated WebRTC session must never produce a hardware stream).
    unsafe { (control.reset)() };
    let profiles = [PROFILE_MAIN, PROFILE_HIGH];
    unsafe { (control.set_profiles)(profiles.as_ptr(), profiles.len() as i32) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(
        encoder.encode_async(&pattern, true).await.is_err(),
        "main/high-only drivers must fall back"
    );

    // Empty profile list: rejected.
    unsafe { (control.reset)() };
    unsafe { (control.set_profiles)(std::ptr::null(), 0) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_err());

    // Entrypoint order: EncSlice wins even when LP is listed first;
    // LP-only works; a non-encode entrypoint list is rejected.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let eps = [ENTRYPOINT_ENC_SLICE_LP, ENTRYPOINT_ENC_SLICE];
    unsafe { (control.set_entrypoints)(eps.as_ptr(), eps.len() as i32) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_ok());
    let (mut profile, mut entrypoint, mut rc) = (0i32, 0i32, 0u32);
    unsafe { (control.get_last_config)(&mut profile, &mut entrypoint, &mut rc) };
    assert_eq!(entrypoint, ENTRYPOINT_ENC_SLICE);

    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let eps = [ENTRYPOINT_ENC_SLICE_LP];
    unsafe { (control.set_entrypoints)(eps.as_ptr(), eps.len() as i32) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_ok());

    unsafe { (control.reset)() };
    let eps = [3i32]; // some non-encode entrypoint
    unsafe { (control.set_entrypoints)(eps.as_ptr(), 1) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_err());

    // Rate-control preference: VBR > CBR > constrained-VBR > CQP; empty
    // mask defaults to VBR.
    for (mask, expected, label) in [
        (VA_RC_VBR | VA_RC_CBR, VA_RC_VBR, "vbr over cbr"),
        (
            VA_RC_CBR | VA_RC_VBR_CONSTRAINED,
            VA_RC_CBR,
            "cbr over constrained",
        ),
        (
            VA_RC_VBR_CONSTRAINED | VA_RC_CQP,
            VA_RC_VBR_CONSTRAINED,
            "constrained over cqp",
        ),
        (VA_RC_CQP, VA_RC_CQP, "cqp last resort"),
        (0, VA_RC_VBR, "empty mask defaults vbr"),
    ] {
        unsafe { (control.reset)() };
        assert_eq!(
            unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
            0
        );
        unsafe { (control.set_rc_mask)(mask) };
        let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
        let mut encoder =
            preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
        assert!(
            encoder.encode_async(&pattern, true).await.is_ok(),
            "{label}: selection must succeed"
        );
        let (mut profile, mut entrypoint, mut rc) = (0i32, 0i32, 0u32);
        unsafe { (control.get_last_config)(&mut profile, &mut entrypoint, &mut rc) };
        assert_eq!(rc, expected, "{label}");
    }

    // RT format: a driver without YUV420 surfaces is rejected.
    unsafe { (control.reset)() };
    unsafe { (control.set_rt_format)(0x2) }; // YUV422 only
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_err());
}

async fn scenario_driver_faults(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let pattern = canned_pattern();
    for (code, label) in [
        (FAULT_INITIALIZE, "vaInitialize"),
        (FAULT_CREATE_CONFIG, "vaCreateConfig"),
        (FAULT_CREATE_SURFACES, "vaCreateSurfaces"),
        (FAULT_CREATE_CONTEXT, "vaCreateContext"),
        (FAULT_CREATE_BUFFER, "vaCreateBuffer"),
        (FAULT_DERIVE_IMAGE, "vaDeriveImage"),
        (FAULT_BEGIN, "vaBeginPicture"),
        (FAULT_RENDER, "vaRenderPicture"),
        (FAULT_END, "vaEndPicture"),
        (FAULT_SYNC, "vaSyncSurface"),
    ] {
        unsafe { (control.reset)() };
        assert_eq!(
            unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
            0
        );
        unsafe { (control.set_fault)(code) };
        let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
        let mut encoder =
            preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
        assert!(
            encoder.encode_async(&pattern, true).await.is_err(),
            "injected {label} failure must fail the frame (the pipeline falls back)"
        );
    }
    // Odd geometry the pipeline pads to even still constructs and
    // encodes (the probe geometry is fixed; production geometry comes
    // from the caller). The canned 130x130 "driver output" passes the
    // SPS envelope validation at any geometry (profile/level/flags only
    // — dimensions are gated before construction).
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder = preferred_video_encoder_with(&env, 64, 66).expect("lazy proxy");
    assert_eq!(encoder.dimensions(), (64, 66));
    assert!(
        encoder
            .encode_async(&solid_rgba(64, 66, 1, 2, 3), true)
            .await
            .is_ok(),
        "non-probe geometry encodes fine"
    );
    // Geometry over the level 3.1 envelope (1080p = 8160 macroblocks)
    // is rejected by the factory before any worker is spawned.
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    assert!(
        preferred_video_encoder_with(&env, 1920, 1080).is_none(),
        "1080p exceeds level 3.1 MaxFS; the factory must not spawn a worker"
    );
    assert_eq!(
        preferred_video_encoder_with(
            &env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout),
            1280,
            720
        )
        .map(|e| e.dimensions()),
        Some((1280, 720)),
        "720p is exactly the level 3.1 MaxFS limit; hardware stays available"
    );
}

async fn scenario_coded_buffer_guards(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let pattern = canned_pattern();

    // BAD_BITSTREAM status on a coded segment must surface as an encode
    // error (the pipeline then retries that frame as a software IDR).
    // Startup runs on the first frame, so the injection is armed after
    // the first successful frame.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("hardware encoder");
    assert!(encoder.encode_async(&pattern, true).await.is_ok());
    unsafe { (control.set_coded_status)(0x8000) };
    let result = encoder.encode_async(&pattern, false).await;
    assert!(result.is_err(), "bad coded status must fail the frame");
    unsafe { (control.set_coded_status)(0) };
    // Clearing the injection recovers the encoder at its own level.
    assert!(encoder.encode_async(&pattern, true).await.is_ok());

    // Empty canned output: zero-size segment guard. Build with a valid
    // canned AU first (the probe needs one), then empty the "driver
    // output" so subsequent frames hit the zero-size segment guard.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("hardware encoder");
    assert!(encoder.encode_async(&pattern, true).await.is_ok());
    assert_eq!(unsafe { (control.set_canned)(std::ptr::null(), 0) }, 0);
    let result = encoder.encode_async(&pattern, true).await;
    assert!(result.is_err(), "empty access unit must fail the frame");
}

async fn scenario_i420_conversion(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let red = solid_rgba(64, 64, 255, 0, 0);

    // Packed layout (no pitch padding): verify exact BT.601 video-range
    // values for solid red — Y=82, U=90, V=240 everywhere.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder = preferred_video_encoder_with(&env, 64, 64).expect("hardware encoder");
    let frame = encoder
        .encode_async(&red, true)
        .await
        .expect("red frame encodes");
    assert!(frame.keyframe);
    let (mut ptr, mut len) = (std::ptr::null(), 0u32);
    unsafe { (control.get_input_view)(&mut ptr, &mut len) };
    assert!(!ptr.is_null());
    let view = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    // Mock layout at 64x64, pad=0: y_pitch=64, uv_pitch=32,
    // offsets [0, 4096, 5120], data_size 6144.
    assert_eq!(view.len(), 6144, "packed I420 layout size");
    assert!(
        view[..4096].iter().all(|&b| b == 82),
        "Y plane = 82 for red"
    );
    assert!(
        view[4096..5120].iter().all(|&b| b == 90),
        "U plane = 90 for red"
    );
    assert!(
        view[5120..].iter().all(|&b| b == 240),
        "V plane = 240 for red"
    );

    // Padded layout (pitch padding 8): rows land at the padded pitches,
    // padding bytes are zeroed.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    unsafe { (control.set_input_pitch_pad)(8) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder = preferred_video_encoder_with(&env, 64, 64).expect("hardware encoder");
    encoder
        .encode_async(&red, true)
        .await
        .expect("padded red frame encodes");
    let (mut ptr, mut len) = (std::ptr::null(), 0u32);
    unsafe { (control.get_input_view)(&mut ptr, &mut len) };
    let view = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    // Mock layout at 64x64, pad=8: y_pitch=72, uv_pitch=40,
    // offsets [0, 4608, 5888], data_size 7168.
    assert_eq!(view.len(), 7168, "padded I420 layout size");
    for row in 0..64 {
        let start = row * 72;
        assert!(
            view[start..start + 64].iter().all(|&b| b == 82),
            "Y row {row}"
        );
        assert!(
            view[start + 64..start + 72].iter().all(|&b| b == 0),
            "Y pad row {row}"
        );
    }
    for row in 0..32 {
        let u_start = 4608 + row * 40;
        assert!(
            view[u_start..u_start + 32].iter().all(|&b| b == 90),
            "U row {row}"
        );
        assert!(
            view[u_start + 32..u_start + 40].iter().all(|&b| b == 0),
            "U pad row {row}"
        );
        let v_start = 5888 + row * 40;
        assert!(
            view[v_start..v_start + 32].iter().all(|&b| b == 240),
            "V row {row}"
        );
        assert!(
            view[v_start + 32..v_start + 40].iter().all(|&b| b == 0),
            "V pad row {row}"
        );
    }
    unsafe { (control.set_input_pitch_pad)(0) };
}

/// Per-device verification regression (review blocker): the first node
/// opens and `vaInitialize` **succeeds** (the DRM mock marks it
/// decode-only via the node-path token), but its encode config is
/// rejected; the second node is fully usable. The probe must skip the
/// first node, bind the second, and the session's encoder must actually
/// run on the second device. The old "first initialized node wins,
/// construction re-enumerates" behaviour would fail the probe here and
/// cache a process-wide software-only decision.
async fn scenario_device_binding(
    control: &MockControl,
    tmp: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let decode_only = fake_drm_node(tmp, "renderD997-decode-only");
    let full = fake_drm_node(tmp, "renderD998-full");
    let red = solid_rgba(64, 64, 255, 0, 0);

    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(
        library,
        drm,
        vec![decode_only.clone(), full.clone()],
        *timeout,
        *timeout,
    );

    // First connection: the probe walks the decode-only node (its
    // initialize succeeds, its encode config is rejected), then binds the
    // full node; the session's encode runs on the full device.
    let mut encoder =
        preferred_video_encoder_with(&env, 64, 64).expect("hardware encoder on the second node");
    let frame = encoder
        .encode_async(&red, true)
        .await
        .expect("the bound full device encodes");
    assert!(frame.keyframe);
    let decode_inits = unsafe { (control.decode_init_count)() };
    let full_inits = unsafe { (control.full_init_count)() };
    assert!(
        decode_inits >= 1,
        "the decode-only node must be tried (its vaInitialize succeeds)"
    );
    assert!(full_inits >= 1, "the full node must initialize");
    assert_eq!(
        unsafe { (control.surface_kind)() },
        0,
        "the session's encode must run on the full-featured device, never \
         the decode-only one"
    );

    // A second connection (fresh probe walk — the uncached test core):
    // same binding, and the decode-only node still cannot mask it. Its
    // walk tries the decode-only node again, so the decode init count
    // must grow.
    let mut encoder2 = preferred_video_encoder_with(&env, 64, 64)
        .expect("hardware encoder on the second node (again)");
    encoder2
        .encode_async(&red, true)
        .await
        .expect("the second connection encodes on the bound device");
    assert_eq!(unsafe { (control.surface_kind)() }, 0);
    assert!(
        unsafe { (control.decode_init_count)() } > decode_inits,
        "the second walk must re-verify the decode-only node (no stale \
         cache masking the bind)"
    );
}

/// NV12 (two-plane, U-first interleaved UV) input-surface support: the
/// conversion writes the layout the derived image's fourcc resolved to,
/// honoring the padded pitch, with the pitch padding zeroed. The UV pair
/// order (U first, NV12 — not NV21's V-first) is asserted per chroma
/// sample.
async fn scenario_nv12_conversion(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let red = solid_rgba(64, 64, 255, 0, 0);

    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    unsafe { (control.set_input_fourcc)(vaapi::FOURCC_NV12) };
    unsafe { (control.set_input_pitch_pad)(8) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder = preferred_video_encoder_with(&env, 64, 64).expect("hardware encoder");
    encoder
        .encode_async(&red, true)
        .await
        .expect("NV12 red frame encodes");

    let (mut ptr, mut len) = (std::ptr::null(), 0u32);
    unsafe { (control.get_input_view)(&mut ptr, &mut len) };
    assert!(!ptr.is_null());
    let view = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
    // Mock NV12 layout at 64x64, pad=8: y_pitch=72,
    // uv_pitch=2*32+8=72, offsets [0, 4608], data_size 4608+72*32=6912.
    assert_eq!(view.len(), 6912, "NV12 layout size");
    for row in 0..64 {
        let start = row * 72;
        assert!(
            view[start..start + 64].iter().all(|&b| b == 82),
            "Y row {row} = 82 for red"
        );
        assert!(
            view[start + 64..start + 72].iter().all(|&b| b == 0),
            "Y pad row {row}"
        );
    }
    for row in 0..32 {
        let uv_start = 4608 + row * 72;
        for cx in 0..32 {
            // U first (NV12), then V: the pair order is the regression
            // this scenario exists for (NV21 would swap them, and a
            // planar write would land elsewhere entirely).
            assert_eq!(
                view[uv_start + 2 * cx],
                90,
                "NV12 U pair row {row} col {cx}"
            );
            assert_eq!(
                view[uv_start + 2 * cx + 1],
                240,
                "NV12 V pair row {row} col {cx}"
            );
        }
        assert!(
            view[uv_start + 64..uv_start + 72].iter().all(|&b| b == 0),
            "NV12 UV pad row {row}"
        );
    }
}

/// Foreign input-surface fourccs are rejected (the frame errors and the
/// pipeline falls back to software), never misinterpreted: NV21
/// (V-first interleaving) and an unknown code both fail, and the worker
/// retires cleanly (the orchestrator drains between scenarios).
async fn scenario_wrong_fourcc(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    let red = solid_rgba(64, 64, 255, 0, 0);
    for &fourcc in &[0x3132_564Eu32, 0xdead_beefu32] {
        unsafe { (control.reset)() };
        assert_eq!(
            unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
            0
        );
        unsafe { (control.set_input_fourcc)(fourcc) };
        let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
        let mut encoder = preferred_video_encoder_with(&env, 64, 64)
            .expect("the lazy factory still hands back a proxy");
        let result = encoder.encode_async(&red, true).await;
        assert!(
            result.is_err(),
            "fourcc {fourcc:#010x} must be rejected, not misinterpreted"
        );
    }
}

async fn scenario_frame_chaining(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
    pattern: &[u8],
) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("hardware encoder");

    // Frame 1: forced IDR.
    let frame1 = encoder
        .encode_async(pattern, true)
        .await
        .expect("IDR frame");
    assert!(frame1.keyframe);
    let mut log = [0i32; 8];
    let count = unsafe { (control.render_log)(log.as_mut_ptr(), 8) };
    assert_eq!(
        &log[..count as usize],
        &[BUF_SEQ, BUF_MISC, BUF_PIC, BUF_SLICE],
        "IDR submits sequence+rc+pic+slice"
    );

    let pic1: ffi::VAEncPictureParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_PIC).as_ptr() as *const ffi::VAEncPictureParameterBufferH264)
    };
    assert_eq!(pic1.frame_num, 0);
    assert_ne!(pic1.curr_pic.picture_id, ffi::VA_INVALID_ID);
    assert_ne!(pic1.coded_buf, ffi::VA_INVALID_ID);
    assert_eq!(pic1.pic_fields & 1, 1, "idr_pic_flag set");
    assert_eq!((pic1.pic_fields >> 1) & 3, 1, "reference_pic_flag = 1");
    // Baseline: CAVLC, no 8x8 transforms, deblocking control present.
    assert_eq!(
        (pic1.pic_fields >> 3) & 1,
        0,
        "entropy_coding_mode_flag = 0 (CAVLC)"
    );
    assert_eq!((pic1.pic_fields >> 8) & 1, 0, "transform_8x8_mode_flag = 0");

    let slice1: ffi::VAEncSliceParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_SLICE).as_ptr() as *const ffi::VAEncSliceParameterBufferH264)
    };
    assert_eq!(slice1.slice_type, 2, "IDR slice type I");
    assert_eq!(slice1.idr_pic_id, 1);
    assert_eq!(slice1.pic_order_cnt_lsb, 0);
    // 130x130 → 9x9 macroblocks.
    assert_eq!(slice1.num_macroblocks, 81);
    assert_eq!(slice1.macroblock_info, ffi::VA_INVALID_ID);

    let seq: ffi::VAEncSequenceParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_SEQ).as_ptr() as *const ffi::VAEncSequenceParameterBufferH264)
    };
    // Level 3.1: exactly what the WebRTC layer advertises (42e01f).
    assert_eq!(seq.level_idc, 31);
    assert_eq!(seq.picture_width_in_mbs, 9);
    assert_eq!(seq.picture_height_in_mbs, 9);
    assert_eq!(seq.bits_per_second, crate::encoder::DEFAULT_BITRATE_BPS);
    assert_eq!(seq.max_num_ref_frames, 1);
    assert_eq!(seq.frame_cropping_flag, 1, "130 is MB-misaligned → crop");
    assert_eq!(seq.frame_crop_right_offset, 7, "(144-130)/2");
    assert_eq!(seq.frame_crop_bottom_offset, 7);
    assert_eq!(seq.seq_fields & 3, 1, "chroma_format_idc = 1 (4:2:0)");
    assert_eq!((seq.seq_fields >> 2) & 1, 1, "frame_mbs_only_flag");
    assert_eq!((seq.seq_fields >> 5) & 1, 1, "direct_8x8_inference_flag");
    assert_eq!((seq.seq_fields >> 10) & 3, 0, "pic_order_cnt_type = 0");

    let misc = param_bytes(control, BUF_MISC);
    // The staged payload is the full VAEncMiscParameterBuffer data: the
    // 4-byte parameter-type header (rate control = 1) followed by the RC
    // struct. (The buffer *type* 27 goes to vaCreateBuffer separately.)
    assert_eq!(
        &misc[..4],
        ffi::VA_ENC_MISC_PARAMETER_TYPE_RATE_CONTROL
            .to_ne_bytes()
            .as_slice(),
        "misc payload header = rate-control parameter type"
    );
    let rc: ffi::VAEncMiscParameterRateControl =
        *unsafe { &*(misc[4..].as_ptr() as *const ffi::VAEncMiscParameterRateControl) };
    assert_eq!(rc.bits_per_second, crate::encoder::DEFAULT_BITRATE_BPS);
    assert_eq!(rc.target_percentage, 100);
    assert_eq!(rc.window_size, 1000);

    // Frame 2: P referencing the IDR's reconstruction surface.
    let mut changed = pattern.to_vec();
    changed[0] = !changed[0];
    let frame2 = encoder
        .encode_async(&changed, false)
        .await
        .expect("P frame");
    assert!(!frame2.keyframe);
    let count = unsafe { (control.render_log)(log.as_mut_ptr(), 8) };
    assert_eq!(
        &log[..count as usize],
        &[BUF_PIC, BUF_SLICE],
        "P frame submits pic+slice only"
    );
    let pic2: ffi::VAEncPictureParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_PIC).as_ptr() as *const ffi::VAEncPictureParameterBufferH264)
    };
    assert_eq!(pic2.frame_num, 1);
    assert_eq!(pic2.pic_fields & 1, 0, "not IDR");
    let reference = pic2.reference_frames[0];
    assert_eq!(
        reference.picture_id, pic1.curr_pic.picture_id,
        "P references the IDR recon"
    );
    assert_eq!(reference.flags, 8, "short-term reference");
    assert_eq!(reference.frame_idx, 0);
    assert_eq!(reference.top_field_order_cnt, 0);
    let slice2: ffi::VAEncSliceParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_SLICE).as_ptr() as *const ffi::VAEncSliceParameterBufferH264)
    };
    assert_eq!(slice2.slice_type, 0, "P slice");
    assert_eq!(slice2.pic_order_cnt_lsb, 1);
    assert_eq!(slice2.ref_pic_list0[0].picture_id, pic1.curr_pic.picture_id);

    // Frame 3: alternating reconstruction, referencing frame 2.
    let frame3 = encoder
        .encode_async(pattern, false)
        .await
        .expect("second P frame");
    assert!(!frame3.keyframe);
    let pic3: ffi::VAEncPictureParameterBufferH264 = *unsafe {
        &*(param_bytes(control, BUF_PIC).as_ptr() as *const ffi::VAEncPictureParameterBufferH264)
    };
    assert_eq!(pic3.frame_num, 2);
    assert_eq!(
        pic3.reference_frames[0].picture_id,
        pic2.curr_pic.picture_id
    );
    assert_ne!(
        pic3.curr_pic.picture_id, pic2.curr_pic.picture_id,
        "recon surfaces alternate"
    );

    // map/unmap stay balanced across the whole scenario.
    assert_eq!(unsafe { (control.map_count)() }, unsafe {
        (control.unmap_count)()
    });
}

async fn scenario_periodic_idr(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut encoder = preferred_video_encoder_with(&env, 64, 64).expect("hardware encoder");
    let frame = solid_rgba(64, 64, 10, 20, 30);
    for index in 1..=300u64 {
        let forced = index == 1;
        let result = encoder.encode_async(&frame, forced).await;
        match result {
            Ok(encoded) => {
                let expected_keyframe = forced || index % 300 == 0;
                assert_eq!(
                    encoded.keyframe, expected_keyframe,
                    "frame {index} keyframe expectation"
                );
            }
            Err(error) => panic!("frame {index} encode failed: {error}"),
        }
    }
}

async fn scenario_pipeline_fallback(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
    pattern: &[u8],
) {
    let library = mock().unwrap().0.as_path();

    // Init failure: the first frame fails on the worker (probe →
    // vaCreateConfig) and the pipeline delivers a software IDR at the
    // real geometry (decodable, unlike the mock's canned 130x130
    // output).
    unsafe { (control.reset)() };
    unsafe { (control.set_fault)(FAULT_CREATE_CONFIG) };
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut pipeline = VideoPipeline::with_preferred_encoder(64, 64, |w, h| {
        preferred_video_encoder_with(&env, w, h)
    })
    .expect("pipeline builds");
    let frame = pipeline
        .encode_frame(&solid_rgba(64, 64, 200, 30, 30), 64, 64)
        .await
        .expect("software frame after init failure");
    assert!(frame.keyframe);
    assert_eq!(
        decode_dimensions(&frame.data),
        Some((64, 64)),
        "init-failure pipeline must encode real software frames"
    );

    // Mid-stream failure: the pipeline retries the failing frame as an
    // independently decodable software IDR and stays on software.
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    let env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    let mut pipeline = VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
        preferred_video_encoder_with(&env, w, h)
    })
    .expect("pipeline builds");
    let first = pipeline
        .encode_frame(pattern, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("hardware frame");
    assert!(first.keyframe);
    assert_eq!(first.data, canned, "hardware path returns the driver AU");
    assert_eq!(decode_dimensions(&first.data), Some((130, 130)));

    unsafe { (control.set_fault)(FAULT_END) };
    let mut inverted = pattern.to_vec();
    for byte in inverted.iter_mut() {
        *byte = !*byte;
    }
    let recovery = pipeline
        .encode_frame(&inverted, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("pipeline falls back to a software IDR");
    assert!(recovery.keyframe, "fallback frame is an IDR");
    assert_ne!(recovery.data, canned);
    assert_eq!(
        decode_dimensions(&recovery.data),
        Some((130, 130)),
        "fallback IDR must decode"
    );

    // Software persistence: the next frame is a normal software P frame.
    // (Re-encode the same input: a drastic content change would trip
    // openh264's scene-cut detection into a spontaneous IDR, which is
    // encoder policy, not a pipeline behavior.)
    let third = pipeline
        .encode_frame(&inverted, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("software P frame");
    assert!(!third.keyframe, "steady-state software frames stay P");
    unsafe { (control.set_fault)(0) };
}

async fn scenario_forced_software(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    timeout: &Duration,
) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    // A fully working mock backend, forced off: the factory must return
    // None without probing (the same env selects hardware in other
    // scenarios), proving the switch short-circuits selection.
    let mut env = env_for(library, drm, vec![node.to_path_buf()], *timeout, *timeout);
    env.force_software = true;
    let started = Instant::now();
    assert!(preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).is_none());
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "forced mode must not probe"
    );
    env.force_software = false;
    let pattern = canned_pattern();
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    assert!(encoder.encode_async(&pattern, true).await.is_ok());
}

async fn scenario_bounded_timeout(control: &MockControl, node: &Path, drm: &Path, pattern: &[u8]) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    // The worker sleeps 200ms inside vaInitialize, twice (read-write and
    // read-only node attempts), then hits the injected fault; the first
    // frame's single startup budget (80ms) must expire long before that,
    // and the pipeline-style caller then falls back to software.
    unsafe { (control.set_initialize_delay_ms)(200) };
    unsafe { (control.set_fault)(FAULT_INITIALIZE) };
    let env = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(80),
        Duration::from_millis(200),
    );
    let mut encoder =
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).expect("lazy proxy");
    let started = Instant::now();
    assert!(
        encoder.encode_async(pattern, true).await.is_err(),
        "hung driver must fail the frame within the startup budget"
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "fallback must be bounded, took {elapsed:?}"
    );
    // The proxy drops here; the worker finishes its delayed startup,
    // fails, sees the disconnect and retires (the orchestrator drains).
}

async fn scenario_hang_encode(
    control: &MockControl,
    node: &Path,
    drm: &Path,
    canned: &[u8],
    pattern: &[u8],
) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    set_worker_cap(MAX_HW_WORKERS);

    // Connection A: a normal hardware frame first, then the driver
    // encode (vaSyncSurface) hangs. The pipeline's frame budget expires,
    // the guard retries the frame as a software IDR, and the connection
    // keeps delivering — while A's worker stays hung, holding its slot.
    let env_a = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(300),
        Duration::from_millis(150),
    );
    let mut pipeline_a =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env_a, w, h)
        })
        .expect("pipeline builds");
    let first = pipeline_a
        .encode_frame(pattern, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("hardware frame before the hang");
    assert_eq!(first.data, canned);
    unsafe { (control.set_fault)(FAULT_HANG_ENCODE) };
    let mut inverted = pattern.to_vec();
    for byte in inverted.iter_mut() {
        *byte = !*byte;
    }
    let hung_frame = pipeline_a
        .encode_frame(&inverted, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("the pipeline must fall back and deliver despite the hung encode");
    assert!(hung_frame.keyframe);
    assert_ne!(hung_frame.data, canned);
    assert_eq!(decode_dimensions(&hung_frame.data), Some((130, 130)));
    assert_eq!(
        live_worker_count(),
        1,
        "A's worker holds its slot while hung"
    );

    // Connection B while A is hung: the global fault also hangs B's
    // probe-time encode, so B's startup budget expires and B's pipeline
    // delivers a software IDR — other connections keep making progress.
    let env_b = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(300),
        Duration::from_millis(150),
    );
    let mut pipeline_b =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env_b, w, h)
        })
        .expect("pipeline builds");
    let b_frame = pipeline_b
        .encode_frame(pattern, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("B must deliver despite the hung driver");
    assert!(b_frame.keyframe);
    assert_eq!(decode_dimensions(&b_frame.data), Some((130, 130)));
    assert_eq!(live_worker_count(), 2, "A and B workers are both hung");

    // Cap exhaustion: with the cap at 2 and both slots held by hung
    // workers, a new connection gets no worker and encodes in software
    // immediately (no spawn, no wait).
    set_worker_cap(2);
    let env_c = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(300),
        Duration::from_millis(150),
    );
    assert!(
        preferred_video_encoder_with(&env_c, PROBE_WIDTH, PROBE_HEIGHT).is_none(),
        "cap reached: the factory must short-circuit to software"
    );
    let mut pipeline_c =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env_c, w, h)
        })
        .expect("pipeline builds");
    let c_frame = pipeline_c
        .encode_frame(pattern, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("C delivers software frames");
    assert!(c_frame.keyframe);
    assert_eq!(decode_dimensions(&c_frame.data), Some((130, 130)));

    // Release: clearing the fault returns errors from the hung calls;
    // the failed frames/startups end, the dropped proxies disconnect the
    // workers and every slot is released.
    unsafe { (control.set_fault)(0) };
    set_worker_cap(MAX_HW_WORKERS);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_worker_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "hung workers did not retire after release"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn scenario_hang_initialize(control: &MockControl, node: &Path, drm: &Path) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    unsafe { (control.set_fault)(FAULT_HANG_INITIALIZE) };
    set_worker_cap(MAX_HW_WORKERS);
    let env = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(150),
        Duration::from_millis(100),
    );

    // Connection A: the worker hangs inside the probe's vaInitialize;
    // the first frame's startup budget expires and the pipeline delivers
    // a software IDR.
    let frame = solid_rgba(130, 130, 40, 50, 60);
    let mut pipeline_a =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env, w, h)
        })
        .expect("pipeline builds");
    let a_frame = pipeline_a
        .encode_frame(&frame, 130, 130)
        .await
        .expect("A delivers software despite the hung initialize");
    assert!(a_frame.keyframe);
    assert_eq!(decode_dimensions(&a_frame.data), Some((130, 130)));
    assert_eq!(live_worker_count(), 1);

    // Connection B: one slot remains (cap 2) → B also hangs and falls
    // back; the cap then short-circuits connection C.
    set_worker_cap(2);
    let mut pipeline_b =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env, w, h)
        })
        .expect("pipeline builds");
    let b_frame = pipeline_b
        .encode_frame(&frame, 130, 130)
        .await
        .expect("B delivers software despite the hung initialize");
    assert!(b_frame.keyframe);
    assert_eq!(live_worker_count(), 2);
    assert!(
        preferred_video_encoder_with(&env, PROBE_WIDTH, PROBE_HEIGHT).is_none(),
        "cap reached: no third worker may start"
    );

    // Release: the hung vaInitialize returns an error, the probe's
    // second (read-only) attempt then succeeds on the cleared fault,
    // each worker finishes startup, sees its proxy gone and retires.
    unsafe { (control.set_fault)(0) };
    set_worker_cap(MAX_HW_WORKERS);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_worker_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "hung workers did not retire after release"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn scenario_hang_cleanup(control: &MockControl, node: &Path, drm: &Path, canned: &[u8]) {
    let library = mock().unwrap().0.as_path();
    unsafe { (control.reset)() };
    assert_eq!(
        unsafe { (control.set_canned)(canned.as_ptr(), canned.len() as u32) },
        0
    );
    // The cleanup fault does not touch the encode path: the first frame
    // is a normal hardware frame. The hang arms in the encoder's Drop —
    // which runs on the WORKER thread when the proxy disconnects.
    unsafe { (control.set_fault)(FAULT_HANG_CLEANUP) };
    set_worker_cap(MAX_HW_WORKERS);
    let env = env_for(
        library,
        drm,
        vec![node.to_path_buf()],
        Duration::from_millis(300),
        Duration::from_millis(150),
    );
    let mut pipeline = VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
        preferred_video_encoder_with(&env, w, h)
    })
    .expect("pipeline builds");
    let pattern = canned_pattern();
    let first = pipeline
        .encode_frame(&pattern, PROBE_WIDTH as usize, PROBE_HEIGHT as usize)
        .await
        .expect("hardware frame");
    assert_eq!(first.data, canned);

    // Dropping the pipeline (and with it the proxy) must return
    // immediately: no driver cleanup runs on the calling thread.
    let started = Instant::now();
    drop(pipeline);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "proxy drop must not run driver teardown on the calling thread"
    );
    // The worker notices the disconnect and hangs in vaDestroyContext,
    // holding its slot.
    let deadline = Instant::now() + Duration::from_secs(2);
    while live_worker_count() == 0 {
        assert!(
            Instant::now() < deadline,
            "worker never reached the cleanup hang"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(live_worker_count(), 1);

    // With the cap at 1 and the hung worker holding the only slot, a
    // new connection short-circuits to software.
    set_worker_cap(1);
    let frame = solid_rgba(130, 130, 70, 80, 90);
    let mut pipeline_b =
        VideoPipeline::with_preferred_encoder(PROBE_WIDTH, PROBE_HEIGHT, |w, h| {
            preferred_video_encoder_with(&env, w, h)
        })
        .expect("pipeline builds");
    let b_frame = pipeline_b
        .encode_frame(&frame, 130, 130)
        .await
        .expect("B delivers software while the cleanup hangs");
    assert!(b_frame.keyframe);

    // Release: the cleanup hang completes and the worker retires.
    unsafe { (control.set_fault)(0) };
    set_worker_cap(MAX_HW_WORKERS);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live_worker_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "hung worker did not retire after release"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
