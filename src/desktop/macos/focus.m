#import <Cocoa/Cocoa.h>

// Do not launch applications, resolve file paths or guess between duplicates.
int32_t dd_focus_running_app(const char *name) {
    @autoreleasepool {
        NSString *target = [NSString stringWithUTF8String:name];
        NSRunningApplication *match = nil;
        for (NSRunningApplication *app in NSWorkspace.sharedWorkspace.runningApplications) {
            if (app.activationPolicy != NSApplicationActivationPolicyRegular ||
                !app.localizedName.length ||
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
