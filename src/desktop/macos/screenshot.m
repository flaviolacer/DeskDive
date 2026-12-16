#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

// The completion handler may outlive a timed-out caller. Keep all its state
// on the heap and never expose Rust buffers to an asynchronous callback.
@interface DDFrame : NSObject
@property(nonatomic) CGImageRef image;
@property(nonatomic) NSInteger error;
@end
@implementation DDFrame
- (void)dealloc {
    if (_image) CGImageRelease(_image);
}
@end

bool dd_has_screenshots(void) {
    if (@available(macOS 14.0, *)) return true;
    return false;
}

CGImageRef dd_screenshot(uint32_t displayID, uint32_t width, uint32_t height,
                         uint32_t canvas, uint32_t pill, int64_t *status) {
    @autoreleasepool {
        if (@available(macOS 14.0, *)) {
            DDFrame *frame = [DDFrame new];
            dispatch_semaphore_t done = dispatch_semaphore_create(0);
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                onScreenWindowsOnly:NO completionHandler:^(SCShareableContent *content, NSError *err) {
                SCDisplay *target = nil;
                for (SCDisplay *display in content.displays) {
                    if (display.displayID == displayID) {
                        target = display;
                        break;
                    }
                }
                if (!target) {
                    frame.error = err ? err.code : ENODEV;
                    dispatch_semaphore_signal(done);
                    return;
                }
                NSMutableArray<SCWindow *> *excluded = [NSMutableArray array];
                for (SCWindow *window in content.windows) {
                    if (window.windowID == canvas || window.windowID == pill)
                        [excluded addObject:window];
                }
                SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:target
                    excludingWindows:excluded];
                SCStreamConfiguration *config = [SCStreamConfiguration new];
                config.width = width;
                config.height = height;
                config.showsCursor = NO;
                [SCScreenshotManager captureImageWithFilter:filter configuration:config
                    completionHandler:^(CGImageRef image, NSError *error) {
                    if (image) frame.image = CGImageRetain(image);
                    else frame.error = error ? error.code : EIO;
                    dispatch_semaphore_signal(done);
                }];
            }];
            if (dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC))) {
                *status = ETIMEDOUT;
                return NULL;
            }
            *status = frame.error;
            return frame.image ? CGImageRetain(frame.image) : NULL;
        }
        *status = ENOTSUP;
        return NULL;
    }
}
