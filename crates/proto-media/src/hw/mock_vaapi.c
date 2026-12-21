/* mock_vaapi.c — a test double for libva (VA-API), used by proto-media's
 * hardware-encoder tests. It is compiled at test runtime with the host C
 * compiler (cc) and dlopen'ed like the real library, so the Rust FFI layer
 * under test runs against a fully observable stand-in: injectable failures
 * per stage, injectable driver advertisements (profiles / entrypoints /
 * rate-control / RT-format), a canned "driver output" access unit, an
 * inspectable parameter-buffer log, and a CPU-visible input-surface region
 * for verifying the RGBA->YUV conversion (I420 planes or NV12 interleaved
 * UV, selectable via the derived-image fourcc) and pitch handling.
 *
 * Device-kind modelling: `mock_vaapi_drm.c` encodes a decode-only device
 * in bit 0 of the display pointer (it readlinks the node fd's path for
 * the "decode-only" token). `vaInitialize` here records the active kind,
 * counts initializes per kind, and rejects encode configs on the
 * decode-only kind — so the per-device probe walk (skip a node that
 * initializes but cannot encode; bind the winning node) is testable by
 * node path, never by call order.
 *
 * Allocation contract: `vaMaxNumProfiles` / `vaMaxNumEntrypoints` are
 * exported (the production probe sizes its query buffers from them
 * before querying); the query functions still honour the caller's
 * in/out capacity.
 *
 * Struct layouts (MockVAConfigAttrib, MockVAImageFormat, MockVAImage,
 * MockCodedSegment) mirror the Rust repr(C) definitions in
 * src/hw/vaapi/ffi.rs exactly; parameter-buffer payloads are stored as
 * opaque byte copies and reinterpreted on the Rust side.
 *
 * This file is a test fixture, not part of any build: cargo never compiles
 * it (it is not a .rs source), and it must never be linked into a product
 * binary.
 *
 * Two shared objects mirror the real library split: this file builds the
 * CORE stand-in (`libva_mock.so`) and must NOT export `vaGetDisplayDRM`
 * (on standard Linux that symbol lives in the DRM backend, `libva-drm.so.2`
 * — see `mock_vaapi_drm.c`, which exports only that symbol). A single-SO
 * mock would let a core-only loader pass falsely.
 *
 * Concurrency: the mock keeps process-global state and is only safe under
 * sequential scenario use (the Rust tests serialize scenarios and run the
 * timeout/hang scenarios last). Hang faults (codes 11-13) loop while the
 * fault is set; clearing the fault releases every hung thread
 * deterministically (the call then returns an error, or success for the
 * cleanup hang), so no hung thread leaks into a later scenario.
 */

#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

/* ------------------------------------------------------------------ */
/* Types mirroring the Rust FFI (repr(C), identical layout).          */
/* ------------------------------------------------------------------ */

typedef struct {
    int32_t kind;   /* VAConfigAttribType */
    uint32_t value; /* OR'd flags / value */
} MockVAConfigAttrib;

typedef struct {
    uint32_t fourcc;
    uint32_t byte_order;
    uint32_t bits_per_pixel;
    uint32_t depth;
    uint32_t red_mask;
    uint32_t green_mask;
    uint32_t blue_mask;
    uint32_t alpha_mask;
    uint32_t va_reserved[4];
} MockVAImageFormat;

typedef struct {
    uint32_t image_id;
    MockVAImageFormat format;
    uint32_t buf; /* image-data buffer id */
    uint16_t width;
    uint16_t height;
    uint32_t data_size;
    uint32_t num_planes;
    uint32_t pitches[3];
    uint32_t offsets[3];
    int32_t num_palette_entries;
    int32_t entry_bytes;
    int8_t component_order[4];
    uint32_t va_reserved[4];
} MockVAImage;

typedef struct {
    uint32_t size;
    uint32_t bit_offset;
    uint32_t status;
    uint32_t reserved;
    void *buf;
    void *next;
    uint32_t va_reserved[4];
} MockCodedSegment;

/* ------------------------------------------------------------------ */
/* Fault codes (mock_set_fault).                                      */
/* ------------------------------------------------------------------ */

#define MOCK_FAULT_NONE 0
#define MOCK_FAULT_INITIALIZE 1
#define MOCK_FAULT_CREATE_CONFIG 2
#define MOCK_FAULT_CREATE_SURFACES 3
#define MOCK_FAULT_CREATE_CONTEXT 4
#define MOCK_FAULT_CREATE_BUFFER 5
#define MOCK_FAULT_DERIVE_IMAGE 6
#define MOCK_FAULT_BEGIN 7
#define MOCK_FAULT_RENDER 8
#define MOCK_FAULT_END 9
#define MOCK_FAULT_SYNC 10

/* Hang injections: the call loops while the fault is set. Clearing the
 * fault (mock_set_fault(0) or mock_reset) releases the loop and the call
 * then returns an error (success for the cleanup hang), so hung test
 * threads retire deterministically instead of leaking forever. */
#define MOCK_FAULT_HANG_INITIALIZE 11
#define MOCK_FAULT_HANG_ENCODE 12
#define MOCK_FAULT_HANG_CLEANUP 13

/* ------------------------------------------------------------------ */
/* Constants.                                                          */
/* ------------------------------------------------------------------ */

#define MOCK_VA_STATUS_SUCCESS 0
#define MOCK_VA_STATUS_ERROR 5 /* any nonzero works for the Rust checks */

/* VA profile / entrypoint / buffer-type values (mirror ffi.rs). */
#define MOCK_PROFILE_BASELINE 5
#define MOCK_PROFILE_MAIN 6
#define MOCK_PROFILE_HIGH 7
#define MOCK_PROFILE_CB 13
#define MOCK_ENTRYPOINT_ENC_SLICE 6
#define MOCK_ENTRYPOINT_ENC_SLICE_LP 8

#define MOCK_BUF_CODED 21
#define MOCK_BUF_SEQ 22
#define MOCK_BUF_PIC 23
#define MOCK_BUF_SLICE 24
#define MOCK_BUF_MISC 27

#define MOCK_IMAGE_BUF_ID 0x3000u
#define MOCK_CANNED_MAX (1u << 16)
#define MOCK_INPUT_MAX (1u << 20)
#define MOCK_MAX_BUFFERS 128
#define MOCK_MAX_SURFACES 32
#define MOCK_MAX_RENDER_LOG 32

/* fourcc codes mirrored from libva's va.h (little-endian four-character
 * codes): I420 = 'I','4','2','0'; NV12 = 'N','V','1','2'. */
#define MOCK_FOURCC_I420 0x30323449u
#define MOCK_FOURCC_NV12 0x3231564Eu

/* ------------------------------------------------------------------ */
/* State.                                                              */
/* ------------------------------------------------------------------ */

typedef struct {
    uint32_t id;
    int type;
    uint32_t size;
    uint8_t *data; /* malloc'ed copy (NULL for the coded buffer) */
    int in_use;
} MockBuffer;

typedef struct {
    uint32_t id;
    uint32_t width;
    uint32_t height;
    int in_use;
} MockSurface;

typedef struct {
    int fault;
    uint32_t initialize_delay_ms;
    uint32_t coded_status;
    uint32_t input_pitch_pad;
    /* Input-surface fourcc reported by vaDeriveImage (default I420;
     * mock_set_input_fourcc overrides for the NV12 / wrong-format
     * scenarios). */
    uint32_t input_fourcc;
    /* Device kind of the display most recently passed to vaInitialize:
     * 0 = full-featured, 1 = decode-only. The DRM mock encodes the kind
     * in bit 0 of the display pointer (it readlinks the fd's path), so a
     * decode-only node that initializes successfully can be modelled
     * without touching call order. */
    int active_kind;
    int decode_inits;
    int full_inits;
    /* Kind active when vaCreateSurfaces last ran: which device family the
     * most recent surface allocation (hence encode) happened on. */
    int surface_kind;

    int profiles[16];
    int profile_count;
    int entrypoints[16];
    int entrypoint_count;
    uint32_t rt_format_mask;
    uint32_t rc_mask;

    uint8_t canned[MOCK_CANNED_MAX];
    uint32_t canned_len;

    MockBuffer buffers[MOCK_MAX_BUFFERS];
    MockSurface surfaces[MOCK_MAX_SURFACES];
    uint32_t next_buffer_id;
    uint32_t next_surface_id;
    uint32_t next_config_id;
    uint32_t next_context_id;
    uint32_t next_image_id;

    /* Parameter staging: vaCreateBuffer copies parameter payloads here so
     * the Rust tests can inspect the last SEQ/PIC/SLICE/MISC buffer even
     * after vaDestroyBuffer freed the working copy. Index: 0=SEQ, 1=PIC,
     * 2=SLICE, 3=MISC. 4 KiB each covers every payload (largest is the
     * slice parameter at ~2.7 KiB). */
    uint8_t param_staging[4][4096];
    uint32_t param_staging_len[4];

    int render_types[MOCK_MAX_RENDER_LOG];
    int render_count;
    uint32_t begin_target;

    uint32_t last_config_profile;
    uint32_t last_config_entrypoint;
    uint32_t last_config_rc_value;

    uint8_t input_region[MOCK_INPUT_MAX];
    uint32_t input_region_len;

    MockCodedSegment segment;

    int map_count;
    int unmap_count;
    int terminate_count;
    int end_count;
} MockState;

static MockState state;

/* ------------------------------------------------------------------ */
/* Control API (used by the Rust tests through a second dlopen).      */
/* ------------------------------------------------------------------ */

void mock_reset(void) {
    memset(&state, 0, sizeof(state));
    state.fault = MOCK_FAULT_NONE;
    state.input_fourcc = MOCK_FOURCC_I420;
    /* Driver defaults that make the success scenario work: a
     * constrained-baseline profile list, the slice entrypoint, YUV420
     * surfaces and VBR|CBR rate control. */
    state.profiles[0] = MOCK_PROFILE_CB;
    state.profiles[1] = MOCK_PROFILE_MAIN;
    state.profiles[2] = MOCK_PROFILE_HIGH;
    state.profile_count = 3;
    state.entrypoints[0] = MOCK_ENTRYPOINT_ENC_SLICE;
    state.entrypoint_count = 1;
    state.rt_format_mask = 0x3u; /* YUV420 | YUV422 */
    state.rc_mask = 0x6u;        /* VBR | CBR */
    state.next_buffer_id = 0x1000u;
    state.next_surface_id = 0x2000u;
    state.next_config_id = 0x4000u;
    state.next_context_id = 0x5000u;
    state.next_image_id = 0x6000u;
    state.segment.status = 0;
    state.segment.next = NULL;
}

void mock_set_fault(int code) { state.fault = code; }

void mock_set_initialize_delay_ms(uint32_t ms) {
    state.initialize_delay_ms = ms;
}

void mock_set_coded_status(uint32_t status) { state.coded_status = status; }

void mock_set_input_pitch_pad(uint32_t pad) { state.input_pitch_pad = pad; }

void mock_set_input_fourcc(uint32_t fourcc) { state.input_fourcc = fourcc; }

int mock_decode_init_count(void) { return state.decode_inits; }
int mock_full_init_count(void) { return state.full_inits; }
int mock_surface_kind(void) { return state.surface_kind; }

int mock_set_canned(const uint8_t *data, uint32_t len) {
    if (len > MOCK_CANNED_MAX) {
        return -1;
    }
    if (len == 0 || data == NULL) {
        /* Emptying the "driver output" (the zero-size segment guard
         * scenario) must not memcpy from a null pointer. */
        state.canned_len = 0;
        return 0;
    }
    memcpy(state.canned, data, len);
    state.canned_len = len;
    return 0;
}

void mock_set_profiles(const int *profiles, int count) {
    state.profile_count = count > 16 ? 16 : count;
    for (int i = 0; i < state.profile_count; i++) {
        state.profiles[i] = profiles[i];
    }
}

void mock_set_entrypoints(const int *entrypoints, int count) {
    state.entrypoint_count = count > 16 ? 16 : count;
    for (int i = 0; i < state.entrypoint_count; i++) {
        state.entrypoints[i] = entrypoints[i];
    }
}

void mock_set_rt_format(uint32_t mask) { state.rt_format_mask = mask; }

void mock_set_rc_mask(uint32_t mask) { state.rc_mask = mask; }

void mock_get_last_config(int *profile, int *entrypoint, uint32_t *rc_value) {
    if (profile) {
        *profile = (int)state.last_config_profile;
    }
    if (entrypoint) {
        *entrypoint = (int)state.last_config_entrypoint;
    }
    if (rc_value) {
        *rc_value = state.last_config_rc_value;
    }
}

const uint8_t *mock_last_param(int type, uint32_t *size) {
    int index;
    switch (type) {
    case MOCK_BUF_SEQ: index = 0; break;
    case MOCK_BUF_PIC: index = 1; break;
    case MOCK_BUF_SLICE: index = 2; break;
    case MOCK_BUF_MISC: index = 3; break;
    default:
        if (size) {
            *size = 0;
        }
        return NULL;
    }
    if (state.param_staging_len[index] == 0) {
        if (size) {
            *size = 0;
        }
        return NULL;
    }
    if (size) {
        *size = state.param_staging_len[index];
    }
    return state.param_staging[index];
}

int mock_render_log(int *types, int max) {
    int count = state.render_count < max ? state.render_count : max;
    for (int i = 0; i < count; i++) {
        types[i] = state.render_types[i];
    }
    return count;
}

void mock_get_input_view(const uint8_t **ptr, uint32_t *len) {
    if (ptr) {
        *ptr = state.input_region;
    }
    if (len) {
        *len = state.input_region_len;
    }
}

int mock_terminate_count(void) { return state.terminate_count; }
int mock_map_count(void) { return state.map_count; }
int mock_unmap_count(void) { return state.unmap_count; }
int mock_end_count(void) { return state.end_count; }
uint32_t mock_begin_target(void) { return state.begin_target; }

/* ------------------------------------------------------------------ */
/* va* entry points.                                                   */
/*                                                                     */
/* vaGetDisplayDRM is deliberately NOT here: the DRM backend is a      */
/* separate shared object (mock_vaapi_drm.c), mirroring the real       */
/* libva-drm.so.2.                                                    */
/* ------------------------------------------------------------------ */

int vaInitialize(void *dpy, int *major, int *minor) {
    /* The DRM mock encodes the device kind in bit 0 of the display
     * pointer (1 = decode-only node). Record the active kind and count
     * initializes per kind before anything can fail or hang. */
    int kind = (int)(((uintptr_t)dpy) & (uintptr_t)1);
    state.active_kind = kind;
    if (kind) {
        state.decode_inits++;
    } else {
        state.full_inits++;
    }
    if (state.fault == MOCK_FAULT_HANG_INITIALIZE) {
        while (state.fault == MOCK_FAULT_HANG_INITIALIZE) {
            usleep(20000);
        }
        return MOCK_VA_STATUS_ERROR;
    }
    if (state.initialize_delay_ms > 0) {
        usleep(state.initialize_delay_ms * 1000u);
    }
    if (state.fault == MOCK_FAULT_INITIALIZE) {
        return MOCK_VA_STATUS_ERROR;
    }
    if (major) {
        *major = 1;
    }
    if (minor) {
        *minor = 22;
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaTerminate(void *dpy) {
    (void)dpy;
    state.terminate_count++;
    return MOCK_VA_STATUS_SUCCESS;
}

/* The allocation-contract declarations: the production probe sizes its
 * query buffers from these before querying. 16 matches the state arrays
 * (mock_set_profiles/mock_set_entrypoints cap at 16 as well). */
int vaMaxNumProfiles(void *dpy) {
    (void)dpy;
    return 16;
}

int vaMaxNumEntrypoints(void *dpy) {
    (void)dpy;
    return 16;
}

int vaQueryConfigProfiles(void *dpy, int *profile_list, int *num_profiles) {
    (void)dpy;
    if (!profile_list || !num_profiles) {
        return MOCK_VA_STATUS_ERROR;
    }
    int capacity = *num_profiles;
    int count = state.profile_count < capacity ? state.profile_count : capacity;
    for (int i = 0; i < count; i++) {
        profile_list[i] = state.profiles[i];
    }
    *num_profiles = count;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaQueryConfigEntrypoints(void *dpy, int profile, int *entrypoint_list,
                             int *num_entrypoints) {
    (void)dpy;
    (void)profile;
    if (!entrypoint_list || !num_entrypoints) {
        return MOCK_VA_STATUS_ERROR;
    }
    int capacity = *num_entrypoints;
    int count =
        state.entrypoint_count < capacity ? state.entrypoint_count : capacity;
    for (int i = 0; i < count; i++) {
        entrypoint_list[i] = state.entrypoints[i];
    }
    *num_entrypoints = count;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaGetConfigAttributes(void *dpy, int profile, int entrypoint,
                          MockVAConfigAttrib *attrib_list, int num_attribs) {
    (void)dpy;
    (void)profile;
    (void)entrypoint;
    if (!attrib_list) {
        return MOCK_VA_STATUS_ERROR;
    }
    for (int i = 0; i < num_attribs; i++) {
        switch (attrib_list[i].kind) {
        case 0: /* VAConfigAttribRTFormat */
            attrib_list[i].value = state.rt_format_mask;
            break;
        case 5: /* VAConfigAttribRateControl */
            attrib_list[i].value = state.rc_mask;
            break;
        default:
            attrib_list[i].value = 0;
            break;
        }
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaCreateConfig(void *dpy, int profile, int entrypoint,
                   MockVAConfigAttrib *attrib_list, int num_attribs,
                   uint32_t *config_id) {
    (void)dpy;
    if (state.fault == MOCK_FAULT_CREATE_CONFIG) {
        return MOCK_VA_STATUS_ERROR;
    }
    if (state.active_kind == 1) {
        /* A decode-only device rejects encode configs even though its
         * vaInitialize succeeded — the "initializes but cannot encode"
         * node family the per-device probe walk must skip. */
        return MOCK_VA_STATUS_ERROR;
    }
    state.last_config_profile = (uint32_t)profile;
    state.last_config_entrypoint = (uint32_t)entrypoint;
    state.last_config_rc_value = 0;
    for (int i = 0; i < num_attribs; i++) {
        if (attrib_list && attrib_list[i].kind == 5) {
            state.last_config_rc_value = attrib_list[i].value;
        }
    }
    if (!config_id) {
        return MOCK_VA_STATUS_ERROR;
    }
    *config_id = state.next_config_id++;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDestroyConfig(void *dpy, uint32_t config) {
    (void)dpy;
    (void)config;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaCreateSurfaces(void *dpy, uint32_t format, uint32_t width,
                     uint32_t height, uint32_t *surfaces, uint32_t num,
                     void *attrib_list, uint32_t num_attribs) {
    (void)dpy;
    (void)format;
    (void)attrib_list;
    (void)num_attribs;
    if (state.fault == MOCK_FAULT_CREATE_SURFACES) {
        return MOCK_VA_STATUS_ERROR;
    }
    /* Which device family the surfaces (hence the encodes) land on. */
    state.surface_kind = state.active_kind;
    if (!surfaces || num > MOCK_MAX_SURFACES) {
        return MOCK_VA_STATUS_ERROR;
    }
    for (uint32_t i = 0; i < num; i++) {
        uint32_t id = state.next_surface_id++;
        surfaces[i] = id;
        for (int s = 0; s < MOCK_MAX_SURFACES; s++) {
            if (!state.surfaces[s].in_use) {
                state.surfaces[s].id = id;
                state.surfaces[s].width = width;
                state.surfaces[s].height = height;
                state.surfaces[s].in_use = 1;
                break;
            }
        }
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDestroySurfaces(void *dpy, uint32_t *surfaces, int num) {
    (void)dpy;
    for (int i = 0; i < num; i++) {
        for (int s = 0; s < MOCK_MAX_SURFACES; s++) {
            if (state.surfaces[s].in_use && state.surfaces[s].id == surfaces[i]) {
                state.surfaces[s].in_use = 0;
                break;
            }
        }
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaCreateContext(void *dpy, uint32_t config, int width, int height,
                    int flag, uint32_t *targets, int num_targets,
                    uint32_t *context) {
    (void)dpy;
    (void)config;
    (void)width;
    (void)height;
    (void)flag;
    (void)targets;
    (void)num_targets;
    if (state.fault == MOCK_FAULT_CREATE_CONTEXT) {
        return MOCK_VA_STATUS_ERROR;
    }
    if (!context) {
        return MOCK_VA_STATUS_ERROR;
    }
    *context = state.next_context_id++;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDestroyContext(void *dpy, uint32_t context) {
    (void)dpy;
    (void)context;
    if (state.fault == MOCK_FAULT_HANG_CLEANUP) {
        while (state.fault == MOCK_FAULT_HANG_CLEANUP) {
            usleep(20000);
        }
        /* Released: report success so the encoder's teardown completes. */
        return MOCK_VA_STATUS_SUCCESS;
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaCreateBuffer(void *dpy, uint32_t context, int type, uint32_t size,
                   uint32_t num_elements, void *data, uint32_t *buf_id) {
    (void)dpy;
    (void)context;
    (void)num_elements;
    if (state.fault == MOCK_FAULT_CREATE_BUFFER) {
        return MOCK_VA_STATUS_ERROR;
    }
    if (!buf_id) {
        return MOCK_VA_STATUS_ERROR;
    }
    MockBuffer *slot = NULL;
    for (int i = 0; i < MOCK_MAX_BUFFERS; i++) {
        if (!state.buffers[i].in_use) {
            slot = &state.buffers[i];
            break;
        }
    }
    if (!slot) {
        return MOCK_VA_STATUS_ERROR;
    }
    slot->in_use = 1;
    slot->id = state.next_buffer_id++;
    slot->type = type;
    slot->size = size;
    slot->data = NULL;
    if (type == MOCK_BUF_CODED) {
        /* Coded buffers are created with data == NULL per va.h; their
         * contents come from the canned access unit at map time. */
        slot->data = NULL;
    } else {
        if (!data || size == 0) {
            slot->in_use = 0;
            return MOCK_VA_STATUS_ERROR;
        }
        slot->data = (uint8_t *)malloc(size);
        if (!slot->data) {
            slot->in_use = 0;
            return MOCK_VA_STATUS_ERROR;
        }
        memcpy(slot->data, data, size);
    }
    *buf_id = slot->id;
    switch (type) {
    case MOCK_BUF_SEQ:
    case MOCK_BUF_PIC:
    case MOCK_BUF_SLICE:
    case MOCK_BUF_MISC: {
        int index = type == MOCK_BUF_SEQ
                        ? 0
                        : type == MOCK_BUF_PIC
                            ? 1
                            : type == MOCK_BUF_SLICE ? 2 : 3;
        uint32_t copy = size < 4096 ? size : 4096;
        memcpy(state.param_staging[index], data, copy);
        state.param_staging_len[index] = copy;
        break;
    }
    default:
        break;
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDestroyBuffer(void *dpy, uint32_t buf_id) {
    (void)dpy;
    for (int i = 0; i < MOCK_MAX_BUFFERS; i++) {
        MockBuffer *buffer = &state.buffers[i];
        if (buffer->in_use && buffer->id == buf_id) {
            free(buffer->data);
            buffer->data = NULL;
            buffer->in_use = 0;
            break;
        }
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaMapBuffer(void *dpy, uint32_t buf_id, void **pbuf) {
    (void)dpy;
    if (!pbuf) {
        return MOCK_VA_STATUS_ERROR;
    }
    state.map_count++;
    if (buf_id == MOCK_IMAGE_BUF_ID) {
        *pbuf = state.input_region;
        return MOCK_VA_STATUS_SUCCESS;
    }
    for (int i = 0; i < MOCK_MAX_BUFFERS; i++) {
        MockBuffer *buffer = &state.buffers[i];
        if (buffer->in_use && buffer->id == buf_id && buffer->type == MOCK_BUF_CODED) {
            state.segment.size = state.canned_len;
            state.segment.bit_offset = 0;
            state.segment.status = state.coded_status;
            state.segment.reserved = 0;
            state.segment.buf = (void *)state.canned;
            state.segment.next = NULL;
            memset(state.segment.va_reserved, 0, sizeof(state.segment.va_reserved));
            *pbuf = &state.segment;
            return MOCK_VA_STATUS_SUCCESS;
        }
    }
    return MOCK_VA_STATUS_ERROR;
}

int vaUnmapBuffer(void *dpy, uint32_t buf_id) {
    (void)dpy;
    (void)buf_id;
    state.unmap_count++;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDeriveImage(void *dpy, uint32_t surface_id, MockVAImage *image) {
    (void)dpy;
    if (state.fault == MOCK_FAULT_DERIVE_IMAGE) {
        return MOCK_VA_STATUS_ERROR;
    }
    if (!image) {
        return MOCK_VA_STATUS_ERROR;
    }
    uint32_t width = 0;
    uint32_t height = 0;
    for (int s = 0; s < MOCK_MAX_SURFACES; s++) {
        if (state.surfaces[s].in_use && state.surfaces[s].id == surface_id) {
            width = state.surfaces[s].width;
            height = state.surfaces[s].height;
            break;
        }
    }
    if (width == 0 || height == 0) {
        return MOCK_VA_STATUS_ERROR;
    }
    uint32_t chroma_width = width / 2;
    uint32_t chroma_height = height / 2;
    uint32_t pad = state.input_pitch_pad;
    uint32_t y_pitch = width + pad;
    uint32_t y_offset = 0;
    uint32_t data_size;

    memset(image, 0, sizeof(*image));
    image->image_id = state.next_image_id++;
    image->format.fourcc = state.input_fourcc;
    image->format.byte_order = 0;
    image->format.bits_per_pixel = 8;
    image->buf = MOCK_IMAGE_BUF_ID;
    image->width = (uint16_t)width;
    image->height = (uint16_t)height;

    if (state.input_fourcc == MOCK_FOURCC_NV12) {
        /* Two planes: Y, then U and V interleaved in pairs (U first —
         * the NV12 contract; NV21's V-first order is a different fourcc
         * and the production code rejects it). */
        uint32_t uv_pitch = 2 * chroma_width + pad;
        uint32_t uv_offset = y_offset + y_pitch * height;
        data_size = uv_offset + uv_pitch * chroma_height;
        if (data_size > MOCK_INPUT_MAX) {
            return MOCK_VA_STATUS_ERROR;
        }
        image->data_size = data_size;
        image->num_planes = 2;
        image->pitches[0] = y_pitch;
        image->pitches[1] = uv_pitch;
        image->offsets[0] = y_offset;
        image->offsets[1] = uv_offset;
    } else {
        /* Three planes (Y/U/V) for I420 — and for any other configured
         * fourcc: the production code rejects non-I420/NV12 fourccs on
         * the fourcc itself before any plane write, so the layout values
         * for those scenarios only need to be structurally plausible. */
        uint32_t uv_pitch = chroma_width + pad;
        uint32_t u_offset = y_offset + y_pitch * height;
        uint32_t v_offset = u_offset + uv_pitch * chroma_height;
        data_size = v_offset + uv_pitch * chroma_height;
        if (data_size > MOCK_INPUT_MAX) {
            return MOCK_VA_STATUS_ERROR;
        }
        image->data_size = data_size;
        image->num_planes = 3;
        image->pitches[0] = y_pitch;
        image->pitches[1] = uv_pitch;
        image->pitches[2] = uv_pitch;
        image->offsets[0] = y_offset;
        image->offsets[1] = u_offset;
        image->offsets[2] = v_offset;
    }
    image->num_palette_entries = 0;
    image->entry_bytes = 0;
    memset(image->component_order, 0, sizeof(image->component_order));
    state.input_region_len = data_size;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaDestroyImage(void *dpy, uint32_t image_id) {
    (void)dpy;
    (void)image_id;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaBeginPicture(void *dpy, uint32_t context, uint32_t surface) {
    (void)dpy;
    (void)context;
    if (state.fault == MOCK_FAULT_BEGIN) {
        return MOCK_VA_STATUS_ERROR;
    }
    state.begin_target = surface;
    state.render_count = 0;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaRenderPicture(void *dpy, uint32_t context, uint32_t *buffers,
                    int count) {
    (void)dpy;
    (void)context;
    if (state.fault == MOCK_FAULT_RENDER) {
        return MOCK_VA_STATUS_ERROR;
    }
    for (int i = 0; i < count && state.render_count < MOCK_MAX_RENDER_LOG; i++) {
        for (int b = 0; b < MOCK_MAX_BUFFERS; b++) {
            if (state.buffers[b].in_use && state.buffers[b].id == buffers[i]) {
                state.render_types[state.render_count++] = state.buffers[b].type;
                break;
            }
        }
    }
    return MOCK_VA_STATUS_SUCCESS;
}

int vaEndPicture(void *dpy, uint32_t context) {
    (void)dpy;
    (void)context;
    if (state.fault == MOCK_FAULT_END) {
        return MOCK_VA_STATUS_ERROR;
    }
    state.end_count++;
    return MOCK_VA_STATUS_SUCCESS;
}

int vaSyncSurface(void *dpy, uint32_t surface) {
    (void)dpy;
    (void)surface;
    if (state.fault == MOCK_FAULT_HANG_ENCODE) {
        while (state.fault == MOCK_FAULT_HANG_ENCODE) {
            usleep(20000);
        }
        return MOCK_VA_STATUS_ERROR;
    }
    if (state.fault == MOCK_FAULT_SYNC) {
        return MOCK_VA_STATUS_ERROR;
    }
    return MOCK_VA_STATUS_SUCCESS;
}

const char *vaErrorStr(int status) {
    (void)status;
    return "mock-vaapi";
}