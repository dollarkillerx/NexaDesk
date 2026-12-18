/*
 * Dynamic-loaded VA-API hardware encoder + VPP shim for Linux (Intel iHD / AMD radeonsi).
 *
 * Uses `dlopen` for bare SONAMEs (`libva.so.2`, `libva-drm.so.2`) and vendored MIT
 * headers (`third_party/libva/va/*.h`) so NexaDesk builds and runs cleanly with zero
 * compile-time `libva-dev` or link-time `libva.so.2` dependency.
 *
 * Supports:
 * - H.264 High / Main / Constrained Baseline (IPPP, 0 B-frames, 4-slot DPB RFI)
 * - HEVC Main 4:2:0 and optional HEVC RExt / SCC 4:4:4 (IPPP, 4-slot DPB RFI)
 * - VA-API VPP GPU color conversion (BGRA -> NV12 / AYUV) & scaling
 * - Native DRM_PRIME_2 DMA-BUF zero-copy import -> VPP -> encode
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include <va/va.h>
#include <va/va_drm.h>
#include <va/va_drmcommon.h>
#include <va/va_enc_h264.h>
#include <va/va_enc_hevc.h>
#include <va/va_vpp.h>

#define NEXA_VA_DPB_SLOTS 4
#define NEXA_VA_CODEC_H264 0
#define NEXA_VA_CODEC_HEVC 1

/* Minimal DRM fourcc constants so we don't depend on system libdrm headers. */
#ifndef DRM_FORMAT_XRGB8888
#define DRM_FORMAT_XRGB8888 0x34325258u /* 'XR24' */
#endif
#ifndef DRM_FORMAT_ARGB8888
#define DRM_FORMAT_ARGB8888 0x34325241u /* 'AR24' */
#endif
#ifndef DRM_FORMAT_XBGR8888
#define DRM_FORMAT_XBGR8888 0x34324258u /* 'XB24' */
#endif
#ifndef DRM_FORMAT_ABGR8888
#define DRM_FORMAT_ABGR8888 0x34324241u /* 'AB24' */
#endif
#ifndef DRM_FORMAT_NV12
#define DRM_FORMAT_NV12 0x3231564eu /* 'NV12' */
#endif

typedef VADisplay (*pfn_vaGetDisplayDRM)(int fd);
typedef VAStatus (*pfn_vaInitialize)(VADisplay dpy, int *major, int *minor);
typedef VAStatus (*pfn_vaTerminate)(VADisplay dpy);
typedef const char *(*pfn_vaQueryVendorString)(VADisplay dpy);
typedef VAMessageCallback (*pfn_vaSetInfoCallback)(VADisplay dpy, VAMessageCallback cb, void *ctx);
typedef VAMessageCallback (*pfn_vaSetErrorCallback)(VADisplay dpy, VAMessageCallback cb, void *ctx);
typedef VAStatus (*pfn_vaQueryConfigEntrypoints)(
    VADisplay dpy, VAProfile profile, VAEntrypoint *entrypoints, int *num_entrypoints);
typedef VAStatus (*pfn_vaGetConfigAttributes)(
    VADisplay dpy, VAProfile profile, VAEntrypoint entrypoint,
    VAConfigAttrib *attrib_list, int num_attribs);
typedef VAStatus (*pfn_vaCreateConfig)(
    VADisplay dpy, VAProfile profile, VAEntrypoint entrypoint,
    VAConfigAttrib *attrib_list, int num_attribs, VAConfigID *config_id);
typedef VAStatus (*pfn_vaDestroyConfig)(VADisplay dpy, VAConfigID config_id);
typedef VAStatus (*pfn_vaCreateSurfaces)(
    VADisplay dpy, unsigned int format, unsigned int width, unsigned int height,
    VASurfaceID *surfaces, unsigned int num_surfaces,
    VASurfaceAttrib *attrib_list, unsigned int num_attribs);
typedef VAStatus (*pfn_vaDestroySurfaces)(VADisplay dpy, VASurfaceID *surfaces, int num_surfaces);
typedef VAStatus (*pfn_vaCreateContext)(
    VADisplay dpy, VAConfigID config_id, int picture_width, int picture_height, int flag,
    VASurfaceID *render_targets, int num_render_targets, VAContextID *context);
typedef VAStatus (*pfn_vaDestroyContext)(VADisplay dpy, VAContextID context);
typedef VAStatus (*pfn_vaCreateBuffer)(
    VADisplay dpy, VAContextID context, VABufferType type,
    unsigned int size, unsigned int num_elements, void *data, VABufferID *buf_id);
typedef VAStatus (*pfn_vaDestroyBuffer)(VADisplay dpy, VABufferID buffer_id);
typedef VAStatus (*pfn_vaMapBuffer)(VADisplay dpy, VABufferID buf_id, void **pbuf);
typedef VAStatus (*pfn_vaUnmapBuffer)(VADisplay dpy, VABufferID buf_id);
typedef VAStatus (*pfn_vaBeginPicture)(VADisplay dpy, VAContextID context, VASurfaceID render_target);
typedef VAStatus (*pfn_vaRenderPicture)(
    VADisplay dpy, VAContextID context, VABufferID *buffers, int num_buffers);
typedef VAStatus (*pfn_vaEndPicture)(VADisplay dpy, VAContextID context);
typedef VAStatus (*pfn_vaSyncSurface)(VADisplay dpy, VASurfaceID render_target);
typedef VAStatus (*pfn_vaQueryImageFormats)(
    VADisplay dpy, VAImageFormat *format_list, int *num_formats);
typedef int (*pfn_vaMaxNumImageFormats)(VADisplay dpy);
typedef int (*pfn_vaMaxNumEntrypoints)(VADisplay dpy);
typedef VAStatus (*pfn_vaCreateImage)(
    VADisplay dpy, VAImageFormat *format, int width, int height, VAImage *image);
typedef VAStatus (*pfn_vaDestroyImage)(VADisplay dpy, VAImageID image);
typedef VAStatus (*pfn_vaPutImage)(
    VADisplay dpy, VASurfaceID surface, VAImageID image,
    int src_x, int src_y, unsigned int src_width, unsigned int src_height,
    int dest_x, int dest_y, unsigned int dest_width, unsigned int dest_height);

typedef struct {
    int loaded;
    void *lib_va;
    void *lib_va_drm;
    pfn_vaGetDisplayDRM vaGetDisplayDRM;
    pfn_vaInitialize vaInitialize;
    pfn_vaTerminate vaTerminate;
    pfn_vaQueryVendorString vaQueryVendorString;
    pfn_vaSetInfoCallback vaSetInfoCallback;
    pfn_vaSetErrorCallback vaSetErrorCallback;
    pfn_vaQueryConfigEntrypoints vaQueryConfigEntrypoints;
    pfn_vaGetConfigAttributes vaGetConfigAttributes;
    pfn_vaCreateConfig vaCreateConfig;
    pfn_vaDestroyConfig vaDestroyConfig;
    pfn_vaCreateSurfaces vaCreateSurfaces;
    pfn_vaDestroySurfaces vaDestroySurfaces;
    pfn_vaCreateContext vaCreateContext;
    pfn_vaDestroyContext vaDestroyContext;
    pfn_vaCreateBuffer vaCreateBuffer;
    pfn_vaDestroyBuffer vaDestroyBuffer;
    pfn_vaMapBuffer vaMapBuffer;
    pfn_vaUnmapBuffer vaUnmapBuffer;
    pfn_vaBeginPicture vaBeginPicture;
    pfn_vaRenderPicture vaRenderPicture;
    pfn_vaEndPicture vaEndPicture;
    pfn_vaSyncSurface vaSyncSurface;
    pfn_vaQueryImageFormats vaQueryImageFormats;
    pfn_vaMaxNumImageFormats vaMaxNumImageFormats;
    pfn_vaMaxNumEntrypoints vaMaxNumEntrypoints;
    pfn_vaCreateImage vaCreateImage;
    pfn_vaDestroyImage vaDestroyImage;
    pfn_vaPutImage vaPutImage;
} VaApi;

static VaApi g_va = {0};

static void quiet_va_msg(void *ctx, const char *msg) {
    (void)ctx;
    (void)msg;
}

static int load_va_api(void) {
    if (g_va.loaded > 0) return 1;
    if (g_va.loaded < 0) return 0;

    /* Bare SONAMEs only (ld.so + RUNPATH / addDriverRunpath handle distro paths). */
    g_va.lib_va = dlopen("libva.so.2", RTLD_LAZY | RTLD_GLOBAL);
    g_va.lib_va_drm = dlopen("libva-drm.so.2", RTLD_LAZY | RTLD_LOCAL);
    if (!g_va.lib_va || !g_va.lib_va_drm) {
        g_va.loaded = -1;
        return 0;
    }

#define LOAD_SYM(lib, name) \
    do { \
        g_va.name = (pfn_##name)dlsym(lib, #name); \
        if (!g_va.name) { g_va.loaded = -1; return 0; } \
    } while (0)

    LOAD_SYM(g_va.lib_va_drm, vaGetDisplayDRM);
    LOAD_SYM(g_va.lib_va, vaInitialize);
    LOAD_SYM(g_va.lib_va, vaTerminate);
    LOAD_SYM(g_va.lib_va, vaQueryVendorString);
    LOAD_SYM(g_va.lib_va, vaQueryConfigEntrypoints);
    LOAD_SYM(g_va.lib_va, vaGetConfigAttributes);
    LOAD_SYM(g_va.lib_va, vaCreateConfig);
    LOAD_SYM(g_va.lib_va, vaDestroyConfig);
    LOAD_SYM(g_va.lib_va, vaCreateSurfaces);
    LOAD_SYM(g_va.lib_va, vaDestroySurfaces);
    LOAD_SYM(g_va.lib_va, vaCreateContext);
    LOAD_SYM(g_va.lib_va, vaDestroyContext);
    LOAD_SYM(g_va.lib_va, vaCreateBuffer);
    LOAD_SYM(g_va.lib_va, vaDestroyBuffer);
    LOAD_SYM(g_va.lib_va, vaMapBuffer);
    LOAD_SYM(g_va.lib_va, vaUnmapBuffer);
    LOAD_SYM(g_va.lib_va, vaBeginPicture);
    LOAD_SYM(g_va.lib_va, vaRenderPicture);
    LOAD_SYM(g_va.lib_va, vaEndPicture);
    LOAD_SYM(g_va.lib_va, vaSyncSurface);
    LOAD_SYM(g_va.lib_va, vaQueryImageFormats);
    LOAD_SYM(g_va.lib_va, vaMaxNumImageFormats);
    LOAD_SYM(g_va.lib_va, vaMaxNumEntrypoints);
    LOAD_SYM(g_va.lib_va, vaCreateImage);
    LOAD_SYM(g_va.lib_va, vaDestroyImage);
    LOAD_SYM(g_va.lib_va, vaPutImage);
#undef LOAD_SYM

    g_va.vaSetInfoCallback = (pfn_vaSetInfoCallback)dlsym(g_va.lib_va, "vaSetInfoCallback");
    g_va.vaSetErrorCallback = (pfn_vaSetErrorCallback)dlsym(g_va.lib_va, "vaSetErrorCallback");

    g_va.loaded = 1;
    return 1;
}

int nexa_vaapi_available(void) {
    return load_va_api();
}

typedef struct {
    int drm_fd;
    VADisplay dpy;
    int codec; /* 0 = H264, 1 = HEVC */
    int yuv444;
    uint32_t width;
    uint32_t height;
    uint32_t aligned_w;
    uint32_t aligned_h;
    uint32_t fps;
    uint32_t bitrate_bps;
    int rc_dirty;
    uint32_t rc_mode;
    uint32_t packed_caps;
    int profile_idc; /* H.264: 100/77/66; HEVC: 1/4 */
    int log2_ctb_size; /* HEVC: 5 or 6 */
    int is_low_power;
    int init_qp;

    VAConfigID enc_cfg;
    VAContextID enc_ctx;
    VASurfaceID input_surface;
    VASurfaceID dpb[NEXA_VA_DPB_SLOTS];
    VABufferID coded_buf;
    uint32_t coded_buf_size;

    /* VPP BGRA -> NV12 / AYUV hardware conversion */
    int vpp_ready;
    VAConfigID vpp_cfg;
    VAContextID vpp_ctx;
    VASurfaceID bgra_surface;
    uint32_t bgra_w;
    uint32_t bgra_h;
    VAImageFormat bgra_fmt;
    int has_bgra_fmt;
    VAImageFormat yuv_fmt;
    int has_yuv_fmt;
} NexaVaapi;

typedef struct {
    int profile_idc;
    int log2_ctb_size;
    int is_low_power;
    uint32_t packed_caps;
    int init_qp;
} NexaVaapiInfo;

static int find_image_format(VADisplay dpy, uint32_t fourcc, VAImageFormat *out) {
    int max_fmts = g_va.vaMaxNumImageFormats(dpy);
    if (max_fmts <= 0 || max_fmts > 128) return 0;
    VAImageFormat fmts[128];
    int count = 0;
    if (g_va.vaQueryImageFormats(dpy, fmts, &count) != VA_STATUS_SUCCESS) return 0;
    for (int i = 0; i < count; i++) {
        if (fmts[i].fourcc == fourcc) {
            *out = fmts[i];
            return 1;
        }
    }
    return 0;
}

static int find_entrypoint(VADisplay dpy, VAProfile profile, VAEntrypoint *out_ep, int *out_lp) {
    int max_eps = g_va.vaMaxNumEntrypoints(dpy);
    if (max_eps <= 0 || max_eps > 64) return 0;
    VAEntrypoint eps[64];
    int count = 0;
    if (g_va.vaQueryConfigEntrypoints(dpy, profile, eps, &count) != VA_STATUS_SUCCESS) return 0;
    int has_lp = 0, has_normal = 0;
    for (int i = 0; i < count; i++) {
        if (eps[i] == VAEntrypointEncSliceLP) has_lp = 1;
        if (eps[i] == VAEntrypointEncSlice) has_normal = 1;
    }
    if (has_lp) {
        *out_ep = VAEntrypointEncSliceLP;
        *out_lp = 1;
        return 1;
    }
    if (has_normal) {
        *out_ep = VAEntrypointEncSlice;
        *out_lp = 0;
        return 1;
    }
    return 0;
}

static int has_vpp_entrypoint(VADisplay dpy) {
    int max_eps = g_va.vaMaxNumEntrypoints(dpy);
    if (max_eps <= 0 || max_eps > 64) return 0;
    VAEntrypoint eps[64];
    int count = 0;
    if (g_va.vaQueryConfigEntrypoints(dpy, VAProfileNone, eps, &count) != VA_STATUS_SUCCESS) return 0;
    for (int i = 0; i < count; i++) {
        if (eps[i] == VAEntrypointVideoProc) return 1;
    }
    return 0;
}

void nexa_vaapi_close(void *ptr) {
    if (!ptr) return;
    NexaVaapi *s = (NexaVaapi *)ptr;
    if (s->dpy) {
        if (s->coded_buf != VA_INVALID_ID) g_va.vaDestroyBuffer(s->dpy, s->coded_buf);
        if (s->enc_ctx != VA_INVALID_ID) g_va.vaDestroyContext(s->dpy, s->enc_ctx);
        if (s->enc_cfg != VA_INVALID_ID) g_va.vaDestroyConfig(s->dpy, s->enc_cfg);
        if (s->vpp_ctx != VA_INVALID_ID) g_va.vaDestroyContext(s->dpy, s->vpp_ctx);
        if (s->vpp_cfg != VA_INVALID_ID) g_va.vaDestroyConfig(s->dpy, s->vpp_cfg);
        if (s->bgra_surface != VA_INVALID_ID) g_va.vaDestroySurfaces(s->dpy, &s->bgra_surface, 1);
        if (s->input_surface != VA_INVALID_ID) g_va.vaDestroySurfaces(s->dpy, &s->input_surface, 1);
        for (int i = 0; i < NEXA_VA_DPB_SLOTS; i++) {
            if (s->dpb[i] != VA_INVALID_ID) g_va.vaDestroySurfaces(s->dpy, &s->dpb[i], 1);
        }
        g_va.vaTerminate(s->dpy);
    }
    if (s->drm_fd >= 0) close(s->drm_fd);
    free(s);
}

void *nexa_vaapi_open(
    const char *drm_device_path,
    int codec,
    int yuv444,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    char *out_vendor,
    size_t out_vendor_cap,
    NexaVaapiInfo *out_info,
    int *out_status)
{
    if (out_status) *out_status = -1;
    if (out_vendor && out_vendor_cap > 0) out_vendor[0] = '\0';
    if (!load_va_api() || !drm_device_path || width < 16 || height < 16) return NULL;
    if (codec == NEXA_VA_CODEC_H264 && yuv444) return NULL;

    NexaVaapi *s = (NexaVaapi *)calloc(1, sizeof(NexaVaapi));
    if (!s) return NULL;
    s->drm_fd = -1;
    s->enc_cfg = VA_INVALID_ID;
    s->enc_ctx = VA_INVALID_ID;
    s->vpp_cfg = VA_INVALID_ID;
    s->vpp_ctx = VA_INVALID_ID;
    s->input_surface = VA_INVALID_ID;
    s->bgra_surface = VA_INVALID_ID;
    s->coded_buf = VA_INVALID_ID;
    for (int i = 0; i < NEXA_VA_DPB_SLOTS; i++) s->dpb[i] = VA_INVALID_ID;

    s->drm_fd = open(drm_device_path, O_RDWR | O_CLOEXEC);
    if (s->drm_fd < 0) {
        if (out_status) *out_status = -errno;
        nexa_vaapi_close(s);
        return NULL;
    }

    s->dpy = g_va.vaGetDisplayDRM(s->drm_fd);
    if (!s->dpy) {
        nexa_vaapi_close(s);
        return NULL;
    }
    if (g_va.vaSetInfoCallback) g_va.vaSetInfoCallback(s->dpy, quiet_va_msg, NULL);
    if (g_va.vaSetErrorCallback) g_va.vaSetErrorCallback(s->dpy, quiet_va_msg, NULL);

    int major = 0, minor = 0;
    VAStatus st = g_va.vaInitialize(s->dpy, &major, &minor);
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        s->dpy = NULL;
        nexa_vaapi_close(s);
        return NULL;
    }

    const char *vendor = g_va.vaQueryVendorString(s->dpy);
    if (vendor && out_vendor && out_vendor_cap > 1) {
        strncpy(out_vendor, vendor, out_vendor_cap - 1);
        out_vendor[out_vendor_cap - 1] = '\0';
    }

    VAProfile profile = VAProfileNone;
    VAEntrypoint ep = VAEntrypointEncSlice;
    int is_lp = 0;

    if (codec == NEXA_VA_CODEC_H264) {
        static const struct { VAProfile p; int idc; } h264_order[] = {
            { VAProfileH264High, 100 },
            { VAProfileH264Main, 77 },
            { VAProfileH264ConstrainedBaseline, 66 },
        };
        for (size_t i = 0; i < 3; i++) {
            if (find_entrypoint(s->dpy, h264_order[i].p, &ep, &is_lp)) {
                profile = h264_order[i].p;
                s->profile_idc = h264_order[i].idc;
                break;
            }
        }
    } else if (codec == NEXA_VA_CODEC_HEVC && !yuv444) {
        if (find_entrypoint(s->dpy, VAProfileHEVCMain, &ep, &is_lp)) {
            profile = VAProfileHEVCMain;
            s->profile_idc = 1;
        }
    } else if (codec == NEXA_VA_CODEC_HEVC && yuv444) {
        static const VAProfile hevc444_order[] = {
            VAProfileHEVCMain444,
            VAProfileHEVCSccMain444,
        };
        for (size_t i = 0; i < 2; i++) {
            if (find_entrypoint(s->dpy, hevc444_order[i], &ep, &is_lp)) {
                profile = hevc444_order[i];
                s->profile_idc = 4;
                break;
            }
        }
    }

    if (profile == VAProfileNone) {
        if (out_status) *out_status = (int)VA_STATUS_ERROR_UNSUPPORTED_PROFILE;
        nexa_vaapi_close(s);
        return NULL;
    }

    s->codec = codec;
    s->yuv444 = yuv444 ? 1 : 0;
    s->width = width;
    s->height = height;
    s->fps = fps ? fps : 60;
    s->bitrate_bps = bitrate_bps ? bitrate_bps : 4000000;
    s->is_low_power = is_lp;
    s->init_qp = 26;
    s->log2_ctb_size = 5; /* default 32x32, refined from driver below */

    VAConfigAttrib query[5];
    memset(query, 0, sizeof(query));
    query[0].type = VAConfigAttribRTFormat;
    query[1].type = VAConfigAttribRateControl;
    query[2].type = VAConfigAttribEncPackedHeaders;
    query[3].type = VAConfigAttribEncMaxRefFrames;
    query[4].type = VAConfigAttribEncHEVCBlockSizes;
    int qcount = (codec == NEXA_VA_CODEC_HEVC) ? 5 : 4;
    st = g_va.vaGetConfigAttributes(s->dpy, profile, ep, query, qcount);
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    unsigned int rt_fmt = yuv444 ? VA_RT_FORMAT_YUV444 : VA_RT_FORMAT_YUV420;
    if (query[0].value != VA_ATTRIB_NOT_SUPPORTED && !(query[0].value & rt_fmt)) {
        if (out_status) *out_status = (int)VA_STATUS_ERROR_UNSUPPORTED_RT_FORMAT;
        nexa_vaapi_close(s);
        return NULL;
    }

    uint32_t rc_avail = query[1].value;
    if (rc_avail != VA_ATTRIB_NOT_SUPPORTED && (rc_avail & VA_RC_CBR)) {
        s->rc_mode = VA_RC_CBR;
    } else if (rc_avail != VA_ATTRIB_NOT_SUPPORTED && (rc_avail & VA_RC_VBR)) {
        s->rc_mode = VA_RC_VBR;
    } else {
        s->rc_mode = VA_RC_CQP;
    }

    uint32_t packed_avail = query[2].value;
    if (packed_avail == VA_ATTRIB_NOT_SUPPORTED) packed_avail = 0;
    s->packed_caps = packed_avail & (VA_ENC_PACKED_HEADER_SEQUENCE |
                                     VA_ENC_PACKED_HEADER_PICTURE |
                                     VA_ENC_PACKED_HEADER_SLICE);

    if (codec == NEXA_VA_CODEC_HEVC && query[4].value != VA_ATTRIB_NOT_SUPPORTED) {
        VAConfigAttribValEncHEVCBlockSizes bs;
        bs.value = query[4].value;
        int max_ctb = (int)bs.bits.log2_max_coding_tree_block_size_minus3 + 3;
        int min_ctb = (int)bs.bits.log2_min_coding_tree_block_size_minus3 + 3;
        if (max_ctb >= 6 && min_ctb <= 6) {
            s->log2_ctb_size = 6; /* 64x64 */
        } else if (max_ctb >= 5) {
            s->log2_ctb_size = 5; /* 32x32 */
        } else if (max_ctb >= 4) {
            s->log2_ctb_size = 4; /* 16x16 */
        }
    }

    if (codec == NEXA_VA_CODEC_H264) {
        s->aligned_w = ((width + 15u) / 16u) * 16u;
        s->aligned_h = ((height + 15u) / 16u) * 16u;
    } else {
        /* HEVC: align to min coding block size (8px) */
        s->aligned_w = ((width + 7u) / 8u) * 8u;
        s->aligned_h = ((height + 7u) / 8u) * 8u;
    }

    VAConfigAttrib cfg_attribs[3];
    int n_cfg = 0;
    cfg_attribs[n_cfg].type = VAConfigAttribRTFormat;
    cfg_attribs[n_cfg].value = rt_fmt;
    n_cfg++;
    cfg_attribs[n_cfg].type = VAConfigAttribRateControl;
    cfg_attribs[n_cfg].value = s->rc_mode;
    n_cfg++;
    if (s->packed_caps != 0) {
        cfg_attribs[n_cfg].type = VAConfigAttribEncPackedHeaders;
        cfg_attribs[n_cfg].value = s->packed_caps;
        n_cfg++;
    }

    st = g_va.vaCreateConfig(s->dpy, profile, ep, cfg_attribs, n_cfg, &s->enc_cfg);
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    uint32_t yuv_fourcc = yuv444 ? VA_FOURCC_AYUV : VA_FOURCC_NV12;
    VASurfaceAttrib surf_attr;
    memset(&surf_attr, 0, sizeof(surf_attr));
    surf_attr.type = VASurfaceAttribPixelFormat;
    surf_attr.flags = VA_SURFACE_ATTRIB_SETTABLE;
    surf_attr.value.type = VAGenericValueTypeInteger;
    surf_attr.value.value.i = (int)yuv_fourcc;

    st = g_va.vaCreateSurfaces(
        s->dpy, rt_fmt, s->aligned_w, s->aligned_h, &s->input_surface, 1, &surf_attr, 1);
    if (st != VA_STATUS_SUCCESS && yuv444) {
        /* Some drivers expose XYUV instead of AYUV for YUV444. */
        yuv_fourcc = VA_FOURCC_XYUV;
        surf_attr.value.value.i = (int)yuv_fourcc;
        st = g_va.vaCreateSurfaces(
            s->dpy, rt_fmt, s->aligned_w, s->aligned_h, &s->input_surface, 1, &surf_attr, 1);
    }
    if (st != VA_STATUS_SUCCESS) {
        /* Fallback without explicit pixel format attrib */
        st = g_va.vaCreateSurfaces(
            s->dpy, rt_fmt, s->aligned_w, s->aligned_h, &s->input_surface, 1, NULL, 0);
    }
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    st = g_va.vaCreateSurfaces(
        s->dpy, rt_fmt, s->aligned_w, s->aligned_h, s->dpb, NEXA_VA_DPB_SLOTS, &surf_attr, 1);
    if (st != VA_STATUS_SUCCESS) {
        st = g_va.vaCreateSurfaces(
            s->dpy, rt_fmt, s->aligned_w, s->aligned_h, s->dpb, NEXA_VA_DPB_SLOTS, NULL, 0);
    }
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    VASurfaceID targets[NEXA_VA_DPB_SLOTS + 1];
    targets[0] = s->input_surface;
    for (int i = 0; i < NEXA_VA_DPB_SLOTS; i++) targets[i + 1] = s->dpb[i];

    st = g_va.vaCreateContext(
        s->dpy, s->enc_cfg, (int)s->aligned_w, (int)s->aligned_h, VA_PROGRESSIVE,
        targets, NEXA_VA_DPB_SLOTS + 1, &s->enc_ctx);
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    s->coded_buf_size = (s->aligned_w * s->aligned_h * (yuv444 ? 4u : 2u));
    if (s->coded_buf_size < (1u << 20)) s->coded_buf_size = (1u << 20);
    st = g_va.vaCreateBuffer(
        s->dpy, s->enc_ctx, VAEncCodedBufferType, s->coded_buf_size, 1, NULL, &s->coded_buf);
    if (st != VA_STATUS_SUCCESS) {
        if (out_status) *out_status = (int)st;
        nexa_vaapi_close(s);
        return NULL;
    }

    s->has_bgra_fmt = find_image_format(s->dpy, VA_FOURCC_BGRA, &s->bgra_fmt)
                   || find_image_format(s->dpy, VA_FOURCC_BGRX, &s->bgra_fmt);
    s->has_yuv_fmt = find_image_format(s->dpy, yuv_fourcc, &s->yuv_fmt);

    /* Set up VA-API VPP context for GPU BGRA -> NV12/AYUV conversion & scaling. */
    if (has_vpp_entrypoint(s->dpy)) {
        if (g_va.vaCreateConfig(s->dpy, VAProfileNone, VAEntrypointVideoProc, NULL, 0, &s->vpp_cfg)
            == VA_STATUS_SUCCESS) {
            if (g_va.vaCreateContext(
                    s->dpy, s->vpp_cfg, (int)s->aligned_w, (int)s->aligned_h,
                    VA_PROGRESSIVE, &s->input_surface, 1, &s->vpp_ctx) == VA_STATUS_SUCCESS) {
                s->vpp_ready = 1;
            }
        }
    }

    if (out_info) {
        out_info->profile_idc = s->profile_idc;
        out_info->log2_ctb_size = s->log2_ctb_size;
        out_info->is_low_power = s->is_low_power;
        out_info->packed_caps = s->packed_caps;
        out_info->init_qp = s->init_qp;
    }
    if (out_status) *out_status = 0;
    return s;
}

static int ensure_bgra_surface(NexaVaapi *s, uint32_t src_w, uint32_t src_h) {
    if (s->bgra_surface != VA_INVALID_ID && s->bgra_w == src_w && s->bgra_h == src_h) {
        return 1;
    }
    if (s->bgra_surface != VA_INVALID_ID) {
        g_va.vaDestroySurfaces(s->dpy, &s->bgra_surface, 1);
        s->bgra_surface = VA_INVALID_ID;
    }
    VASurfaceAttrib attr;
    memset(&attr, 0, sizeof(attr));
    attr.type = VASurfaceAttribPixelFormat;
    attr.flags = VA_SURFACE_ATTRIB_SETTABLE;
    attr.value.type = VAGenericValueTypeInteger;
    attr.value.value.i = (int)(s->has_bgra_fmt ? s->bgra_fmt.fourcc : VA_FOURCC_BGRA);

    VAStatus st = g_va.vaCreateSurfaces(
        s->dpy, VA_RT_FORMAT_RGB32, src_w, src_h, &s->bgra_surface, 1, &attr, 1);
    if (st != VA_STATUS_SUCCESS) return 0;
    s->bgra_w = src_w;
    s->bgra_h = src_h;
    return 1;
}

static int run_vpp_surface(NexaVaapi *s, VASurfaceID src_surf, uint32_t src_w, uint32_t src_h) {
    if (!s->vpp_ready) return 0;
    VARectangle src_rect = { 0, 0, (uint16_t)src_w, (uint16_t)src_h };
    VARectangle dst_rect = { 0, 0, (uint16_t)s->width, (uint16_t)s->height };

    VAProcPipelineParameterBuffer pp;
    memset(&pp, 0, sizeof(pp));
    pp.surface = src_surf;
    pp.surface_region = &src_rect;
    pp.output_region = &dst_rect;
    pp.surface_color_standard = VAProcColorStandardNone;
    pp.output_color_standard = VAProcColorStandardBT709;
    pp.filter_flags = VA_FILTER_SCALING_FAST;

    VABufferID pp_buf = VA_INVALID_ID;
    if (g_va.vaCreateBuffer(s->dpy, s->vpp_ctx, VAProcPipelineParameterBufferType,
                            sizeof(pp), 1, &pp, &pp_buf) != VA_STATUS_SUCCESS) {
        return 0;
    }
    VAStatus st = g_va.vaBeginPicture(s->dpy, s->vpp_ctx, s->input_surface);
    if (st == VA_STATUS_SUCCESS) st = g_va.vaRenderPicture(s->dpy, s->vpp_ctx, &pp_buf, 1);
    if (st == VA_STATUS_SUCCESS) st = g_va.vaEndPicture(s->dpy, s->vpp_ctx);
    g_va.vaDestroyBuffer(s->dpy, pp_buf);
    return st == VA_STATUS_SUCCESS;
}

static int upload_bgra_to_input(
    NexaVaapi *s, const uint8_t *bgra, uint32_t src_w, uint32_t src_h, uint32_t stride)
{
    if (!bgra || src_w == 0 || src_h == 0 || stride < src_w * 4u) return -1;

    /* Fast path: upload BGRA into RGB32 VA surface and convert on GPU via VPP. */
    if (s->vpp_ready && s->has_bgra_fmt && ensure_bgra_surface(s, src_w, src_h)) {
        VAImage img;
        memset(&img, 0, sizeof(img));
        if (g_va.vaCreateImage(s->dpy, &s->bgra_fmt, (int)src_w, (int)src_h, &img)
            == VA_STATUS_SUCCESS) {
            void *dst_ptr = NULL;
            if (g_va.vaMapBuffer(s->dpy, img.buf, &dst_ptr) == VA_STATUS_SUCCESS) {
                uint8_t *dst = (uint8_t *)dst_ptr + img.offsets[0];
                uint32_t dst_pitch = img.pitches[0];
                size_t row_bytes = (size_t)src_w * 4u;
                for (uint32_t y = 0; y < src_h; y++) {
                    memcpy(dst + (size_t)y * dst_pitch, bgra + (size_t)y * stride, row_bytes);
                }
                g_va.vaUnmapBuffer(s->dpy, img.buf);
                VAStatus pst = g_va.vaPutImage(
                    s->dpy, s->bgra_surface, img.image_id,
                    0, 0, src_w, src_h, 0, 0, src_w, src_h);
                g_va.vaDestroyImage(s->dpy, img.image_id);
                if (pst == VA_STATUS_SUCCESS && run_vpp_surface(s, s->bgra_surface, src_w, src_h)) {
                    return 0;
                }
            } else {
                g_va.vaDestroyImage(s->dpy, img.image_id);
            }
        }
    }

    /* CPU fallback: convert BGRA -> NV12 (4:2:0) or AYUV (4:4:4) and vaPutImage directly. */
    if (!s->has_yuv_fmt) return -2;
    VAImage img;
    memset(&img, 0, sizeof(img));
    if (g_va.vaCreateImage(s->dpy, &s->yuv_fmt, (int)s->aligned_w, (int)s->aligned_h, &img)
        != VA_STATUS_SUCCESS) {
        return -3;
    }
    void *dst_ptr = NULL;
    if (g_va.vaMapBuffer(s->dpy, img.buf, &dst_ptr) != VA_STATUS_SUCCESS) {
        g_va.vaDestroyImage(s->dpy, img.image_id);
        return -4;
    }

    uint32_t dw = s->width;
    uint32_t dh = s->height;
    if (!s->yuv444) {
        uint8_t *y_plane = (uint8_t *)dst_ptr + img.offsets[0];
        uint8_t *uv_plane = (uint8_t *)dst_ptr + img.offsets[1];
        uint32_t y_pitch = img.pitches[0];
        uint32_t uv_pitch = img.pitches[1];
        for (uint32_t y = 0; y < dh; y++) {
            uint32_t sy = (src_h == dh) ? y : (y * src_h) / dh;
            const uint8_t *row = bgra + (size_t)sy * stride;
            uint8_t *yrow = y_plane + (size_t)y * y_pitch;
            for (uint32_t x = 0; x < dw; x++) {
                uint32_t sx = (src_w == dw) ? x : (x * src_w) / dw;
                int b = row[sx * 4], g = row[sx * 4 + 1], r = row[sx * 4 + 2];
                int yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                yrow[x] = (uint8_t)(yv < 16 ? 16 : (yv > 235 ? 235 : yv));
            }
        }
        for (uint32_t cy = 0; cy < dh / 2; cy++) {
            uint32_t sy = (src_h == dh) ? (cy * 2) : ((cy * 2 * src_h) / dh);
            const uint8_t *row = bgra + (size_t)sy * stride;
            uint8_t *uvrow = uv_plane + (size_t)cy * uv_pitch;
            for (uint32_t cx = 0; cx < dw / 2; cx++) {
                uint32_t sx = (src_w == dw) ? (cx * 2) : ((cx * 2 * src_w) / dw);
                int b = row[sx * 4], g = row[sx * 4 + 1], r = row[sx * 4 + 2];
                int u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                int v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                uvrow[cx * 2] = (uint8_t)(u < 16 ? 16 : (u > 240 ? 240 : u));
                uvrow[cx * 2 + 1] = (uint8_t)(v < 16 ? 16 : (v > 240 ? 240 : v));
            }
        }
    } else {
        /* Packed AYUV / XYUV: [V, U, Y, A/X] little-endian in VA_FOURCC_AYUV */
        uint8_t *plane = (uint8_t *)dst_ptr + img.offsets[0];
        uint32_t pitch = img.pitches[0];
        for (uint32_t y = 0; y < dh; y++) {
            uint32_t sy = (src_h == dh) ? y : (y * src_h) / dh;
            const uint8_t *row = bgra + (size_t)sy * stride;
            uint8_t *drow = plane + (size_t)y * pitch;
            for (uint32_t x = 0; x < dw; x++) {
                uint32_t sx = (src_w == dw) ? x : (x * src_w) / dw;
                int b = row[sx * 4], g = row[sx * 4 + 1], r = row[sx * 4 + 2];
                int yv = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                int u = ((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128;
                int v = ((112 * r - 102 * g - 10 * b + 128) >> 8) + 128;
                drow[x * 4 + 0] = (uint8_t)(v < 16 ? 16 : (v > 240 ? 240 : v));
                drow[x * 4 + 1] = (uint8_t)(u < 16 ? 16 : (u > 240 ? 240 : u));
                drow[x * 4 + 2] = (uint8_t)(yv < 16 ? 16 : (yv > 235 ? 235 : yv));
                drow[x * 4 + 3] = 255;
            }
        }
    }

    g_va.vaUnmapBuffer(s->dpy, img.buf);
    VAStatus pst = g_va.vaPutImage(
        s->dpy, s->input_surface, img.image_id,
        0, 0, s->aligned_w, s->aligned_h, 0, 0, s->aligned_w, s->aligned_h);
    g_va.vaDestroyImage(s->dpy, img.image_id);
    return pst == VA_STATUS_SUCCESS ? 0 : -5;
}

static int submit_packed_header(
    NexaVaapi *s,
    VAEncPackedHeaderType type,
    const uint8_t *data,
    uint32_t byte_len,
    uint32_t bit_len,
    VABufferID *bufs,
    int *n_bufs)
{
    if (!data || byte_len == 0 || bit_len == 0) return 1;
    VAEncPackedHeaderParameterBuffer param;
    memset(&param, 0, sizeof(param));
    param.type = (unsigned int)type;
    param.bit_length = bit_len;
    param.has_emulation_bytes = 1;

    VABufferID pbuf = VA_INVALID_ID, dbuf = VA_INVALID_ID;
    if (g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncPackedHeaderParameterBufferType,
                            sizeof(param), 1, &param, &pbuf) != VA_STATUS_SUCCESS) {
        return 0;
    }
    if (g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncPackedHeaderDataBufferType,
                            byte_len, 1, (void *)data, &dbuf) != VA_STATUS_SUCCESS) {
        g_va.vaDestroyBuffer(s->dpy, pbuf);
        return 0;
    }
    bufs[(*n_bufs)++] = pbuf;
    bufs[(*n_bufs)++] = dbuf;
    return 1;
}

static int submit_rc_misc(NexaVaapi *s, VABufferID *bufs, int *n_bufs) {
    if (s->rc_mode == VA_RC_CQP) return 1;

    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterRateControl rc;
    } rc_buf;
    memset(&rc_buf, 0, sizeof(rc_buf));
    rc_buf.hdr.type = VAEncMiscParameterTypeRateControl;
    rc_buf.rc.bits_per_second = s->bitrate_bps;
    rc_buf.rc.target_percentage = 100;
    rc_buf.rc.window_size = 500;
    rc_buf.rc.initial_qp = (unsigned int)s->init_qp;
    rc_buf.rc.min_qp = 12;
    rc_buf.rc.max_qp = 46;

    VABufferID id = VA_INVALID_ID;
    if (g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncMiscParameterBufferType,
                            sizeof(rc_buf), 1, &rc_buf, &id) == VA_STATUS_SUCCESS) {
        bufs[(*n_bufs)++] = id;
    }

    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterFrameRate fr;
    } fr_buf;
    memset(&fr_buf, 0, sizeof(fr_buf));
    fr_buf.hdr.type = VAEncMiscParameterTypeFrameRate;
    fr_buf.fr.framerate = s->fps;
    if (g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncMiscParameterBufferType,
                            sizeof(fr_buf), 1, &fr_buf, &id) == VA_STATUS_SUCCESS) {
        bufs[(*n_bufs)++] = id;
    }

    struct {
        VAEncMiscParameterBuffer hdr;
        VAEncMiscParameterHRD hrd;
    } hrd_buf;
    memset(&hrd_buf, 0, sizeof(hrd_buf));
    hrd_buf.hdr.type = VAEncMiscParameterTypeHRD;
    hrd_buf.hrd.buffer_size = s->bitrate_bps;
    hrd_buf.hrd.initial_buffer_fullness = s->bitrate_bps / 2;
    if (g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncMiscParameterBufferType,
                            sizeof(hrd_buf), 1, &hrd_buf, &id) == VA_STATUS_SUCCESS) {
        bufs[(*n_bufs)++] = id;
    }
    return 1;
}

typedef struct {
    int is_idr;
    uint16_t idr_pic_id;
    uint16_t frame_num;
    int32_t poc;
    uint32_t recon_slot;
    int32_t ref_slot; /* -1 for IDR */
    uint16_t ref_frame_num;
    int32_t ref_poc;
    /* Packed Annex-B headers supplied by Rust vaapi_headers.rs */
    const uint8_t *vps_data;
    uint32_t vps_bytes;
    uint32_t vps_bits;
    const uint8_t *sps_data;
    uint32_t sps_bytes;
    uint32_t sps_bits;
    const uint8_t *pps_data;
    uint32_t pps_bytes;
    uint32_t pps_bits;
    const uint8_t *slice_data;
    uint32_t slice_bytes;
    uint32_t slice_bits;
} NexaVaapiFrameArgs;

static int encode_current_input(
    NexaVaapi *s,
    const NexaVaapiFrameArgs *a,
    uint8_t *out_buf,
    uint32_t out_cap,
    uint32_t *out_len)
{
    if (!a || a->recon_slot >= NEXA_VA_DPB_SLOTS) return -10;
    if (!a->is_idr && (a->ref_slot < 0 || a->ref_slot >= NEXA_VA_DPB_SLOTS)) return -11;

    VABufferID bufs[24];
    int n_bufs = 0;
    VAStatus st = VA_STATUS_SUCCESS;

    if (s->codec == NEXA_VA_CODEC_H264) {
        if (a->is_idr || s->rc_dirty) {
            VAEncSequenceParameterBufferH264 seq;
            memset(&seq, 0, sizeof(seq));
            seq.seq_parameter_set_id = 0;
            seq.level_idc = 41;
            seq.intra_period = 0;
            seq.intra_idr_period = 0;
            seq.ip_period = 1;
            seq.bits_per_second = s->bitrate_bps;
            seq.max_num_ref_frames = NEXA_VA_DPB_SLOTS;
            seq.picture_width_in_mbs = (uint16_t)(s->aligned_w / 16u);
            seq.picture_height_in_mbs = (uint16_t)(s->aligned_h / 16u);
            seq.seq_fields.bits.chroma_format_idc = 1;
            seq.seq_fields.bits.frame_mbs_only_flag = 1;
            seq.seq_fields.bits.direct_8x8_inference_flag = 1;
            seq.seq_fields.bits.log2_max_frame_num_minus4 = 4;
            seq.seq_fields.bits.pic_order_cnt_type = 2;
            if (s->aligned_w > s->width || s->aligned_h > s->height) {
                seq.frame_cropping_flag = 1;
                seq.frame_crop_right_offset = (s->aligned_w - s->width) / 2;
                seq.frame_crop_bottom_offset = (s->aligned_h - s->height) / 2;
            }
            seq.vui_parameters_present_flag = 1;
            seq.vui_fields.bits.timing_info_present_flag = 1;
            seq.vui_fields.bits.bitstream_restriction_flag = 1;
            seq.vui_fields.bits.motion_vectors_over_pic_boundaries_flag = 1;
            seq.vui_fields.bits.log2_max_mv_length_horizontal = 11;
            seq.vui_fields.bits.log2_max_mv_length_vertical = 11;
            seq.num_units_in_tick = 1;
            seq.time_scale = s->fps * 2;

            VABufferID seq_id = VA_INVALID_ID;
            st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncSequenceParameterBufferType,
                                     sizeof(seq), 1, &seq, &seq_id);
            if (st != VA_STATUS_SUCCESS) goto fail;
            bufs[n_bufs++] = seq_id;
            submit_rc_misc(s, bufs, &n_bufs);
            s->rc_dirty = 0;

            if ((s->packed_caps & VA_ENC_PACKED_HEADER_SEQUENCE) && a->is_idr) {
                submit_packed_header(
                    s, VAEncPackedHeaderSequence, a->sps_data, a->sps_bytes, a->sps_bits,
                    bufs, &n_bufs);
            }
            if ((s->packed_caps & VA_ENC_PACKED_HEADER_PICTURE) && a->is_idr) {
                submit_packed_header(
                    s, VAEncPackedHeaderPicture, a->pps_data, a->pps_bytes, a->pps_bits,
                    bufs, &n_bufs);
            }
        }

        VAEncPictureParameterBufferH264 pic;
        memset(&pic, 0, sizeof(pic));
        pic.CurrPic.picture_id = s->dpb[a->recon_slot];
        pic.CurrPic.frame_idx = a->frame_num;
        pic.CurrPic.flags = 0;
        pic.CurrPic.TopFieldOrderCnt = a->poc * 2;
        pic.CurrPic.BottomFieldOrderCnt = a->poc * 2;
        for (int i = 0; i < 16; i++) {
            pic.ReferenceFrames[i].picture_id = VA_INVALID_SURFACE;
            pic.ReferenceFrames[i].flags = VA_PICTURE_H264_INVALID;
        }
        if (!a->is_idr) {
            pic.ReferenceFrames[0].picture_id = s->dpb[a->ref_slot];
            pic.ReferenceFrames[0].frame_idx = a->ref_frame_num;
            pic.ReferenceFrames[0].flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
            pic.ReferenceFrames[0].TopFieldOrderCnt = a->ref_poc * 2;
            pic.ReferenceFrames[0].BottomFieldOrderCnt = a->ref_poc * 2;
        }
        pic.coded_buf = s->coded_buf;
        pic.pic_parameter_set_id = 0;
        pic.seq_parameter_set_id = 0;
        pic.frame_num = a->frame_num;
        pic.pic_init_qp = (uint8_t)s->init_qp;
        pic.num_ref_idx_l0_active_minus1 = 0;
        pic.num_ref_idx_l1_active_minus1 = 0;
        pic.pic_fields.bits.idr_pic_flag = a->is_idr ? 1 : 0;
        pic.pic_fields.bits.reference_pic_flag = 1;
        pic.pic_fields.bits.entropy_coding_mode_flag = (s->profile_idc >= 77) ? 1 : 0;
        pic.pic_fields.bits.transform_8x8_mode_flag = (s->profile_idc == 100) ? 1 : 0;
        pic.pic_fields.bits.deblocking_filter_control_present_flag = 1;

        VABufferID pic_id = VA_INVALID_ID;
        st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncPictureParameterBufferType,
                                 sizeof(pic), 1, &pic, &pic_id);
        if (st != VA_STATUS_SUCCESS) goto fail;
        bufs[n_bufs++] = pic_id;

        if (s->packed_caps & VA_ENC_PACKED_HEADER_SLICE) {
            submit_packed_header(
                s, VAEncPackedHeaderSlice, a->slice_data, a->slice_bytes, a->slice_bits,
                bufs, &n_bufs);
        }

        VAEncSliceParameterBufferH264 sl;
        memset(&sl, 0, sizeof(sl));
        sl.macroblock_address = 0;
        sl.num_macroblocks = (s->aligned_w / 16u) * (s->aligned_h / 16u);
        sl.macroblock_info = VA_INVALID_ID;
        sl.slice_type = a->is_idr ? 2 : 0;
        sl.pic_parameter_set_id = 0;
        sl.idr_pic_id = a->idr_pic_id;
        sl.pic_order_cnt_lsb = (uint16_t)((a->poc * 2) & 0xff);
        for (int i = 0; i < 32; i++) {
            sl.RefPicList0[i].picture_id = VA_INVALID_SURFACE;
            sl.RefPicList0[i].flags = VA_PICTURE_H264_INVALID;
            sl.RefPicList1[i].picture_id = VA_INVALID_SURFACE;
            sl.RefPicList1[i].flags = VA_PICTURE_H264_INVALID;
        }
        if (!a->is_idr) {
            sl.RefPicList0[0] = pic.ReferenceFrames[0];
        }
        sl.cabac_init_idc = 0;
        sl.slice_qp_delta = 0;
        sl.disable_deblocking_filter_idc = 0;

        VABufferID sl_id = VA_INVALID_ID;
        st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncSliceParameterBufferType,
                                 sizeof(sl), 1, &sl, &sl_id);
        if (st != VA_STATUS_SUCCESS) goto fail;
        bufs[n_bufs++] = sl_id;
    } else {
        /* HEVC (Main 4:2:0 or RExt 4:4:4) */
        if (a->is_idr || s->rc_dirty) {
            VAEncSequenceParameterBufferHEVC seq;
            memset(&seq, 0, sizeof(seq));
            seq.general_profile_idc = (uint8_t)s->profile_idc;
            seq.general_level_idc = 120; /* Level 4.0 */
            seq.general_tier_flag = 0;
            seq.intra_period = 0;
            seq.intra_idr_period = 0;
            seq.ip_period = 1;
            seq.bits_per_second = s->bitrate_bps;
            seq.pic_width_in_luma_samples = (uint16_t)s->aligned_w;
            seq.pic_height_in_luma_samples = (uint16_t)s->aligned_h;
            seq.seq_fields.bits.chroma_format_idc = s->yuv444 ? 3 : 1;
            seq.seq_fields.bits.separate_colour_plane_flag = 0;
            seq.seq_fields.bits.bit_depth_luma_minus8 = 0;
            seq.seq_fields.bits.bit_depth_chroma_minus8 = 0;
            seq.seq_fields.bits.low_delay_seq = 1;
            seq.log2_min_luma_coding_block_size_minus3 = 0;
            seq.log2_diff_max_min_luma_coding_block_size = (uint8_t)(s->log2_ctb_size - 3);
            seq.log2_min_transform_block_size_minus2 = 0;
            seq.log2_diff_max_min_transform_block_size = 3;
            seq.max_transform_hierarchy_depth_inter = 2;
            seq.max_transform_hierarchy_depth_intra = 2;
            seq.vui_parameters_present_flag = 1;
            seq.vui_fields.bits.vui_timing_info_present_flag = 1;
            seq.vui_num_units_in_tick = 1;
            seq.vui_time_scale = s->fps;

            VABufferID seq_id = VA_INVALID_ID;
            st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncSequenceParameterBufferType,
                                     sizeof(seq), 1, &seq, &seq_id);
            if (st != VA_STATUS_SUCCESS) goto fail;
            bufs[n_bufs++] = seq_id;
            submit_rc_misc(s, bufs, &n_bufs);
            s->rc_dirty = 0;

            if ((s->packed_caps & VA_ENC_PACKED_HEADER_SEQUENCE) && a->is_idr) {
                submit_packed_header(
                    s, VAEncPackedHeaderSequence, a->vps_data, a->vps_bytes, a->vps_bits,
                    bufs, &n_bufs);
                submit_packed_header(
                    s, VAEncPackedHeaderSequence, a->sps_data, a->sps_bytes, a->sps_bits,
                    bufs, &n_bufs);
            }
            if ((s->packed_caps & VA_ENC_PACKED_HEADER_PICTURE) && a->is_idr) {
                submit_packed_header(
                    s, VAEncPackedHeaderPicture, a->pps_data, a->pps_bytes, a->pps_bits,
                    bufs, &n_bufs);
            }
        }

        VAEncPictureParameterBufferHEVC pic;
        memset(&pic, 0, sizeof(pic));
        pic.decoded_curr_pic.picture_id = s->dpb[a->recon_slot];
        pic.decoded_curr_pic.pic_order_cnt = a->poc;
        pic.decoded_curr_pic.flags = 0;
        for (int i = 0; i < 15; i++) {
            pic.reference_frames[i].picture_id = VA_INVALID_SURFACE;
            pic.reference_frames[i].flags = VA_PICTURE_HEVC_INVALID;
        }
        if (!a->is_idr) {
            pic.reference_frames[0].picture_id = s->dpb[a->ref_slot];
            pic.reference_frames[0].pic_order_cnt = a->ref_poc;
            pic.reference_frames[0].flags = VA_PICTURE_HEVC_RPS_ST_CURR_BEFORE;
        }
        pic.coded_buf = s->coded_buf;
        pic.collocated_ref_pic_index = 0xff;
        pic.pic_init_qp = (uint8_t)s->init_qp;
        pic.num_ref_idx_l0_default_active_minus1 = 0;
        pic.num_ref_idx_l1_default_active_minus1 = 0;
        pic.slice_pic_parameter_set_id = 0;
        pic.nal_unit_type = a->is_idr ? 19 : 1;
        pic.pic_fields.bits.idr_pic_flag = a->is_idr ? 1 : 0;
        pic.pic_fields.bits.coding_type = a->is_idr ? 1 : 2;
        pic.pic_fields.bits.reference_pic_flag = 1;
        pic.pic_fields.bits.pps_loop_filter_across_slices_enabled_flag = 1;
        pic.pic_fields.bits.screen_content_flag = 1;

        VABufferID pic_id = VA_INVALID_ID;
        st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncPictureParameterBufferType,
                                 sizeof(pic), 1, &pic, &pic_id);
        if (st != VA_STATUS_SUCCESS) goto fail;
        bufs[n_bufs++] = pic_id;

        if (s->packed_caps & VA_ENC_PACKED_HEADER_SLICE) {
            submit_packed_header(
                s, VAEncPackedHeaderSlice, a->slice_data, a->slice_bytes, a->slice_bits,
                bufs, &n_bufs);
        }

        uint32_t ctb_size = 1u << s->log2_ctb_size;
        uint32_t ctu_w = (s->aligned_w + ctb_size - 1u) / ctb_size;
        uint32_t ctu_h = (s->aligned_h + ctb_size - 1u) / ctb_size;

        VAEncSliceParameterBufferHEVC sl;
        memset(&sl, 0, sizeof(sl));
        sl.slice_segment_address = 0;
        sl.num_ctu_in_slice = ctu_w * ctu_h;
        sl.slice_type = a->is_idr ? 2 : 1;
        sl.slice_pic_parameter_set_id = 0;
        sl.num_ref_idx_l0_active_minus1 = 0;
        sl.num_ref_idx_l1_active_minus1 = 0;
        for (int i = 0; i < 15; i++) {
            sl.ref_pic_list0[i].picture_id = VA_INVALID_SURFACE;
            sl.ref_pic_list0[i].flags = VA_PICTURE_HEVC_INVALID;
            sl.ref_pic_list1[i].picture_id = VA_INVALID_SURFACE;
            sl.ref_pic_list1[i].flags = VA_PICTURE_HEVC_INVALID;
        }
        if (!a->is_idr) {
            sl.ref_pic_list0[0] = pic.reference_frames[0];
        }
        sl.max_num_merge_cand = 5;
        sl.slice_qp_delta = 0;
        sl.slice_fields.bits.last_slice_of_pic_flag = 1;
        sl.slice_fields.bits.slice_loop_filter_across_slices_enabled_flag = 1;

        VABufferID sl_id = VA_INVALID_ID;
        st = g_va.vaCreateBuffer(s->dpy, s->enc_ctx, VAEncSliceParameterBufferType,
                                 sizeof(sl), 1, &sl, &sl_id);
        if (st != VA_STATUS_SUCCESS) goto fail;
        bufs[n_bufs++] = sl_id;
    }

    st = g_va.vaBeginPicture(s->dpy, s->enc_ctx, s->input_surface);
    if (st != VA_STATUS_SUCCESS) goto fail;
    st = g_va.vaRenderPicture(s->dpy, s->enc_ctx, bufs, n_bufs);
    if (st != VA_STATUS_SUCCESS) {
        g_va.vaEndPicture(s->dpy, s->enc_ctx);
        goto fail;
    }
    st = g_va.vaEndPicture(s->dpy, s->enc_ctx);
    if (st != VA_STATUS_SUCCESS) goto fail;

    st = g_va.vaSyncSurface(s->dpy, s->input_surface);
    if (st != VA_STATUS_SUCCESS) goto fail;

    VACodedBufferSegment *seg = NULL;
    st = g_va.vaMapBuffer(s->dpy, s->coded_buf, (void **)&seg);
    if (st != VA_STATUS_SUCCESS) goto fail;

    uint32_t total = 0;
    for (VACodedBufferSegment *cur = seg; cur != NULL; cur = (VACodedBufferSegment *)cur->next) {
        total += cur->size;
    }
    if (total > out_cap) {
        g_va.vaUnmapBuffer(s->dpy, s->coded_buf);
        for (int i = 0; i < n_bufs; i++) g_va.vaDestroyBuffer(s->dpy, bufs[i]);
        if (out_len) *out_len = total;
        return -100; /* caller should grow buffer */
    }
    uint32_t off = 0;
    for (VACodedBufferSegment *cur = seg; cur != NULL; cur = (VACodedBufferSegment *)cur->next) {
        if (cur->size > 0 && cur->buf) {
            memcpy(out_buf + off, cur->buf, cur->size);
            off += cur->size;
        }
    }
    g_va.vaUnmapBuffer(s->dpy, s->coded_buf);
    if (out_len) *out_len = off;

    for (int i = 0; i < n_bufs; i++) g_va.vaDestroyBuffer(s->dpy, bufs[i]);
    return 0;

fail:
    for (int i = 0; i < n_bufs; i++) g_va.vaDestroyBuffer(s->dpy, bufs[i]);
    return (st != VA_STATUS_SUCCESS) ? (int)st : -1;
}

int nexa_vaapi_encode_bgra(
    void *ptr,
    const uint8_t *bgra,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t stride,
    const NexaVaapiFrameArgs *args,
    uint8_t *out_buf,
    uint32_t out_cap,
    uint32_t *out_len)
{
    if (!ptr || !args) return -1;
    NexaVaapi *s = (NexaVaapi *)ptr;
    int urc = upload_bgra_to_input(s, bgra, src_w, src_h, stride);
    if (urc != 0) return urc;
    return encode_current_input(s, args, out_buf, out_cap, out_len);
}

/*
 * Safe synchronous DRM_PRIME_2 DMA-BUF import + VPP copy into encoder-owned input_surface.
 * Does NOT close `dmabuf_fd` and destroys the temporary VA surface wrapper immediately
 * before returning so PipeWire buffers can be requeued inside the process callback.
 */
int nexa_vaapi_import_dmabuf_to_input(
    void *ptr,
    int dmabuf_fd,
    uint32_t drm_fourcc,
    uint32_t src_w,
    uint32_t src_h,
    uint32_t pitch,
    uint32_t offset,
    uint32_t size,
    uint64_t modifier)
{
    if (!ptr || dmabuf_fd < 0 || src_w == 0 || src_h == 0) return -1;
    NexaVaapi *s = (NexaVaapi *)ptr;
    if (!s->vpp_ready) return -2;

    uint32_t va_fourcc = VA_FOURCC_BGRA;
    if (drm_fourcc == DRM_FORMAT_XRGB8888) va_fourcc = VA_FOURCC_BGRX;
    else if (drm_fourcc == DRM_FORMAT_ARGB8888) va_fourcc = VA_FOURCC_BGRA;
    else if (drm_fourcc == DRM_FORMAT_XBGR8888) va_fourcc = VA_FOURCC_RGBX;
    else if (drm_fourcc == DRM_FORMAT_ABGR8888) va_fourcc = VA_FOURCC_RGBA;
    else if (drm_fourcc == DRM_FORMAT_NV12) va_fourcc = VA_FOURCC_NV12;

    VADRMPRIMESurfaceDescriptor desc;
    memset(&desc, 0, sizeof(desc));
    desc.fourcc = va_fourcc;
    desc.width = src_w;
    desc.height = src_h;
    desc.num_objects = 1;
    desc.objects[0].fd = dmabuf_fd;
    desc.objects[0].size = size;
    desc.objects[0].drm_format_modifier = modifier;
    desc.num_layers = 1;
    desc.layers[0].drm_format = drm_fourcc;
    desc.layers[0].num_planes = 1;
    desc.layers[0].object_index[0] = 0;
    desc.layers[0].offset[0] = offset;
    desc.layers[0].pitch[0] = pitch;

    VASurfaceAttrib attribs[2];
    memset(attribs, 0, sizeof(attribs));
    attribs[0].type = VASurfaceAttribMemoryType;
    attribs[0].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[0].value.type = VAGenericValueTypeInteger;
    attribs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2;
    attribs[1].type = VASurfaceAttribExternalBufferDescriptor;
    attribs[1].flags = VA_SURFACE_ATTRIB_SETTABLE;
    attribs[1].value.type = VAGenericValueTypePointer;
    attribs[1].value.value.p = &desc;

    unsigned int rt_fmt = (drm_fourcc == DRM_FORMAT_NV12) ? VA_RT_FORMAT_YUV420 : VA_RT_FORMAT_RGB32;
    VASurfaceID tmp_surf = VA_INVALID_ID;
    VAStatus st = g_va.vaCreateSurfaces(s->dpy, rt_fmt, src_w, src_h, &tmp_surf, 1, attribs, 2);
    if (st != VA_STATUS_SUCCESS) return (int)st;

    int ok = run_vpp_surface(s, tmp_surf, src_w, src_h);
    /* Wait for VPP GPU copy to finish before destroying wrapper and releasing caller's DMA-BUF! */
    if (ok) g_va.vaSyncSurface(s->dpy, s->input_surface);
    g_va.vaDestroySurfaces(s->dpy, &tmp_surf, 1);
    return ok ? 0 : -3;
}

int nexa_vaapi_set_bitrate(void *ptr, uint32_t bitrate_bps) {
    if (!ptr) return -1;
    NexaVaapi *s = (NexaVaapi *)ptr;
    if (bitrate_bps < 100000) bitrate_bps = 100000;
    s->bitrate_bps = bitrate_bps;
    s->rc_dirty = 1;
    return 0;
}
