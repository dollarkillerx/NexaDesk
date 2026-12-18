#define _GNU_SOURCE
#include <dlfcn.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "dynlink_cuda.h"
#include "nvEncodeAPI.h"

/*
 * Dynamic dlopen NVENC + CUDA shim for Linux (DETAILED_DESIGN.md §0, §6.5).
 * No compile-time or runtime link dependency on NVIDIA drivers.
 * Thread-safe across up to MAX_SESSIONS concurrent encoders via cuCtxPushCurrent/Pop.
 */

typedef CUresult (*p_cuInit)(unsigned int);
typedef CUresult (*p_cuDeviceGet)(CUdevice *, int);
typedef CUresult (*p_cuDeviceGetCount)(int *);
typedef CUresult (*p_cuDeviceGetPCIBusId)(char *, int, CUdevice);
typedef CUresult (*p_cuDeviceGetByPCIBusId)(CUdevice *, const char *);
typedef CUresult (*p_cuCtxCreate)(CUcontext *, unsigned int, CUdevice);
typedef CUresult (*p_cuCtxDestroy)(CUcontext);
typedef CUresult (*p_cuCtxPushCurrent)(CUcontext);
typedef CUresult (*p_cuCtxPopCurrent)(CUcontext *);
typedef CUresult (*p_cuMemAllocPitch)(CUdeviceptr *, size_t *, size_t, size_t, unsigned int);
typedef CUresult (*p_cuMemFree)(CUdeviceptr);
typedef CUresult (*p_cuMemcpy2D)(const CUDA_MEMCPY2D *);
typedef NVENCSTATUS (*p_NvEncodeAPICreateInstance)(NV_ENCODE_API_FUNCTION_LIST *);
typedef NVENCSTATUS (*p_NvEncodeAPIGetMaxSupportedVersion)(uint32_t *);

static pthread_mutex_t g_init_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_loaded = 0; /* 0 = untested, 1 = ok, -1 = unavailable */

static p_cuInit f_cuInit;
static p_cuDeviceGet f_cuDeviceGet;
static p_cuDeviceGetCount f_cuDeviceGetCount;
static p_cuDeviceGetPCIBusId f_cuDeviceGetPCIBusId;
static p_cuDeviceGetByPCIBusId f_cuDeviceGetByPCIBusId;
static p_cuCtxCreate f_cuCtxCreate;
static p_cuCtxDestroy f_cuCtxDestroy;
static p_cuCtxPushCurrent f_cuCtxPushCurrent;
static p_cuCtxPopCurrent f_cuCtxPopCurrent;
static p_cuMemAllocPitch f_cuMemAllocPitch;
static p_cuMemFree f_cuMemFree;
static p_cuMemcpy2D f_cuMemcpy2D;
static p_NvEncodeAPICreateInstance f_NvCreateInstance;
static p_NvEncodeAPIGetMaxSupportedVersion f_NvMaxVer;
static NV_ENCODE_API_FUNCTION_LIST g_nv;

static void *dlopen_any(const char *const *paths) {
    for (int i = 0; paths[i] != NULL; i++) {
        void *h = dlopen(paths[i], RTLD_NOW | RTLD_LOCAL);
        if (h) return h;
    }
    return NULL;
}

static int ensure_loaded(void) {
    pthread_mutex_lock(&g_init_mu);
    if (g_loaded != 0) {
        int r = g_loaded;
        pthread_mutex_unlock(&g_init_mu);
        return r == 1 ? 0 : -1;
    }

    /* Bare SONAMEs first so standard ld.so (RUNPATH / ld.so.cache) wins across distros;
     * /run/opengl-driver/lib fallback supports NixOS dev shells without addDriverRunpath. */
    static const char *const cuda_paths[] = {
        "libcuda.so.1",
        "/run/opengl-driver/lib/libcuda.so.1",
        "libcuda.so",
        NULL
    };
    static const char *const nvenc_paths[] = {
        "libnvidia-encode.so.1",
        "/run/opengl-driver/lib/libnvidia-encode.so.1",
        "libnvidia-encode.so",
        NULL
    };

    void *libcuda = dlopen_any(cuda_paths);
    void *libnvenc = dlopen_any(nvenc_paths);
    if (!libcuda || !libnvenc) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }

    f_cuInit = (p_cuInit)dlsym(libcuda, "cuInit");
    f_cuDeviceGet = (p_cuDeviceGet)dlsym(libcuda, "cuDeviceGet");
    f_cuDeviceGetCount = (p_cuDeviceGetCount)dlsym(libcuda, "cuDeviceGetCount");
    f_cuDeviceGetPCIBusId = (p_cuDeviceGetPCIBusId)dlsym(libcuda, "cuDeviceGetPCIBusId");
    f_cuDeviceGetByPCIBusId = (p_cuDeviceGetByPCIBusId)dlsym(libcuda, "cuDeviceGetByPCIBusId");
    f_cuCtxCreate = (p_cuCtxCreate)dlsym(libcuda, "cuCtxCreate_v2");
    f_cuCtxDestroy = (p_cuCtxDestroy)dlsym(libcuda, "cuCtxDestroy_v2");
    f_cuCtxPushCurrent = (p_cuCtxPushCurrent)dlsym(libcuda, "cuCtxPushCurrent_v2");
    f_cuCtxPopCurrent = (p_cuCtxPopCurrent)dlsym(libcuda, "cuCtxPopCurrent_v2");
    f_cuMemAllocPitch = (p_cuMemAllocPitch)dlsym(libcuda, "cuMemAllocPitch_v2");
    f_cuMemFree = (p_cuMemFree)dlsym(libcuda, "cuMemFree_v2");
    f_cuMemcpy2D = (p_cuMemcpy2D)dlsym(libcuda, "cuMemcpy2D_v2");
    f_NvCreateInstance = (p_NvEncodeAPICreateInstance)dlsym(libnvenc, "NvEncodeAPICreateInstance");
    f_NvMaxVer = (p_NvEncodeAPIGetMaxSupportedVersion)dlsym(libnvenc, "NvEncodeAPIGetMaxSupportedVersion");

    if (!f_cuInit || !f_cuDeviceGet || !f_cuCtxCreate || !f_cuCtxDestroy ||
        !f_cuCtxPushCurrent || !f_cuCtxPopCurrent || !f_cuMemAllocPitch ||
        !f_cuMemFree || !f_cuMemcpy2D || !f_NvCreateInstance || !f_NvMaxVer) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }

    uint32_t max_ver = 0;
    if (f_NvMaxVer(&max_ver) != NV_ENC_SUCCESS) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }
    uint32_t req_ver = (NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION;
    if (max_ver < req_ver) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }

    if (f_cuInit(0) != CUDA_SUCCESS) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }

    memset(&g_nv, 0, sizeof(g_nv));
    g_nv.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    if (f_NvCreateInstance(&g_nv) != NV_ENC_SUCCESS) {
        g_loaded = -1;
        pthread_mutex_unlock(&g_init_mu);
        return -1;
    }

    g_loaded = 1;
    pthread_mutex_unlock(&g_init_mu);
    return 0;
}

typedef struct NexaNvenc {
    CUcontext cu_ctx;
    void *enc;
    CUdeviceptr dev_ptr;
    size_t pitch;
    NV_ENC_REGISTERED_PTR reg;
    NV_ENC_OUTPUT_PTR bs;
    NV_ENC_INITIALIZE_PARAMS init_p;
    NV_ENC_CONFIG cfg;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    int is_game;
    int has_rfi;
    int has_intra_refresh;
    int has_uploaded_full;
} NexaNvenc;

int nexa_nvenc_available(void) {
    return ensure_loaded() == 0 ? 1 : 0;
}

typedef struct CudaDevEntry {
    CUdevice dev;
    char pci[32];
} CudaDevEntry;

static int cmp_cuda_dev_pci(const void *a, const void *b) {
    const CudaDevEntry *ea = (const CudaDevEntry *)a;
    const CudaDevEntry *eb = (const CudaDevEntry *)b;
    return strcmp(ea->pci, eb->pci);
}

static NexaNvenc *open_on_cuda_device(
    CUdevice dev,
    const char *pci_id,
    int codec,
    int yuv444,
    int mode,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    int *out_rfi,
    int *out_status,
    char *out_pci_buf,
    size_t out_pci_cap
);

/* codec: 1 = H264, 2 = HEVC. yuv444: 0 or 1. mode: 0 = Office, 1 = Balanced, 2 = Game.
 * If preferred_pci is non-empty and strict_pci != 0, only that CUDA device is tried.
 * If strict_pci == 0, tries preferred_pci first (when given), then all CUDA devices sorted
 * by PCI bus ID so multi-GPU & Optimus/llvmpipe hosts reliably find an NVENC-capable GPU. */
NexaNvenc *nexa_nvenc_open_pci(
    const char *preferred_pci,
    int strict_pci,
    int codec,
    int yuv444,
    int mode,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    int *out_rfi,
    int *out_status,
    char *out_pci_buf,
    size_t out_pci_cap
) {
    if (out_rfi) *out_rfi = 0;
    if (out_status) *out_status = -1;
    if (out_pci_buf && out_pci_cap > 0) out_pci_buf[0] = '\0';
    if (ensure_loaded() != 0) return NULL;
    if (codec != 1 && codec != 2) return NULL;
    if (width < 64 || height < 64 || width > 16384 || height > 16384 || fps == 0 || bitrate_bps == 0) {
        return NULL;
    }

    if (preferred_pci && preferred_pci[0] != '\0' && f_cuDeviceGetByPCIBusId) {
        CUdevice dev = 0;
        if (f_cuDeviceGetByPCIBusId(&dev, preferred_pci) == CUDA_SUCCESS) {
            char resolved_pci[32] = {0};
            if (f_cuDeviceGetPCIBusId) {
                f_cuDeviceGetPCIBusId(resolved_pci, (int)sizeof(resolved_pci), dev);
            }
            const char *id_str = resolved_pci[0] ? resolved_pci : preferred_pci;
            NexaNvenc *s = open_on_cuda_device(
                dev, id_str, codec, yuv444, mode, width, height, fps, bitrate_bps,
                out_rfi, out_status, out_pci_buf, out_pci_cap
            );
            if (s || strict_pci) return s;
        } else if (strict_pci) {
            return NULL;
        }
    } else if (strict_pci) {
        return NULL;
    }

    int count = 0;
    if (!f_cuDeviceGetCount || f_cuDeviceGetCount(&count) != CUDA_SUCCESS || count <= 0) {
        CUdevice dev = 0;
        if (f_cuDeviceGet(&dev, 0) != CUDA_SUCCESS) return NULL;
        return open_on_cuda_device(
            dev, "", codec, yuv444, mode, width, height, fps, bitrate_bps,
            out_rfi, out_status, out_pci_buf, out_pci_cap
        );
    }
    if (count > 16) count = 16;
    CudaDevEntry devs[16];
    int n = 0;
    for (int i = 0; i < count; i++) {
        CUdevice d = 0;
        if (f_cuDeviceGet(&d, i) != CUDA_SUCCESS) continue;
        devs[n].dev = d;
        devs[n].pci[0] = '\0';
        if (f_cuDeviceGetPCIBusId) {
            f_cuDeviceGetPCIBusId(devs[n].pci, (int)sizeof(devs[n].pci), d);
        }
        n++;
    }
    if (n > 1) {
        qsort(devs, (size_t)n, sizeof(CudaDevEntry), cmp_cuda_dev_pci);
    }
    for (int i = 0; i < n; i++) {
        NexaNvenc *s = open_on_cuda_device(
            devs[i].dev, devs[i].pci, codec, yuv444, mode, width, height, fps, bitrate_bps,
            out_rfi, out_status, out_pci_buf, out_pci_cap
        );
        if (s) return s;
    }
    return NULL;
}

NexaNvenc *nexa_nvenc_open(
    int codec,
    int yuv444,
    int mode,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    int *out_rfi,
    int *out_status
) {
    return nexa_nvenc_open_pci(
        NULL, 0, codec, yuv444, mode, width, height, fps, bitrate_bps,
        out_rfi, out_status, NULL, 0
    );
}

static NexaNvenc *open_on_cuda_device(
    CUdevice dev,
    const char *pci_id,
    int codec,
    int yuv444,
    int mode,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    int *out_rfi,
    int *out_status,
    char *out_pci_buf,
    size_t out_pci_cap
) {
    GUID codec_guid = (codec == 2) ? NV_ENC_CODEC_HEVC_GUID : NV_ENC_CODEC_H264_GUID;
    width &= ~1u;
    height &= ~1u;

    CUcontext ctx = NULL;
    if (f_cuCtxCreate(&ctx, 0, dev) != CUDA_SUCCESS) return NULL;
    if (out_pci_buf && out_pci_cap > 0 && pci_id) {
        snprintf(out_pci_buf, out_pci_cap, "%s", pci_id);
    }

    NexaNvenc *s = (NexaNvenc *)calloc(1, sizeof(NexaNvenc));
    if (!s) {
        f_cuCtxDestroy(ctx);
        return NULL;
    }
    s->cu_ctx = ctx;
    s->width = width;
    s->height = height;
    s->fps = fps;
    s->is_game = (mode == 2);

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_p;
    memset(&open_p, 0, sizeof(open_p));
    open_p.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open_p.deviceType = NV_ENC_DEVICE_TYPE_CUDA;
    open_p.device = ctx;
    open_p.apiVersion = NVENCAPI_VERSION;

    NVENCSTATUS st = g_nv.nvEncOpenEncodeSessionEx(&open_p, &s->enc);
    if (st != NV_ENC_SUCCESS) {
        if (out_status) *out_status = (int)st;
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }

    NV_ENC_CAPS_PARAM cap_p;
    memset(&cap_p, 0, sizeof(cap_p));
    cap_p.version = NV_ENC_CAPS_PARAM_VER;
    cap_p.capsToQuery = NV_ENC_CAPS_SUPPORT_REF_PIC_INVALIDATION;
    int rfi_cap = 0;
    g_nv.nvEncGetEncodeCaps(s->enc, codec_guid, &cap_p, &rfi_cap);
    s->has_rfi = rfi_cap > 0 ? 1 : 0;

    if (yuv444) {
        cap_p.capsToQuery = NV_ENC_CAPS_SUPPORT_YUV444_ENCODE;
        int y444 = 0;
        g_nv.nvEncGetEncodeCaps(s->enc, codec_guid, &cap_p, &y444);
        if (y444 <= 0) {
            if (out_status) *out_status = (int)NV_ENC_ERR_UNSUPPORTED_PARAM;
            g_nv.nvEncDestroyEncoder(s->enc);
            f_cuCtxDestroy(ctx);
            free(s);
            return NULL;
        }
    }

    GUID preset_guid = s->is_game ? NV_ENC_PRESET_P1_GUID : NV_ENC_PRESET_P4_GUID;
    NV_ENC_TUNING_INFO tuning = s->is_game
        ? NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY
        : NV_ENC_TUNING_INFO_LOW_LATENCY;

    NV_ENC_PRESET_CONFIG preset_cfg;
    memset(&preset_cfg, 0, sizeof(preset_cfg));
    preset_cfg.version = NV_ENC_PRESET_CONFIG_VER;
    preset_cfg.presetCfg.version = NV_ENC_CONFIG_VER;
    st = g_nv.nvEncGetEncodePresetConfigEx(s->enc, codec_guid, preset_guid, tuning, &preset_cfg);
    if (st != NV_ENC_SUCCESS) {
        if (out_status) *out_status = (int)st;
        g_nv.nvEncDestroyEncoder(s->enc);
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }

    s->cfg = preset_cfg.presetCfg;
    s->cfg.version = NV_ENC_CONFIG_VER;
    s->cfg.gopLength = NVENC_INFINITE_GOPLENGTH;
    s->cfg.frameIntervalP = 1;
    s->cfg.rcParams.rateControlMode = NV_ENC_PARAMS_RC_CBR;
    s->cfg.rcParams.averageBitRate = bitrate_bps;
    s->cfg.rcParams.maxBitRate = bitrate_bps;
    uint32_t vbv = s->is_game
        ? (bitrate_bps / fps)
        : (uint32_t)((uint64_t)bitrate_bps * 3 / (2 * fps));
    if (vbv < 65536) vbv = 65536;
    s->cfg.rcParams.vbvBufferSize = vbv;
    s->cfg.rcParams.vbvInitialDelay = vbv;
    s->cfg.rcParams.enableAQ = s->is_game ? 0 : 1;
    s->cfg.rcParams.zeroReorderDelay = 1;

    if (codec == 1) {
        s->cfg.profileGUID = yuv444
            ? NV_ENC_H264_PROFILE_HIGH_444_GUID
            : NV_ENC_H264_PROFILE_HIGH_GUID;
        s->cfg.encodeCodecConfig.h264Config.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        s->cfg.encodeCodecConfig.h264Config.repeatSPSPPS = 1;
        s->cfg.encodeCodecConfig.h264Config.maxNumRefFrames = s->is_game ? 8 : 4;
        s->cfg.encodeCodecConfig.h264Config.chromaFormatIDC = yuv444 ? 3 : 1;
        if (!s->has_rfi) {
            s->cfg.encodeCodecConfig.h264Config.enableIntraRefresh = 1;
            s->cfg.encodeCodecConfig.h264Config.intraRefreshPeriod = fps * 2;
            s->cfg.encodeCodecConfig.h264Config.intraRefreshCnt = 15;
            s->has_intra_refresh = 1;
        }
    } else {
        s->cfg.profileGUID = yuv444
            ? NV_ENC_HEVC_PROFILE_FREXT_GUID
            : NV_ENC_HEVC_PROFILE_MAIN_GUID;
        s->cfg.encodeCodecConfig.hevcConfig.idrPeriod = NVENC_INFINITE_GOPLENGTH;
        s->cfg.encodeCodecConfig.hevcConfig.repeatSPSPPS = 1;
        s->cfg.encodeCodecConfig.hevcConfig.maxNumRefFramesInDPB = s->is_game ? 8 : 4;
        s->cfg.encodeCodecConfig.hevcConfig.chromaFormatIDC = yuv444 ? 3 : 1;
        if (!s->has_rfi) {
            s->cfg.encodeCodecConfig.hevcConfig.enableIntraRefresh = 1;
            s->cfg.encodeCodecConfig.hevcConfig.intraRefreshPeriod = fps * 2;
            s->cfg.encodeCodecConfig.hevcConfig.intraRefreshCnt = 15;
            s->has_intra_refresh = 1;
        }
    }

    memset(&s->init_p, 0, sizeof(s->init_p));
    s->init_p.version = NV_ENC_INITIALIZE_PARAMS_VER;
    s->init_p.encodeGUID = codec_guid;
    s->init_p.presetGUID = preset_guid;
    s->init_p.tuningInfo = tuning;
    s->init_p.encodeWidth = width;
    s->init_p.encodeHeight = height;
    s->init_p.darWidth = width;
    s->init_p.darHeight = height;
    s->init_p.frameRateNum = fps;
    s->init_p.frameRateDen = 1;
    s->init_p.enablePTD = 1;
    s->init_p.enableEncodeAsync = 0;
    s->init_p.encodeConfig = &s->cfg;

    st = g_nv.nvEncInitializeEncoder(s->enc, &s->init_p);
    if (st != NV_ENC_SUCCESS) {
        if (out_status) *out_status = (int)st;
        g_nv.nvEncDestroyEncoder(s->enc);
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }

    if (f_cuMemAllocPitch(&s->dev_ptr, &s->pitch, (size_t)width * 4, height, 16) != CUDA_SUCCESS) {
        if (out_status) *out_status = -2;
        g_nv.nvEncDestroyEncoder(s->enc);
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }

    NV_ENC_REGISTER_RESOURCE reg;
    memset(&reg, 0, sizeof(reg));
    reg.version = NV_ENC_REGISTER_RESOURCE_VER;
    reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_CUDADEVICEPTR;
    reg.width = width;
    reg.height = height;
    reg.pitch = (uint32_t)s->pitch;
    reg.resourceToRegister = (void *)s->dev_ptr;
    reg.bufferFormat = NV_ENC_BUFFER_FORMAT_ARGB;
    reg.bufferUsage = NV_ENC_INPUT_IMAGE;
    st = g_nv.nvEncRegisterResource(s->enc, &reg);
    if (st != NV_ENC_SUCCESS) {
        if (out_status) *out_status = (int)st;
        f_cuMemFree(s->dev_ptr);
        g_nv.nvEncDestroyEncoder(s->enc);
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }
    s->reg = reg.registeredResource;

    NV_ENC_CREATE_BITSTREAM_BUFFER bs;
    memset(&bs, 0, sizeof(bs));
    bs.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    st = g_nv.nvEncCreateBitstreamBuffer(s->enc, &bs);
    if (st != NV_ENC_SUCCESS) {
        if (out_status) *out_status = (int)st;
        g_nv.nvEncUnregisterResource(s->enc, s->reg);
        f_cuMemFree(s->dev_ptr);
        g_nv.nvEncDestroyEncoder(s->enc);
        f_cuCtxDestroy(ctx);
        free(s);
        return NULL;
    }
    s->bs = bs.bitstreamBuffer;

    CUcontext popped = NULL;
    f_cuCtxPopCurrent(&popped);

    if (out_rfi) *out_rfi = s->has_rfi;
    if (out_status) *out_status = 0;
    return s;
}

static int encode_loaded_device_surface(
    NexaNvenc *s,
    uint32_t frame_id,
    int force_idr,
    uint8_t *out_buf,
    uint32_t out_cap,
    uint32_t *out_len,
    int *out_key
) {
    NV_ENC_MAP_INPUT_RESOURCE map;
    memset(&map, 0, sizeof(map));
    map.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
    map.registeredResource = s->reg;
    NVENCSTATUS st = g_nv.nvEncMapInputResource(s->enc, &map);
    if (st != NV_ENC_SUCCESS) {
        return (int)st;
    }

    NV_ENC_PIC_PARAMS pic;
    memset(&pic, 0, sizeof(pic));
    pic.version = NV_ENC_PIC_PARAMS_VER;
    pic.inputWidth = s->width;
    pic.inputHeight = s->height;
    pic.inputPitch = (uint32_t)s->pitch;
    pic.inputBuffer = map.mappedResource;
    pic.outputBitstream = s->bs;
    pic.bufferFmt = map.mappedBufferFmt;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
    pic.inputTimeStamp = (uint64_t)frame_id;
    if (force_idr) {
        pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
    }

    st = g_nv.nvEncEncodePicture(s->enc, &pic);
    if (st != NV_ENC_SUCCESS) {
        g_nv.nvEncUnmapInputResource(s->enc, map.mappedResource);
        return (int)st;
    }

    NV_ENC_LOCK_BITSTREAM lock;
    memset(&lock, 0, sizeof(lock));
    lock.version = NV_ENC_LOCK_BITSTREAM_VER;
    lock.outputBitstream = s->bs;
    st = g_nv.nvEncLockBitstream(s->enc, &lock);
    if (st != NV_ENC_SUCCESS) {
        g_nv.nvEncUnmapInputResource(s->enc, map.mappedResource);
        return (int)st;
    }

    uint32_t sz = lock.bitstreamSizeInBytes;
    int key = (lock.pictureType == NV_ENC_PIC_TYPE_IDR || lock.pictureType == NV_ENC_PIC_TYPE_I) ? 1 : 0;
    int rc = 0;
    if (sz <= out_cap) {
        memcpy(out_buf, lock.bitstreamBufferPtr, sz);
        *out_len = sz;
        *out_key = key;
    } else {
        *out_len = sz;
        rc = -12;
    }

    g_nv.nvEncUnlockBitstream(s->enc, s->bs);
    g_nv.nvEncUnmapInputResource(s->enc, map.mappedResource);
    return rc;
}

int nexa_nvenc_encode_bgra(
    NexaNvenc *s,
    const uint8_t *bgra,
    uint32_t stride,
    uint32_t dirty_y,
    uint32_t dirty_h,
    uint32_t frame_id,
    int force_idr,
    uint8_t *out_buf,
    uint32_t out_cap,
    uint32_t *out_len,
    int *out_key
) {
    if (!s || !bgra || !out_buf || !out_len || !out_key) return -1;
    if (stride < s->width * 4u) return -2;
    *out_len = 0;
    *out_key = 0;

    if (f_cuCtxPushCurrent(s->cu_ctx) != CUDA_SUCCESS) return -10;

    /* Force full-frame upload on first frame or on IDR/recovery so GPU surface never
     * retains stale pixels after dropped damage or reference invalidation. */
    uint32_t copy_y = 0;
    uint32_t copy_h = s->height;
    if (s->has_uploaded_full && !force_idr && dirty_h > 0 && dirty_y < s->height) {
        copy_y = dirty_y;
        copy_h = dirty_h;
        if (copy_y > s->height - copy_h) copy_h = s->height - copy_y;
    }

    CUDA_MEMCPY2D cp;
    memset(&cp, 0, sizeof(cp));
    cp.srcMemoryType = CU_MEMORYTYPE_HOST;
    cp.srcHost = bgra + (size_t)copy_y * stride;
    cp.srcPitch = stride;
    cp.dstMemoryType = CU_MEMORYTYPE_DEVICE;
    cp.dstDevice = s->dev_ptr + (CUdeviceptr)((size_t)copy_y * s->pitch);
    cp.dstPitch = s->pitch;
    cp.WidthInBytes = (size_t)s->width * 4;
    cp.Height = copy_h;

    if (f_cuMemcpy2D(&cp) != CUDA_SUCCESS) {
        CUcontext popped = NULL;
        f_cuCtxPopCurrent(&popped);
        return -11;
    }
    if (copy_y == 0 && copy_h == s->height) {
        s->has_uploaded_full = 1;
    }

    int rc = encode_loaded_device_surface(s, frame_id, force_idr, out_buf, out_cap, out_len, out_key);
    CUcontext popped = NULL;
    f_cuCtxPopCurrent(&popped);
    return rc;
}

/*
 * Zero-copy GPU-to-GPU encode path from an owned CUDA BGRA surface (`OwnedCudaSurface`).
 * Always performs a full-frame device-to-device copy (dirty-row partial upload is dropped
 * on the GPU zero-copy path).
 */
int nexa_nvenc_encode_cuda_ptr(
    NexaNvenc *s,
    uint64_t src_dev_ptr,
    uint32_t src_pitch,
    uint32_t frame_id,
    int force_idr,
    uint8_t *out_buf,
    uint32_t out_cap,
    uint32_t *out_len,
    int *out_key
) {
    if (!s || !src_dev_ptr || !out_buf || !out_len || !out_key) return -1;
    if (src_pitch < s->width * 4u) return -2;
    *out_len = 0;
    *out_key = 0;

    if (f_cuCtxPushCurrent(s->cu_ctx) != CUDA_SUCCESS) return -10;

    CUDA_MEMCPY2D cp;
    memset(&cp, 0, sizeof(cp));
    cp.srcMemoryType = CU_MEMORYTYPE_DEVICE;
    cp.srcDevice = (CUdeviceptr)src_dev_ptr;
    cp.srcPitch = src_pitch;
    cp.dstMemoryType = CU_MEMORYTYPE_DEVICE;
    cp.dstDevice = s->dev_ptr;
    cp.dstPitch = s->pitch;
    cp.WidthInBytes = (size_t)s->width * 4;
    cp.Height = s->height;

    if (f_cuMemcpy2D(&cp) != CUDA_SUCCESS) {
        CUcontext popped = NULL;
        f_cuCtxPopCurrent(&popped);
        return -11;
    }
    s->has_uploaded_full = 1;

    int rc = encode_loaded_device_surface(s, frame_id, force_idr, out_buf, out_cap, out_len, out_key);
    CUcontext popped = NULL;
    f_cuCtxPopCurrent(&popped);
    return rc;
}

int nexa_nvenc_set_bitrate(NexaNvenc *s, uint32_t bitrate_bps) {
    if (!s || bitrate_bps == 0) return -1;
    if (f_cuCtxPushCurrent(s->cu_ctx) != CUDA_SUCCESS) return -10;

    s->cfg.rcParams.averageBitRate = bitrate_bps;
    s->cfg.rcParams.maxBitRate = bitrate_bps;
    uint32_t vbv = s->is_game
        ? (bitrate_bps / s->fps)
        : (uint32_t)((uint64_t)bitrate_bps * 3 / (2 * s->fps));
    if (vbv < 65536) vbv = 65536;
    s->cfg.rcParams.vbvBufferSize = vbv;
    s->cfg.rcParams.vbvInitialDelay = vbv;

    NV_ENC_RECONFIGURE_PARAMS rec;
    memset(&rec, 0, sizeof(rec));
    rec.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    rec.reInitEncodeParams = s->init_p;
    rec.reInitEncodeParams.encodeConfig = &s->cfg;
    NVENCSTATUS st = g_nv.nvEncReconfigureEncoder(s->enc, &rec);

    CUcontext popped = NULL;
    f_cuCtxPopCurrent(&popped);
    return (int)st;
}

int nexa_nvenc_invalidate_ref(NexaNvenc *s, uint32_t first_lost) {
    if (!s || !s->has_rfi) return -1;
    if (f_cuCtxPushCurrent(s->cu_ctx) != CUDA_SUCCESS) return -10;
    NVENCSTATUS st = g_nv.nvEncInvalidateRefFrames(s->enc, (uint64_t)first_lost);
    CUcontext popped = NULL;
    f_cuCtxPopCurrent(&popped);
    return (int)st;
}

void nexa_nvenc_close(NexaNvenc *s) {
    if (!s) return;
    if (f_cuCtxPushCurrent(s->cu_ctx) == CUDA_SUCCESS) {
        if (s->bs) g_nv.nvEncDestroyBitstreamBuffer(s->enc, s->bs);
        if (s->reg) g_nv.nvEncUnregisterResource(s->enc, s->reg);
        if (s->dev_ptr) f_cuMemFree(s->dev_ptr);
        if (s->enc) g_nv.nvEncDestroyEncoder(s->enc);
        CUcontext popped = NULL;
        f_cuCtxPopCurrent(&popped);
    }
    if (s->cu_ctx) f_cuCtxDestroy(s->cu_ctx);
    free(s);
}
