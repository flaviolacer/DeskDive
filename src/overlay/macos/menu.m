#import <Cocoa/Cocoa.h>

extern void dd_menu_action(NSInteger tag);

@interface DDMenu : NSObject
@property(strong) NSStatusItem *item;
@end

@implementation DDMenu
- (void)performItem:(NSMenuItem *)sender {
    dd_menu_action(sender.tag);
}
- (void)add:(NSString *)title tag:(NSInteger)tag {
    NSMenuItem *entry = [self.item.menu addItemWithTitle:title
        action:@selector(performItem:) keyEquivalent:@""];
    entry.tag = tag;
    entry.target = self;
}
@end

void dd_app_menu(void) {
    static DDMenu *owner;
    owner = [DDMenu new];
    owner.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSSquareStatusItemLength];
    NSImage *icon = [NSImage imageNamed:@"DeskDiveTemplate"];
    icon.template = YES;
    if (icon) owner.item.button.image = icon;
    else owner.item.button.title = @"DD";
    owner.item.button.toolTip = @"DeskDive";
    [owner.item.button setAccessibilityLabel:@"DeskDive"];
    owner.item.menu = [NSMenu new];
    [owner add:@"Show DeskDive" tag:4];
    [owner add:@"Settings…" tag:1];
    [owner add:@"History…" tag:2];
    [owner.item.menu addItem:NSMenuItem.separatorItem];
    [owner add:@"Quit DeskDive" tag:3];
}
