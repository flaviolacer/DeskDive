// All coordinates here are global AppKit points, including on Retina displays.
// The single HUD and its standalone panels live on the main thread.
#import <Cocoa/Cocoa.h>

static __weak NSPanel *bar;
static __weak NSPanel *auxiliary;
static NSDictionary *anchor;
static NSRect lastArea;

static NSURL *positionURL(void) {
    return [NSFileManager.defaultManager.homeDirectoryForCurrentUser
        URLByAppendingPathComponent:@".config/deskdive/position.json"];
}

static NSString *displayKey(NSScreen *screen) {
    NSNumber *number = screen.deviceDescription[@"NSScreenNumber"];
    CFUUIDRef uuid = CGDisplayCreateUUIDFromDisplayID(number.unsignedIntValue);
    if (!uuid) return number.stringValue;
    NSString *key = CFBridgingRelease(CFUUIDCreateString(NULL, uuid));
    CFRelease(uuid);
    return key;
}

static NSDictionary *loadAnchor(void) {
    NSData *data = [NSData dataWithContentsOfURL:positionURL()];
    if (!data || data.length > 4096) return nil;
    NSDictionary *d = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (![d isKindOfClass:NSDictionary.class] || ![d[@"display"] isKindOfClass:NSString.class]) return nil;
    for (NSString *key in @[@"centerX", @"top"]) {
        NSNumber *n = d[key];
        if (![n isKindOfClass:NSNumber.class] || !(n.doubleValue >= 0 && n.doubleValue <= 1)) return nil;
    }
    return d;
}

static NSRect fit(NSRect frame, NSRect area) {
    frame.origin.x = MAX(NSMinX(area), MIN(round(frame.origin.x), NSMaxX(area) - NSWidth(frame)));
    frame.origin.y = MAX(NSMinY(area), MIN(round(frame.origin.y), NSMaxY(area) - NSHeight(frame)));
    return frame;
}

static void centerOn(NSPanel *panel, NSScreen *screen) {
    NSRect area = screen.visibleFrame, frame = panel.frame;
    frame.origin.x = NSMidX(area) - NSWidth(frame) / 2;
    frame.origin.y = NSMidY(area) - NSHeight(frame) / 2;
    [panel setFrameOrigin:fit(frame, area).origin];
}

void dd_center_on_bar(NSPanel *panel) {
    auxiliary = panel;
    centerOn(panel, bar.screen ?: NSScreen.screens.firstObject);
}

// Resolve the saved display again on every layout. A temporary fallback must
// not overwrite the preferred display when it is unplugged.
void dd_bar_frame(NSPanel *panel, NSRect *frame) {
    if (bar != panel) {
        bar = panel;
        anchor = loadAnchor();
        lastArea = NSZeroRect;
    }
    NSScreen *target = nil;
    for (NSScreen *screen in NSScreen.screens) {
        if (anchor && [anchor[@"display"] isEqual:displayKey(screen)]) {
            target = screen;
            break;
        }
    }
    BOOL found = target != nil;
    if (!target) target = NSScreen.screens.firstObject;
    NSRect area = target.visibleFrame;
    CGFloat x = found ? [anchor[@"centerX"] doubleValue] : 0.5;
    CGFloat top = found ? [anchor[@"top"] doubleValue] * NSHeight(area) : 18;
    frame->origin.x = NSMinX(area) + x * NSWidth(area) - NSWidth(*frame) / 2;
    frame->origin.y = NSMaxY(area) - top - NSHeight(*frame);
    *frame = fit(*frame, area);
    if (!NSEqualRects(lastArea, area) && auxiliary.visible) centerOn(auxiliary, target);
    lastArea = area;
}

void dd_move_bar(NSPanel *panel, NSPoint pointer, NSPoint offset, bool dropped, NSRect *frame) {
    *frame = panel.frame;
    frame->origin = NSMakePoint(round(pointer.x - offset.x), round(pointer.y - offset.y));
    if (dropped) {
        NSScreen *target = panel.screen ?: NSScreen.screens.firstObject;
        for (NSScreen *screen in NSScreen.screens) {
            if (NSPointInRect(pointer, screen.frame)) { target = screen; break; }
        }
        NSRect area = target.visibleFrame;
        *frame = fit(*frame, area);
        anchor = @{@"display":displayKey(target),
                   @"centerX":@((NSMidX(*frame) - NSMinX(area)) / MAX(1, NSWidth(area))),
                   @"top":@((NSMaxY(area) - NSMaxY(*frame)) / MAX(1, NSHeight(area)))};
        NSURL *url = positionURL();
        NSError *error = nil;
        NSData *data = [NSJSONSerialization dataWithJSONObject:anchor options:0 error:&error];
        if (!data || ![NSFileManager.defaultManager createDirectoryAtURL:url.URLByDeletingLastPathComponent
                withIntermediateDirectories:YES attributes:nil error:&error] ||
            ![data writeToURL:url options:NSDataWritingAtomic error:&error]) {
            NSLog(@"DeskDive could not save the bar position (%ld)", (long)error.code);
        }
        if (auxiliary.visible) centerOn(auxiliary, target);
        lastArea = area;
    }
    [panel setFrameOrigin:frame->origin];
    // The event monitor consumes Quartz coordinates (top-left origin).
    frame->origin.y = NSMaxY(NSScreen.screens.firstObject.frame) - NSMaxY(*frame);
}
