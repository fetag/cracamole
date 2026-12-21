/* mock_vaapi_drm.c — test double for the libva DRM backend
 * (`libva-drm.so.2`), used by proto-media's hardware-encoder tests.
 *
 * On standard Linux `vaGetDisplayDRM` is exported by the DRM backend
 * library, NOT by the core `libva.so.2` (in the libva tree the symbol
 * lives in `va/drm/va_drm.c`, which the DRM backend build compiles into
 * its own shared object). This file mirrors that split: it exports
 * exactly one symbol and nothing else — no core entry points, no mock
 * control functions (those live in `mock_vaapi.c`, the core stand-in).
 * The two are compiled into separate shared objects at test time, so a
 * loader that (like the pre-review version) resolved `vaGetDisplayDRM`
 * from the core library fails loudly here instead of passing falsely.
 *
 * Device-kind encoding: the production code opens each DRM node file
 * itself and hands the fd to `vaGetDisplayDRM`. To let the tests model
 * a *decode-only* node (one whose `vaInitialize` succeeds but whose
 * encode config is rejected — the per-device probe walk must skip it),
 * this file readlinks `/proc/self/fd/<fd>` to recover the node path and
 * encodes the kind in **bit 0 of the returned display pointer**:
 *
 *   - node path containing "decode-only" → display = base | 1
 *   - otherwise                          → display = base | 0
 *
 * The core mock's `vaInitialize` keys its behaviour off that bit (it
 * counts initializes per kind and rejects encode configs on kind 1), so
 * the scenario is driven by the *node path* the tests create, never by
 * call order. The base address is masked to a multiple of 2 so the kind
 * bit is free regardless of the token's alignment; the pointer is only
 * ever compared for nullness by production code and for bit 0 by the
 * core mock — it is never dereferenced.
 *
 * This file is a test fixture, not part of any build: cargo never
 * compiles it (it is not a .rs source), and it must never be linked
 * into a product binary.
 */

#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

/* A file-scope static: a stable base address for every caller. */
static char g_mock_drm_display_token;

/* Node paths containing this token get the decode-only display. The
 * tests name their fake node files accordingly (e.g.
 * "renderD998-decode-only" vs "renderD999"). */
#define MOCK_DECODE_ONLY_TOKEN "decode-only"

void *vaGetDisplayDRM(int fd) {
    uintptr_t base = (uintptr_t)&g_mock_drm_display_token & ~(uintptr_t)1;
    int kind = 0;

    char link_path[64];
    int len = snprintf(link_path, sizeof(link_path), "/proc/self/fd/%d", fd);
    if (len > 0 && (size_t)len < sizeof(link_path)) {
        char path[512];
        ssize_t n = readlink(link_path, path, sizeof(path) - 1);
        if (n > 0) {
            path[n] = '\0';
            if (strstr(path, MOCK_DECODE_ONLY_TOKEN) != NULL) {
                kind = 1;
            }
        }
    }
    /* A readlink failure (should not happen for an open fd on Linux)
     * falls back to the full-featured kind: only the scenarios that
     * name a "decode-only" node rely on bit 1. */
    return (void *)(base | (uintptr_t)kind);
}
