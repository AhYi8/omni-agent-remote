#import <Foundation/Foundation.h>
#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <VideoToolbox/VideoToolbox.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#import <QuartzCore/QuartzCore.h>
#import <dispatch/dispatch.h>
#import <dlfcn.h>
#import <math.h>
#import <os/lock.h>
#import <stdint.h>
#import <string.h>
#import <time.h>
#import <unistd.h>

typedef struct {
    uint32_t display_id;
    int32_t origin_x;
    int32_t origin_y;
    int32_t point_w;
    int32_t point_h;
    int32_t pixel_w;
    int32_t pixel_h;
    int32_t is_primary;
} MacDisplayInfo;

typedef struct {
    uint64_t wait_us;
    uint64_t overflow;
    uint32_t depth;
} MacFrameQueueSample;

@interface MacEncodedFrame : NSObject
@property (nonatomic, strong) NSData *data;
@property (nonatomic, assign) int64_t pts_ms;
@property (nonatomic, assign) int32_t is_key;
@property (nonatomic, assign) uint64_t enqueued_ns;
@end

@implementation MacEncodedFrame
@end

@interface MacCaptureEngine : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, strong) SCStream *stream;
@property (nonatomic, assign) VTCompressionSessionRef encoder;
@property (nonatomic, strong) dispatch_queue_t captureQueue;
@property (nonatomic, strong) dispatch_queue_t audioQueue;
@property (nonatomic, strong) NSCondition *cond;
@property (nonatomic, strong) NSMutableArray<MacEncodedFrame *> *queue;
@property (nonatomic, assign) uint64_t queueOverflowSincePop;
@property (nonatomic, strong) NSMutableData *audioPcm;
@property (nonatomic, assign) os_unfair_lock audioLock;
@property (nonatomic, assign) os_unfair_lock lastFrameLock;
@property (nonatomic, assign) CVPixelBufferRef lastPixelBuffer;
@property (nonatomic, assign) CMTime lastPts;
@property (nonatomic, assign) BOOL audioEnabled;
@property (nonatomic, assign) double audioPhase;
@property (nonatomic, assign) BOOL stopped;
@property (nonatomic, assign) BOOL forceNextKey;
@property (nonatomic, assign) int32_t encW;
@property (nonatomic, assign) int32_t encH;
@property (nonatomic, assign) int32_t fps;
@property (nonatomic, assign) int32_t bitrateKbps;
@property (nonatomic, assign) int64_t startMs;
@property (nonatomic, assign) uint32_t displayId;
@property (nonatomic, strong) NSMutableArray<NSWindow *> *privacyWindows;
@property (nonatomic, assign) BOOL privacyEnabled;
@property (nonatomic, copy) NSString *lastError;
- (int32_t)refineLastFrame;
- (void)clearLastFrame;
@end

static void append_annexb(NSMutableData *out, const uint8_t *bytes, size_t len) {
    static const uint8_t sc[4] = {0, 0, 0, 1};
    [out appendBytes:sc length:4];
    [out appendBytes:bytes length:len];
}

static void vt_output_callback(
    void *outputCallbackRefCon,
    void *sourceFrameRefCon,
    OSStatus status,
    VTEncodeInfoFlags infoFlags,
    CMSampleBufferRef sampleBuffer
) {
    (void)sourceFrameRefCon;
    (void)infoFlags;
    if (status != noErr || !sampleBuffer || !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)outputCallbackRefCon;
    if (eng.stopped) return;

    BOOL isKey = YES;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        CFBooleanRef notSync = (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
        if (notSync && CFBooleanGetValue(notSync)) {
            isKey = NO;
        }
    }

    NSMutableData *annexb = [NSMutableData dataWithCapacity:65536];
    if (isKey) {
        CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
        if (fmt) {
            size_t count = 0;
            if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, NULL, NULL, &count, NULL) == noErr) {
                for (size_t i = 0; i < count; i++) {
                    const uint8_t *ps = NULL;
                    size_t psLen = 0;
                    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, i, &ps, &psLen, NULL, NULL) == noErr && ps && psLen > 0) {
                        append_annexb(annexb, ps, psLen);
                    }
                }
            }
        }
    }

    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sampleBuffer);
    if (!block) return;
    size_t totalLen = 0;
    char *dataPtr = NULL;
    if (CMBlockBufferGetDataPointer(block, 0, NULL, &totalLen, &dataPtr) != kCMBlockBufferNoErr || !dataPtr) {
        return;
    }

    size_t offset = 0;
    while (offset + 4 <= totalLen) {
        uint32_t naluLen = 0;
        memcpy(&naluLen, dataPtr + offset, 4);
        naluLen = CFSwapInt32BigToHost(naluLen);
        offset += 4;
        if (naluLen == 0 || offset + naluLen > totalLen) break;
        append_annexb(annexb, (const uint8_t *)(dataPtr + offset), naluLen);
        offset += naluLen;
    }
    if (annexb.length == 0) return;

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    int64_t ptsMs = (int64_t)(CMTimeGetSeconds(pts) * 1000.0);
    if (eng.startMs == 0) eng.startMs = ptsMs;
    ptsMs -= eng.startMs;
    if (ptsMs < 0) ptsMs = 0;

    MacEncodedFrame *frame = [MacEncodedFrame new];
    frame.data = annexb;
    frame.pts_ms = ptsMs;
    frame.is_key = isKey ? 1 : 0;

    [eng.cond lock];
    if (eng.queue.count >= 8) {
        // Drop oldest queued frame to keep latency low.
        [eng.queue removeObjectAtIndex:0];
        eng.queueOverflowSincePop += 1;
    }
    frame.enqueued_ns = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
    [eng.queue addObject:frame];
    [eng.cond signal];
    [eng.cond unlock];
}

@implementation MacCaptureEngine

- (void)dealloc {
    os_unfair_lock_lock(&_lastFrameLock);
    if (_lastPixelBuffer) {
        CVPixelBufferRelease(_lastPixelBuffer);
        _lastPixelBuffer = NULL;
    }
    os_unfair_lock_unlock(&_lastFrameLock);
}

- (int32_t)refineLastFrame {
    if (self.stopped || !self.encoder) return 0;
    CVPixelBufferRef pb = NULL;
    CMTime pts = kCMTimeInvalid;
    os_unfair_lock_lock(&_lastFrameLock);
    if (_lastPixelBuffer && CMTIME_IS_VALID(_lastPts)) {
        pb = CVPixelBufferRetain(_lastPixelBuffer);
        _lastPts = CMTimeAdd(_lastPts, CMTimeMake(16, 1000));
        pts = _lastPts;
    }
    os_unfair_lock_unlock(&_lastFrameLock);
    if (!pb) return 0;
    OSStatus st = VTCompressionSessionEncodeFrame(
        self.encoder,
        pb,
        pts,
        kCMTimeInvalid,
        NULL,
        NULL,
        NULL
    );
    CVPixelBufferRelease(pb);
    return st == noErr ? 1 : 0;
}

- (void)clearLastFrame {
    os_unfair_lock_lock(&_lastFrameLock);
    if (_lastPixelBuffer) {
        CVPixelBufferRelease(_lastPixelBuffer);
        _lastPixelBuffer = NULL;
    }
    _lastPts = kCMTimeInvalid;
    os_unfair_lock_unlock(&_lastFrameLock);
}

- (void)applyEncoderRateControl {
    if (!self.encoder) return;
    int32_t fps = self.fps > 0 ? self.fps : 30;
    int32_t maxKey = fps * 2;
    if (maxKey < 30) maxKey = 30;
    if (maxKey > 180) maxKey = 180;
    int64_t bps = (int64_t)(self.bitrateKbps > 0 ? self.bitrateKbps : 2000) * 1000LL;
    int64_t limitBytesPerSec = (bps / 8LL) * 3LL / 2LL;
    if (limitBytesPerSec < 65536LL) limitBytesPerSec = 65536LL;

    CFNumberRef cfFps = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fps);
    CFNumberRef cfBps = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt64Type, &bps);
    CFNumberRef cfKey = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &maxKey);
    VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_ExpectedFrameRate, cfFps);
    VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_AverageBitRate, cfBps);
    VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_MaxKeyFrameInterval, cfKey);
    NSArray *rateLimits = @[@(limitBytesPerSec), @(1.0)];
    VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)rateLimits);
    CFRelease(cfFps);
    CFRelease(cfBps);
    CFRelease(cfKey);
}

- (BOOL)setupEncoderWithWidth:(int32_t)w height:(int32_t)h fps:(int32_t)fps bitrateKbps:(int32_t)kbps error:(NSString **)outErr {
    if (self.encoder) {
        VTCompressionSessionInvalidate(self.encoder);
        CFRelease(self.encoder);
        self.encoder = NULL;
    }
    self.encW = w & ~1;
    self.encH = h & ~1;
    self.fps = fps > 0 ? fps : 30;
    self.bitrateKbps = kbps > 0 ? kbps : 2000;

    NSDictionary *spec = @{
        (__bridge NSString *)kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: @YES
    };
    VTCompressionSessionRef session = NULL;
    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        self.encW,
        self.encH,
        kCMVideoCodecType_H264,
        (__bridge CFDictionaryRef)spec,
        NULL,
        NULL,
        vt_output_callback,
        (__bridge void *)self,
        &session
    );
    if (st != noErr || !session) {
        if (outErr) *outErr = [NSString stringWithFormat:@"VTCompressionSessionCreate failed: %d", (int)st];
        return NO;
    }
    VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
    // High Profile enables 8x8 DCT transforms + CABAC for sharper desktop text edges.
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC);
    // Zero frame delay reinforces low-latency baseline.
    int32_t zeroDelay = 0;
    CFNumberRef cfZero = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &zeroDelay);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxFrameDelayCount, cfZero);
    CFRelease(cfZero);
    // Explicit BT.709 colorimetry VUI matching ScreenCaptureKit colorMatrix.
    VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2);
    VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2);

    self.encoder = session;
    [self applyEncoderRateControl];
    VTCompressionSessionPrepareToEncodeFrames(session);
    self.forceNextKey = YES;
    return YES;
}

- (SCStreamConfiguration *)buildStreamConfig API_AVAILABLE(macos(12.3)) {
    SCStreamConfiguration *cfg = [SCStreamConfiguration new];
    cfg.width = (size_t)self.encW;
    cfg.height = (size_t)self.encH;
    cfg.minimumFrameInterval = CMTimeMake(1, self.fps > 0 ? self.fps : 30);
    cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    cfg.colorSpaceName = kCGColorSpaceSRGB;
    cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
    cfg.showsCursor = YES;
    cfg.queueDepth = 4;
    if (@available(macOS 14.0, *)) {
        cfg.captureResolution = SCCaptureResolutionBest;
    }
    if (@available(macOS 13.0, *)) {
        cfg.capturesAudio = self.audioEnabled;
        cfg.excludesCurrentProcessAudio = YES;
        cfg.sampleRate = 24000;
        cfg.channelCount = 1;
    }
    return cfg;
}

- (void)handleAudioSampleBuffer:(CMSampleBufferRef)sampleBuffer {
    if (!self.audioEnabled || !CMSampleBufferDataIsReady(sampleBuffer)) return;
    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (!fmt) return;
    const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt);
    if (!asbd || asbd->mSampleRate < 8000.0 || asbd->mChannelsPerFrame == 0) return;

    size_t ablSize = 0;
    CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, &ablSize, NULL, 0, NULL, NULL, 0, NULL);
    if (ablSize == 0 || ablSize > 4096) return;

    uint8_t ablStorage[4096];
    AudioBufferList *abl = (AudioBufferList *)ablStorage;
    CMBlockBufferRef blockBuf = NULL;
    OSStatus st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer, NULL, abl, ablSize, NULL, NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, &blockBuf);
    if (st != noErr || !blockBuf || abl->mNumberBuffers == 0) {
        if (blockBuf) CFRelease(blockBuf);
        return;
    }

    BOOL isFloat = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    BOOL isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t bits = asbd->mBitsPerChannel;
    uint32_t channels = asbd->mChannelsPerFrame;
    size_t numFrames = (size_t)CMSampleBufferGetNumSamples(sampleBuffer);
    if (numFrames == 0) {
        CFRelease(blockBuf);
        return;
    }

    double step = asbd->mSampleRate / 24000.0;
    double fi = self.audioPhase;
    int16_t tmp[2048];
    size_t outCount = 0;

    while ((size_t)fi < numFrames) {
        size_t idx = (size_t)fi;
        float mono = 0.0f;
        if (isFloat && bits == 32) {
            if (isNonInterleaved || abl->mNumberBuffers >= channels) {
                uint32_t nbuf = abl->mNumberBuffers < channels ? abl->mNumberBuffers : channels;
                for (uint32_t c = 0; c < nbuf; c++) {
                    const float *p = (const float *)abl->mBuffers[c].mData;
                    if (p && (idx + 1) * sizeof(float) <= abl->mBuffers[c].mDataByteSize) {
                        mono += p[idx];
                    }
                }
                mono /= (float)(nbuf > 0 ? nbuf : 1);
            } else {
                const float *p = (const float *)abl->mBuffers[0].mData;
                if (p && (idx + 1) * channels * sizeof(float) <= abl->mBuffers[0].mDataByteSize) {
                    for (uint32_t c = 0; c < channels; c++) {
                        mono += p[idx * channels + c];
                    }
                    mono /= (float)channels;
                }
            }
        } else if (!isFloat && bits == 16) {
            const int16_t *p = (const int16_t *)abl->mBuffers[0].mData;
            if (p && (idx + 1) * channels * sizeof(int16_t) <= abl->mBuffers[0].mDataByteSize) {
                float acc = 0.0f;
                for (uint32_t c = 0; c < channels; c++) {
                    acc += (float)p[idx * channels + c] / 32768.0f;
                }
                mono = acc / (float)channels;
            }
        }
        if (mono > 1.0f) mono = 1.0f;
        else if (mono < -1.0f) mono = -1.0f;
        tmp[outCount++] = (int16_t)(mono * 32767.0f);
        if (outCount == 2048) {
            os_unfair_lock_lock(&_audioLock);
            if (self.audioPcm.length < 48000) {
                [self.audioPcm appendBytes:tmp length:outCount * sizeof(int16_t)];
            }
            os_unfair_lock_unlock(&_audioLock);
            outCount = 0;
        }
        fi += step;
    }
    self.audioPhase = fi - (double)numFrames;
    if (outCount > 0) {
        os_unfair_lock_lock(&_audioLock);
        if (self.audioPcm.length < 48000) {
            [self.audioPcm appendBytes:tmp length:outCount * sizeof(int16_t)];
        }
        os_unfair_lock_unlock(&_audioLock);
    }
    CFRelease(blockBuf);
}

- (void)clearAudio {
    os_unfair_lock_lock(&_audioLock);
    [self.audioPcm setLength:0];
    os_unfair_lock_unlock(&_audioLock);
    self.audioPhase = 0.0;
}

- (int32_t)popAudioSamples:(int16_t *)outPcm max:(int32_t)maxSamples {
    os_unfair_lock_lock(&_audioLock);
    NSUInteger availBytes = self.audioPcm.length;
    NSUInteger availSamples = availBytes / sizeof(int16_t);
    NSUInteger take = availSamples < (NSUInteger)maxSamples ? availSamples : (NSUInteger)maxSamples;
    if (take > 0) {
        NSUInteger takeBytes = take * sizeof(int16_t);
        memcpy(outPcm, self.audioPcm.bytes, takeBytes);
        [self.audioPcm replaceBytesInRange:NSMakeRange(0, takeBytes) withBytes:NULL length:0];
    }
    os_unfair_lock_unlock(&_audioLock);
    return (int32_t)take;
}

- (void)teardownPrivacyWindows {
    if (self.privacyWindows.count == 0) {
        self.privacyEnabled = NO;
        return;
    }
    for (NSWindow *win in self.privacyWindows) {
        [win setAlphaValue:0.0];
        [win orderOut:nil];
        [win close];
    }
    [self.privacyWindows removeAllObjects];
    [CATransaction flush];
    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, false);
    self.privacyEnabled = NO;
}

- (BOOL)applyContentFilterExcludingOverlay:(BOOL)exclude API_AVAILABLE(macos(12.3)) {
    if (!self.stream) return NO;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block SCShareableContent *content = nil;
    __block NSError *contentErr = nil;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                              onScreenWindowsOnly:YES
                                                completionHandler:^(SCShareableContent *sc, NSError *err) {
        content = sc;
        contentErr = err;
        dispatch_semaphore_signal(sem);
    }];
    if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0 || contentErr || !content) {
        return NO;
    }
    SCDisplay *target = nil;
    uint32_t want = self.displayId ? self.displayId : CGMainDisplayID();
    for (SCDisplay *d in content.displays) {
        if (d.displayID == want) { target = d; break; }
    }
    if (!target) target = content.displays.firstObject;
    if (!target) return NO;

    NSMutableArray<SCWindow *> *excluded = [NSMutableArray array];
    if (exclude) {
        if (self.privacyWindows.count == 0) return NO;
        NSMutableSet<NSNumber *> *wantIds = [NSMutableSet setWithCapacity:self.privacyWindows.count];
        for (NSWindow *w in self.privacyWindows) {
            if (w.windowNumber > 0) {
                [wantIds addObject:@((uint32_t)w.windowNumber)];
            }
        }
        pid_t myPid = getpid();
        NSUInteger matchedOwned = 0;
        for (SCWindow *scw in content.windows) {
            if ([wantIds containsObject:@(scw.windowID)]) {
                [excluded addObject:scw];
                matchedOwned++;
            } else if (scw.owningApplication && scw.owningApplication.processID == myPid) {
                [excluded addObject:scw];
            }
        }
        // Safety guard: refuse to keep overlay up unless every created overlay window
        // is verified present in the SCContentFilter exclusion list.
        if (matchedOwned < wantIds.count || excluded.count == 0) {
            NSLog(@"privacy: safety abort (matched %lu/%lu overlay windows in SCShareableContent)",
                  (unsigned long)matchedOwned, (unsigned long)wantIds.count);
            return NO;
        }
    }

    SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:target excludingWindows:excluded];
    dispatch_semaphore_t updSem = dispatch_semaphore_create(0);
    __block NSError *updErr = nil;
    [self.stream updateContentFilter:filter completionHandler:^(NSError *err) {
        updErr = err;
        dispatch_semaphore_signal(updSem);
    }];
    if (dispatch_semaphore_wait(updSem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC)) != 0 || updErr) {
        NSLog(@"privacy: updateContentFilter failed: %@", updErr.localizedDescription);
        return NO;
    }
    return YES;
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer ofType:(SCStreamOutputType)type {
    (void)stream;
    if (self.stopped) return;
    if (@available(macOS 13.0, *)) {
        if (type == SCStreamOutputTypeAudio) {
            [self handleAudioSampleBuffer:sampleBuffer];
            return;
        }
    }
    if (type != SCStreamOutputTypeScreen || !self.encoder) return;
    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (!pb) return;

    CMTime pts = CMSampleBufferGetPresentationTimeStamp(sampleBuffer);
    // Retain latest frame for still-frame quality polish after screen motion stops.
    os_unfair_lock_lock(&_lastFrameLock);
    if (_lastPixelBuffer != pb) {
        if (_lastPixelBuffer) CVPixelBufferRelease(_lastPixelBuffer);
        _lastPixelBuffer = CVPixelBufferRetain(pb);
    }
    _lastPts = pts;
    os_unfair_lock_unlock(&_lastFrameLock);

    NSDictionary *frameProps = nil;
    if (self.forceNextKey) {
        self.forceNextKey = NO;
        frameProps = @{(__bridge NSString *)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES};
    }
    VTCompressionSessionEncodeFrame(
        self.encoder,
        pb,
        pts,
        kCMTimeInvalid,
        (__bridge CFDictionaryRef)frameProps,
        NULL,
        NULL
    );
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    if (error) {
        self.lastError = error.localizedDescription ?: @"SCStream stopped with error";
    }
    [self.cond lock];
    self.stopped = YES;
    [self.cond broadcast];
    [self.cond unlock];
}

@end

// --- C ABI exported to Rust --------------------------------------------------

typedef int (*CGSSeedFn)(void);
static NSArray<NSArray *> *gCursorTable = nil;
static CGSSeedFn gCursorSeedFn = NULL;
static os_unfair_lock gCursorLock = OS_UNFAIR_LOCK_INIT;
static int gLastCursorSeed = -1;
static int32_t gLastCursorId = 0;

void mac_init_app(void) {
    @autoreleasepool {
        static dispatch_once_t onceToken;
        dispatch_once(&onceToken, ^{
            [NSApplication sharedApplication];
            [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];
            [NSApp finishLaunching];
            gCursorSeedFn = (CGSSeedFn)dlsym(RTLD_DEFAULT, "CGSCurrentCursorSeed");

            NSMutableArray<NSArray *> *list = [NSMutableArray array];
            void (^add)(int32_t, NSCursor *) = ^(int32_t code, NSCursor *c) {
                if (!c) return;
                NSData *d = c.image.TIFFRepresentation;
                if (d.length > 0) {
                    [list addObject:@[@(code), d]];
                }
            };
            add(0, [NSCursor arrowCursor]);
            add(1, [NSCursor IBeamCursor]);
            add(2, [NSCursor pointingHandCursor]);
            add(3, [NSCursor crosshairCursor]);
            add(4, [NSCursor resizeLeftRightCursor]);
            add(4, [NSCursor resizeLeftCursor]);
            add(4, [NSCursor resizeRightCursor]);
            add(5, [NSCursor resizeUpDownCursor]);
            add(5, [NSCursor resizeUpCursor]);
            add(5, [NSCursor resizeDownCursor]);
            add(8, [NSCursor operationNotAllowedCursor]);
            add(9, [NSCursor openHandCursor]);
            add(10, [NSCursor closedHandCursor]);
            add(11, [NSCursor dragCopyCursor]);
            add(17, [NSCursor IBeamCursorForVerticalLayout]);
            add(18, [NSCursor contextualMenuCursor]);
            add(19, [NSCursor dragLinkCursor]);
            if (@available(macOS 15.0, *)) {
                add(6, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionTopLeft
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(6, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionBottomRight
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(7, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionTopRight
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(7, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionBottomLeft
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(4, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionLeft
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(4, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionRight
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(5, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionTop
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(5, [NSCursor frameResizeCursorFromPosition:NSCursorFrameResizePositionBottom
                                                  inDirections:NSCursorFrameResizeDirectionsAll]);
                add(13, [NSCursor columnResizeCursor]);
                add(14, [NSCursor rowResizeCursor]);
                add(15, [NSCursor zoomInCursor]);
                add(16, [NSCursor zoomOutCursor]);
            }
            gCursorTable = [list copy];
        });
    }
}

int32_t mac_current_cursor_shape_id(void) {
    os_unfair_lock_lock(&gCursorLock);
    if (gCursorSeedFn) {
        int seed = gCursorSeedFn();
        if (seed == gLastCursorSeed) {
            int32_t cached = gLastCursorId;
            os_unfair_lock_unlock(&gCursorLock);
            return cached;
        }
        gLastCursorSeed = seed;
    }
    os_unfair_lock_unlock(&gCursorLock);

    int32_t result = 0;
    @autoreleasepool {
        NSArray<NSArray *> *table = gCursorTable;
        if (table.count > 0) {
            NSCursor *cur = [NSCursor currentSystemCursor];
            NSData *curData = cur ? cur.image.TIFFRepresentation : nil;
            if (curData.length > 0) {
                for (NSArray *row in table) {
                    NSData *refData = row[1];
                    if (refData.length == curData.length && [curData isEqualToData:refData]) {
                        result = [row[0] intValue];
                        break;
                    }
                }
            }
        }
    }

    os_unfair_lock_lock(&gCursorLock);
    gLastCursorId = result;
    os_unfair_lock_unlock(&gCursorLock);
    return result;
}

uint32_t mac_clipboard_change_count(void) {
    @autoreleasepool {
        return (uint32_t)[[NSPasteboard generalPasteboard] changeCount];
    }
}

int32_t mac_clipboard_get_text(uint8_t *out_buf, int32_t out_cap) {
    if (!out_buf || out_cap <= 0) return -1;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        NSString *s = [pb stringForType:NSPasteboardTypeString];
        if (!s || s.length == 0) return 0;
        NSData *utf8 = [s dataUsingEncoding:NSUTF8StringEncoding];
        if (!utf8 || utf8.length == 0 || (int32_t)utf8.length > out_cap) return 0;
        memcpy(out_buf, utf8.bytes, utf8.length);
        return (int32_t)utf8.length;
    }
}

int32_t mac_clipboard_set_text(const uint8_t *utf8_ptr, int32_t utf8_len) {
    if (!utf8_ptr || utf8_len < 0) return 0;
    @autoreleasepool {
        NSString *s = [[NSString alloc] initWithBytes:utf8_ptr
                                               length:(NSUInteger)utf8_len
                                             encoding:NSUTF8StringEncoding];
        if (!s) return 0;
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        return [pb setString:s forType:NSPasteboardTypeString] ? 1 : 0;
    }
}

int32_t mac_clipboard_get_image_rgba(uint32_t *out_w, uint32_t *out_h, uint8_t *out_buf, int32_t out_cap) {
    if (!out_w || !out_h || !out_buf || out_cap <= 0) return 0;
    @autoreleasepool {
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        NSData *data = [pb dataForType:NSPasteboardTypePNG];
        if (!data || data.length == 0) data = [pb dataForType:NSPasteboardTypeTIFF];
        if (!data || data.length == 0) return 0;
        NSImage *img = [[NSImage alloc] initWithData:data];
        if (!img) return 0;
        CGImageRef cg = [img CGImageForProposedRect:NULL context:nil hints:nil];
        if (!cg) return 0;
        size_t sw = CGImageGetWidth(cg);
        size_t sh = CGImageGetHeight(cg);
        if (sw == 0 || sh == 0) return 0;
        size_t dw = sw, dh = sh;
        if (dw > 1920) {
            dh = (sh * 1920) / sw;
            dw = 1920;
        }
        size_t maxPixels = (size_t)out_cap / 4;
        if (dw * dh > maxPixels && maxPixels > 0) {
            double scale = sqrt((double)maxPixels / (double)(dw * dh));
            dw = (size_t)floor((double)dw * scale);
            dh = (size_t)floor((double)dh * scale);
        }
        if (dw == 0 || dh == 0 || dw * dh * 4 > (size_t)out_cap) return 0;
        CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!cs) return 0;
        memset(out_buf, 0, dw * dh * 4);
        CGContextRef ctx = CGBitmapContextCreate(
            out_buf, dw, dh, 8, dw * 4, cs,
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
        );
        CGColorSpaceRelease(cs);
        if (!ctx) return 0;
        CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
        CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)dw, (CGFloat)dh), cg);
        CGContextRelease(ctx);
        *out_w = (uint32_t)dw;
        *out_h = (uint32_t)dh;
        return (int32_t)(dw * dh * 4);
    }
}

int32_t mac_clipboard_set_image_rgba(uint32_t w, uint32_t h, const uint8_t *rgba_ptr, int32_t rgba_len) {
    if (w == 0 || h == 0 || !rgba_ptr) return 0;
    size_t expected = (size_t)w * (size_t)h * 4;
    if ((size_t)rgba_len < expected) return 0;
    @autoreleasepool {
        CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!cs) return 0;
        // Copy into mutable buffer so CGBitmapContext never mutates caller const memory.
        NSMutableData *copy = [NSMutableData dataWithBytes:rgba_ptr length:expected];
        CGContextRef ctx = CGBitmapContextCreate(
            copy.mutableBytes, w, h, 8, (size_t)w * 4, cs,
            kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big
        );
        CGColorSpaceRelease(cs);
        if (!ctx) return 0;
        CGImageRef img = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        if (!img) return 0;
        NSBitmapImageRep *rep = [[NSBitmapImageRep alloc] initWithCGImage:img];
        CGImageRelease(img);
        if (!rep) return 0;
        NSData *png = [rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
        NSData *tiff = [rep TIFFRepresentation];
        NSPasteboard *pb = [NSPasteboard generalPasteboard];
        [pb clearContents];
        BOOL ok = NO;
        if (png.length > 0) ok = [pb setData:png forType:NSPasteboardTypePNG] || ok;
        if (tiff.length > 0) ok = [pb setData:tiff forType:NSPasteboardTypeTIFF] || ok;
        return ok ? 1 : 0;
    }
}

int32_t mac_check_screen_recording(void) {
    if (@available(macOS 10.15, *)) {
        return CGPreflightScreenCaptureAccess() ? 1 : 0;
    }
    return 1;
}

int32_t mac_check_accessibility(void) {
    return AXIsProcessTrusted() ? 1 : 0;
}

static os_unfair_lock gWakeLock = OS_UNFAIR_LOCK_INIT;
static IOPMAssertionID gWakeAssertionId = kIOPMNullAssertionID;

// Public IOKit power management API (macOS 10.7.3+): declare local user activity
// to power on a sleeping display and reset the idle display sleep timer.
int32_t mac_wake_display(void) {
    os_unfair_lock_lock(&gWakeLock);
    IOReturn ret = IOPMAssertionDeclareUserActivity(
        CFSTR("omni-agent-remote wake display"),
        kIOPMUserActiveLocal,
        &gWakeAssertionId
    );
    os_unfair_lock_unlock(&gWakeLock);
    return (ret == kIOReturnSuccess) ? 1 : 0;
}

int32_t mac_list_displays(MacDisplayInfo *out_buf, int32_t max_count) {
    if (!out_buf || max_count <= 0) return 0;
    uint32_t ids[16];
    uint32_t count = 0;
    if (CGGetActiveDisplayList(16, ids, &count) != kCGErrorSuccess) return 0;
    CGDirectDisplayID mainId = CGMainDisplayID();
    int32_t written = 0;
    for (uint32_t i = 0; i < count && written < max_count; i++) {
        CGDirectDisplayID did = ids[i];
        CGRect b = CGDisplayBounds(did);
        // CGDisplayPixelsWide returns logical points on macOS Retina HiDPI displays;
        // query CGDisplayModeGetPixelWidth/Height to get true physical backing pixels.
        size_t pw = CGDisplayPixelsWide(did);
        size_t ph = CGDisplayPixelsHigh(did);
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(did);
        if (mode) {
            size_t mpw = CGDisplayModeGetPixelWidth(mode);
            size_t mph = CGDisplayModeGetPixelHeight(mode);
            if (mpw > 0 && mph > 0) {
                pw = mpw;
                ph = mph;
            }
            CGDisplayModeRelease(mode);
        }
        out_buf[written].display_id = did;
        out_buf[written].origin_x = (int32_t)b.origin.x;
        out_buf[written].origin_y = (int32_t)b.origin.y;
        out_buf[written].point_w = (int32_t)b.size.width;
        out_buf[written].point_h = (int32_t)b.size.height;
        out_buf[written].pixel_w = (int32_t)pw;
        out_buf[written].pixel_h = (int32_t)ph;
        out_buf[written].is_primary = (did == mainId) ? 1 : 0;
        written++;
    }
    return written;
}

void *mac_capture_start(
    uint32_t display_id,
    int32_t enc_w,
    int32_t enc_h,
    int32_t fps,
    int32_t bitrate_kbps,
    char *err_buf,
    int32_t err_len
) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            MacCaptureEngine *eng = [MacCaptureEngine new];
            eng.cond = [NSCondition new];
            eng.queue = [NSMutableArray array];
            eng.privacyWindows = [NSMutableArray array];
            eng.privacyEnabled = NO;
            eng.displayId = display_id ? display_id : CGMainDisplayID();
            eng.audioPcm = [NSMutableData dataWithCapacity:16384];
            eng.audioLock = OS_UNFAIR_LOCK_INIT;
            eng.lastFrameLock = OS_UNFAIR_LOCK_INIT;
            eng.lastPixelBuffer = NULL;
            eng.lastPts = kCMTimeInvalid;
            eng.audioEnabled = NO;
            eng.audioPhase = 0.0;
            eng.captureQueue = dispatch_queue_create("com.omni.streamer.sck", DISPATCH_QUEUE_SERIAL);
            eng.audioQueue = dispatch_queue_create("com.omni.streamer.sck.audio", DISPATCH_QUEUE_SERIAL);

            NSString *encErr = nil;
            if (![eng setupEncoderWithWidth:enc_w height:enc_h fps:fps bitrateKbps:bitrate_kbps error:&encErr]) {
                if (err_buf && err_len > 0) {
                    snprintf(err_buf, (size_t)err_len, "%s", encErr.UTF8String ?: "encoder init failed");
                }
                return NULL;
            }

            dispatch_semaphore_t sem = dispatch_semaphore_create(0);
            __block SCShareableContent *content = nil;
            __block NSError *contentErr = nil;
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                                      onScreenWindowsOnly:YES
                                                        completionHandler:^(SCShareableContent *sc, NSError *err) {
                content = sc;
                contentErr = err;
                dispatch_semaphore_signal(sem);
            }];
            if (dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0 || contentErr || !content) {
                if (err_buf && err_len > 0) {
                    const char *msg = contentErr ? contentErr.localizedDescription.UTF8String : "SCShareableContent timeout";
                    snprintf(err_buf, (size_t)err_len, "%s", msg ?: "SCShareableContent failed");
                }
                if (eng.encoder) {
                    VTCompressionSessionInvalidate(eng.encoder);
                    CFRelease(eng.encoder);
                    eng.encoder = NULL;
                }
                return NULL;
            }

            SCDisplay *target = nil;
            uint32_t want = display_id ? display_id : CGMainDisplayID();
            for (SCDisplay *d in content.displays) {
                if (d.displayID == want) { target = d; break; }
            }
            if (!target) target = content.displays.firstObject;
            if (!target) {
                if (err_buf && err_len > 0) snprintf(err_buf, (size_t)err_len, "no active SCDisplay");
                return NULL;
            }

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:target excludingWindows:@[]];
            SCStreamConfiguration *cfg = [eng buildStreamConfig];

            SCStream *stream = [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:eng];
            NSError *addErr = nil;
            if (![stream addStreamOutput:eng type:SCStreamOutputTypeScreen sampleHandlerQueue:eng.captureQueue error:&addErr]) {
                if (err_buf && err_len > 0) {
                    snprintf(err_buf, (size_t)err_len, "%s", addErr.localizedDescription.UTF8String ?: "addStreamOutput failed");
                }
                return NULL;
            }
            if (@available(macOS 13.0, *)) {
                NSError *audioAddErr = nil;
                if (![stream addStreamOutput:eng type:SCStreamOutputTypeAudio sampleHandlerQueue:eng.audioQueue error:&audioAddErr]) {
                    NSLog(@"audio: addStreamOutput(Audio) warning: %@", audioAddErr.localizedDescription);
                }
            }
            eng.stream = stream;

            __block NSError *startErr = nil;
            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            [stream startCaptureWithCompletionHandler:^(NSError *err) {
                startErr = err;
                dispatch_semaphore_signal(startSem);
            }];
            if (dispatch_semaphore_wait(startSem, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0 || startErr) {
                if (err_buf && err_len > 0) {
                    const char *msg = startErr ? startErr.localizedDescription.UTF8String : "startCapture timeout";
                    snprintf(err_buf, (size_t)err_len, "%s", msg ?: "startCapture failed");
                }
                return NULL;
            }
            return (__bridge_retained void *)eng;
        } else {
            if (err_buf && err_len > 0) snprintf(err_buf, (size_t)err_len, "ScreenCaptureKit requires macOS 12.3+");
            return NULL;
        }
    }
}

void mac_capture_set_params(void *handle, int32_t fps, int32_t bitrate_kbps) {
    if (!handle) return;
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
    BOOL changedEnc = NO;
    if (fps > 0 && fps != eng.fps) {
        eng.fps = fps;
        changedEnc = YES;
        if (@available(macOS 12.3, *)) {
            if (eng.stream) {
                SCStreamConfiguration *cfg = [eng buildStreamConfig];
                [eng.stream updateConfiguration:cfg completionHandler:^(NSError *err) { (void)err; }];
            }
        }
    }
    if (bitrate_kbps > 0 && bitrate_kbps != eng.bitrateKbps) {
        int32_t prev = eng.bitrateKbps;
        eng.bitrateKbps = bitrate_kbps;
        changedEnc = YES;
        if (prev > 0 && bitrate_kbps > (prev * 12) / 10) {
            // Immediate IDR when stepping up quality significantly so sharp text arrives right away.
            eng.forceNextKey = YES;
        }
    }
    if (changedEnc && eng.encoder) {
        [eng applyEncoderRateControl];
    }
}

void mac_capture_set_audio(void *handle, int32_t enabled) {
    if (!handle) return;
    @autoreleasepool {
        MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
        BOOL want = enabled != 0;
        if (eng.audioEnabled == want) return;
        eng.audioEnabled = want;
        [eng clearAudio];
        if (@available(macOS 13.0, *)) {
            if (eng.stream) {
                SCStreamConfiguration *cfg = [eng buildStreamConfig];
                [eng.stream updateConfiguration:cfg completionHandler:^(NSError *err) {
                    if (err) NSLog(@"audio: updateConfiguration error: %@", err.localizedDescription);
                }];
            }
        }
    }
}

int32_t mac_capture_pop_audio(void *handle, int16_t *out_pcm, int32_t max_samples) {
    if (!handle || !out_pcm || max_samples <= 0) return 0;
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
    return [eng popAudioSamples:out_pcm max:max_samples];
}

// Enable/disable privacy overlay using SCContentFilter excludingWindows (NEVER NSWindowSharingNone).
// Must be invoked on the main thread. Returns authoritative privacy state (1=on, 0=off).
int32_t mac_capture_set_privacy(void *handle, int32_t enabled) {
    if (!handle) return 0;
    @autoreleasepool {
        MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
        if (@available(macOS 12.3, *)) {
            if (enabled != 0) {
                if (eng.privacyEnabled) return 1;
                NSArray<NSScreen *> *screens = [NSScreen screens];
                if (screens.count == 0) return 0;
                for (NSScreen *scr in screens) {
                    NSWindow *win = [[NSWindow alloc] initWithContentRect:scr.frame
                                                                styleMask:NSWindowStyleMaskBorderless
                                                                  backing:NSBackingStoreBuffered
                                                                    defer:NO];
                    [win setReleasedWhenClosed:NO];
                    [win setBackgroundColor:[NSColor blackColor]];
                    [win setOpaque:YES];
                    [win setAlphaValue:1.0];
                    [win setLevel:NSScreenSaverWindowLevel];
                    [win setIgnoresMouseEvents:YES];
                    // Keep default NSWindowSharingReadOnly so SCShareableContent lists the window
                    // and SCContentFilter excludingWindows excludes it from remote capture.
                    [win setCollectionBehavior:
                        NSWindowCollectionBehaviorCanJoinAllSpaces |
                        NSWindowCollectionBehaviorFullScreenAuxiliary |
                        NSWindowCollectionBehaviorStationary];
                    [win orderFrontRegardless];
                    [eng.privacyWindows addObject:win];
                }
                [CATransaction flush];
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.08, false);
                if (![eng applyContentFilterExcludingOverlay:YES]) {
                    [eng teardownPrivacyWindows];
                    return 0;
                }
                eng.privacyEnabled = YES;
                eng.forceNextKey = YES;
                return 1;
            } else {
                [eng teardownPrivacyWindows];
                [eng applyContentFilterExcludingOverlay:NO];
                eng.forceNextKey = YES;
                return 0;
            }
        }
        return 0;
    }
}

void mac_pump_runloop(void) {
    @autoreleasepool {
        CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.001, true);
    }
}

void mac_capture_force_idr(void *handle) {
    if (!handle) return;
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
    eng.forceNextKey = YES;
}

// Re-encode the last retained CVPixelBuffer for static-screen quality refinement
// after SCStream goes quiet (motion stops). Returns 1 if submitted, 0 otherwise.
int32_t mac_capture_refine_last_frame(void *handle) {
    if (!handle) return 0;
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
    return [eng refineLastFrame];
}

// Returns: 1 = got frame, 0 = timeout or buffer too small (*out_len > out_cap), -1 = stopped/error
int32_t mac_capture_pop_frame(
    void *handle,
    uint8_t *out_buf,
    int32_t out_cap,
    int32_t *out_len,
    int64_t *out_pts_ms,
    int32_t *out_is_key,
    MacFrameQueueSample *out_queue_sample,
    int32_t timeout_ms
) {
    if (!handle || !out_len || !out_pts_ms || !out_is_key) return -1;
    MacCaptureEngine *eng = (__bridge MacCaptureEngine *)handle;
    [eng.cond lock];
    if (eng.queue.count == 0 && !eng.stopped) {
        NSDate *until = [NSDate dateWithTimeIntervalSinceNow:(double)timeout_ms / 1000.0];
        [eng.cond waitUntilDate:until];
    }
    if (eng.queue.count == 0) {
        int32_t rc = eng.stopped ? -1 : 0;
        [eng.cond unlock];
        return rc;
    }
    MacEncodedFrame *f = eng.queue.firstObject;
    int32_t len = (int32_t)f.data.length;
    if (out_buf && out_cap > 0 && out_cap < len) {
        // Keep the frame at the head of the queue so caller can resize and retry
        // without dropping a large Retina IDR keyframe.
        *out_len = len;
        *out_pts_ms = f.pts_ms;
        *out_is_key = f.is_key;
        [eng.cond unlock];
        return 0;
    }
    if (out_queue_sample) {
        uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
        out_queue_sample->wait_us = (now >= f.enqueued_ns) ? (now - f.enqueued_ns) / 1000 : 0;
        out_queue_sample->overflow = eng.queueOverflowSincePop;
        out_queue_sample->depth = (uint32_t)eng.queue.count;
        eng.queueOverflowSincePop = 0;
    }
    [eng.queue removeObjectAtIndex:0];
    [eng.cond unlock];

    *out_len = len;
    *out_pts_ms = f.pts_ms;
    *out_is_key = f.is_key;
    if (out_buf && out_cap >= len) {
        memcpy(out_buf, f.data.bytes, (size_t)len);
    }
    return 1;
}

void mac_capture_stop(void *handle) {
    if (!handle) return;
    @autoreleasepool {
        MacCaptureEngine *eng = (__bridge_transfer MacCaptureEngine *)handle;
        [eng teardownPrivacyWindows];
        [eng.cond lock];
        eng.stopped = YES;
        [eng.cond broadcast];
        [eng.cond unlock];
        if (@available(macOS 12.3, *)) {
            if (eng.stream) {
                dispatch_semaphore_t sem = dispatch_semaphore_create(0);
                [eng.stream stopCaptureWithCompletionHandler:^(NSError *err) {
                    (void)err;
                    dispatch_semaphore_signal(sem);
                }];
                dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC));
                eng.stream = nil;
            }
        }
        if (eng.encoder) {
            VTCompressionSessionCompleteFrames(eng.encoder, kCMTimeInvalid);
            VTCompressionSessionInvalidate(eng.encoder);
            CFRelease(eng.encoder);
            eng.encoder = NULL;
        }
        [eng clearLastFrame];
    }
}
