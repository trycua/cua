// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#import <Cocoa/Cocoa.h>
#include <unistd.h>

// File-controlled activation keeps the fixture independent of driver state.
// Status is published by each app's own main run loop, not by the driver.
int main(int argc, const char **argv) {
    @autoreleasepool {
        if (argc != 3) {
            return 2;
        }
        NSString *root = [NSString stringWithUTF8String:argv[1]];
        NSString *role = [NSString stringWithUTF8String:argv[2]];
        NSApplication *app = NSApplication.sharedApplication;
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];
        NSRect frame = NSMakeRect([role isEqualToString:@"A"] ? 50 : 350,
                                  450, 260, 160);
        NSWindow *window = [[NSWindow alloc]
            initWithContentRect:frame
                      styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable)
                        backing:NSBackingStoreBuffered
                          defer:NO];
        window.title = [@"Cua focus sentinel " stringByAppendingString:role];
        window.releasedWhenClosed = NO;
        [window makeKeyAndOrderFront:nil];
        [NSTimer scheduledTimerWithTimeInterval:0.02 repeats:YES block:^(NSTimer *timer) {
            NSString *command = [root stringByAppendingPathComponent:
                [role stringByAppendingString:@".command"]];
            NSString *action = [NSString stringWithContentsOfFile:command
                encoding:NSUTF8StringEncoding error:NULL];
            if (action) {
                [NSFileManager.defaultManager removeItemAtPath:command error:NULL];
                if ([action isEqualToString:@"quit"]) {
                    [app terminate:nil];
                }
                if ([action isEqualToString:@"activate"]) {
                    [app activateIgnoringOtherApps:YES];
                    [window makeKeyAndOrderFront:nil];
                }
            }
            NSDictionary *status = @{
                @"pid": @(getpid()),
                @"front": @(NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier),
                @"active": @(app.active)
            };
            NSData *data = [NSJSONSerialization dataWithJSONObject:status
                options:0 error:NULL];
            [data writeToFile:[root stringByAppendingPathComponent:
                [role stringByAppendingString:@".json"]] atomically:YES];
        }];
        [app run];
    }
    return 0;
}
