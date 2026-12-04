// FastRustDesk 1.6.0: native helpers for the macOS privacy screen
// (FastRustDesk-DESIGN-v1.6.md, section 6).
//
// * The FastRustDesk virtual displays (vendor 0x4652, vdisplay.rs) have no panel
//   anyone can look at, so they never count as "physical" here.
// * The notice screen is a shielding-level window on every physical display. It is
//   kept out of the remote picture by adding its window numbers to the
//   ScreenCaptureKit filter (libs/scrap/src/sck/mod.rs), not by sharingType, which
//   ScreenCaptureKit no longer honours.
// * Locking uses the private SACLockScreenImmediate, looked up at run time.

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#include <dlfcn.h>
#include <stdint.h>

#define FR_VD_VENDOR 0x4652

static NSMutableArray<NSWindow *> *g_notice_windows;

static BOOL fr_is_physical(CGDirectDisplayID d) {
    return CGDisplayVendorNumber(d) != FR_VD_VENDOR;
}

uint32_t fr_privacy_physical_count(void) {
    uint32_t n = 0;
    CGDirectDisplayID ids[32];
    if (CGGetOnlineDisplayList(32, ids, &n) != kCGErrorSuccess) return 0;
    uint32_t c = 0;
    for (uint32_t i = 0; i < n; i++)
        if (fr_is_physical(ids[i])) c++;
    return c;
}

int32_t fr_is_fast_virtual_display(uint32_t d) { return !fr_is_physical(d); }

static void fr_on_main(dispatch_block_t b) {
    if ([NSThread isMainThread])
        b();
    else
        dispatch_sync(dispatch_get_main_queue(), b);
}

// Show the notice on every physical screen. Writes up to `cap` window numbers
// (CGWindowIDs) to `ids` and returns how many windows exist, or -1 on failure.
int32_t fr_notice_show(const char *text_utf8, uint32_t *ids, uint32_t cap) {
    __block int32_t count = -1;
    NSString *text = text_utf8 ? @(text_utf8) : @"";
    fr_on_main(^{
      @autoreleasepool {
          if (!NSApp) [NSApplication sharedApplication];
          for (NSWindow *w in g_notice_windows) [w orderOut:nil];
          g_notice_windows = [NSMutableArray array];
          for (NSScreen *s in [NSScreen screens]) {
              NSNumber *num = s.deviceDescription[@"NSScreenNumber"];
              if (num && !fr_is_physical((CGDirectDisplayID)num.unsignedIntValue)) continue;
              NSWindow *w = [[NSWindow alloc] initWithContentRect:s.frame
                                                        styleMask:NSWindowStyleMaskBorderless
                                                          backing:NSBackingStoreBuffered
                                                            defer:NO
                                                           screen:s];
              w.level = CGShieldingWindowLevel();
              w.opaque = YES;
              w.backgroundColor = NSColor.blackColor;
              w.ignoresMouseEvents = YES;
              w.releasedWhenClosed = NO;
              w.hasShadow = NO;
              w.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                     NSWindowCollectionBehaviorStationary |
                                     NSWindowCollectionBehaviorFullScreenAuxiliary |
                                     NSWindowCollectionBehaviorIgnoresCycle;
              NSTextField *label = [NSTextField labelWithString:text];
              label.textColor = [NSColor colorWithWhite:0.85 alpha:1];
              label.font = [NSFont systemFontOfSize:MAX(24, s.frame.size.height / 30)
                                             weight:NSFontWeightMedium];
              label.alignment = NSTextAlignmentCenter;
              label.translatesAutoresizingMaskIntoConstraints = NO;
              [w.contentView addSubview:label];
              [NSLayoutConstraint activateConstraints:@[
                  [label.centerXAnchor constraintEqualToAnchor:w.contentView.centerXAnchor],
                  [label.centerYAnchor constraintEqualToAnchor:w.contentView.centerYAnchor],
                  [label.widthAnchor constraintLessThanOrEqualToAnchor:w.contentView.widthAnchor
                                                            multiplier:0.9],
              ]];
              [w setFrame:s.frame display:YES];
              [w orderFrontRegardless];
              [g_notice_windows addObject:w];
          }
          count = (int32_t)g_notice_windows.count;
          for (uint32_t i = 0; i < (uint32_t)g_notice_windows.count && i < cap; i++)
              ids[i] = (uint32_t)g_notice_windows[i].windowNumber;
      }
    });
    return count;
}

void fr_notice_hide(void) {
    fr_on_main(^{
      for (NSWindow *w in g_notice_windows) [w orderOut:nil];
      [g_notice_windows removeAllObjects];
    });
}

// 1 = locked via SACLockScreenImmediate, 2 = display put to sleep instead (locks
// only if "require password after sleep" is on), 0 = nothing worked.
int32_t fr_lock_screen(void) {
    void *h = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/Current/login",
                     RTLD_LAZY);
    if (h) {
        int (*lock)(void) = (int (*)(void))dlsym(h, "SACLockScreenImmediate");
        if (lock) {
            lock();
            return 1;
        }
    }
    NSTask *t = [[NSTask alloc] init];
    t.launchPath = @"/usr/bin/pmset";
    t.arguments = @[ @"displaysleepnow" ];
    @try {
        [t launch];
        [t waitUntilExit];
        return t.terminationStatus == 0 ? 2 : 0;
    } @catch (NSException *e) {
        return 0;
    }
}
