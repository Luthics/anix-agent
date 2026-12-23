// Zero-copy macOS ScreenCaptureKit + VideoToolbox hardware H.264 capture & encode shim.
// Compiled via `cc` with `-fobjc-arc`.

#import <Foundation/Foundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>

#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

typedef struct {
    int32_t target_kind; // 0 = display (target_id = display index), 1 = window (target_id = CGWindowID)
    uint32_t target_id;
    uint32_t max_w;
    uint32_t fps;
    uint32_t bitrate_kbps;
    int32_t codec_mode;  // 0 = h264 (VideoToolbox), 1 = raw BGRA (for JPEG fallback)
} AnixCaptureParams;

typedef struct {
    const uint8_t *data;
    size_t len;
    uint32_t width;
    uint32_t height;
    uint32_t stride;
    uint64_t timestamp_us;
    uint64_t encode_us;
    int32_t is_keyframe;
    int32_t is_h264;
    int32_t bounds_x;
    int32_t bounds_y;
    uint32_t bounds_w;
    uint32_t bounds_h;
} AnixEncodedFrameC;

typedef void (*AnixFrameCallback)(void *ctx, const AnixEncodedFrameC *frame);
typedef void (*AnixErrorCallback)(void *ctx, const char *error_msg);

static char *anix_strdup_ns(NSString *s) {
    if (!s) return NULL;
    const char *utf8 = [s UTF8String];
    if (!utf8) return NULL;
    return strdup(utf8);
}

static void anix_set_error(char **out_error, NSString *msg) {
    if (out_error) {
        *out_error = anix_strdup_ns(msg ?: @"unknown macOS capture error");
    }
}

void anix_macos_free(void *ptr) {
    free(ptr);
}

static uint64_t anix_now_us(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000ULL;
}

static float anix_display_scale_factor(CGDirectDisplayID displayID, CGRect logicalFrame) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(displayID);
    float scale = 1.0f;
    if (mode) {
        size_t pxW = CGDisplayModeGetPixelWidth(mode);
        CGDisplayModeRelease(mode);
        if (pxW > 0 && logicalFrame.size.width > 0.0) {
            double ratio = (double)pxW / logicalFrame.size.width;
            if (ratio >= 0.5 && ratio <= 4.0) {
                scale = (float)ratio;
            }
        }
    }
    return scale;
}

static void anix_compute_even_dims(double srcW, double srcH, uint32_t maxW, uint32_t *outW, uint32_t *outH) {
    double sw = srcW < 16.0 ? 16.0 : srcW;
    double sh = srcH < 16.0 ? 16.0 : srcH;
    double limit = (double)(maxW < 320 ? 320 : (maxW > 3840 ? 3840 : maxW));
    double w = sw;
    double h = sh;
    if (w > limit) {
        h = (sh * limit) / sw;
        w = limit;
    }
    uint32_t iw = ((uint32_t)llround(w)) & ~1U;
    uint32_t ih = ((uint32_t)llround(h)) & ~1U;
    if (iw < 16) iw = 16;
    if (ih < 16) ih = 16;
    *outW = iw;
    *outH = ih;
}

static BOOL anix_should_skip_app(NSString *appName, NSString *title) {
    if (title.length > 0) {
        return NO;
    }
    if (appName.length == 0) {
        return YES;
    }
    static NSSet<NSString *> *ignoredApps = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        ignoredApps = [NSSet setWithArray:@[
            @"Window Server",
            @"WindowServer",
            @"Dock",
            @"Control Center",
            @"Notification Center",
            @"Spotlight",
            @"Wallpaper",
            @"SystemUIServer",
            @"loginwindow",
            @"CoreServicesUIAgent",
        ]];
    });
    return [ignoredApps containsObject:appName];
}

static SCShareableContent *anix_fetch_shareable_content(NSError **outErr) {
    __block SCShareableContent *result = nil;
    __block NSError *capErr = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);

    [SCShareableContent getShareableContentExcludingDesktopWindows:YES
                                               onScreenWindowsOnly:YES
                                                 completionHandler:^(SCShareableContent *content, NSError *error) {
        result = content;
        capErr = error;
        dispatch_semaphore_signal(sem);
    }];

    dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(8 * NSEC_PER_SEC));
    if (dispatch_semaphore_wait(sem, timeout) != 0) {
        if (outErr) {
            *outErr = [NSError errorWithDomain:@"AnixDesktopView"
                                          code:-2
                                      userInfo:@{NSLocalizedDescriptionKey: @"Timed out waiting for ScreenCaptureKit shareable content"}];
        }
        return nil;
    }
    if (outErr) {
        *outErr = capErr;
    }
    return result;
}

int32_t anix_macos_list_targets_json(char **out_json, char **out_error) {
    @autoreleasepool {
        NSError *err = nil;
        SCShareableContent *content = anix_fetch_shareable_content(&err);
        if (!content) {
            NSString *msg = err ? err.localizedDescription : @"ScreenCaptureKit unavailable (check Screen Recording permission)";
            anix_set_error(out_error, msg);
            return -1;
        }

        NSMutableArray *displaysArr = [NSMutableArray arrayWithCapacity:content.displays.count];
        NSUInteger idx = 0;
        for (SCDisplay *d in content.displays) {
            CGRect frame = d.frame;
            float scale = anix_display_scale_factor(d.displayID, frame);
            BOOL isPrimary = CGDisplayIsMain(d.displayID) != 0;
            BOOL isBuiltin = CGDisplayIsBuiltin(d.displayID) != 0;
            NSString *name = isBuiltin
                ? [NSString stringWithFormat:@"Built-in Display %lu", (unsigned long)(idx + 1)]
                : [NSString stringWithFormat:@"Display %lu", (unsigned long)(idx + 1)];
            [displaysArr addObject:@{
                @"index": @(idx),
                @"id": @(d.displayID),
                @"name": name,
                @"x": @((int32_t)llround(frame.origin.x)),
                @"y": @((int32_t)llround(frame.origin.y)),
                @"width": @((uint32_t)MAX(0, llround(frame.size.width))),
                @"height": @((uint32_t)MAX(0, llround(frame.size.height))),
                @"scale_factor": @(scale),
                @"is_primary": @(isPrimary),
            }];
            idx++;
        }

        NSMutableArray *windowsArr = [NSMutableArray array];
        pid_t selfPid = getpid();
        for (SCWindow *w in content.windows) {
            if (!w.isOnScreen) continue;
            if (w.windowLayer != 0) continue;
            CGRect wf = w.frame;
            if (wf.size.width < 64.0 || wf.size.height < 64.0) continue;
            if (w.owningApplication && w.owningApplication.processID == selfPid) continue;

            NSString *title = w.title ?: @"";
            NSString *appName = w.owningApplication.applicationName ?: @"";
            if (anix_should_skip_app(appName, title)) continue;
            if (title.length == 0 && appName.length == 0) continue;

            // Find best matching display index by intersection area.
            NSNumber *bestDisplay = nil;
            double bestArea = 0.0;
            NSUInteger dIdx = 0;
            for (SCDisplay *d in content.displays) {
                CGRect inter = CGRectIntersection(d.frame, wf);
                if (!CGRectIsNull(inter)) {
                    double area = inter.size.width * inter.size.height;
                    if (area > bestArea) {
                        bestArea = area;
                        bestDisplay = @(dIdx);
                    }
                }
                dIdx++;
            }

            NSMutableDictionary *winObj = [@{
                @"id": @((uint32_t)w.windowID),
                @"title": title.length > 0 ? title : appName,
                @"app_name": appName,
                @"x": @((int32_t)llround(wf.origin.x)),
                @"y": @((int32_t)llround(wf.origin.y)),
                @"width": @((uint32_t)MAX(0, llround(wf.size.width))),
                @"height": @((uint32_t)MAX(0, llround(wf.size.height))),
            } mutableCopy];
            if (bestDisplay != nil) {
                winObj[@"display_index"] = bestDisplay;
            }
            [windowsArr addObject:winObj];
        }

        NSDictionary *root = @{
            @"displays": displaysArr,
            @"windows": windowsArr,
        };
        NSError *jsonErr = nil;
        NSData *jsonData = [NSJSONSerialization dataWithJSONObject:root options:0 error:&jsonErr];
        if (!jsonData) {
            anix_set_error(out_error, jsonErr.localizedDescription ?: @"JSON serialization failed");
            return -2;
        }
        char *buf = (char *)malloc(jsonData.length + 1);
        if (!buf) {
            anix_set_error(out_error, @"out of memory");
            return -3;
        }
        memcpy(buf, jsonData.bytes, jsonData.length);
        buf[jsonData.length] = '\0';
        *out_json = buf;
        return 0;
    }
}

// ---------------------------------------------------------------------------
// Active ScreenCaptureKit + VideoToolbox streaming session
// ---------------------------------------------------------------------------

typedef struct AnixMacStream AnixMacStream;

@interface AnixStreamDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, assign) AnixMacStream *owner;
@end

struct AnixMacStream {
    AnixCaptureParams params;
    AnixFrameCallback frame_cb;
    AnixErrorCallback error_cb;
    void *ctx;

    SCStream *stream;
    AnixStreamDelegate *delegate;
    dispatch_queue_t capture_queue;

    VTCompressionSessionRef vt_session;
    uint32_t vt_width;
    uint32_t vt_height;
    float display_scale;

    int32_t bounds_x;
    int32_t bounds_y;
    uint32_t bounds_w;
    uint32_t bounds_h;

    uint64_t start_us;
    uint64_t last_pts_us;
    uint64_t frame_index;

    CVPixelBufferRef last_pixel_buffer;
    _Atomic int32_t force_keyframe;
    _Atomic int32_t stopped;
};

typedef struct {
    uint64_t encode_start_us;
    uint64_t timestamp_us;
    uint32_t width;
    uint32_t height;
    int32_t bounds_x;
    int32_t bounds_y;
    uint32_t bounds_w;
    uint32_t bounds_h;
} AnixFrameMeta;

static void anix_vt_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    AnixFrameMeta *meta = (AnixFrameMeta *)sourceFrameRefCon;
    AnixMacStream *s = (AnixMacStream *)outputCallbackRefCon;

    if (!s || atomic_load(&s->stopped) != 0) {
        free(meta);
        return;
    }
    if (status != noErr || !sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) {
        free(meta);
        return;
    }

    // Detect IDR keyframe via kCMSampleAttachmentKey_NotSync.
    BOOL isKeyframe = YES;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict) {
            CFBooleanRef notSync = (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
            if (notSync && CFBooleanGetValue(notSync)) {
                isKeyframe = NO;
            }
        }
    }

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    int nalHeaderLen = 4;
    size_t paramCount = 0;
    if (fmt) {
        CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &paramCount, &nalHeaderLen);
        if (nalHeaderLen != 1 && nalHeaderLen != 2 && nalHeaderLen != 4) {
            nalHeaderLen = 4;
        }
    }

    CMBlockBufferRef blockBuf = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!blockBuf) {
        free(meta);
        return;
    }
    size_t totalLen = CMBlockBufferGetDataLength(blockBuf);
    if (totalLen == 0) {
        free(meta);
        return;
    }

    // Ensure contiguous access to AVCC payload.
    uint8_t *copiedAvcc = NULL;
    const uint8_t *avccBytes = NULL;
    size_t lengthAtOffset = 0;
    char *rawPtr = NULL;
    OSStatus bbStatus = CMBlockBufferGetDataPointer(blockBuf, 0, &lengthAtOffset, NULL, &rawPtr);
    if (bbStatus == kCMBlockBufferNoErr && lengthAtOffset == totalLen && rawPtr != NULL) {
        avccBytes = (const uint8_t *)rawPtr;
    } else {
        copiedAvcc = (uint8_t *)malloc(totalLen);
        if (!copiedAvcc) {
            free(meta);
            return;
        }
        if (CMBlockBufferCopyDataBytes(blockBuf, 0, totalLen, copiedAvcc) != kCMBlockBufferNoErr) {
            free(copiedAvcc);
            free(meta);
            return;
        }
        avccBytes = copiedAvcc;
    }

    // Reserve Annex-B output buffer: parameter sets + AVCC payload + slack for start codes.
    size_t estCap = totalLen + 256;
    if (isKeyframe && fmt && paramCount > 0) {
        for (size_t i = 0; i < paramCount; i++) {
            size_t psLen = 0;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, NULL, &psLen, NULL, NULL) == noErr) {
                estCap += 4 + psLen;
            }
        }
    }

    uint8_t *annexb = (uint8_t *)malloc(estCap);
    if (!annexb) {
        free(copiedAvcc);
        free(meta);
        return;
    }
    size_t outLen = 0;
    size_t outCap = estCap;

    static const uint8_t kStartCode[4] = {0x00, 0x00, 0x00, 0x01};

    // Helper macro to grow Annex-B buffer if needed.
    #define ENSURE_CAP(add) do { \
        if (outLen + (add) > outCap) { \
            size_t newCap = (outLen + (add)) * 2; \
            uint8_t *tmp = (uint8_t *)realloc(annexb, newCap); \
            if (!tmp) { free(annexb); free(copiedAvcc); free(meta); return; } \
            annexb = tmp; \
            outCap = newCap; \
        } \
    } while (0)

    // Prepend SPS + PPS on EVERY IDR keyframe so WebCodecs VideoDecoder initializes cleanly.
    if (isKeyframe && fmt && paramCount > 0) {
        for (size_t i = 0; i < paramCount; i++) {
            const uint8_t *psPtr = NULL;
            size_t psLen = 0;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &psPtr, &psLen, NULL, NULL) == noErr
                && psPtr != NULL && psLen > 0) {
                ENSURE_CAP(4 + psLen);
                memcpy(annexb + outLen, kStartCode, 4);
                outLen += 4;
                memcpy(annexb + outLen, psPtr, psLen);
                outLen += psLen;
            }
        }
    }

    // Walk AVCC length-prefixed NALUs and emit 00 00 00 01 + NALU.
    size_t off = 0;
    while (off + (size_t)nalHeaderLen <= totalLen) {
        uint32_t naluLen = 0;
        if (nalHeaderLen == 4) {
            naluLen = ((uint32_t)avccBytes[off] << 24)
                    | ((uint32_t)avccBytes[off + 1] << 16)
                    | ((uint32_t)avccBytes[off + 2] << 8)
                    | ((uint32_t)avccBytes[off + 3]);
        } else if (nalHeaderLen == 2) {
            naluLen = ((uint32_t)avccBytes[off] << 8) | (uint32_t)avccBytes[off + 1];
        } else {
            naluLen = avccBytes[off];
        }
        off += (size_t)nalHeaderLen;
        if (naluLen == 0) continue;
        if (off + naluLen > totalLen) break;

        ENSURE_CAP(4 + naluLen);
        memcpy(annexb + outLen, kStartCode, 4);
        outLen += 4;
        memcpy(annexb + outLen, avccBytes + off, naluLen);
        outLen += naluLen;
        off += naluLen;
    }

    #undef ENSURE_CAP

    uint64_t nowUs = anix_now_us();
    uint64_t encUs = (meta && nowUs >= meta->encode_start_us) ? (nowUs - meta->encode_start_us) : 0;

    if (outLen > 0 && atomic_load(&s->stopped) == 0 && s->frame_cb != NULL) {
        AnixEncodedFrameC out = {0};
        out.data = annexb;
        out.len = outLen;
        out.width = meta ? meta->width : s->vt_width;
        out.height = meta ? meta->height : s->vt_height;
        out.stride = 0;
        out.timestamp_us = meta ? meta->timestamp_us : (nowUs - s->start_us);
        out.encode_us = encUs;
        out.is_keyframe = isKeyframe ? 1 : 0;
        out.is_h264 = 1;
        out.bounds_x = meta ? meta->bounds_x : s->bounds_x;
        out.bounds_y = meta ? meta->bounds_y : s->bounds_y;
        out.bounds_w = meta ? meta->bounds_w : s->bounds_w;
        out.bounds_h = meta ? meta->bounds_h : s->bounds_h;
        s->frame_cb(s->ctx, &out);
    }

    free(annexb);
    free(copiedAvcc);
    free(meta);
}

static void anix_destroy_vt_session(AnixMacStream *s) {
    if (s->vt_session) {
        VTCompressionSessionInvalidate(s->vt_session);
        CFRelease(s->vt_session);
        s->vt_session = NULL;
    }
    s->vt_width = 0;
    s->vt_height = 0;
}

static OSStatus anix_create_vt_session(AnixMacStream *s, uint32_t width, uint32_t height) {
    anix_destroy_vt_session(s);

    NSMutableDictionary *encoderSpec = [@{
        (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES,
    } mutableCopy];
    if (@available(macOS 11.3, *)) {
        encoderSpec[(__bridge NSString *)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
    }

    VTCompressionSessionRef session = NULL;
    OSStatus err = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)width,
        (int32_t)height,
        kCMVideoCodecType_H264,
        (__bridge CFDictionaryRef)encoderSpec,
        NULL,
        kCFAllocatorDefault,
        anix_vt_output_callback,
        s,
        &session
    );
    if (err != noErr || !session) {
        return err != noErr ? err : -1;
    }

    // Ultra-low-latency realtime H.264 configuration (zero B-frames, closed GOP).
    VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowOpenGOP, kCFBooleanFalse);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel);
    if (@available(macOS 11.0, *)) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kCFBooleanTrue);
    }

    int32_t fps = (int32_t)(s->params.fps < 1 ? 30 : (s->params.fps > 120 ? 120 : s->params.fps));
    CFNumberRef fpsNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps);
    if (fpsNum) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate, fpsNum);
        CFRelease(fpsNum);
    }

    int32_t maxKeyInterval = fps * 4;
    CFNumberRef keyIntNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &maxKeyInterval);
    if (keyIntNum) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, keyIntNum);
        CFRelease(keyIntNum);
    }
    double maxKeyDur = 4.0;
    CFNumberRef keyDurNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &maxKeyDur);
    if (keyDurNum) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, keyDurNum);
        CFRelease(keyDurNum);
    }

    int32_t bitrateKbps = (int32_t)(s->params.bitrate_kbps < 250 ? 250 : (s->params.bitrate_kbps > 50000 ? 50000 : s->params.bitrate_kbps));
    int32_t bitrateBps = bitrateKbps * 1000;
    CFNumberRef brNum = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bitrateBps);
    if (brNum) {
        VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, brNum);
        CFRelease(brNum);
    }

    // Note: `EnableLowLatencyRateControl` + `AverageBitRate` + `ExpectedFrameRate` is Apple's
    // recommended ultra-low-latency streaming recipe; avoiding a hard `DataRateLimits` window cap
    // prevents VideoToolbox from dropping frames on sudden full-screen scroll / IDR bursts.

    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

    OSStatus prepErr = VTCompressionSessionPrepareToEncodeFrames(session);
    if (prepErr != noErr) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return prepErr;
    }

    s->vt_session = session;
    s->vt_width = width;
    s->vt_height = height;
    atomic_store(&s->force_keyframe, 1);
    return noErr;
}

static void anix_encode_pixel_buffer_on_queue(AnixMacStream *s, CVPixelBufferRef pixelBuffer, BOOL forceIdr) {
    if (!s || !pixelBuffer || atomic_load(&s->stopped) != 0) {
        return;
    }
    uint32_t pbW = (uint32_t)CVPixelBufferGetWidth(pixelBuffer);
    uint32_t pbH = (uint32_t)CVPixelBufferGetHeight(pixelBuffer);
    if (pbW < 16 || pbH < 16) {
        return;
    }

    uint64_t nowUs = anix_now_us();
    uint64_t relUs = nowUs >= s->start_us ? (nowUs - s->start_us) : 0;
    if (relUs <= s->last_pts_us && s->frame_index > 0) {
        relUs = s->last_pts_us + 1;
    }
    s->last_pts_us = relUs;
    s->frame_index++;

    if (s->params.codec_mode == 1) {
        // Raw BGRA path for explicit JPEG fallback mode.
        if (CVPixelBufferLockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly) == kCVReturnSuccess) {
            const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(pixelBuffer);
            size_t stride = CVPixelBufferGetBytesPerRow(pixelBuffer);
            if (base && stride >= (size_t)pbW * 4 && atomic_load(&s->stopped) == 0 && s->frame_cb != NULL) {
                AnixEncodedFrameC out = {0};
                out.data = base;
                out.len = stride * (size_t)pbH;
                out.width = pbW;
                out.height = pbH;
                out.stride = (uint32_t)stride;
                out.timestamp_us = relUs;
                out.encode_us = 0;
                out.is_keyframe = 1;
                out.is_h264 = 0;
                out.bounds_x = s->bounds_x;
                out.bounds_y = s->bounds_y;
                out.bounds_w = s->bounds_w;
                out.bounds_h = s->bounds_h;
                s->frame_cb(s->ctx, &out);
            }
            CVPixelBufferUnlockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly);
        }
        return;
    }

    // Hardware H.264 via VideoToolbox (re-init automatically if window resized!).
    if (!s->vt_session || s->vt_width != pbW || s->vt_height != pbH) {
        OSStatus vtErr = anix_create_vt_session(s, pbW, pbH);
        if (vtErr != noErr) {
            if (s->error_cb && atomic_load(&s->stopped) == 0) {
                NSString *msg = [NSString stringWithFormat:@"VideoToolbox init failed (%d) for %ux%u", (int)vtErr, pbW, pbH];
                s->error_cb(s->ctx, [msg UTF8String]);
            }
            return;
        }
    }

    BOOL hadPendingKey = (atomic_exchange(&s->force_keyframe, 0) != 0);
    BOOL wantKey = forceIdr || hadPendingKey;
    CFDictionaryRef frameProps = NULL;
    if (wantKey) {
        const void *keys[1] = { kVTEncodeFrameOptionKey_ForceKeyFrame };
        const void *vals[1] = { kCFBooleanTrue };
        frameProps = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys,
            vals,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks
        );
    }

    AnixFrameMeta *meta = (AnixFrameMeta *)malloc(sizeof(AnixFrameMeta));
    if (!meta) {
        if (frameProps) CFRelease(frameProps);
        return;
    }
    meta->encode_start_us = anix_now_us();
    meta->timestamp_us = relUs;
    meta->width = pbW;
    meta->height = pbH;
    meta->bounds_x = s->bounds_x;
    meta->bounds_y = s->bounds_y;
    meta->bounds_w = s->bounds_w;
    meta->bounds_h = s->bounds_h;

    CMTime pts = CMTimeMake((int64_t)relUs, 1000000);
    CMTime duration = CMTimeMake(1, (int32_t)(s->params.fps < 1 ? 60 : s->params.fps));
    VTEncodeInfoFlags flagsOut = 0;

    OSStatus encErr = VTCompressionSessionEncodeFrame(
        s->vt_session,
        pixelBuffer,
        pts,
        duration,
        frameProps,
        meta,
        &flagsOut
    );
    if (frameProps) {
        CFRelease(frameProps);
    }
    if (encErr != noErr) {
        free(meta);
        // Recreate VT session on transient hardware session invalidation (e.g. GPU sleep/wake).
        anix_destroy_vt_session(s);
    }
}

static SCStreamConfiguration *anix_make_stream_config(const AnixCaptureParams *params, uint32_t outW, uint32_t outH) {
    SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
    cfg.width = (size_t)outW;
    cfg.height = (size_t)outH;
    uint32_t fps = params->fps < 1 ? 30 : (params->fps > 120 ? 120 : params->fps);
    cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
    cfg.queueDepth = 3;
    cfg.showsCursor = YES;
    cfg.scalesToFit = YES;
    if (@available(macOS 14.0, *)) {
        cfg.preservesAspectRatio = YES;
    }
    if (params->codec_mode == 1) {
        cfg.pixelFormat = kCVPixelFormatType_32BGRA;
        cfg.colorSpaceName = kCGColorSpaceSRGB;
    } else {
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
        cfg.colorSpaceName = kCGColorSpaceSRGB;
    }
    return cfg;
}

@implementation AnixStreamDelegate

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
    ofType:(SCStreamOutputType)type
{
    if (type != SCStreamOutputTypeScreen) return;
    AnixMacStream *s = self.owner;
    if (!s || atomic_load(&s->stopped) != 0) return;

    // Check frame status attachment so we skip idle/blank/suspended frames.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    NSDictionary *info = nil;
    if (attachments && CFArrayGetCount(attachments) > 0) {
        info = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
        NSNumber *statusNum = info[SCStreamFrameInfoStatus];
        if (statusNum) {
            SCFrameStatus st = (SCFrameStatus)[statusNum integerValue];
            if (st != SCFrameStatusComplete) {
                return;
            }
        }
    }

    CVImageBufferRef pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pixelBuffer) return;

    // Track live window screen rect & dynamically adapt SCStreamConfiguration on window resize.
    if (info && s->params.target_kind == 1) {
        if (@available(macOS 13.1, *)) {
            CFDictionaryRef screenRectDict = (__bridge CFDictionaryRef)info[SCStreamFrameInfoScreenRect];
            CGRect screenRect = CGRectZero;
            if (screenRectDict && CGRectMakeWithDictionaryRepresentation(screenRectDict, &screenRect)) {
                if (screenRect.size.width >= 16.0 && screenRect.size.height >= 16.0) {
                    s->bounds_x = (int32_t)llround(screenRect.origin.x);
                    s->bounds_y = (int32_t)llround(screenRect.origin.y);
                    s->bounds_w = (uint32_t)llround(screenRect.size.width);
                    s->bounds_h = (uint32_t)llround(screenRect.size.height);

                    uint32_t targetW = 0, targetH = 0;
                    anix_compute_even_dims(
                        screenRect.size.width * s->display_scale,
                        screenRect.size.height * s->display_scale,
                        s->params.max_w,
                        &targetW,
                        &targetH
                    );
                    uint32_t curW = (uint32_t)CVPixelBufferGetWidth(pixelBuffer);
                    uint32_t curH = (uint32_t)CVPixelBufferGetHeight(pixelBuffer);
                    if (abs((int)targetW - (int)curW) >= 4 || abs((int)targetH - (int)curH) >= 4) {
                        SCStreamConfiguration *newCfg = anix_make_stream_config(&s->params, targetW, targetH);
                        [stream updateConfiguration:newCfg completionHandler:nil];
                    }
                }
            }
        }
    }

    // Retain latest CVPixelBuffer so on-demand keyframe requests work even on a static desktop.
    if (s->last_pixel_buffer) {
        CVPixelBufferRelease(s->last_pixel_buffer);
    }
    s->last_pixel_buffer = CVPixelBufferRetain(pixelBuffer);

    anix_encode_pixel_buffer_on_queue(s, pixelBuffer, NO);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    AnixMacStream *s = self.owner;
    if (!s || atomic_load(&s->stopped) != 0) return;
    if (s->error_cb) {
        NSString *msg = error
            ? [NSString stringWithFormat:@"ScreenCaptureKit stream stopped: %@", error.localizedDescription]
            : @"ScreenCaptureKit stream stopped (target window may have closed)";
        s->error_cb(s->ctx, [msg UTF8String]);
    }
}

@end

AnixMacStream *anix_macos_stream_start(
    const AnixCaptureParams *params,
    AnixFrameCallback frame_cb,
    AnixErrorCallback error_cb,
    void *ctx,
    uint32_t *out_init_width,
    uint32_t *out_init_height,
    int32_t *out_bounds_x,
    int32_t *out_bounds_y,
    uint32_t *out_bounds_w,
    uint32_t *out_bounds_h,
    char **out_error
) {
    @autoreleasepool {
        if (!params || !frame_cb) {
            anix_set_error(out_error, @"invalid capture parameters");
            return NULL;
        }

        NSError *err = nil;
        SCShareableContent *content = anix_fetch_shareable_content(&err);
        if (!content) {
            anix_set_error(out_error, err ? err.localizedDescription : @"ScreenCaptureKit unavailable (check Screen Recording permission)");
            return NULL;
        }

        SCContentFilter *filter = nil;
        CGRect targetFrame = CGRectZero;
        float scale = 1.0f;

        if (params->target_kind == 1) {
            // Single-window ("Ghost Surface") desktop-independent capture.
            SCWindow *foundWin = nil;
            for (SCWindow *w in content.windows) {
                if ((uint32_t)w.windowID == params->target_id) {
                    foundWin = w;
                    break;
                }
            }
            if (!foundWin) {
                anix_set_error(out_error, [NSString stringWithFormat:@"window id %u not found (may have closed)", params->target_id]);
                return NULL;
            }
            filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:foundWin];
            targetFrame = foundWin.frame;
            // Pick scale factor of display containing the window.
            double bestArea = 0.0;
            for (SCDisplay *d in content.displays) {
                CGRect inter = CGRectIntersection(d.frame, targetFrame);
                if (!CGRectIsNull(inter)) {
                    double area = inter.size.width * inter.size.height;
                    if (area > bestArea) {
                        bestArea = area;
                        scale = anix_display_scale_factor(d.displayID, d.frame);
                    }
                }
            }
        } else {
            if (content.displays.count == 0) {
                anix_set_error(out_error, @"no active displays detected");
                return NULL;
            }
            NSUInteger idx = params->target_id;
            if (idx >= content.displays.count) {
                idx = 0;
            }
            SCDisplay *display = content.displays[idx];
            filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            targetFrame = display.frame;
            scale = anix_display_scale_factor(display.displayID, targetFrame);
        }

        uint32_t outW = 0, outH = 0;
        anix_compute_even_dims(
            targetFrame.size.width * scale,
            targetFrame.size.height * scale,
            params->max_w,
            &outW,
            &outH
        );

        AnixMacStream *s = (AnixMacStream *)calloc(1, sizeof(AnixMacStream));
        if (!s) {
            anix_set_error(out_error, @"out of memory allocating AnixMacStream");
            return NULL;
        }
        s->params = *params;
        s->frame_cb = frame_cb;
        s->error_cb = error_cb;
        s->ctx = ctx;
        s->display_scale = scale;
        s->bounds_x = (int32_t)llround(targetFrame.origin.x);
        s->bounds_y = (int32_t)llround(targetFrame.origin.y);
        s->bounds_w = (uint32_t)MAX(1, llround(targetFrame.size.width));
        s->bounds_h = (uint32_t)MAX(1, llround(targetFrame.size.height));
        s->start_us = anix_now_us();
        atomic_init(&s->force_keyframe, 1);
        atomic_init(&s->stopped, 0);

        if (params->codec_mode == 0) {
            OSStatus vtErr = anix_create_vt_session(s, outW, outH);
            if (vtErr != noErr) {
                anix_set_error(out_error, [NSString stringWithFormat:@"VideoToolbox H.264 encoder creation failed (%d)", (int)vtErr]);
                free(s);
                return NULL;
            }
        }

        dispatch_queue_attr_t qAttr = dispatch_queue_attr_make_with_qos_class(
            DISPATCH_QUEUE_SERIAL,
            QOS_CLASS_USER_INTERACTIVE,
            0
        );
        s->capture_queue = dispatch_queue_create("anix.desktop.capture", qAttr);

        AnixStreamDelegate *delegate = [[AnixStreamDelegate alloc] init];
        delegate.owner = s;
        s->delegate = delegate;

        SCStreamConfiguration *cfg = anix_make_stream_config(params, outW, outH);
        SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
        s->stream = stream;

        NSError *addErr = nil;
        if (![stream addStreamOutput:delegate type:SCStreamOutputTypeScreen sampleHandlerQueue:s->capture_queue error:&addErr]) {
            anix_set_error(out_error, addErr ? addErr.localizedDescription : @"addStreamOutput failed");
            anix_destroy_vt_session(s);
            s->stream = nil;
            s->delegate = nil;
            s->capture_queue = nil;
            free(s);
            return NULL;
        }

        __block NSError *startErr = nil;
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [stream startCaptureWithCompletionHandler:^(NSError *error) {
            startErr = error;
            dispatch_semaphore_signal(sem);
        }];

        dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(8 * NSEC_PER_SEC));
        if (dispatch_semaphore_wait(sem, timeout) != 0) {
            anix_set_error(out_error, @"timed out starting ScreenCaptureKit stream");
            atomic_store(&s->stopped, 1);
            anix_destroy_vt_session(s);
            s->stream = nil;
            s->delegate = nil;
            s->capture_queue = nil;
            free(s);
            return NULL;
        }
        if (startErr) {
            anix_set_error(out_error, startErr.localizedDescription ?: @"startCaptureWithCompletionHandler failed");
            atomic_store(&s->stopped, 1);
            anix_destroy_vt_session(s);
            s->stream = nil;
            s->delegate = nil;
            s->capture_queue = nil;
            free(s);
            return NULL;
        }

        if (out_init_width) *out_init_width = outW;
        if (out_init_height) *out_init_height = outH;
        if (out_bounds_x) *out_bounds_x = s->bounds_x;
        if (out_bounds_y) *out_bounds_y = s->bounds_y;
        if (out_bounds_w) *out_bounds_w = s->bounds_w;
        if (out_bounds_h) *out_bounds_h = s->bounds_h;

        return s;
    }
}

void anix_macos_stream_request_keyframe(AnixMacStream *s) {
    if (!s || atomic_load(&s->stopped) != 0) return;
    atomic_store(&s->force_keyframe, 1);
    dispatch_queue_t q = s->capture_queue;
    if (!q) return;
    dispatch_async(q, ^{
        if (atomic_load(&s->stopped) != 0) return;
        if (s->last_pixel_buffer != NULL) {
            anix_encode_pixel_buffer_on_queue(s, s->last_pixel_buffer, YES);
        }
    });
}

void anix_macos_stream_stop(AnixMacStream *s) {
    if (!s) return;
    @autoreleasepool {
        atomic_store(&s->stopped, 1);
        if (s->delegate) {
            s->delegate.owner = NULL;
        }

        SCStream *stream = s->stream;
        if (stream) {
            if (s->delegate) {
                [stream removeStreamOutput:s->delegate type:SCStreamOutputTypeScreen error:nil];
            }
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            [stream stopCaptureWithCompletionHandler:^(NSError *error) {
                dispatch_semaphore_signal(sem);
            }];
            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(3 * NSEC_PER_SEC));
            dispatch_semaphore_wait(sem, timeout);
        }

        // Drain the serial capture queue so no in-flight frame callback or keyframe re-encode
        // can race with VTCompressionSession teardown or Rust context free.
        if (s->capture_queue) {
            dispatch_sync(s->capture_queue, ^{
                anix_destroy_vt_session(s);
                if (s->last_pixel_buffer) {
                    CVPixelBufferRelease(s->last_pixel_buffer);
                    s->last_pixel_buffer = NULL;
                }
            });
        } else {
            anix_destroy_vt_session(s);
            if (s->last_pixel_buffer) {
                CVPixelBufferRelease(s->last_pixel_buffer);
                s->last_pixel_buffer = NULL;
            }
        }

        s->stream = nil;
        s->delegate = nil;
        s->capture_queue = nil;
        free(s);
    }
}

// Exercises the exact production VideoToolbox H.264 session (anix_create_vt_session ->
// anix_encode_pixel_buffer_on_queue -> anix_vt_output_callback -> anix_destroy_vt_session)
// with real NV12 CVPixelBuffers (requires zero TCC permissions). Used by `cargo test`.
int32_t anix_macos_selftest_vt_h264(
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_kbps,
    uint32_t frame_count,
    AnixFrameCallback frame_cb,
    void *ctx,
    char **out_error
) {
    @autoreleasepool {
        if (!frame_cb || width < 16 || height < 16 || frame_count == 0) {
            anix_set_error(out_error, @"invalid VideoToolbox selftest arguments");
            return -1;
        }

        AnixMacStream *s = (AnixMacStream *)calloc(1, sizeof(AnixMacStream));
        if (!s) {
            anix_set_error(out_error, @"out of memory");
            return -2;
        }
        s->params.max_w = width;
        s->params.fps = fps;
        s->params.bitrate_kbps = bitrate_kbps;
        s->params.codec_mode = 0;
        s->frame_cb = frame_cb;
        s->ctx = ctx;
        s->bounds_x = 0;
        s->bounds_y = 0;
        s->bounds_w = width;
        s->bounds_h = height;
        s->start_us = anix_now_us();
        atomic_init(&s->force_keyframe, 1);
        atomic_init(&s->stopped, 0);

        OSStatus vtErr = anix_create_vt_session(s, width, height);
        if (vtErr != noErr) {
            anix_set_error(out_error, [NSString stringWithFormat:@"VTCompressionSessionCreate failed (%d)", (int)vtErr]);
            free(s);
            return -3;
        }

        NSDictionary *pbAttrs = @{
            (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        };
        uint64_t frameStepUs = 1000000ULL / (fps < 1 ? 60 : fps);

        for (uint32_t i = 0; i < frame_count; i++) {
            CVPixelBufferRef pb = NULL;
            CVReturn cvRc = CVPixelBufferCreate(
                kCFAllocatorDefault,
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                (__bridge CFDictionaryRef)pbAttrs,
                &pb
            );
            if (cvRc != kCVReturnSuccess || !pb) {
                anix_destroy_vt_session(s);
                free(s);
                anix_set_error(out_error, @"CVPixelBufferCreate failed");
                return -4;
            }
            if (CVPixelBufferLockBaseAddress(pb, 0) == kCVReturnSuccess) {
                uint8_t *yPlane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
                size_t yStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                uint8_t *uvPlane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
                size_t uvStride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);

                // Draw moving horizontal gradient so VideoToolbox encodes real motion & P-frames.
                for (uint32_t row = 0; row < height; row++) {
                    uint8_t val = (uint8_t)(24 + ((row + i * 17) % 190));
                    memset(yPlane + (size_t)row * yStride, val, width);
                }
                for (uint32_t row = 0; row < height / 2; row++) {
                    uint8_t uvVal = (uint8_t)(96 + ((i * 5 + row) % 64));
                    memset(uvPlane + (size_t)row * uvStride, uvVal, width);
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
            }

            // Pace at real 1/fps cadence so we measure true per-frame hardware encode latency
            // without synthetic 30-frame queue pileup.
            uint64_t frameT0 = anix_now_us();
            BOOL forceIdr = (i == 0 || i == frame_count / 2);
            anix_encode_pixel_buffer_on_queue(s, pb, forceIdr);
            CVPixelBufferRelease(pb);
            uint64_t spentUs = anix_now_us() - frameT0;
            if (spentUs < frameStepUs) {
                usleep((useconds_t)(frameStepUs - spentUs));
            }
        }

        if (s->vt_session) {
            VTCompressionSessionCompleteFrames(s->vt_session, kCMTimeInvalid);
        }
        atomic_store(&s->stopped, 1);
        anix_destroy_vt_session(s);
        free(s);
        return 0;
    }
}
