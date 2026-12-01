// ScreenExtend's Dock tile plug-in (NSDockTilePlugIn).
//
// macOS 26 draws a bundle icon with transparent edges shrunk inside a grey squircle. While the
// app runs it sets its own Dock image (src/macos_utils/dock_icon.rs); this plug-in does the same
// for the tile of a quit app that is kept in the Dock. The Dock loads it into its helper process
// (com.apple.dock.external.extra) at login or when the tile is added, and on 14.4+ only after the
// user has launched the app once.
//
// It only sets the tile's image: no network, no files written, no processes launched. Before
// macOS 26 the bundle icon is already drawn as authored, so it does nothing there. There is no
// API that reports whether the system plates the bundle icon, hence the version check.

#import <AppKit/AppKit.h>

@interface SEScreenExtendDockTilePlugIn : NSObject <NSDockTilePlugIn>
@property(nonatomic, strong) NSDockTile *tile;
@end

@implementation SEScreenExtendDockTilePlugIn

static BOOL SESystemPlatesIcons(void) {
    NSOperatingSystemVersion tahoe = {26, 0, 0};
    return [[NSProcessInfo processInfo] isOperatingSystemAtLeastVersion:tahoe];
}

// read-only: the global AppleInterfaceStyle preference is "Dark" in dark mode and absent in light
static BOOL SESystemIsDark(void) {
    CFPreferencesAppSynchronize(kCFPreferencesAnyApplication);
    CFPropertyListRef style =
        CFPreferencesCopyAppValue(CFSTR("AppleInterfaceStyle"), kCFPreferencesAnyApplication);
    BOOL dark = style != NULL && CFGetTypeID(style) == CFStringGetTypeID() &&
                CFStringCompare((CFStringRef)style, CFSTR("Dark"), kCFCompareCaseInsensitive) ==
                    kCFCompareEqualTo;
    if (style != NULL) CFRelease(style);
    return dark;
}

- (void)redraw {
    NSDockTile *tile = self.tile;
    if (tile == nil) return;
    NSBundle *bundle = [NSBundle bundleForClass:[self class]];
    NSString *path = [bundle pathForResource:(SESystemIsDark() ? @"dock-dark" : @"dock-light")
                                      ofType:@"png"];
    NSImage *image = path ? [[NSImage alloc] initWithContentsOfFile:path] : nil;
    if (image == nil) return; // the bundle icon stays
    NSSize size = tile.size;
    NSImageView *view = [[NSImageView alloc] initWithFrame:NSMakeRect(0, 0, size.width, size.height)];
    view.image = image;
    view.imageScaling = NSImageScaleProportionallyUpOrDown;
    tile.contentView = view;
    [tile display];
}

- (void)appearanceChanged:(NSNotification *)note {
    dispatch_async(dispatch_get_main_queue(), ^{
        [self redraw];
    });
}

- (void)setDockTile:(NSDockTile *)dockTile {
    NSDistributedNotificationCenter *center = [NSDistributedNotificationCenter defaultCenter];
    [center removeObserver:self];
    self.tile = nil;
    // nil: the tile is going away
    if (dockTile == nil || !SESystemPlatesIcons()) return;
    self.tile = dockTile;
    [center addObserver:self
               selector:@selector(appearanceChanged:)
                   name:@"AppleInterfaceThemeChangedNotification"
                 object:nil];
    [self redraw];
}

- (void)dealloc {
    [[NSDistributedNotificationCenter defaultCenter] removeObserver:self];
}

@end
