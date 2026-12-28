// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only
#include "frame.h"
#include <IOKit/IOKitLib.h>
#include <VideoToolbox/VideoToolbox.h>
#include <pthread.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>

typedef struct {
    VTDecompressionSessionRef vt;
    CMVideoFormatDescriptionRef format;
} Decoder;

static void receive(void *ctx, void *frame, OSStatus status, VTDecodeInfoFlags flags,
                    CVImageBufferRef image, CMTime pts, CMTime duration) {
    (void)ctx; (void)flags; (void)pts; (void)duration;
    if (!status && image && frame) {
        CVPixelBufferRef *dst = frame;
        if (*dst) CVPixelBufferRelease(*dst);
        *dst = CVPixelBufferRetain(image);
    }
}

static CFDictionaryRef attribute(CFStringRef key, CFTypeRef value) {
    return CFDictionaryCreate(NULL, (const void **)&key, (const void **)&value, 1,
                              &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
}

static int h264_available;

static void check_device(void) {
    // A VirtualMac can expose a paravirtual Metal GPU without the Apple
    // video decoder. Avoid entering the native decoder in such a guest,
    // including when the helper itself runs under Rosetta. Physical Intel
    // Macs use other providers and must not require an AppleAVD service.
    char model[128] = {0};
    size_t size = sizeof(model);
    if (sysctlbyname("hw.model", model, &size, NULL, 0) == 0 &&
        strncmp(model, "VirtualMac", sizeof("VirtualMac") - 1) == 0) {
        io_service_t avd = IOServiceGetMatchingService(MACH_PORT_NULL, IOServiceMatching("AppleAVD"));
        if (!avd) return;
        IOObjectRelease(avd);
    }
    h264_available = VTIsHardwareDecodeSupported(kCMVideoCodecType_H264);
}

void ot_close(void *raw) {
    Decoder *d = raw;
    if (!d) return;
    if (d->vt) {
        VTDecompressionSessionInvalidate(d->vt);
        CFRelease(d->vt);
    }
    if (d->format) CFRelease(d->format);
    free(d);
}

void *ot_open(int codec, uint32_t width, uint32_t height, const uint8_t *sps,
              size_t ns, const uint8_t *pps, size_t np) {
    (void)width; (void)height;
    static pthread_once_t once = PTHREAD_ONCE_INIT;
    if (codec != 1 || !ns || !np) return NULL;
    pthread_once(&once, check_device);
    if (!h264_available) return NULL;
    Decoder *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    const uint8_t *sets[] = { sps, pps };
    const size_t lengths[] = { ns, np };
    if (CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL, 2, sets, lengths, 4, &d->format)) {
        ot_close(d);
        return NULL;
    }
    CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(d->format);
    if (size.width <= 0 || size.height <= 0 || (uint64_t)size.width * size.height > 33554432) {
        ot_close(d);
        return NULL;
    }
    CFDictionaryRef spec = attribute(kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder, kCFBooleanTrue);
    // Do not force an RGB conversion or rewrite the stream's range.
    CFDictionaryRef empty = CFDictionaryCreate(NULL,NULL,NULL,0,NULL,NULL);
    CFDictionaryRef attrs = empty ? attribute(kCVPixelBufferIOSurfacePropertiesKey,empty) : NULL;
    VTDecompressionOutputCallbackRecord callback = { receive, NULL };
    OSStatus err = spec && attrs
        ? VTDecompressionSessionCreate(NULL,d->format,spec,attrs,&callback,&d->vt)
        : kVTAllocationFailedErr;
    if (attrs) CFRelease(attrs);
    if (empty) CFRelease(empty);
    if (spec) CFRelease(spec);
    if (err || !d->vt) { ot_close(d); return NULL; }
    CFTypeRef hardware = NULL;
    err = VTSessionCopyProperty(d->vt, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                                NULL, &hardware);
    int active = !err && hardware && CFEqual(hardware, kCFBooleanTrue);
    if (hardware) CFRelease(hardware);
    if (!active) { ot_close(d); return NULL; }
    VTSessionSetProperty(d->vt, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    return d;
}

int ot_supported(int codec) {
    // Probe actual hardware-only session creation with baseline H.264
    // parameter sets (128x128, 4:2:0). No pixels or stream state are shared
    // with the real decoder. Transient session failures are not cached.
    static const uint8_t sps[] = {
        103, 66, 192, 11, 218, 8, 17, 176, 17, 0, 0, 3, 0, 1, 0, 0, 3, 0, 60, 143, 20, 42, 160
    };
    static const uint8_t pps[] = {104, 206, 15, 200};
    void *session = ot_open(codec, 128, 128, sps, sizeof(sps), pps, sizeof(pps));
    if (!session) return 0;
    ot_close(session);
    return 1;
}

int ot_submit(void *raw, const uint8_t *data, size_t len, ot_frame *out) {
    Decoder *d = raw;
    CMBlockBufferRef block = NULL;
    CMSampleBufferRef sample = NULL;
    CVPixelBufferRef result = NULL;
    // CoreMedia owns the compressed storage even if VT internally retains a sample.
    OSStatus err = CMBlockBufferCreateWithMemoryBlock(NULL, NULL, len, NULL, NULL, 0, len, 0, &block);
    if (!err) err = CMBlockBufferReplaceDataBytes(data, block, 0, len);
    if (!err) err = CMSampleBufferCreateReady(NULL, block, d->format, 1, 0, NULL, 1, &len, &sample);
    // No temporal processing or asynchronous flag: callback scope is one access
    // unit. RDP drives this on a bounded worker, not the connection task.
    if (!err) err = VTDecompressionSessionDecodeFrame(d->vt, sample, 0, &result, NULL);
    if (sample) CFRelease(sample);
    if (block) CFRelease(block);
    if (err || !result) goto fail;
    OSType format = CVPixelBufferGetPixelFormatType(result);
    if ((format != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange &&
         format != kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) ||
        CVPixelBufferGetPlaneCount(result) != 2) goto fail;
    out->owner = result;
    out->width = (uint32_t)CVPixelBufferGetWidth(result);
    out->height = (uint32_t)CVPixelBufferGetHeight(result);
    out->full_range = format == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange;
    CFTypeRef matrix = CVBufferCopyAttachment(result,kCVImageBufferYCbCrMatrixKey,NULL);
    out->bt709 = matrix && CFEqual(matrix,kCVImageBufferYCbCrMatrix_ITU_R_709_2);
    if (matrix) CFRelease(matrix);
    return 1;
fail:
    if (result) CFRelease(result);
    return 0;
}

int ot_map(ot_frame *frame) {
    CVPixelBufferRef b = frame->owner;
    if (CVPixelBufferLockBaseAddress(b,kCVPixelBufferLock_ReadOnly)) return 0;
    frame->y = CVPixelBufferGetBaseAddressOfPlane(b,0);
    frame->uv = CVPixelBufferGetBaseAddressOfPlane(b,1);
    frame->y_pitch = CVPixelBufferGetBytesPerRowOfPlane(b,0);
    frame->uv_pitch = CVPixelBufferGetBytesPerRowOfPlane(b,1);
    return 1;
}
void ot_unmap(ot_frame *frame) {
    CVPixelBufferUnlockBaseAddress(frame->owner,kCVPixelBufferLock_ReadOnly);
}
void ot_release(ot_frame *frame) {
    CVPixelBufferRelease(frame->owner);
}
