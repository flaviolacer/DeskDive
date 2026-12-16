#import <Cocoa/Cocoa.h>

static BOOL eligible(NSRunningApplication *app) {
    return app.activationPolicy == NSApplicationActivationPolicyRegular &&
           !app.terminated && app.localizedName.length > 0;
}

// Only app names, never paths, arguments or window titles.
size_t dd_running_apps(void *buffer, size_t capacity) {
    @autoreleasepool {
        NSMutableArray *names = [NSMutableArray array];
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            if (eligible(app)) [names addObject:app.localizedName];
        }
        NSData *data = [NSJSONSerialization dataWithJSONObject:names options:0 error:nil];
        if (!data || data.length > capacity) return 0;
        [data getBytes:buffer length:data.length];
        return data.length;
    }
}

// Do not launch applications, resolve file paths or guess between duplicates.
int32_t dd_focus_running_app(const char *name) {
    @autoreleasepool {
        NSString *target = [NSString stringWithUTF8String:name];
        NSRunningApplication *match = nil;
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            if (!eligible(app) ||
                [app.localizedName caseInsensitiveCompare:target] != NSOrderedSame) continue;
            if (match) return 0;
            match = app;
        }
        if (!match) return 0;
        if (!match.active) {
            NSApplicationActivationOptions options = 0;
            if (@available(macOS 14.0, *)) {
                [NSApp yieldActivationToApplication:match];
            } else {
                options = NSApplicationActivateIgnoringOtherApps;
            }
            if (![match activateWithOptions:options]) return -1;
        }
        return match.processIdentifier;
    }
}

int32_t dd_foreground_pid(void) {
    @autoreleasepool {
        return NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
    }
}
