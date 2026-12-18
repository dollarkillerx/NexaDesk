/*
 * Linux DMA-BUF zero-copy helpers:
 * 1. DRM SyncObj timeline wait/signal (`SPA_META_SyncTimeline`, mandatory on NVIDIA).
 * 2. Headless `EGL_PLATFORM_DEVICE_EXT` + `cuGraphicsEGLRegisterImage` synchronous
 *    in-callback GPU-to-GPU import/copy into an owned pooled `CUdeviceptr`, plus
 *    1-shot D->H BGRA readback for `nexa-web` idle 4:4:4 tile refinement.
 *
 * Uses bare SONAME `dlopen("libEGL.so.1")` + `dlopen("libcuda.so.1")` and kernel
 * `linux/ioctl.h` definitions directly (zero compile/link dependency on libEGL/libdrm/CUDA).
 */

#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/ioctl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

#include "dynlink_cuda.h"

/* ============================================================================
 * 1. Linux DRM SyncObj timeline ioctls (UAPI stable ABI from <drm/drm.h>)
 * ============================================================================ */

#define NEXA_DRM_IOCTL_BASE 'd'

struct nexa_drm_syncobj_destroy {
    uint32_t handle;
    uint32_t pad;
};

struct nexa_drm_syncobj_handle {
    uint32_t handle;
    uint32_t flags;
    int32_t fd;
    uint32_t pad;
};

struct nexa_drm_syncobj_timeline_wait {
    uint64_t handles;
    uint64_t points;
    int64_t timeout_nsec;
    uint32_t count_handles;
    uint32_t flags;
    uint32_t first_signaled;
    uint32_t pad;
};

struct nexa_drm_syncobj_timeline_array {
    uint64_t handles;
    uint64_t points;
    uint32_t count_handles;
    uint32_t flags;
};

#define NEXA_DRM_IOCTL_SYNCOBJ_DESTROY \
    _IOWR(NEXA_DRM_IOCTL_BASE, 0xC0, struct nexa_drm_syncobj_destroy)
#define NEXA_DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE \
    _IOWR(NEXA_DRM_IOCTL_BASE, 0xC2, struct nexa_drm_syncobj_handle)
#define NEXA_DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT \
    _IOWR(NEXA_DRM_IOCTL_BASE, 0xCA, struct nexa_drm_syncobj_timeline_wait)
#define NEXA_DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL \
    _IOWR(NEXA_DRM_IOCTL_BASE, 0xCB, struct nexa_drm_syncobj_timeline_array)

#define NEXA_DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL (1u << 0)
#define NEXA_DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT (1u << 1)

static int64_t monotonic_ns_plus(uint64_t delta_ns) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000000000LL + (int64_t)ts.tv_nsec + (int64_t)delta_ns;
}

int nexa_syncobj_timeline_wait(int drm_fd, int syncobj_fd, uint64_t point, uint64_t timeout_ns) {
    if (drm_fd < 0 || syncobj_fd < 0) return -1;
    struct nexa_drm_syncobj_handle conv;
    memset(&conv, 0, sizeof(conv));
    conv.fd = syncobj_fd;
    if (ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &conv) != 0) {
        return -errno;
    }

    uint32_t handle = conv.handle;
    uint64_t pt = point;
    struct nexa_drm_syncobj_timeline_wait w;
    memset(&w, 0, sizeof(w));
    w.handles = (uint64_t)(uintptr_t)&handle;
    w.points = (uint64_t)(uintptr_t)&pt;
    w.timeout_nsec = monotonic_ns_plus(timeout_ns);
    w.count_handles = 1;
    w.flags = NEXA_DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL | NEXA_DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT;

    int rc = 0;
    if (ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_TIMELINE_WAIT, &w) != 0) {
        rc = -errno;
    }

    struct nexa_drm_syncobj_destroy dst = { handle, 0 };
    ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_DESTROY, &dst);
    return rc;
}

int nexa_syncobj_timeline_signal(int drm_fd, int syncobj_fd, uint64_t point) {
    if (drm_fd < 0 || syncobj_fd < 0) return -1;
    struct nexa_drm_syncobj_handle conv;
    memset(&conv, 0, sizeof(conv));
    conv.fd = syncobj_fd;
    if (ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE, &conv) != 0) {
        return -errno;
    }

    uint32_t handle = conv.handle;
    uint64_t pt = point;
    struct nexa_drm_syncobj_timeline_array sig;
    memset(&sig, 0, sizeof(sig));
    sig.handles = (uint64_t)(uintptr_t)&handle;
    sig.points = (uint64_t)(uintptr_t)&pt;
    sig.count_handles = 1;

    int rc = 0;
    if (ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL, &sig) != 0) {
        rc = -errno;
    }

    struct nexa_drm_syncobj_destroy dst = { handle, 0 };
    ioctl(drm_fd, NEXA_DRM_IOCTL_SYNCOBJ_DESTROY, &dst);
    return rc;
}

/* ============================================================================
 * 2. Minimal EGL + CUDA EGL interop definitions (stable Khronos / CUDA ABI)
 * ============================================================================ */

typedef void *EGLDisplay;
typedef void *EGLContext;
typedef void *EGLImageKHR;
typedef void *EGLDeviceEXT;
typedef void *EGLClientBuffer;
typedef unsigned int EGLBoolean;
typedef unsigned int EGLenum;
typedef int32_t EGLint;
typedef intptr_t EGLAttrib;

#define EGL_FALSE 0
#define EGL_TRUE 1
#define EGL_NO_DISPLAY ((EGLDisplay)0)
#define EGL_NO_CONTEXT ((EGLContext)0)
#define EGL_NO_IMAGE_KHR ((EGLImageKHR)0)
#define EGL_NONE 0x3038
#define EGL_WIDTH 0x3057
#define EGL_HEIGHT 0x3056
#define EGL_PLATFORM_DEVICE_EXT 0x313F
#define EGL_DRM_DEVICE_FILE_EXT 0x3233
#define EGL_CUDA_DEVICE_NV 0x323A
#define EGL_DRM_RENDER_NODE_FILE_EXT 0x3377
#define EGL_LINUX_DMA_BUF_EXT 0x3270
#define EGL_LINUX_DRM_FOURCC_EXT 0x3271
#define EGL_DMA_BUF_PLANE0_FD_EXT 0x3272
#define EGL_DMA_BUF_PLANE0_OFFSET_EXT 0x3273
#define EGL_DMA_BUF_PLANE0_PITCH_EXT 0x3274
#define EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT 0x3443
#define EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT 0x3444
#define NEXA_DRM_FORMAT_MOD_INVALID 0x00ffffffffffffffULL

/* CUgraphicsResource, CUarray, CUstream, CUeglFrame, CU_EGL_FRAME_TYPE_* are defined in dynlink_cuda.h */
#ifndef CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY
#define CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY 1u
#endif

typedef void *(*pfn_eglGetProcAddress)(const char *name);
typedef EGLBoolean (*pfn_eglInitialize)(EGLDisplay dpy, EGLint *major, EGLint *minor);
typedef EGLBoolean (*pfn_eglTerminate)(EGLDisplay dpy);
typedef EGLBoolean (*pfn_eglQueryDevicesEXT)(EGLint max_devices, EGLDeviceEXT *devices, EGLint *num_devices);
typedef const char *(*pfn_eglQueryDeviceStringEXT)(EGLDeviceEXT device, EGLint name);
typedef EGLBoolean (*pfn_eglQueryDeviceAttribEXT)(EGLDeviceEXT device, EGLint attribute, EGLAttrib *value);
typedef EGLDisplay (*pfn_eglGetPlatformDisplayEXT)(EGLenum platform, void *native_display, const EGLint *attrib_list);
typedef EGLImageKHR (*pfn_eglCreateImageKHR)(EGLDisplay dpy, EGLContext ctx, EGLenum target, EGLClientBuffer buffer, const EGLint *attrib_list);
typedef EGLBoolean (*pfn_eglDestroyImageKHR)(EGLDisplay dpy, EGLImageKHR image);
typedef EGLBoolean (*pfn_eglQueryDmaBufModifiersEXT)(EGLDisplay dpy, EGLint format, EGLint max_modifiers, uint64_t *modifiers, EGLBoolean *external_only, EGLint *num_modifiers);

typedef CUresult (CUDAAPI *pfn_cuInit)(unsigned int);
typedef CUresult (CUDAAPI *pfn_cuDeviceGetByPCIBusId)(CUdevice *, const char *);
typedef CUresult (CUDAAPI *pfn_cuDevicePrimaryCtxRetain)(CUcontext *, CUdevice);
typedef CUresult (CUDAAPI *pfn_cuDevicePrimaryCtxRelease)(CUdevice);
typedef CUresult (CUDAAPI *pfn_cuCtxPushCurrent)(CUcontext);
typedef CUresult (CUDAAPI *pfn_cuCtxPopCurrent)(CUcontext *);
typedef CUresult (CUDAAPI *pfn_cuMemAllocPitch)(CUdeviceptr *, size_t *, size_t, size_t, unsigned int);
typedef CUresult (CUDAAPI *pfn_cuMemFree)(CUdeviceptr);
typedef CUresult (CUDAAPI *pfn_cuMemcpy2D)(const CUDA_MEMCPY2D *);
typedef CUresult (CUDAAPI *pfn_cuCtxSynchronize)(void);
typedef CUresult (CUDAAPI *pfn_cuGraphicsEGLRegisterImage)(CUgraphicsResource *, EGLImageKHR, unsigned int);
typedef CUresult (CUDAAPI *pfn_cuGraphicsResourceGetMappedEglFrame)(CUeglFrame *, CUgraphicsResource, unsigned int, unsigned int);
typedef CUresult (CUDAAPI *pfn_cuGraphicsUnregisterResource)(CUgraphicsResource);

typedef struct {
    int loaded;
    void *lib_egl;
    void *lib_cuda;
    pfn_eglGetProcAddress eglGetProcAddress;
    pfn_eglInitialize eglInitialize;
    pfn_eglTerminate eglTerminate;
    pfn_eglQueryDevicesEXT eglQueryDevicesEXT;
    pfn_eglQueryDeviceStringEXT eglQueryDeviceStringEXT;
    pfn_eglQueryDeviceAttribEXT eglQueryDeviceAttribEXT;
    pfn_eglGetPlatformDisplayEXT eglGetPlatformDisplayEXT;
    pfn_eglCreateImageKHR eglCreateImageKHR;
    pfn_eglDestroyImageKHR eglDestroyImageKHR;
    pfn_eglQueryDmaBufModifiersEXT eglQueryDmaBufModifiersEXT;

    pfn_cuInit cuInit;
    pfn_cuDeviceGetByPCIBusId cuDeviceGetByPCIBusId;
    pfn_cuDevicePrimaryCtxRetain cuDevicePrimaryCtxRetain;
    pfn_cuDevicePrimaryCtxRelease cuDevicePrimaryCtxRelease;
    pfn_cuCtxPushCurrent cuCtxPushCurrent;
    pfn_cuCtxPopCurrent cuCtxPopCurrent;
    pfn_cuMemAllocPitch cuMemAllocPitch;
    pfn_cuMemFree cuMemFree;
    pfn_cuMemcpy2D cuMemcpy2D;
    pfn_cuCtxSynchronize cuCtxSynchronize;
    pfn_cuGraphicsEGLRegisterImage cuGraphicsEGLRegisterImage;
    pfn_cuGraphicsResourceGetMappedEglFrame cuGraphicsResourceGetMappedEglFrame;
    pfn_cuGraphicsUnregisterResource cuGraphicsUnregisterResource;
} EglCudaApi;

static EglCudaApi g_ec = {0};

static int load_egl_cuda(void) {
    if (g_ec.loaded > 0) return 1;
    if (g_ec.loaded < 0) return 0;

    g_ec.lib_egl = dlopen("libEGL.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!g_ec.lib_egl) g_ec.lib_egl = dlopen("libEGL_nvidia.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!g_ec.lib_egl) g_ec.lib_egl = dlopen("/run/opengl-driver/lib/libEGL_nvidia.so.0", RTLD_LAZY | RTLD_LOCAL);
    g_ec.lib_cuda = dlopen("libcuda.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!g_ec.lib_cuda) g_ec.lib_cuda = dlopen("/run/opengl-driver/lib/libcuda.so.1", RTLD_LAZY | RTLD_LOCAL);
    if (!g_ec.lib_egl || !g_ec.lib_cuda) {
        g_ec.loaded = -1;
        return 0;
    }

    g_ec.eglGetProcAddress = (pfn_eglGetProcAddress)dlsym(g_ec.lib_egl, "eglGetProcAddress");
    g_ec.eglInitialize = (pfn_eglInitialize)dlsym(g_ec.lib_egl, "eglInitialize");
    g_ec.eglTerminate = (pfn_eglTerminate)dlsym(g_ec.lib_egl, "eglTerminate");
    if (!g_ec.eglGetProcAddress) {
        g_ec.loaded = -1;
        return 0;
    }
    if (!g_ec.eglInitialize) g_ec.eglInitialize = (pfn_eglInitialize)g_ec.eglGetProcAddress("eglInitialize");
    if (!g_ec.eglTerminate) g_ec.eglTerminate = (pfn_eglTerminate)g_ec.eglGetProcAddress("eglTerminate");
    if (!g_ec.eglInitialize || !g_ec.eglTerminate) {
        g_ec.loaded = -1;
        return 0;
    }
    g_ec.eglQueryDevicesEXT = (pfn_eglQueryDevicesEXT)g_ec.eglGetProcAddress("eglQueryDevicesEXT");
    g_ec.eglQueryDeviceStringEXT = (pfn_eglQueryDeviceStringEXT)g_ec.eglGetProcAddress("eglQueryDeviceStringEXT");
    g_ec.eglQueryDeviceAttribEXT = (pfn_eglQueryDeviceAttribEXT)g_ec.eglGetProcAddress("eglQueryDeviceAttribEXT");
    g_ec.eglGetPlatformDisplayEXT = (pfn_eglGetPlatformDisplayEXT)g_ec.eglGetProcAddress("eglGetPlatformDisplayEXT");
    g_ec.eglCreateImageKHR = (pfn_eglCreateImageKHR)g_ec.eglGetProcAddress("eglCreateImageKHR");
    g_ec.eglDestroyImageKHR = (pfn_eglDestroyImageKHR)g_ec.eglGetProcAddress("eglDestroyImageKHR");
    g_ec.eglQueryDmaBufModifiersEXT = (pfn_eglQueryDmaBufModifiersEXT)g_ec.eglGetProcAddress("eglQueryDmaBufModifiersEXT");

    g_ec.cuInit = (pfn_cuInit)dlsym(g_ec.lib_cuda, "cuInit");
    g_ec.cuDeviceGetByPCIBusId = (pfn_cuDeviceGetByPCIBusId)dlsym(g_ec.lib_cuda, "cuDeviceGetByPCIBusId");
    g_ec.cuDevicePrimaryCtxRetain = (pfn_cuDevicePrimaryCtxRetain)dlsym(g_ec.lib_cuda, "cuDevicePrimaryCtxRetain");
    g_ec.cuDevicePrimaryCtxRelease = (pfn_cuDevicePrimaryCtxRelease)dlsym(g_ec.lib_cuda, "cuDevicePrimaryCtxRelease");
    g_ec.cuCtxPushCurrent = (pfn_cuCtxPushCurrent)dlsym(g_ec.lib_cuda, "cuCtxPushCurrent_v2");
    if (!g_ec.cuCtxPushCurrent) g_ec.cuCtxPushCurrent = (pfn_cuCtxPushCurrent)dlsym(g_ec.lib_cuda, "cuCtxPushCurrent");
    g_ec.cuCtxPopCurrent = (pfn_cuCtxPopCurrent)dlsym(g_ec.lib_cuda, "cuCtxPopCurrent_v2");
    if (!g_ec.cuCtxPopCurrent) g_ec.cuCtxPopCurrent = (pfn_cuCtxPopCurrent)dlsym(g_ec.lib_cuda, "cuCtxPopCurrent");
    g_ec.cuMemAllocPitch = (pfn_cuMemAllocPitch)dlsym(g_ec.lib_cuda, "cuMemAllocPitch_v2");
    if (!g_ec.cuMemAllocPitch) g_ec.cuMemAllocPitch = (pfn_cuMemAllocPitch)dlsym(g_ec.lib_cuda, "cuMemAllocPitch");
    g_ec.cuMemFree = (pfn_cuMemFree)dlsym(g_ec.lib_cuda, "cuMemFree_v2");
    if (!g_ec.cuMemFree) g_ec.cuMemFree = (pfn_cuMemFree)dlsym(g_ec.lib_cuda, "cuMemFree");
    g_ec.cuMemcpy2D = (pfn_cuMemcpy2D)dlsym(g_ec.lib_cuda, "cuMemcpy2D_v2");
    if (!g_ec.cuMemcpy2D) g_ec.cuMemcpy2D = (pfn_cuMemcpy2D)dlsym(g_ec.lib_cuda, "cuMemcpy2D");
    g_ec.cuCtxSynchronize = (pfn_cuCtxSynchronize)dlsym(g_ec.lib_cuda, "cuCtxSynchronize");
    g_ec.cuGraphicsEGLRegisterImage = (pfn_cuGraphicsEGLRegisterImage)dlsym(g_ec.lib_cuda, "cuGraphicsEGLRegisterImage");
    g_ec.cuGraphicsResourceGetMappedEglFrame = (pfn_cuGraphicsResourceGetMappedEglFrame)dlsym(g_ec.lib_cuda, "cuGraphicsResourceGetMappedEglFrame");
    g_ec.cuGraphicsUnregisterResource = (pfn_cuGraphicsUnregisterResource)dlsym(g_ec.lib_cuda, "cuGraphicsUnregisterResource");

    if (!g_ec.eglQueryDevicesEXT || !g_ec.eglGetPlatformDisplayEXT ||
        !g_ec.eglCreateImageKHR || !g_ec.eglDestroyImageKHR ||
        !g_ec.cuInit || !g_ec.cuDeviceGetByPCIBusId || !g_ec.cuDevicePrimaryCtxRetain ||
        !g_ec.cuCtxPushCurrent || !g_ec.cuCtxPopCurrent || !g_ec.cuMemAllocPitch ||
        !g_ec.cuMemFree || !g_ec.cuMemcpy2D || !g_ec.cuCtxSynchronize ||
        !g_ec.cuGraphicsEGLRegisterImage || !g_ec.cuGraphicsResourceGetMappedEglFrame ||
        !g_ec.cuGraphicsUnregisterResource) {
        g_ec.loaded = -1;
        return 0;
    }

    if (g_ec.cuInit(0) != CUDA_SUCCESS) {
        g_ec.loaded = -1;
        return 0;
    }
    g_ec.loaded = 1;
    return 1;
}

typedef struct {
    EGLDisplay egl_dpy;
    CUdevice cu_dev;
    CUcontext cu_ctx;
    int drm_fd;
} NexaEglCuda;

void nexa_egl_cuda_close(void *ptr) {
    if (!ptr) return;
    NexaEglCuda *c = (NexaEglCuda *)ptr;
    if (c->egl_dpy != EGL_NO_DISPLAY) g_ec.eglTerminate(c->egl_dpy);
    if (c->cu_ctx && g_ec.cuDevicePrimaryCtxRelease) g_ec.cuDevicePrimaryCtxRelease(c->cu_dev);
    if (c->drm_fd >= 0) close(c->drm_fd);
    free(c);
}

/*
 * Opens a headless EGL_PLATFORM_DEVICE_EXT + CUDA primary context strictly bound to
 * `pci_bus_id` (and `drm_render_path`, e.g. `/dev/dri/renderD129`). Fails closed on
 * any PCI/device mismatch (never crosses GPU boundaries on Optimus hosts).
 */
void *nexa_egl_cuda_open(const char *pci_bus_id, const char *drm_render_path) {
    if (!load_egl_cuda() || !pci_bus_id || !pci_bus_id[0]) return NULL;

    CUdevice dev = 0;
    if (g_ec.cuDeviceGetByPCIBusId(&dev, pci_bus_id) != CUDA_SUCCESS) {
        return NULL;
    }

    EGLDeviceEXT devices[16];
    EGLint num_devs = 0;
    if (!g_ec.eglQueryDevicesEXT(16, devices, &num_devs) || num_devs <= 0) {
        return NULL;
    }

    EGLDeviceEXT chosen = NULL;
    /* Pass 1 (highest priority): direct NVIDIA CUDA ordinal match (`EGL_CUDA_DEVICE_NV == dev`).
     * Crucial on hybrid/libglvnd hosts where Mesa may also advertise an EGLDevice for the same
     * render node; `cuGraphicsEGLRegisterImage` ONLY accepts EGLImages from NVIDIA's EGLDisplay. */
    if (g_ec.eglQueryDeviceAttribEXT) {
        for (EGLint i = 0; i < num_devs; i++) {
            EGLAttrib cuda_ord = -1;
            if (g_ec.eglQueryDeviceAttribEXT(devices[i], EGL_CUDA_DEVICE_NV, &cuda_ord) == EGL_TRUE &&
                (CUdevice)cuda_ord == dev) {
                chosen = devices[i];
                break;
            }
        }
    }
    /* Pass 2: fallback to exact DRM render/card node match when EGL_CUDA_DEVICE_NV is unavailable. */
    if (!chosen && g_ec.eglQueryDeviceStringEXT && drm_render_path) {
        for (EGLint i = 0; i < num_devs; i++) {
            const char *render_file = g_ec.eglQueryDeviceStringEXT(devices[i], EGL_DRM_RENDER_NODE_FILE_EXT);
            const char *dev_file = g_ec.eglQueryDeviceStringEXT(devices[i], EGL_DRM_DEVICE_FILE_EXT);
            if ((render_file && strcmp(render_file, drm_render_path) == 0) ||
                (dev_file && strcmp(dev_file, drm_render_path) == 0)) {
                chosen = devices[i];
                break;
            }
        }
    }
    if (!chosen) return NULL;

    EGLDisplay dpy = g_ec.eglGetPlatformDisplayEXT(EGL_PLATFORM_DEVICE_EXT, chosen, NULL);
    if (dpy == EGL_NO_DISPLAY) return NULL;

    EGLint major = 0, minor = 0;
    if (!g_ec.eglInitialize(dpy, &major, &minor)) {
        return NULL;
    }

    CUcontext ctx = NULL;
    if (g_ec.cuDevicePrimaryCtxRetain(&ctx, dev) != CUDA_SUCCESS || !ctx) {
        g_ec.eglTerminate(dpy);
        return NULL;
    }

    NexaEglCuda *c = (NexaEglCuda *)calloc(1, sizeof(NexaEglCuda));
    if (!c) {
        g_ec.cuDevicePrimaryCtxRelease(dev);
        g_ec.eglTerminate(dpy);
        return NULL;
    }
    c->egl_dpy = dpy;
    c->cu_dev = dev;
    c->cu_ctx = ctx;
    c->drm_fd = drm_render_path ? open(drm_render_path, O_RDWR | O_CLOEXEC) : -1;
    return c;
}

int nexa_egl_cuda_drm_fd(void *ptr) {
    if (!ptr) return -1;
    return ((NexaEglCuda *)ptr)->drm_fd;
}

/*
 * Queries supported DMA-BUF DRM modifiers for `drm_fourcc` on the opened EGLDisplay.
 * Returns number of modifiers written to `out_mods` (0 if extension unavailable).
 */
int nexa_egl_cuda_query_modifiers(
    void *ptr, uint32_t drm_fourcc, uint64_t *out_mods, int max_mods)
{
    if (!ptr || !out_mods || max_mods <= 0 || !g_ec.eglQueryDmaBufModifiersEXT) return 0;
    NexaEglCuda *c = (NexaEglCuda *)ptr;
    EGLint total = 0;
    if (!g_ec.eglQueryDmaBufModifiersEXT(c->egl_dpy, (EGLint)drm_fourcc, 0, NULL, NULL, &total) ||
        total <= 0) {
        return 0;
    }
    if (total > max_mods) total = max_mods;
    EGLBoolean *ext_only = (EGLBoolean *)calloc((size_t)total, sizeof(EGLBoolean));
    uint64_t *raw_mods = (uint64_t *)calloc((size_t)total, sizeof(uint64_t));
    if (!ext_only || !raw_mods) {
        free(ext_only);
        free(raw_mods);
        return 0;
    }
    EGLint got = 0;
    int written = 0;
    if (g_ec.eglQueryDmaBufModifiersEXT(
            c->egl_dpy, (EGLint)drm_fourcc, total, raw_mods, ext_only, &got)) {
        for (EGLint i = 0; i < got && written < max_mods; i++) {
            out_mods[written++] = raw_mods[i];
        }
    }
    free(ext_only);
    free(raw_mods);
    return written;
}

int nexa_egl_cuda_alloc_bgra(
    void *ptr, uint32_t width, uint32_t height, uint64_t *out_dev_ptr, uint32_t *out_pitch)
{
    if (!ptr || width == 0 || height == 0 || !out_dev_ptr || !out_pitch) return -1;
    NexaEglCuda *c = (NexaEglCuda *)ptr;
    if (g_ec.cuCtxPushCurrent(c->cu_ctx) != CUDA_SUCCESS) return -2;

    CUdeviceptr dptr = 0;
    size_t pitch = 0;
    CUresult r = g_ec.cuMemAllocPitch(&dptr, &pitch, (size_t)width * 4u, height, 16);
    CUcontext popped = NULL;
    g_ec.cuCtxPopCurrent(&popped);
    if (r != CUDA_SUCCESS) return (int)r;

    *out_dev_ptr = (uint64_t)dptr;
    *out_pitch = (uint32_t)pitch;
    return 0;
}

void nexa_egl_cuda_free_bgra(void *ptr, uint64_t dev_ptr) {
    if (!ptr || !dev_ptr) return;
    NexaEglCuda *c = (NexaEglCuda *)ptr;
    if (g_ec.cuCtxPushCurrent(c->cu_ctx) == CUDA_SUCCESS) {
        g_ec.cuMemFree((CUdeviceptr)dev_ptr);
        CUcontext popped = NULL;
        g_ec.cuCtxPopCurrent(&popped);
    }
}

/*
 * Synchronous in-callback DMA-BUF -> EGLImage -> CUDA GPU-to-GPU copy into owned `dst_dev_ptr`.
 * Synchronizes, unregisters CUDA resource, and destroys EGLImage BEFORE returning so
 * the caller can signal the release fence and requeue `pw_buffer` immediately.
 */
int nexa_egl_cuda_import_copy(
    void *ptr,
    int dmabuf_fd,
    uint32_t drm_fourcc,
    uint32_t width,
    uint32_t height,
    uint32_t src_pitch,
    uint32_t src_offset,
    uint64_t modifier,
    uint64_t dst_dev_ptr,
    uint32_t dst_pitch)
{
    if (!ptr || dmabuf_fd < 0 || width == 0 || height == 0 || !dst_dev_ptr) return -1;
    NexaEglCuda *c = (NexaEglCuda *)ptr;

    /* NVIDIA CUDA EGL interop accepts AR24/AB24 (4-channel 8-bit) reliably; some drivers
     * reject XR24/XB24 with CUDA_ERROR_INVALID_VALUE even though the memory layout is identical. */
    uint32_t try_fourccs[2] = { drm_fourcc, 0 };
    int n_try = 1;
    if (drm_fourcc == 0x34325258u /* XR24 */) {
        try_fourccs[1] = 0x34325241u; /* AR24 */
        n_try = 2;
    } else if (drm_fourcc == 0x34324258u /* XB24 */) {
        try_fourccs[1] = 0x34324241u; /* AB24 */
        n_try = 2;
    }

    if (g_ec.cuCtxPushCurrent(c->cu_ctx) != CUDA_SUCCESS) {
        return -3;
    }

    EGLImageKHR img = EGL_NO_IMAGE_KHR;
    CUgraphicsResource res = NULL;
    CUresult cr = (CUresult)1;

    for (int t = 0; t < n_try; t++) {
        EGLint attrs[20];
        int n = 0;
        attrs[n++] = EGL_WIDTH; attrs[n++] = (EGLint)width;
        attrs[n++] = EGL_HEIGHT; attrs[n++] = (EGLint)height;
        attrs[n++] = EGL_LINUX_DRM_FOURCC_EXT; attrs[n++] = (EGLint)try_fourccs[t];
        attrs[n++] = EGL_DMA_BUF_PLANE0_FD_EXT; attrs[n++] = dmabuf_fd;
        attrs[n++] = EGL_DMA_BUF_PLANE0_OFFSET_EXT; attrs[n++] = (EGLint)src_offset;
        attrs[n++] = EGL_DMA_BUF_PLANE0_PITCH_EXT; attrs[n++] = (EGLint)src_pitch;
        if (modifier != NEXA_DRM_FORMAT_MOD_INVALID) {
            attrs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT;
            attrs[n++] = (EGLint)(modifier & 0xffffffffu);
            attrs[n++] = EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT;
            attrs[n++] = (EGLint)((modifier >> 32) & 0xffffffffu);
        }
        attrs[n++] = EGL_NONE;

        img = g_ec.eglCreateImageKHR(
            c->egl_dpy, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
        if (img == EGL_NO_IMAGE_KHR) continue;

        cr = g_ec.cuGraphicsEGLRegisterImage(&res, img, CU_GRAPHICS_REGISTER_FLAGS_READ_ONLY);
        if (cr != CUDA_SUCCESS) {
            cr = g_ec.cuGraphicsEGLRegisterImage(&res, img, 0);
        }
        if (cr == CUDA_SUCCESS && res) {
            break;
        }
        g_ec.eglDestroyImageKHR(c->egl_dpy, img);
        img = EGL_NO_IMAGE_KHR;
        res = NULL;
    }

    if (img == EGL_NO_IMAGE_KHR || !res) {
        fprintf(stderr, "[nexa-media/dmabuf] cuGraphicsEGLRegisterImage failed: CUresult=%d\n", (int)cr);
        CUcontext popped = NULL;
        g_ec.cuCtxPopCurrent(&popped);
        return -4;
    }

    CUeglFrame frame;
    memset(&frame, 0, sizeof(frame));
    cr = g_ec.cuGraphicsResourceGetMappedEglFrame(&frame, res, 0, 0);
    int rc = 0;
    if (cr == CUDA_SUCCESS) {
        CUDA_MEMCPY2D cp;
        memset(&cp, 0, sizeof(cp));
        if (frame.frameType == CU_EGL_FRAME_TYPE_ARRAY) {
            cp.srcMemoryType = CU_MEMORYTYPE_ARRAY;
            cp.srcArray = frame.frame.pArray[0];
        } else {
            cp.srcMemoryType = CU_MEMORYTYPE_DEVICE;
            cp.srcDevice = (CUdeviceptr)(uintptr_t)frame.frame.pPitch[0];
            cp.srcPitch = frame.pitch;
        }
        cp.dstMemoryType = CU_MEMORYTYPE_DEVICE;
        cp.dstDevice = (CUdeviceptr)dst_dev_ptr;
        cp.dstPitch = dst_pitch;
        cp.WidthInBytes = (size_t)width * 4u;
        cp.Height = height;

        if (g_ec.cuMemcpy2D(&cp) != CUDA_SUCCESS || g_ec.cuCtxSynchronize() != CUDA_SUCCESS) {
            rc = -5;
        }
    } else {
        rc = -6;
    }

    g_ec.cuGraphicsUnregisterResource(res);
    CUcontext popped = NULL;
    g_ec.cuCtxPopCurrent(&popped);
    g_ec.eglDestroyImageKHR(c->egl_dpy, img);
    return rc;
}

/* 1-shot D->H readback for `nexa-web` idle 4:4:4 refiner or software fallback. */
int nexa_egl_cuda_download_bgra(
    void *ptr,
    uint64_t src_dev_ptr,
    uint32_t src_pitch,
    uint32_t width,
    uint32_t height,
    uint8_t *dst_host,
    uint32_t dst_stride)
{
    if (!ptr || !src_dev_ptr || !dst_host || width == 0 || height == 0 || dst_stride < width * 4u) {
        return -1;
    }
    NexaEglCuda *c = (NexaEglCuda *)ptr;
    if (g_ec.cuCtxPushCurrent(c->cu_ctx) != CUDA_SUCCESS) return -2;

    CUDA_MEMCPY2D cp;
    memset(&cp, 0, sizeof(cp));
    cp.srcMemoryType = CU_MEMORYTYPE_DEVICE;
    cp.srcDevice = (CUdeviceptr)src_dev_ptr;
    cp.srcPitch = src_pitch;
    cp.dstMemoryType = CU_MEMORYTYPE_HOST;
    cp.dstHost = dst_host;
    cp.dstPitch = dst_stride;
    cp.WidthInBytes = (size_t)width * 4u;
    cp.Height = height;

    CUresult cr = g_ec.cuMemcpy2D(&cp);
    CUcontext popped = NULL;
    g_ec.cuCtxPopCurrent(&popped);
    return (cr == CUDA_SUCCESS) ? 0 : (int)cr;
}
