#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "nvEncodeAPI.h"

typedef struct {
    HMODULE library;
    NV_ENCODE_API_FUNCTION_LIST api;
    void *session;
    NV_ENC_REGISTERED_PTR registered_input;
    NV_ENC_OUTPUT_PTR output;
    NV_ENC_CONFIG config;
    NV_ENC_INITIALIZE_PARAMS params;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t codec;
    bool av1_lab;
    bool target_quality;
    uint32_t average_qp;
    HANDLE completion;
    bool registered_event;
} NanoWinNvenc;

typedef void (*NanoWinNvencOutput)(void *, const uint8_t *, size_t);

enum {
    NANO_WIN_CODEC_H264 = 0,
    NANO_WIN_CODEC_HEVC = 1,
    NANO_WIN_CODEC_AV1 = 2,
};

static int fail(char *error, size_t len, const char *message, int code) {
    if (error && len > 0) {
        snprintf(error, len, "%s (%d)", message, code);
    }
    return -1;
}

static void rate_control(NanoWinNvenc *h, uint32_t bitrate) {
    NV_ENC_RC_PARAMS *rc = &h->config.rcParams;
    uint32_t fps = h->fps;
    if (fps == 0) {
        fps = 60;
    }
    if (h->target_quality) {
        // An average rate would make the driver spend it. Without one, a frame
        // stops growing at this quality and the bitrate is only a limit. H.264
        // and HEVC use a scale up to 51, AV1 up to 63.
        rc->rateControlMode = NV_ENC_PARAMS_RC_VBR;
        rc->averageBitRate = 0;
        rc->targetQuality = h->codec == NANO_WIN_CODEC_AV1    ? 25
                            : h->codec == NANO_WIN_CODEC_HEVC ? 20
                                                              : 19;
    } else {
        rc->rateControlMode = h->av1_lab ? NV_ENC_PARAMS_RC_CBR : NV_ENC_PARAMS_RC_VBR;
        rc->averageBitRate = bitrate;
    }
    rc->maxBitRate = bitrate;
    rc->vbvBufferSize = bitrate / fps + (bitrate % fps != 0 ? 1u : 0u);
    rc->vbvInitialDelay = rc->vbvBufferSize;
}

static int codec_guid(uint32_t codec, GUID *guid) {
    switch (codec) {
    case NANO_WIN_CODEC_H264:
        *guid = NV_ENC_CODEC_H264_GUID;
        return 0;
    case NANO_WIN_CODEC_HEVC:
        *guid = NV_ENC_CODEC_HEVC_GUID;
        return 0;
    case NANO_WIN_CODEC_AV1:
        *guid = NV_ENC_CODEC_AV1_GUID;
        return 0;
    default:
        return -1;
    }
}

static int supports_codec(NanoWinNvenc *h, GUID guid) {
    uint32_t count = 0;
    if (h->api.nvEncGetEncodeGUIDCount(h->session, &count) != NV_ENC_SUCCESS || count == 0 ||
        count > 64) {
        return 0;
    }
    GUID guids[64];
    uint32_t returned = 0;
    if (h->api.nvEncGetEncodeGUIDs(h->session, guids, count, &returned) != NV_ENC_SUCCESS) {
        return 0;
    }
    for (uint32_t i = 0; i < returned; i++) {
        if (memcmp(&guids[i], &guid, sizeof(guid)) == 0) {
            return 1;
        }
    }
    return 0;
}

static int get_cap(NanoWinNvenc *h, GUID encode_guid, NV_ENC_CAPS cap) {
    NV_ENC_CAPS_PARAM param;
    memset(&param, 0, sizeof(param));
    param.version = NV_ENC_CAPS_PARAM_VER;
    param.capsToQuery = cap;
    int value = 0;
    if (h->api.nvEncGetEncodeCaps(h->session, encode_guid, &param, &value) == NV_ENC_SUCCESS) {
        return value;
    }
    return 0;
}

void nanoctl_win_nvenc_close(NanoWinNvenc *h) {
    if (!h) {
        return;
    }
    if (h->session) {
        if (h->registered_event) {
            NV_ENC_EVENT_PARAMS event = {0};
            event.version = NV_ENC_EVENT_PARAMS_VER;
            event.completionEvent = h->completion;
            h->api.nvEncUnregisterAsyncEvent(h->session, &event);
        }
        if (h->output && h->api.nvEncDestroyBitstreamBuffer) {
            h->api.nvEncDestroyBitstreamBuffer(h->session, h->output);
        }
        if (h->registered_input && h->api.nvEncUnregisterResource) {
            h->api.nvEncUnregisterResource(h->session, h->registered_input);
        }
        if (h->api.nvEncDestroyEncoder) {
            h->api.nvEncDestroyEncoder(h->session);
        }
    }
    if (h->completion) CloseHandle(h->completion);
    if (h->library) {
        FreeLibrary(h->library);
    }
    free(h);
}

int nanoctl_win_nvenc_probe(void) {
    HMODULE lib = LoadLibraryW(L"nvEncodeAPI64.dll");
    if (!lib) {
        return 0;
    }
    typedef NVENCSTATUS(NVENCAPI * MaxVersion)(uint32_t *);
    MaxVersion max_version = (MaxVersion)GetProcAddress(lib, "NvEncodeAPIGetMaxSupportedVersion");
    uint32_t supported = 0;
    int ok = 0;
    if (max_version && max_version(&supported) == NV_ENC_SUCCESS &&
        supported >= ((NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION)) {
        ok = 1;
    }
    FreeLibrary(lib);
    return ok;
}

NanoWinNvenc *nanoctl_win_nvenc_open(
    void *d3d11_device,
    void *d3d11_texture,
    uint32_t codec,
    uint32_t h264_high,
    uint32_t width,
    uint32_t height,
    uint32_t bitrate,
    uint32_t fps,
    uint32_t quality,
    uint32_t av1_lab,
    uint32_t events,
    uint32_t full_color,
    uint32_t target_quality,
    char *error,
    size_t len
) {
    if (!d3d11_device || !d3d11_texture) {
        fail(error, len, "D3D11 device and input texture are required", 0);
        return NULL;
    }
    NanoWinNvenc *h = (NanoWinNvenc *)calloc(1, sizeof(*h));
    if (!h) {
        fail(error, len, "allocating Windows NVENC state failed", 0);
        return NULL;
    }
    h->width = width;
    h->height = height;
    h->fps = fps == 0 ? 60 : fps;
    h->codec = codec;
    h->av1_lab = codec == NANO_WIN_CODEC_AV1 && av1_lab;
    h->target_quality = target_quality != 0;

    h->library = LoadLibraryW(L"nvEncodeAPI64.dll");
    if (!h->library) {
        fail(error, len, "nvEncodeAPI64.dll is not installed", (int)GetLastError());
        goto failed;
    }

    typedef NVENCSTATUS(NVENCAPI * CreateApi)(NV_ENCODE_API_FUNCTION_LIST *);
    typedef NVENCSTATUS(NVENCAPI * MaxVersion)(uint32_t *);
    CreateApi create_api = (CreateApi)GetProcAddress(h->library, "NvEncodeAPICreateInstance");
    MaxVersion max_version =
        (MaxVersion)GetProcAddress(h->library, "NvEncodeAPIGetMaxSupportedVersion");
    if (!create_api || !max_version) {
        fail(error, len, "nvEncodeAPI64.dll is missing required entry points", 0);
        goto failed;
    }

    uint32_t supported = 0;
    NVENCSTATUS status = max_version(&supported);
    if (status != NV_ENC_SUCCESS ||
        supported < ((NVENCAPI_MAJOR_VERSION << 4) | NVENCAPI_MINOR_VERSION)) {
        fail(error, len, "NVIDIA driver NVENC version is older than 12.1", (int)supported);
        goto failed;
    }

    h->api.version = NV_ENCODE_API_FUNCTION_LIST_VER;
    status = create_api(&h->api);
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "NvEncodeAPICreateInstance failed", (int)status);
        goto failed;
    }

    GUID codec_id;
    if (codec_guid(codec, &codec_id) != 0) {
        fail(error, len, "unsupported NVENC codec", (int)codec);
        goto failed;
    }

    NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params;
    memset(&open_params, 0, sizeof(open_params));
    open_params.version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
    open_params.apiVersion = NVENCAPI_VERSION;
    open_params.device = d3d11_device;
    open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
    status = h->api.nvEncOpenEncodeSessionEx(&open_params, &h->session);
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "nvEncOpenEncodeSessionEx (D3D11) failed", (int)status);
        goto failed;
    }

    if (!supports_codec(h, codec_id)) {
        fail(error, len, "this NVIDIA GPU does not support the requested NVENC codec", (int)codec);
        goto failed;
    }

    if (full_color && (codec != NANO_WIN_CODEC_HEVC ||
                       !get_cap(h, codec_id, NV_ENC_CAPS_SUPPORT_YUV444_ENCODE))) {
        fail(error, len, "NVENC cannot encode 4:4:4 with this codec", (int)codec);
        goto failed;
    }

    int max_w = get_cap(h, codec_id, NV_ENC_CAPS_WIDTH_MAX);
    int max_h = get_cap(h, codec_id, NV_ENC_CAPS_HEIGHT_MAX);
    if ((max_w > 0 && (int)width > max_w) || (max_h > 0 && (int)height > max_h)) {
        fail(error, len, "requested resolution exceeds NVENC hardware maximum", 0);
        goto failed;
    }

    GUID preset = quality == 0 ? NV_ENC_PRESET_P1_GUID :
                  quality == 2 ? NV_ENC_PRESET_P4_GUID :
                                 NV_ENC_PRESET_P2_GUID;

    if (h->av1_lab) {
        preset = quality == 0 ? NV_ENC_PRESET_P2_GUID :
                 quality == 2 ? NV_ENC_PRESET_P4_GUID : NV_ENC_PRESET_P3_GUID;
    }

    NV_ENC_PRESET_CONFIG defaults;
    memset(&defaults, 0, sizeof(defaults));
    defaults.version = NV_ENC_PRESET_CONFIG_VER;
    defaults.presetCfg.version = NV_ENC_CONFIG_VER;
    status = h->api.nvEncGetEncodePresetConfigEx(
        h->session, codec_id, preset, NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY, &defaults
    );
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "nvEncGetEncodePresetConfigEx failed", (int)status);
        goto failed;
    }

    h->config = defaults.presetCfg;
    h->config.gopLength = NVENC_INFINITE_GOPLENGTH;
    h->config.frameIntervalP = 1;
    h->config.rcParams.enableLookahead = 0;
    h->config.rcParams.enableTemporalAQ = 0;
    h->config.rcParams.zeroReorderDelay = 1;
    h->config.rcParams.lowDelayKeyFrameScale = 1;
    h->config.rcParams.multiPass =
        quality == 2 ? NV_ENC_TWO_PASS_QUARTER_RESOLUTION : NV_ENC_MULTI_PASS_DISABLED;
    rate_control(h, bitrate);

    int multi_ref = get_cap(h, codec_id, NV_ENC_CAPS_SUPPORT_MULTIPLE_REF_FRAMES);
    uint32_t refs = multi_ref ? 4u : 1u;

    if (codec == NANO_WIN_CODEC_H264) {
        h->config.profileGUID =
            h264_high ? NV_ENC_H264_PROFILE_HIGH_GUID : NV_ENC_H264_PROFILE_BASELINE_GUID;
        NV_ENC_CONFIG_H264 *h264 = &h->config.encodeCodecConfig.h264Config;
        h264->idrPeriod = h->config.gopLength;
        h264->chromaFormatIDC = 1;
        h264->repeatSPSPPS = 1;
        h264->disableSPSPPS = 0;
        h264->entropyCodingMode = h264_high ? NV_ENC_H264_ENTROPY_CODING_MODE_CABAC
                                            : NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
        h264->maxNumRefFrames = refs;
        h264->h264VUIParameters.videoSignalTypePresentFlag = 1;
        h264->h264VUIParameters.videoFullRangeFlag = 0;
        h264->h264VUIParameters.colourDescriptionPresentFlag = 1;
        h264->h264VUIParameters.colourPrimaries = 1;
        h264->h264VUIParameters.transferCharacteristics = 13;
        h264->h264VUIParameters.colourMatrix = 6;
    } else if (codec == NANO_WIN_CODEC_HEVC) {
        h->config.profileGUID =
            full_color ? NV_ENC_HEVC_PROFILE_FREXT_GUID : NV_ENC_HEVC_PROFILE_MAIN_GUID;
        NV_ENC_CONFIG_HEVC *hevc = &h->config.encodeCodecConfig.hevcConfig;
        hevc->idrPeriod = h->config.gopLength;
        hevc->chromaFormatIDC = full_color ? 3 : 1;
        hevc->repeatSPSPPS = 1;
        hevc->disableSPSPPS = 0;
        hevc->maxNumRefFramesInDPB = refs;
        hevc->hevcVUIParameters.videoSignalTypePresentFlag = 1;
        hevc->hevcVUIParameters.videoFullRangeFlag = 0;
        hevc->hevcVUIParameters.colourDescriptionPresentFlag = 1;
        hevc->hevcVUIParameters.colourPrimaries = 1;
        hevc->hevcVUIParameters.transferCharacteristics = 13;
        hevc->hevcVUIParameters.colourMatrix = 6;
    } else if (codec == NANO_WIN_CODEC_AV1) {
        h->config.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
        NV_ENC_CONFIG_AV1 *av1 = &h->config.encodeCodecConfig.av1Config;
        if (h->av1_lab) {
            // Analyze this picture at quarter resolution without queuing future pictures.
            h->config.rcParams.multiPass = NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
            h->config.rcParams.enableAQ = 1;
            h->config.rcParams.aqStrength = 6;
            av1->enableBitstreamPadding = 0;
        }
        av1->idrPeriod = h->config.gopLength;
        av1->chromaFormatIDC = 1;
        av1->repeatSeqHdr = 1;
        av1->disableSeqHdr = 0;
        av1->outputAnnexBFormat = 0;
        av1->maxNumRefFramesInDPB = refs;
        av1->colorPrimaries = 1;
        av1->transferCharacteristics = 13;
        av1->matrixCoefficients = 6;
        av1->colorRange = 0;
    }

    memset(&h->params, 0, sizeof(h->params));
    h->params.version = NV_ENC_INITIALIZE_PARAMS_VER;
    h->params.encodeGUID = codec_id;
    h->params.presetGUID = preset;
    h->params.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
    h->params.encodeWidth = width;
    h->params.encodeHeight = height;
    h->params.darWidth = width;
    h->params.darHeight = height;
    h->params.frameRateNum = h->fps;
    h->params.frameRateDen = 1;
    h->params.enablePTD = 1;
    if (events && codec == NANO_WIN_CODEC_AV1) {
        if (!get_cap(h, codec_id, NV_ENC_CAPS_ASYNC_ENCODE_SUPPORT) ||
            !h->api.nvEncRegisterAsyncEvent || !h->api.nvEncUnregisterAsyncEvent) {
            fail(error, len, "NVENC completion events unsupported", 0);
            goto failed;
        }
        h->params.enableEncodeAsync = 1;
    }
    h->params.encodeConfig = &h->config;

    status = h->api.nvEncInitializeEncoder(h->session, &h->params);
    if (status != NV_ENC_SUCCESS && !h->av1_lab && h->config.rcParams.multiPass != NV_ENC_MULTI_PASS_DISABLED) {
        h->config.rcParams.multiPass = NV_ENC_MULTI_PASS_DISABLED;
        status = h->api.nvEncInitializeEncoder(h->session, &h->params);
    }
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "nvEncInitializeEncoder failed", (int)status);
        goto failed;
    }

    NV_ENC_REGISTER_RESOURCE reg;
    memset(&reg, 0, sizeof(reg));
    reg.version = NV_ENC_REGISTER_RESOURCE_VER;
    reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
    reg.width = width;
    reg.height = height;
    reg.resourceToRegister = d3d11_texture;
    // NVENC converts BGRA itself, with the matrix and range set above.
    reg.bufferFormat = full_color ? NV_ENC_BUFFER_FORMAT_ARGB : NV_ENC_BUFFER_FORMAT_NV12;
    reg.bufferUsage = NV_ENC_INPUT_IMAGE;
    status = h->api.nvEncRegisterResource(h->session, &reg);
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "nvEncRegisterResource (D3D11) failed", (int)status);
        goto failed;
    }
    h->registered_input = reg.registeredResource;

    NV_ENC_CREATE_BITSTREAM_BUFFER out_buf;
    memset(&out_buf, 0, sizeof(out_buf));
    out_buf.version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
    status = h->api.nvEncCreateBitstreamBuffer(h->session, &out_buf);
    if (status != NV_ENC_SUCCESS) {
        fail(error, len, "nvEncCreateBitstreamBuffer failed", (int)status);
        goto failed;
    }
    h->output = out_buf.bitstreamBuffer;
    if (h->params.enableEncodeAsync) {
        h->completion = CreateEventW(NULL, FALSE, FALSE, NULL);
        if (!h->completion) {
            fail(error, len, "CreateEventW failed", (int)GetLastError());
            goto failed;
        }
        NV_ENC_EVENT_PARAMS event = {0};
        event.version = NV_ENC_EVENT_PARAMS_VER;
        event.completionEvent = h->completion;
        status = h->api.nvEncRegisterAsyncEvent(h->session, &event);
        if (status != NV_ENC_SUCCESS) {
            fail(error, len, "nvEncRegisterAsyncEvent failed", (int)status);
            goto failed;
        }
        h->registered_event = true;
    }
    return h;

failed:
    nanoctl_win_nvenc_close(h);
    return NULL;
}

int nanoctl_win_nvenc_set_bitrate(NanoWinNvenc *h, uint32_t bitrate, char *error, size_t len) {
    if (!h || !h->session) {
        return fail(error, len, "NVENC session is not initialized", 0);
    }
    rate_control(h, bitrate);
    NV_ENC_RECONFIGURE_PARAMS reconfig;
    memset(&reconfig, 0, sizeof(reconfig));
    reconfig.version = NV_ENC_RECONFIGURE_PARAMS_VER;
    reconfig.reInitEncodeParams = h->params;
    reconfig.reInitEncodeParams.encodeConfig = &h->config;
    NVENCSTATUS status = h->api.nvEncReconfigureEncoder(h->session, &reconfig);
    if (status != NV_ENC_SUCCESS) {
        return fail(error, len, "nvEncReconfigureEncoder failed", (int)status);
    }
    return 0;
}

int nanoctl_win_nvenc_encode(
    NanoWinNvenc *h,
    uint64_t timestamp,
    int force_keyframe,
    NanoWinNvencOutput callback,
    void *user,
    char *error,
    size_t len
) {
    if (!h || !h->session || !h->registered_input || !h->output) {
        return fail(error, len, "NVENC session is not ready", 0);
    }

    NV_ENC_MAP_INPUT_RESOURCE mapped;
    memset(&mapped, 0, sizeof(mapped));
    mapped.version = NV_ENC_MAP_INPUT_RESOURCE_VER;
    mapped.registeredResource = h->registered_input;
    NVENCSTATUS status = h->api.nvEncMapInputResource(h->session, &mapped);
    if (status != NV_ENC_SUCCESS) {
        return fail(error, len, "nvEncMapInputResource failed", (int)status);
    }

    NV_ENC_PIC_PARAMS pic;
    memset(&pic, 0, sizeof(pic));
    pic.version = NV_ENC_PIC_PARAMS_VER;
    pic.inputWidth = h->width;
    pic.inputHeight = h->height;
    pic.inputBuffer = mapped.mappedResource;
    pic.outputBitstream = h->output;
    pic.completionEvent = h->completion;
    pic.bufferFmt = mapped.mappedBufferFmt;
    pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
    pic.inputTimeStamp = timestamp;
    if (force_keyframe) {
        pic.encodePicFlags = NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
    }

    status = h->api.nvEncEncodePicture(h->session, &pic);
    if (status != NV_ENC_SUCCESS) {
        h->api.nvEncUnmapInputResource(h->session, mapped.mappedResource);
        return fail(error, len, "nvEncEncodePicture failed", (int)status);
    }

    NV_ENC_LOCK_BITSTREAM lock;
    memset(&lock, 0, sizeof(lock));
    lock.version = NV_ENC_LOCK_BITSTREAM_VER;
    lock.outputBitstream = h->output;
    // Keep ownership of the mapped input until completion. The native owner
    // watchdog isolates a stalled driver without recycling a live surface.
    if (h->completion && WaitForSingleObject(h->completion, INFINITE) == WAIT_OBJECT_0) {
        lock.doNotWait = 1;
    }
    status = h->api.nvEncLockBitstream(h->session, &lock);
    if (lock.doNotWait && status == NV_ENC_ERR_LOCK_BUSY) {
        lock.doNotWait = 0;
        status = h->api.nvEncLockBitstream(h->session, &lock);
    }
    if (status != NV_ENC_SUCCESS) {
        h->api.nvEncUnmapInputResource(h->session, mapped.mappedResource);
        return fail(error, len, "nvEncLockBitstream failed", (int)status);
    }

    h->average_qp = lock.frameAvgQP;
    callback(user, (const uint8_t *)lock.bitstreamBufferPtr, (size_t)lock.bitstreamSizeInBytes);

    NVENCSTATUS unlock_status = h->api.nvEncUnlockBitstream(h->session, h->output);
    NVENCSTATUS unmap_status = h->api.nvEncUnmapInputResource(h->session, mapped.mappedResource);
    if (unlock_status != NV_ENC_SUCCESS) {
        return fail(error, len, "nvEncUnlockBitstream failed", (int)unlock_status);
    }
    if (unmap_status != NV_ENC_SUCCESS) {
        return fail(error, len, "nvEncUnmapInputResource failed", (int)unmap_status);
    }
    return 0;
}

uint32_t nanoctl_win_nvenc_average_qp(const NanoWinNvenc *h) {
    return h ? h->average_qp : 0;
}

uint64_t nanoctl_win_nvenc_thread_cycles(void) {
    ULONG64 cycles = 0;
    return QueryThreadCycleTime(GetCurrentThread(), &cycles) ? cycles : 0;
}
