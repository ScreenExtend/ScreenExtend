// Renders the icon macOS shows for an app bundle (what Finder and the Dock read), and compares
// two bundles' icons.
//
//   render-app-icon <a.app> <a.png> [<b.app> <b.png>]
//
// With two bundles it prints how far apart their 512 px renders are and exits 1 when any pixel
// channel differs by more than 2 (of 255).
#import <AppKit/AppKit.h>

static NSBitmapImageRep *render(NSString *app) {
    NSImage *icon = [[NSWorkspace sharedWorkspace] iconForFile:app];
    [icon setSize:NSMakeSize(512, 512)];
    NSBitmapImageRep *rep = [[NSBitmapImageRep alloc]
        initWithBitmapDataPlanes:NULL pixelsWide:512 pixelsHigh:512 bitsPerSample:8
        samplesPerPixel:4 hasAlpha:YES isPlanar:NO colorSpaceName:NSDeviceRGBColorSpace
        bytesPerRow:512 * 4 bitsPerPixel:32];
    [NSGraphicsContext saveGraphicsState];
    [NSGraphicsContext setCurrentContext:[NSGraphicsContext graphicsContextWithBitmapImageRep:rep]];
    [icon drawInRect:NSMakeRect(0, 0, 512, 512)];
    [NSGraphicsContext restoreGraphicsState];
    return rep;
}

static void save(NSBitmapImageRep *rep, const char *path) {
    [[rep representationUsingType:NSBitmapImageFileTypePNG properties:@{}]
        writeToFile:[NSString stringWithUTF8String:path] atomically:YES];
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc != 3 && argc != 5) {
            fprintf(stderr, "usage: render-app-icon <a.app> <a.png> [<b.app> <b.png>]\n");
            return 2;
        }
        NSBitmapImageRep *a = render([NSString stringWithUTF8String:argv[1]]);
        save(a, argv[2]);
        if (argc == 3) return 0;
        NSBitmapImageRep *b = render([NSString stringWithUTF8String:argv[3]]);
        save(b, argv[4]);
        const unsigned char *pa = [a bitmapData], *pb = [b bitmapData];
        long n = 512L * 512 * 4, differing = 0;
        int worst = 0;
        double sum = 0;
        for (long i = 0; i < n; i++) {
            int d = abs((int)pa[i] - (int)pb[i]);
            if (d > worst) worst = d;
            if (d > 2) differing++;
            sum += d;
        }
        printf("worst channel difference %d/255, mean %.4f, channels over 2: %ld of %ld\n",
               worst, sum / n, differing, n);
        return differing > 0 ? 1 : 0;
    }
}
