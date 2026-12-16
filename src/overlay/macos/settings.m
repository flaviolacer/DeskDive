#import <Cocoa/Cocoa.h>
#import <Security/Security.h>

extern bool dd_settings_apply(const char *, const char *, bool);
extern void dd_settings_closed(void);
extern void dd_center_on_bar(NSPanel *panel);
extern int dd_cli_check(const char *, const char *, const char *, bool);
static BOOL isCLI(NSString *adapter) {
    return [@[@"codex-cli",@"claude-code",@"dsh"] containsObject:adapter ?: @""];
}
static NSString *cliState(int code) {
    switch (code) {
        case 1: return @"Login required";
        case 2: return @"Available";
        case 3: return @"DEEPSEEK_API_KEY required";
        case 4: return @"Connected";
        case 5: return @"Test failed · check login and model";
        default: return @"Unavailable";
    }
}

static NSString *const service = @"DeskDive.HUD.Brain";
static NSURL *fileURL(void) {
    NSURL *home = [NSFileManager.defaultManager homeDirectoryForCurrentUser];
    return [home URLByAppendingPathComponent:@".config/deskdive/hud.json"];
}
static NSDictionary *readProfile(void) {
    NSData *data = [NSData dataWithContentsOfURL:fileURL()];
    if (!data) return [NSFileManager.defaultManager fileExistsAtPath:fileURL().path] ? nil : @{};
    NSDictionary *dict = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    if (![dict isKindOfClass:NSDictionary.class]) return nil;
    for (id k in dict) if (![dict[k] isKindOfClass:NSString.class]) return nil;
    for (NSString *field in @[@"provider", @"adapter", @"model", @"endpoint", @"keychain", @"monitor", @"language"]) {
        if (dict.count && !dict[field]) return nil;
    }
    return dict;
}
static NSString *json(NSDictionary *d) {
    NSData *data = [NSJSONSerialization dataWithJSONObject:d options:0 error:nil];
    return [[NSString alloc] initWithData:data encoding:NSUTF8StringEncoding];
}
static NSMutableDictionary *query(NSDictionary *d) {
    NSString *account = [NSString stringWithFormat:@"%@|%@", d[@"provider"], d[@"endpoint"]];
    return [@{(__bridge id)kSecClass:(__bridge id)kSecClassGenericPassword,
              (__bridge id)kSecAttrService:service, (__bridge id)kSecAttrAccount:account} mutableCopy];
}
static NSString *lookup(NSDictionary *d) {
    if (![d[@"keychain"] isEqual:@"yes"]) return nil;
    NSMutableDictionary *q = query(d);
    q[(__bridge id)kSecReturnData] = @YES;
    CFTypeRef result = NULL;
    if (SecItemCopyMatching((__bridge CFDictionaryRef)q, &result) != errSecSuccess) return nil;
    return [[NSString alloc] initWithData:CFBridgingRelease(result) encoding:NSUTF8StringEncoding];
}
static BOOL writeKey(NSDictionary *d, NSString *key) {
    NSMutableDictionary *q = query(d);
    NSDictionary *attr = @{(__bridge id)kSecValueData:[key dataUsingEncoding:NSUTF8StringEncoding]};
    OSStatus result = SecItemUpdate((__bridge CFDictionaryRef)q, (__bridge CFDictionaryRef)attr);
    if (result == errSecItemNotFound) {
        [q addEntriesFromDictionary:attr];
        result = SecItemAdd((__bridge CFDictionaryRef)q, NULL);
    }
    return result == errSecSuccess;
}

bool dd_settings_restore(void) {
    @autoreleasepool {
        NSDictionary *d = readProfile();
        if (!d.count) return d != nil;
        if (isCLI(d[@"adapter"])) {
            if (![d[@"tested"] isEqual:@"yes"] || dd_cli_check([d[@"adapter"] UTF8String], [d[@"model"] UTF8String], [d[@"effort"] ?: @"" UTF8String], false) != 2) return false;
            return dd_settings_apply(json(d).UTF8String, NULL, true);
        }
        NSString *key = lookup(d);
        if ([d[@"keychain"] isEqual:@"yes"] && !key.length) return false;
        return dd_settings_apply(json(d).UTF8String, key.UTF8String, true);
    }
}

// Presets use fixed endpoints. Only Custom accepts a user-supplied origin.
static NSArray *providers(void) {
    return @[
        @[@"Default", @"", @"", @[]],
        @[@"Ollama", @"ollama", @"http://127.0.0.1:11434", @[]],
        @[@"OpenAI", @"openai-compat", @"https://api.openai.com/v1", @[@"gpt-4o-mini",@"gpt-4o"]],
        @[@"Gemini", @"openai-compat", @"https://generativelanguage.googleapis.com/v1beta/openai", @[@"gemini-2.5-flash",@"gemini-2.5-pro"]],
        @[@"DeepSeek", @"deepseek-chat", @"https://api.deepseek.com", @[@"deepseek-chat"]],
        @[@"Anthropic", @"anthropic", @"https://api.anthropic.com/v1", @[@"claude-sonnet-4-5"]],
        @[@"Custom · OpenAI compatible", @"openai-compat", @"", @[]],
        @[@"Codex CLI", @"codex-cli", @"", @[@"CLI default"]],
        @[@"Claude Code", @"claude-code", @"", @[@"CLI default",@"sonnet",@"opus",@"haiku"]],
        @[@"DSH · DeepSeek Harness", @"dsh", @"", @[@"CLI default",@"deepseek-flash"]]
    ];
}
// This accessory process has no Edit menu. Route standard shortcuts to
// AppKit's field editor, which enforces secure-field copy restrictions.
@interface DDSettingsPanel : NSPanel
@end
@implementation DDSettingsPanel
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    if ((event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask) == NSEventModifierFlagCommand) {
        NSString *action = @{@"a":@"selectAll:", @"v":@"paste:", @"c":@"copy:", @"x":@"cut:"}[event.charactersIgnoringModifiers ?: @""];
        if (action && [self.firstResponder tryToPerform:NSSelectorFromString(action) with:self]) return YES;
    }
    return [super performKeyEquivalent:event];
}
@end

extern char *dd_diagnostics(int);
extern void dd_history_free(char *);
@interface DDDiagnostics : NSObject
@property(strong) NSPanel *panel;
@property(strong) NSButton *toggle, *reportCopy, *clearButton;
@property(strong) NSTextView *report;
@end
@implementation DDDiagnostics
- (void)show:(NSPanel *)parent {
    self.panel = [[DDSettingsPanel alloc] initWithContentRect:NSMakeRect(0,0,718,476)
        styleMask:NSWindowStyleMaskTitled backing:NSBackingStoreBuffered defer:NO];
    self.panel.title = @"CLI Diagnostics";
    self.panel.releasedWhenClosed = NO;
    NSView *root = self.panel.contentView;
    self.toggle = [NSButton checkboxWithTitle:@"Include detailed CLI diagnostics for this session" target:self action:@selector(toggleRecording:)];
    self.toggle.frame = NSMakeRect(21,432,680,26);
    [root addSubview:self.toggle];
    NSTextField *hint = [NSTextField wrappingLabelWithString:@"Error summaries are automatic. Up to 100 entries stay in memory. No prompts, screenshots or typed text. Turning details off clears existing entries."];
    hint.font = [NSFont systemFontOfSize:12];
    hint.textColor = NSColor.secondaryLabelColor;
    hint.frame = NSMakeRect(24,387,672,40);
    [root addSubview:hint];
    NSScrollView *scroll = [[NSScrollView alloc] initWithFrame:NSMakeRect(22,68,674,312)];
    scroll.hasVerticalScroller = YES;
    scroll.borderType = NSBezelBorder;
    self.report = [[NSTextView alloc] initWithFrame:NSMakeRect(0,0,scroll.contentSize.width,scroll.contentSize.height)];
    self.report.editable = NO;
    self.report.selectable = YES;
    self.report.font = [NSFont monospacedSystemFontOfSize:12 weight:NSFontWeightRegular];
    self.report.textContainerInset = NSMakeSize(8,10);
    self.report.autoresizingMask = NSViewWidthSizable;
    scroll.documentView = self.report;
    [root addSubview:scroll];
    self.clearButton = [NSButton buttonWithTitle:@"Clear" target:self action:@selector(clearLog:)];
    self.clearButton.frame = NSMakeRect(16,17,98,34);
    [root addSubview:self.clearButton];
    self.reportCopy = [NSButton buttonWithTitle:@"Copy Report" target:self action:@selector(copyLog:)];
    self.reportCopy.frame = NSMakeRect(437,17,144,34);
    [root addSubview:self.reportCopy];
    NSButton *done = [NSButton buttonWithTitle:@"Done" target:self action:@selector(done:)];
    done.frame = NSMakeRect(583,17,118,34);
    done.keyEquivalent = @"\e";
    [root addSubview:done];
    [self reload:-1];
    [parent beginSheet:self.panel completionHandler:nil];
}
- (void)reload:(int)mode {
    char *raw = dd_diagnostics(mode);
    if (!raw) { self.report.string = @"Diagnostics unavailable."; return; }
    NSData *bytes = [NSData dataWithBytes:raw length:strlen(raw)];
    dd_history_free(raw);
    NSDictionary *log = [NSJSONSerialization JSONObjectWithData:bytes options:0 error:nil];
    BOOL active = [log[@"enabled"] boolValue];
    self.toggle.state = active ? NSControlStateValueOn : NSControlStateValueOff;
    NSMutableString *text = [NSMutableString string];
    NSDateFormatter *time = [NSDateFormatter new];
    time.dateFormat = @"HH:mm:ss";
    for (NSDictionary *row in log[@"rows"]) {
        NSString *stamp = [time stringFromDate:[NSDate dateWithTimeIntervalSince1970:[row[@"at"] doubleValue]]];
        if (!row[@"model"]) [text appendFormat:@"#%@  %@   %@   %@\n",row[@"id"],stamp,row[@"stage"],row[@"cli"]];
        else [text appendFormat:@"#%@  %@   %@   %@ / %@   %@ ms\n", row[@"id"], stamp, row[@"stage"], row[@"cli"], row[@"model"], row[@"ms"] ?: @"…"];
        if ([row[@"attempt"] integerValue] > 1) [text appendFormat:@"Attempt %@   ",row[@"attempt"]];
        if (row[@"proposal"]) [text appendFormat:@"Review of %@   ", row[@"proposal"]];
        [text appendFormat:@"%@   %@\n", row[@"action"] ?: @"No action", row[@"status"]];
        if (row[@"tokens"]) {
            [text appendFormat:@"Tokens %@   Cached %@   Output %@\n",row[@"tokens"],row[@"cached"],row[@"output"]];
        }
        for (NSString *key in @[@"code",@"http",@"rpc",@"detail",@"extra",@"limitType",@"spendControlReached"]) {
            if (row[key]) [text appendFormat:@"%@  %@\n",key,row[key]];
        }
        for (NSString *key in @[@"primary",@"secondary"]) {
            NSDictionary *window = row[key];
            if (window) [text appendFormat:@"%@  %@%% used in %@ min\n",key,window[@"percent"],window[@"minutes"]];
        }
        [text appendString:@"\n"];
    }
    self.reportCopy.enabled = self.clearButton.enabled = text.length > 0;
    self.report.string = text.length ? text : (active ? @"Run a command in the bar, then return here to view the report." : @"No errors recorded in this session.");
    [self.report scrollRangeToVisible:NSMakeRange(0,0)];
}
- (void)toggleRecording:(NSButton *)sender { [self reload:sender.state == NSControlStateValueOn ? 1 : 0]; }
- (void)clearLog:(id)sender { [self reload:2]; }
- (void)copyLog:(id)sender {
    [NSPasteboard.generalPasteboard clearContents];
    [NSPasteboard.generalPasteboard setString:self.report.string forType:NSPasteboardTypeString];
}
- (void)done:(id)sender { [self.panel.sheetParent endSheet:self.panel]; }
@end

static void showHistory(NSPanel *parent);
@interface DDSettings : NSObject <NSWindowDelegate, NSURLSessionTaskDelegate, NSComboBoxDelegate>
@property(strong) NSPanel *panel;
@property(strong) NSPopUpButton *provider, *display, *language, *steps;
@property(strong) NSTextField *keyLabel;
@property(strong) NSComboBox *model;
@property(strong) NSTextField *endpoint, *feedback, *privacy;
@property(strong) NSSecureTextField *key;
@property(strong) NSButton *test, *saveButton;
@property(copy) NSString *verifiedModel, *verifiedEffort;
@property(strong) NSPopUpButton *effort;
@property(strong) NSTextField *endpointLabel;
@property(strong) NSDictionary *levels;
@property BOOL pendingLogin;
@property NSUInteger attempt;
@property(strong) NSDictionary *saved;
@property(strong) NSURLSessionDataTask *task;
@end
static DDSettings *controller;
@implementation DDSettings
- (void)add:(NSView *)v x:(CGFloat)x y:(CGFloat)y w:(CGFloat)w h:(CGFloat)h {
    v.frame = NSMakeRect(x,y,w,h);
    [self.panel.contentView addSubview:v];
}
- (NSTextField *)label:(NSString *)text y:(CGFloat)y {
    NSTextField *v = [NSTextField labelWithString:text];
    [self add:v x:26 y:y w:488 h:20];
    return v;
}
- (NSTextField *)row:(NSString *)text field:(NSControl *)v y:(CGFloat)y {
    NSTextField *label = [self label:text y:y+2];
    label.frame = NSMakeRect(26,y+2,120,20);
    v.accessibilityLabel = text;
    [self add:v x:155 y:y w:355 h:26];
    return label;
}
- (void)refreshCLI:(id)sender {
    for (NSInteger i = 0; i < self.provider.numberOfItems; i++) {
        NSArray *p = providers()[i];
        if (!isCLI(p[1])) continue;
        NSMenuItem *item = [self.provider itemAtIndex:i];
        if (!item.enabled) item.title = [p[0] stringByAppendingString:@" - Checking…"];
        NSPanel *panel = self.panel;
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY,0), ^{
            int result = dd_cli_check([p[1] UTF8String], "CLI default", "", false);
            dispatch_async(dispatch_get_main_queue(), ^{
                if (self.panel != panel) return;
                item.title = [NSString stringWithFormat:@"%@ - %@",p[0],cliState(result)];
                item.enabled = result == 2;
                if (self.provider.selectedItem == item && !item.enabled) [self changed:nil];
                else if (self.provider.selectedItem == item && !self.model.enabled) [self changed:nil];
            });
        });
    }
}
- (void)windowDidBecomeKey:(NSNotification *)notification {
    if (self.pendingLogin && notification.object == self.panel) {
        self.pendingLogin = NO;
        [self refreshCLI:nil];
    }
}
- (void)login:(NSMenuItem *)sender {
    NSString *command = sender.representedObject;
    [self message:[NSString stringWithFormat:@"Run %@ in Terminal, then choose CLI Setup → Refresh status.", command] error:NO];
    self.pendingLogin = YES;
    [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:@"/System/Applications/Utilities/Terminal.app"]];

}
- (void)updateEffort {
    NSString *adapter = providers()[self.provider.indexOfSelectedItem][1];
    NSArray *standard = @[@"low",@"medium",@"high",@"xhigh",@"max"];
    NSArray *choices = @[];
    if ([adapter isEqual:@"claude-code"]) choices = standard;
    if ([adapter isEqual:@"codex-cli"]) choices = self.levels[self.model.stringValue] ?: standard;
    [self.effort removeAllItems];
    [self.effort addItemWithTitle:@"CLI default"];
    [self.effort addItemsWithTitles:choices];
    self.effort.enabled = choices.count > 0 && self.model.enabled;
}
- (void)effortChanged:(id)sender { [self resetTest]; }
- (void)show {
    if (self.panel.visible) { [self.panel makeKeyAndOrderFront:nil]; return; }
    self.saved = readProfile();
    self.panel = [[DDSettingsPanel alloc] initWithContentRect:NSMakeRect(0,0,540,526)
        styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
    self.panel.title = @"DeskDive Settings";
    self.panel.delegate = self;
    self.panel.releasedWhenClosed = NO;
    self.panel.hidesOnDeactivate = NO;
    self.panel.level = NSFloatingWindowLevel;
    self.panel.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace |
        NSWindowCollectionBehaviorFullScreenAuxiliary;
    NSTextField *title = [self label:@"Command bar" y:476];
    title.font = [NSFont systemFontOfSize:19 weight:NSFontWeightSemibold];
    title.frame = NSMakeRect(26,471,166,30);
    [self add:[NSButton buttonWithTitle:@"Diagnostics…" target:self action:@selector(diagnostics:)] x:193 y:472 w:137 h:30];
    [self add:[NSButton buttonWithTitle:@"History & Memory…" target:self action:@selector(history:)] x:332 y:472 w:184 h:30];
    [self label:@"Choose which model handles requests typed into DeskDive." y:440].textColor = NSColor.secondaryLabelColor;
    self.provider = [NSPopUpButton new];
    self.provider.autoenablesItems = NO;
    for (NSArray *p in providers()) {
        [self.provider addItemWithTitle:p[0]];
        if (!isCLI(p[1])) continue;
        self.provider.lastItem.enabled = NO;
    }
    if (self.saved[@"provider"]) [self.provider selectItemWithTitle:self.saved[@"provider"]];
    if (self.provider.indexOfSelectedItem < 0) [self.provider selectItemAtIndex:0];
    self.provider.target = self;
    self.provider.action = @selector(changed:);
    [self row:@"Brain provider" field:self.provider y:403];
    self.model = [NSComboBox new];
    self.model.completes = YES;
    self.model.delegate = self;
    self.model.placeholderString = @"Enter model ID or test connection";
    [self row:@"Model" field:self.model y:360];
    self.endpoint = [NSTextField new];
    self.endpoint.placeholderString = @"https://host.example/v1";
    self.endpoint.delegate = self;
    self.endpointLabel = [self row:@"Endpoint" field:self.endpoint y:317];
    self.effort = [NSPopUpButton new];
    self.effort.accessibilityLabel = @"Reasoning effort";
    self.effort.target = self;
    self.effort.action = @selector(effortChanged:);
    [self add:self.effort x:155 y:317 w:355 h:26];
    NSString *home = NSProcessInfo.processInfo.environment[@"CODEX_HOME"] ?: [NSHomeDirectory() stringByAppendingPathComponent:@".codex"];
    NSData *cache = [NSData dataWithContentsOfFile:[home stringByAppendingPathComponent:@"models_cache.json"]];
    id catalog = cache ? [NSJSONSerialization JSONObjectWithData:cache options:0 error:nil] : nil;
    NSMutableDictionary *levels = [NSMutableDictionary dictionary];
    id entries = [catalog isKindOfClass:NSDictionary.class] ? catalog[@"models"] : nil;
    if ([entries isKindOfClass:NSArray.class]) for (id entry in entries) {
        if (![entry isKindOfClass:NSDictionary.class] || ![entry[@"slug"] isKindOfClass:NSString.class] ||
            ![entry[@"supported_reasoning_levels"] isKindOfClass:NSArray.class] || [entry[@"visibility"] isEqual:@"hide"]) continue;
        NSMutableArray *values = [NSMutableArray array];
        for (id level in entry[@"supported_reasoning_levels"]) {
            if ([level isKindOfClass:NSDictionary.class] && [@[@"none",@"minimal",@"low",@"medium",@"high",@"xhigh",@"max",@"ultra"] containsObject:level[@"effort"] ?: @""]) [values addObject:level[@"effort"]];
        }
        levels[entry[@"slug"]] = values;
    }
    self.levels = levels;
    self.key = [NSSecureTextField new];
    self.key.delegate = self;
    self.keyLabel = [self row:@"API key" field:self.key y:274];
    self.steps = [NSPopUpButton new];
    [self.steps addItemsWithTitles:@[@"8", @"16", @"24", @"32"]];
    [self.steps selectItemWithTitle:self.saved[@"max_steps"] ?: @"16"];
    self.steps.accessibilityLabel = @"Maximum steps per CLI task";
    self.steps.toolTip = @"Includes questions and visual guidance. A higher limit may use more quota.";
    [self add:self.steps x:155 y:274 w:355 h:26];
    self.display = [NSPopUpButton new];
    [self.display addItemWithTitle:@"All displays"];
    self.display.lastItem.representedObject = @"";
    for (NSScreen *s in NSScreen.screens) {
        NSNumber *num = s.deviceDescription[@"NSScreenNumber"];
        NSString *name = [NSString stringWithFormat:@"%@ · ID %@",s.localizedName,num];
        [self.display addItemWithTitle:name];
        self.display.lastItem.representedObject = num.stringValue;
        if ([self.saved[@"monitor"] isEqual:num.stringValue]) [self.display selectItem:self.display.lastItem];
    }
    if ([self.saved[@"monitor"] length] && !self.display.indexOfSelectedItem) {
        [self.display addItemWithTitle:@"Disconnected · select a display"];
        self.display.lastItem.representedObject = self.saved[@"monitor"];
        [self.display selectItem:self.display.lastItem];
    }
    [self row:@"Screen capture" field:self.display y:231];
    self.language = [NSPopUpButton new];
    [self.language addItemsWithTitles:@[@"Automatic",@"Português",@"English"]];
    [self.language selectItemAtIndex:[self.saved[@"language"] isEqual:@"pt"] ? 1 :
        [self.saved[@"language"] isEqual:@"en"] ? 2 : 0];
    [self row:@"Reply language" field:self.language y:188];
    self.privacy = [NSTextField wrappingLabelWithString:@""];
    self.privacy.textColor = NSColor.secondaryLabelColor;
    [self add:self.privacy x:26 y:118 w:488 h:54];
    self.feedback = [self label:@"" y:85];
    self.feedback.font = [NSFont systemFontOfSize:12 weight:NSFontWeightMedium];
    self.feedback.lineBreakMode = NSLineBreakByTruncatingTail;
    self.test = [NSButton buttonWithTitle:@"Test Connection" target:self action:@selector(check:)];
    [self add:self.test x:20 y:23 w:153 h:34];
    NSPopUpButton *setup = [[NSPopUpButton alloc] initWithFrame:NSZeroRect pullsDown:YES];
    [setup addItemWithTitle:@"CLI Setup"];
    for (NSArray *pair in @[@[@"Open Terminal for Claude Code · claude auth login",@"claude auth login"],@[@"Open Terminal for Codex · codex login",@"codex login"],@[@"Refresh status",@""]]) {
        [setup addItemWithTitle:pair[0]];
        setup.lastItem.target = self;
        setup.lastItem.representedObject = pair[1];
        setup.lastItem.action = [pair[1] length] ? @selector(login:) : @selector(refreshCLI:);
    }
    [self add:setup x:174 y:26 w:124 h:27];
    NSButton *cancel = [NSButton buttonWithTitle:@"Cancel" target:self action:@selector(cancel:)];
    cancel.keyEquivalent = @"\e";
    [self add:cancel x:302 y:23 w:104 h:34];
    NSButton *save = [NSButton buttonWithTitle:@"Save" target:self action:@selector(save:)];
    self.saveButton = save;
    save.keyEquivalent = @"\r";
    [self add:save x:408 y:23 w:108 h:34];
    [self changed:nil];
    [self refreshCLI:nil];
    if (!self.saved) [self message:@"Cannot load profile. Save to replace the invalid file." error:YES];
    dd_center_on_bar(self.panel);
    [NSApp activateIgnoringOtherApps:YES];
    [self.panel makeKeyAndOrderFront:nil];
}
- (void)diagnostics:(id)sender {
    static DDDiagnostics *sheet;
    sheet = [DDDiagnostics new];
    [sheet show:self.panel];
}
- (void)history:(id)sender { showHistory(self.panel); }
- (void)cancel:(id)sender { [self.panel close]; }
- (void)windowWillClose:(NSNotification *)notification {
    self.attempt++;
    [self.task cancel];
    self.task = nil;
    self.key.stringValue = @"";
    [NSApp deactivate];
    dd_settings_closed();
}
- (void)message:(NSString *)message error:(BOOL)error {
    self.feedback.stringValue = message;
    self.feedback.toolTip = message;
    self.feedback.textColor = error ? NSColor.systemRedColor : NSColor.systemGreenColor;
}
- (BOOL)cliSelected {
    return isCLI(providers()[self.provider.indexOfSelectedItem][1]);
}
- (void)resetTest {
    self.attempt++;
    self.verifiedModel = nil;
    self.saveButton.enabled = ![self cliSelected];
    [self.task cancel];
    self.task = nil;
    self.feedback.stringValue = @"";
    self.test.enabled = self.provider.indexOfSelectedItem > 0;
}
- (void)comboBoxSelectionDidChange:(NSNotification *)note {
    if ([self cliSelected]) {
        [self resetTest];
        dispatch_async(dispatch_get_main_queue(), ^{ [self updateEffort]; });
    }
}
- (void)controlTextDidChange:(NSNotification *)notification {
    [self resetTest];
    if (notification.object == self.model && [self cliSelected]) [self updateEffort];
    if (notification.object == self.endpoint) {
        self.key.stringValue = @"";
        self.key.placeholderString = @"Optional · saved in Keychain";
    }
}
- (void)changed:(id)sender {
    [self resetTest];
    NSInteger i = self.provider.indexOfSelectedItem;
    NSArray *p = providers()[i];
    BOOL same = [p[0] isEqual:self.saved[@"provider"]];
    self.model.enabled = self.display.enabled = self.language.enabled = i != 0;
    self.endpoint.enabled = i != 0;
    self.endpoint.editable = i == 6;
    self.endpoint.stringValue = same && i == 6 ? self.saved[@"endpoint"] : p[2];
    [self.model removeAllItems];
    [self.model addItemsWithObjectValues:p[3]];
    if ([p[1] isEqual:@"codex-cli"]) [self.model addItemsWithObjectValues:[self.levels.allKeys sortedArrayUsingSelector:@selector(compare:)]];
    self.key.hidden = isCLI(p[1]);
    self.steps.hidden = !self.key.hidden;
    self.keyLabel.stringValue = self.key.hidden ? @"Max steps" : @"API key";
    self.endpoint.hidden = isCLI(p[1]);
    self.effort.hidden = !self.endpoint.hidden;
    self.endpointLabel.stringValue = self.endpoint.hidden ? @"Effort" : @"Endpoint";
    self.model.stringValue = same ? self.saved[@"model"] : [p[3] firstObject] ?: @"";
    self.key.stringValue = @"";
    if (isCLI(p[1])) {
        BOOL ready = self.provider.selectedItem.enabled;
        self.endpoint.enabled = self.key.enabled = NO;
        self.endpoint.stringValue = @"";
        self.endpoint.placeholderString = @"Managed by the local CLI";
        self.key.placeholderString = @"Uses CLI credentials";
        self.test.enabled = self.model.enabled = ready;
        [self updateEffort];
        if (same && [self.saved[@"effort"] length]) [self.effort selectItemWithTitle:self.saved[@"effort"]];
        self.privacy.stringValue = [p[1] isEqual:@"dsh"] ?
            @"DSH may share commands, app names, window IDs and screen text with its provider. Test Connection sends only a test prompt and may use quota." :
            @"The CLI may share commands, app names, window IDs and screenshots with its provider. Test Connection sends only a test prompt and may use quota.";
        [self message:ready ? @"Test this model before saving." : @"CLI unavailable or checking credentials." error:!ready];
        return;
    }
    self.endpoint.placeholderString = @"https://host.example/v1";
    self.key.enabled = i > 1;
    self.key.placeholderString = same && [self.saved[@"keychain"] isEqual:@"yes"] ?
        @"Saved in Keychain · type to replace" : i <= 1 ? @"Not required" :
        i == 6 ? @"Optional · saved in Keychain" : @"Saved in macOS Keychain";
    self.privacy.stringValue = i == 0 ?
        @"Use the launch configuration. Without a Brain, the command bar will guide you here. Codex MCP tools remain available." :
        @"This provider receives your typed commands and screenshots of the selected display(s). Test Connection only requests the model list. Save applies to the next command.";
}
- (NSDictionary *)profile {
    NSArray *p = providers()[self.provider.indexOfSelectedItem];
    if (isCLI(p[1])) {
        if (!self.provider.selectedItem.enabled) return nil;
        return @{@"provider":p[0], @"adapter":p[1], @"endpoint":@"", @"keychain":@"no",
            @"model":self.model.stringValue, @"monitor":self.display.selectedItem.representedObject ?: @"",
            @"language":@[@"",@"pt",@"en"][self.language.indexOfSelectedItem], @"tested":@"yes", @"max_steps":self.steps.titleOfSelectedItem, @"effort":self.effort.indexOfSelectedItem > 0 ? self.effort.titleOfSelectedItem : @""};
    }
    NSString *endpoint = self.endpoint.stringValue;
    while ([endpoint hasSuffix:@"/"]) endpoint = [endpoint substringToIndex:endpoint.length-1];
    NSURLComponents *url = [NSURLComponents componentsWithString:endpoint];
    BOOL local = [@[@"localhost",@"127.0.0.1",@"[::1]"] containsObject:url.host ?: @""];
    if (!url.host.length || url.user || url.password || url.query || url.fragment ||
        !([url.scheme isEqual:@"https"] || (local && [url.scheme isEqual:@"http"]))) {
        [self message:@"Use HTTPS or a local HTTP address without credentials." error:YES];
        return nil;
    }
    BOOL stored = [p[0] isEqual:self.saved[@"provider"]] && [endpoint isEqual:self.saved[@"endpoint"]]
        && [self.saved[@"keychain"] isEqual:@"yes"];
    return @{@"provider":p[0],@"adapter":p[1],@"endpoint":endpoint,
        @"model":[self.model.stringValue stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet],
        @"keychain":(stored || self.key.stringValue.length) ? @"yes" : @"no",
        @"monitor":self.display.selectedItem.representedObject ?: @"",
        @"language":@[@"",@"pt",@"en"][self.language.indexOfSelectedItem]};
}
- (NSString *)credential:(NSDictionary *)d {
    if ([self.key.stringValue rangeOfCharacterFromSet:NSCharacterSet.whitespaceAndNewlineCharacterSet].location != NSNotFound) {
        [self message:@"The API key contains spaces or line breaks." error:YES];
        return nil;
    }
    NSString *key = self.key.stringValue.length ? self.key.stringValue : lookup(d);
    if (key.length) return key;
    if ([d[@"keychain"] isEqual:@"yes"] || (self.provider.indexOfSelectedItem > 1 && self.provider.indexOfSelectedItem != 6)) {
        [self message:@"Enter an API key for this provider." error:YES];
        return nil;
    }
    return @"";
}
- (void)save:(id)sender {
    NSDictionary *d = self.provider.indexOfSelectedItem ? [self profile] : @{};
    if (!d) return;
    NSString *key = nil;
    if (d.count) {
        if (![d[@"model"] length]) { [self message:@"Choose or enter a model ID." error:YES]; return; }
        if (isCLI(d[@"adapter"]) && (![d[@"model"] isEqual:self.verifiedModel] || ![d[@"effort"] isEqual:self.verifiedEffort])) {
            [self message:@"Test this model before saving." error:YES]; return;
        }
        key = isCLI(d[@"adapter"]) ? @"" : [self credential:d];
        if (!key) return;
        if (!dd_settings_apply(json(d).UTF8String,key.length ? key.UTF8String : NULL,false)) {
            [self message:@"Check the model, endpoint and key format." error:YES]; return;
        }
        if (self.key.stringValue.length && !writeKey(d,key)) {
            [self message:@"Keychain did not save the API key." error:YES]; return;
        }
    }
    NSURL *file = fileURL();
    if (![NSFileManager.defaultManager createDirectoryAtURL:file.URLByDeletingLastPathComponent
        withIntermediateDirectories:YES attributes:@{NSFilePosixPermissions:@0700} error:nil] ||
        ![json(d) writeToURL:file atomically:YES encoding:NSUTF8StringEncoding error:nil]) {
        [self message:@"Cannot save ~/.config/deskdive/hud.json." error:YES]; return;
    }
    if (!dd_settings_apply(d.count ? json(d).UTF8String : NULL,key.length ? key.UTF8String : NULL,true)) {
        [self message:@"Could not activate this model." error:YES]; return;
    }
    [self.panel close];
}
- (void)URLSession:(NSURLSession *)session task:(NSURLSessionTask *)task
 willPerformHTTPRedirection:(NSHTTPURLResponse *)response newRequest:(NSURLRequest *)request
 completionHandler:(void (^)(NSURLRequest *))completionHandler {
    completionHandler(nil);
}
- (void)check:(id)sender {
    NSDictionary *d = [self profile];
    if (!d) return;
    if (isCLI(d[@"adapter"])) {
        if (![d[@"model"] length]) { [self message:@"Choose a model or CLI default." error:YES]; return; }
        [self resetTest];
        NSUInteger request = self.attempt;
        self.test.enabled = NO;
        [self message:@"Testing CLI without a screenshot…" error:NO];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED,0), ^{
            int result = dd_cli_check([d[@"adapter"] UTF8String], [d[@"model"] UTF8String], [d[@"effort"] UTF8String], true);
            dispatch_async(dispatch_get_main_queue(), ^{
                if (request != self.attempt || ![self.model.stringValue isEqual:d[@"model"]]) return;
                self.test.enabled = YES;
                if (result == 4) {
                    self.verifiedModel = d[@"model"];
                    self.verifiedEffort = d[@"effort"];
                    self.saveButton.enabled = YES;
                }
                [self message:cliState(result) error:result != 4];
            });
        });
        return;
    }
    NSString *key = [self credential:d];
    if (!key) return;
    BOOL ollama = [d[@"adapter"] isEqual:@"ollama"];
    BOOL anthropic = [d[@"adapter"] isEqual:@"anthropic"];
    NSURL *url = [NSURL URLWithString:[d[@"endpoint"] stringByAppendingString:ollama ? @"/api/tags" : @"/models"]];
    if (!url) { [self message:@"Invalid URL." error:YES]; return; }
    NSMutableURLRequest *r = [NSMutableURLRequest requestWithURL:url];
    r.timeoutInterval = 8;
    if (anthropic) {
        [r setValue:@"2023-06-01" forHTTPHeaderField:@"anthropic-version"];
        [r setValue:key forHTTPHeaderField:@"x-api-key"];
    } else if (key.length) {
        [r setValue:[@"Bearer " stringByAppendingString:key] forHTTPHeaderField:@"Authorization"];
    }
    self.test.enabled = NO;
    [self message:@"Checking model list…" error:NO];
    NSURLSession *session = [NSURLSession sessionWithConfiguration:NSURLSessionConfiguration.ephemeralSessionConfiguration delegate:self delegateQueue:NSOperationQueue.mainQueue];
    __block __weak NSURLSessionDataTask *sent;
    self.task = [session dataTaskWithRequest:r completionHandler:^(NSData *data, NSURLResponse *reply, NSError *error) {
        if (!sent || sent != self.task) return;
        self.task = nil;
        self.test.enabled = YES;
        NSInteger status = [(NSHTTPURLResponse *)reply statusCode];
        if (error || status != 200) {
            [self message:error ? @"Could not connect. Check the server address." :
                [NSString stringWithFormat:@"Model list unavailable (HTTP %ld). Check the key and endpoint.",(long)status] error:YES];
            return;
        }
        id obj = data ? [NSJSONSerialization JSONObjectWithData:data options:0 error:nil] : nil;
        id rows = [obj isKindOfClass:NSDictionary.class] ? obj[ollama ? @"models" : @"data"] : nil;
        if (![rows isKindOfClass:NSArray.class]) { [self message:@"Unexpected model list." error:YES]; return; }
        NSString *current = self.model.stringValue;
        [self.model removeAllItems];
        for (id row in rows) {
            if (![row isKindOfClass:NSDictionary.class]) continue;
            id name = row[ollama ? @"name" : @"id"];
            if ([name isKindOfClass:NSString.class] && [name length]) [self.model addItemWithObjectValue:name];
        }
        self.model.stringValue = current.length ? current : [self.model.objectValues firstObject] ?: @"";
        [self message:[NSString stringWithFormat:@"Connected · %ld %@ listed",(long)self.model.numberOfItems, self.model.numberOfItems == 1 ? @"model" : @"models"] error:NO];
    }];
    sent = self.task;
    [self.task resume];
    [session finishTasksAndInvalidate];
}
@end

void dd_settings_show(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (!controller) controller = [DDSettings new];
        [controller show];
    });
}

extern char *dd_history_json(void);

extern void dd_history_config(size_t, bool, bool, bool, bool);
extern void dd_history_reuse(const char *);

@interface DDHistory : NSObject <NSWindowDelegate,NSTableViewDelegate,NSTableViewDataSource,NSSearchFieldDelegate>
@property(strong) NSPanel *panel;
@property(weak) NSPanel *parent;
@property(strong) NSSearchField *search;
@property(strong) NSTableView *list;
@property(strong) NSTextView *detail;
@property(strong) NSButton *reuse, *memory, *persist, *clear;
@property(strong) NSPopUpButton *limit;
@property(strong) NSTextField *status;
@property(copy) NSArray *entries, *items;
@end

@implementation DDHistory
- (void)add:(NSView *)view frame:(NSRect)frame {
    view.frame = frame;
    [self.panel.contentView addSubview:view];
}
- (void)show:(NSPanel *)parent {
    self.parent = parent;
    self.panel = [[DDSettingsPanel alloc] initWithContentRect:NSMakeRect(0,0,650,560)
        styleMask:NSWindowStyleMaskTitled|NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
    self.panel.title = @"History & Memory";
    self.panel.delegate = self;
    self.panel.releasedWhenClosed = NO;
    self.panel.hidesOnDeactivate = NO;
    self.panel.level = NSFloatingWindowLevel;
    self.search = [NSSearchField new];
    self.search.placeholderString = @"Search CLI commands and replies";
    self.search.delegate = self;
    [self add:self.search frame:NSMakeRect(20,508,610,30)];
    NSScrollView *scroll = [NSScrollView new];
    scroll.hasVerticalScroller = YES;
    scroll.borderType = NSBezelBorder;
    self.list = [NSTableView new];
    self.list.headerView = nil;
    self.list.rowHeight = 29;
    self.list.usesAlternatingRowBackgroundColors = YES;
    self.list.delegate = self;
    self.list.dataSource = self;
    self.list.allowsMultipleSelection = NO;
    for (NSString *key in @[@"command",@"status"]) {
        NSTableColumn *col = [[NSTableColumn alloc] initWithIdentifier:key];
        col.width = [key isEqual:@"command"] ? 424 : 154;
        [self.list addTableColumn:col];
    }
    scroll.documentView = self.list;
    [self add:scroll frame:NSMakeRect(20,334,610,162)];
    NSScrollView *reply = [NSTextView scrollableTextView];
    self.detail = reply.documentView;
    self.detail.editable = NO;
    self.detail.textContainerInset = NSMakeSize(8,8);
    self.detail.font = [NSFont systemFontOfSize:13];
    reply.borderType = NSBezelBorder;
    [self add:reply frame:NSMakeRect(20,206,610,116)];
    self.status = [NSTextField labelWithString:@""];
    self.status.textColor = NSColor.secondaryLabelColor;
    [self add:self.status frame:NSMakeRect(22,178,606,20)];
    [self add:[NSTextField labelWithString:@"Recent commands"] frame:NSMakeRect(22,145,142,20)];
    self.limit = [NSPopUpButton new];
    [self.limit addItemsWithTitles:@[@"Off",@"10",@"25",@"50",@"100"]];
    self.limit.target = self;
    self.limit.action = @selector(change:);
    [self add:self.limit frame:NSMakeRect(160,142,88,28)];
    self.memory = [NSButton checkboxWithTitle:@"Share context across CLIs (10 turns · 15 min idle)" target:self action:@selector(change:)];
    [self add:self.memory frame:NSMakeRect(264,143,370,24)];
    self.persist = [NSButton checkboxWithTitle:@"Save history on this Mac between sessions" target:self action:@selector(change:)];
    [self add:self.persist frame:NSMakeRect(20,113,600,24)];
    NSTextField *warning = [NSTextField wrappingLabelWithString:@"Saving writes commands and replies to a local, unencrypted file. Avoid sensitive text. Turning saving off removes saved entries. Changes apply immediately."];
    warning.font = [NSFont systemFontOfSize:12];
    warning.textColor = NSColor.secondaryLabelColor;
    [self add:warning frame:NSMakeRect(22,70,604,37)];
    self.clear = [NSButton buttonWithTitle:@"Clear All…" target:self action:@selector(confirm:)];
    [self add:self.clear frame:NSMakeRect(15,18,116,34)];
    [self add:[NSButton buttonWithTitle:@"New Context" target:self action:@selector(reset:)] frame:NSMakeRect(134,18,140,34)];
    NSButton *close = [NSButton buttonWithTitle:@"Done" target:self action:@selector(done:)];
    close.keyEquivalent = @"\e";
    [self add:close frame:NSMakeRect(352,18,100,34)];
    self.reuse = [NSButton buttonWithTitle:@"Edit in Bar" target:self action:@selector(reuseCommand:)];
    [self add:self.reuse frame:NSMakeRect(458,18,176,34)];
    [self reload];
    [self.panel makeFirstResponder:self.search];
    if (parent) {
        [parent beginSheet:self.panel completionHandler:nil];
    } else {
        dd_center_on_bar(self.panel);
        [NSApp activateIgnoringOtherApps:YES];
        [self.panel makeKeyAndOrderFront:nil];
    }
}
- (void)reload {
    char *raw = dd_history_json();
    NSData *data = [NSData dataWithBytes:raw length:strlen(raw)];
    dd_history_free(raw);
    NSDictionary *d = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
    self.entries = d[@"entries"];
    [self.limit selectItemWithTitle:[d[@"limit"] integerValue] ? [d[@"limit"] stringValue] : @"Off"];
    self.memory.state = [d[@"memory"] boolValue];
    self.persist.state = [d[@"persist"] boolValue];
    self.persist.enabled = [d[@"limit"] integerValue] > 0;
    self.status.stringValue = [d[@"error"] boolValue] ? @"Cannot read or update the local history file." :
        [NSString stringWithFormat:@"%lu commands   ·   %@ turns in context   ·   %@",(unsigned long)self.entries.count,d[@"count"],self.persist.state ? @"Saved locally" : @"Session only"];
    [self filter];
}
- (void)filter {
    NSString *q = self.search.stringValue;
    self.items = q.length ? [self.entries filteredArrayUsingPredicate:[NSPredicate predicateWithBlock:^BOOL(NSDictionary *e, NSDictionary *bindings) {
        (void)bindings;
        return [e[@"command"] localizedCaseInsensitiveContainsString:q] || [e[@"answer"] localizedCaseInsensitiveContainsString:q];
    }]] : self.entries;
    [self.list reloadData];
    if (self.items.count) [self.list selectRowIndexes:[NSIndexSet indexSetWithIndex:0] byExtendingSelection:NO];
    [self updateDetail];
}
- (void)controlTextDidChange:(NSNotification *)note { [self filter]; }
- (NSInteger)numberOfRowsInTableView:(NSTableView *)table { return self.items.count; }
- (NSView *)tableView:(NSTableView *)table viewForTableColumn:(NSTableColumn *)column row:(NSInteger)row {
    NSTextField *label = [NSTextField labelWithString:self.items[row][column.identifier]];
    label.lineBreakMode = NSLineBreakByTruncatingTail;
    if ([column.identifier isEqual:@"status"]) label.textColor = NSColor.secondaryLabelColor;
    return label;
}
- (NSDictionary *)selected {
    NSInteger i = self.list.selectedRow;
    return i >= 0 && (NSUInteger)i < self.items.count ? self.items[i] : nil;
}
- (void)tableViewSelectionDidChange:(NSNotification *)note { [self updateDetail]; }
- (void)updateDetail {
    NSDictionary *e = self.selected;
    self.reuse.enabled = e != nil;
    self.reuse.toolTip = self.parent ? @"Close settings without saving changes and edit this command" : @"Review this command before sending it";
    self.detail.string = e ? [NSString stringWithFormat:@"%@   ·   %@\n%@\n\n%@",e[@"provider"],e[@"status"],e[@"command"],e[@"answer"]] :
        (self.entries.count ? @"No matches" : @"Your CLI commands and replies will appear here.");
    [self.detail scrollRangeToVisible:NSMakeRange(0,0)];
}
- (void)applyClear:(BOOL)clear reset:(BOOL)reset {
    dd_history_config(self.limit.titleOfSelectedItem.integerValue,self.memory.state,self.persist.state,clear,reset);
    [self reload];
}
- (void)change:(id)sender { [self applyClear:NO reset:NO]; }
- (void)reset:(id)sender { [self applyClear:NO reset:YES]; }
- (void)confirm:(id)sender {
    NSAlert *alert = [NSAlert new];
    alert.messageText = @"Clear command history and conversation context?";
    [alert addButtonWithTitle:@"Cancel"];
    [alert addButtonWithTitle:@"Clear All"];
    [alert beginSheetModalForWindow:self.panel completionHandler:^(NSModalResponse result) {
        if (result == NSAlertSecondButtonReturn) [self applyClear:YES reset:YES];
    }];
}
- (void)reuseCommand:(id)sender {
    if (!self.selected) return;
    dd_history_reuse([self.selected[@"command"] UTF8String]);
    [self done:nil];
    [self.parent close];
}
- (void)done:(id)sender {
    if (self.parent) [self.parent endSheet:self.panel];
    else [self.panel close];
}
- (void)windowWillClose:(NSNotification *)note {
    if (!self.parent) dd_settings_closed();
}
@end

static void showHistory(NSPanel *parent) {
    static DDHistory *history;
    history = [DDHistory new];
    [history show:parent];
}
void dd_history_show(void) {
    dispatch_async(dispatch_get_main_queue(), ^{ showHistory(nil); });
}
