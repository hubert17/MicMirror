#import <AppKit/AppKit.h>
#import <IOKit/ps/IOPSKeys.h>
#import <IOKit/ps/IOPowerSources.h>
#import <QuartzCore/QuartzCore.h>
#include <math.h>
#include <string.h>
#include <unistd.h>
#include "ui_bridge.h"

// Buffer presets: (Input frames, Output frames, Description)
typedef struct {
    uint32_t in_frames;
    uint32_t out_frames;
    const char *tag;
} BufferPreset;

static const BufferPreset BUFFER_PRESETS[7] = {
    {16,  64,  "Ultra Low"},
    {24,  96,  "Very Low"},
    {32, 128,  "SoX Baseline"}, // Default matching sox --input-buffer 32 --buffer 128
    {48, 128,  "Balanced In"},
    {64, 128,  "Safe Low"},
    {128, 256, "Medium"},
    {256, 512, "Stability"}
};

// Custom Apple-style switch with explicit layer-hosting and persistent systemGreenColor when ON
@interface GreenSwitch : NSControl
@property (nonatomic, strong) CALayer *trackLayer;
@property (nonatomic, strong) CALayer *thumbLayer;
@property (nonatomic, assign) NSControlStateValue state;
@property (nonatomic, assign) BOOL isLocked;
- (void)updateSwitchAnimated:(BOOL)animated;
@end

@implementation GreenSwitch

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        _state = NSControlStateValueOff;
        _isLocked = NO;

        // Explicit layer-hosting so AppKit never swaps out self.layer
        CALayer *rootLayer = [CALayer layer];
        self.layer = rootLayer;
        self.wantsLayer = YES;

        CGFloat width = frameRect.size.width;
        CGFloat height = frameRect.size.height;
        CGFloat corner = height / 2.0;

        _trackLayer = [CALayer layer];
        _trackLayer.frame = CGRectMake(0, 0, width, height);
        _trackLayer.cornerRadius = corner;
        _trackLayer.backgroundColor = [NSColor quaternaryLabelColor].CGColor;
        [rootLayer addSublayer:_trackLayer];

        CGFloat thumbSize = height - 4.0;
        _thumbLayer = [CALayer layer];
        _thumbLayer.frame = CGRectMake(2.0, 2.0, thumbSize, thumbSize);
        _thumbLayer.cornerRadius = thumbSize / 2.0;
        _thumbLayer.backgroundColor = [NSColor whiteColor].CGColor;
        _thumbLayer.shadowColor = [NSColor blackColor].CGColor;
        _thumbLayer.shadowOpacity = 0.25;
        _thumbLayer.shadowOffset = CGSizeMake(0, -1);
        _thumbLayer.shadowRadius = 1.5;
        [rootLayer addSublayer:_thumbLayer];
    }
    return self;
}

- (void)setState:(NSControlStateValue)state {
    _state = state;
    [self updateSwitchAnimated:NO];
}

- (void)setEnabled:(BOOL)enabled {
    [super setEnabled:enabled];
    [self updateAppearanceColorsAnimated:NO];
}

- (void)setIsLocked:(BOOL)isLocked {
    _isLocked = isLocked;
    [self updateAppearanceColorsAnimated:NO];
}

- (void)updateThumbGeometryAnimated:(BOOL)animated {
    BOOL on = (self.state == NSControlStateValueOn);
    CGFloat height = self.bounds.size.height;
    CGFloat width = self.bounds.size.width;
    if (height <= 4.0 || width <= 4.0) return;

    CGFloat thumbSize = height - 4.0;
    CGFloat targetX = on ? (width - thumbSize - 2.0) : 2.0;

    [CATransaction begin];
    if (animated) {
        [CATransaction setAnimationDuration:0.2];
        [CATransaction setAnimationTimingFunction:[CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut]];
    } else {
        [CATransaction setDisableActions:YES];
    }
    self.trackLayer.frame = CGRectMake(0, 0, width, height);
    self.trackLayer.cornerRadius = height / 2.0;
    self.thumbLayer.frame = CGRectMake(targetX, 2.0, thumbSize, thumbSize);
    self.thumbLayer.cornerRadius = thumbSize / 2.0;
    [CATransaction commit];
}

- (void)updateAppearanceColorsAnimated:(BOOL)animated {
    BOOL on = (self.state == NSControlStateValueOn);

    __block CGColorRef targetTrackColor = NULL;
    [self.effectiveAppearance performAsCurrentDrawingAppearance:^{
        if (self.isLocked || !self.isEnabled) {
            targetTrackColor = CGColorRetain([NSColor colorWithWhite:0.5 alpha:0.3].CGColor);
        } else if (on) {
            targetTrackColor = CGColorRetain([NSColor systemGreenColor].CGColor);
        } else {
            targetTrackColor = CGColorRetain([NSColor colorWithWhite:0.75 alpha:0.6].CGColor);
        }
    }];

    [CATransaction begin];
    if (animated) {
        [CATransaction setAnimationDuration:0.2];
        [CATransaction setAnimationTimingFunction:[CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseInEaseOut]];
    } else {
        [CATransaction setDisableActions:YES];
    }
    self.trackLayer.backgroundColor = targetTrackColor;
    [CATransaction commit];

    if (targetTrackColor) {
        CGColorRelease(targetTrackColor);
    }
}

- (void)updateSwitchAnimated:(BOOL)animated {
    [self updateThumbGeometryAnimated:animated];
    [self updateAppearanceColorsAnimated:animated];
}

- (void)viewDidMoveToWindow {
    [super viewDidMoveToWindow];
    [self updateSwitchAnimated:NO];
}

- (void)viewDidChangeEffectiveAppearance {
    [super viewDidChangeEffectiveAppearance];
    [self updateAppearanceColorsAnimated:NO];
}

- (void)layout {
    [super layout];
    // Geometry only inside -layout; never perform appearance drawing lookups here
    [self updateThumbGeometryAnimated:NO];
}

- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    (void)event;
    return YES;
}

- (void)mouseDown:(NSEvent *)event {
    (void)event;
    if (!self.isEnabled || self.isLocked) return;
    _state = (_state == NSControlStateValueOn) ? NSControlStateValueOff : NSControlStateValueOn;
    [self updateSwitchAnimated:YES];

    [self sendAction:self.action to:self.target];
}

@end

// Clean menu-style row button for the popover footer ("About MicMirror..." / "Quit MicMirror")
@interface PopoverRowButton : NSButton
@property (nonatomic, copy) NSString *rowTitle;
@property (nonatomic, copy) NSString *shortcutHint;
@property (nonatomic, assign) BOOL isHovered;
@property (nonatomic, strong) NSTrackingArea *hoverTrackingArea;
@end

@implementation PopoverRowButton

- (instancetype)initWithFrame:(NSRect)frameRect title:(NSString *)title shortcut:(NSString *)shortcut {
    self = [super initWithFrame:frameRect];
    if (self) {
        _rowTitle = [title copy];
        _shortcutHint = [shortcut copy];
        _isHovered = NO;
        self.bordered = NO;
        self.bezelStyle = NSBezelStyleRegularSquare;
        self.buttonType = NSButtonTypeMomentaryChange;
        self.title = @"";
        self.wantsLayer = YES;
        self.layer.cornerRadius = 5.0;
    }
    return self;
}

- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    (void)event;
    return YES;
}

- (void)viewWillMoveToWindow:(NSWindow *)newWindow {
    [super viewWillMoveToWindow:newWindow];
    if (self.isHovered) {
        self.isHovered = NO;
        [self setNeedsDisplay:YES];
    }
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (self.hoverTrackingArea) {
        [self removeTrackingArea:self.hoverTrackingArea];
    }
    NSTrackingAreaOptions options = NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways | NSTrackingInVisibleRect;
    self.hoverTrackingArea = [[NSTrackingArea alloc] initWithRect:self.bounds options:options owner:self userInfo:nil];
    [self addTrackingArea:self.hoverTrackingArea];
}

- (void)mouseEntered:(NSEvent *)event {
    (void)event;
    self.isHovered = YES;
    [self setNeedsDisplay:YES];
}

- (void)mouseExited:(NSEvent *)event {
    (void)event;
    self.isHovered = NO;
    [self setNeedsDisplay:YES];
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    if (self.isHovered || self.isHighlighted) {
        [[NSColor controlAccentColor] setFill];
        NSBezierPath *bg = [NSBezierPath bezierPathWithRoundedRect:self.bounds xRadius:5.0 yRadius:5.0];
        [bg fill];
    }

    NSColor *textColor = (self.isHovered || self.isHighlighted) ? [NSColor whiteColor] : [NSColor labelColor];
    NSDictionary *titleAttrs = @{
        NSFontAttributeName: [NSFont systemFontOfSize:13.0 weight:NSFontWeightRegular],
        NSForegroundColorAttributeName: textColor
    };
    NSSize titleSize = [self.rowTitle sizeWithAttributes:titleAttrs];
    NSPoint titlePt = NSMakePoint(10.0, floor((self.bounds.size.height - titleSize.height) / 2.0));
    [self.rowTitle drawAtPoint:titlePt withAttributes:titleAttrs];

    if (self.shortcutHint.length > 0) {
        NSColor *hintColor = (self.isHovered || self.isHighlighted) ? [NSColor colorWithWhite:1.0 alpha:0.85] : [NSColor secondaryLabelColor];
        NSDictionary *hintAttrs = @{
            NSFontAttributeName: [NSFont systemFontOfSize:12.0 weight:NSFontWeightRegular],
            NSForegroundColorAttributeName: hintColor
        };
        NSSize hintSize = [self.shortcutHint sizeWithAttributes:hintAttrs];
        NSPoint hintPt = NSMakePoint(self.bounds.size.width - hintSize.width - 10.0, floor((self.bounds.size.height - hintSize.height) / 2.0));
        [self.shortcutHint drawAtPoint:hintPt withAttributes:hintAttrs];
    }
}

@end

@interface MicMirrorPopoverViewController : NSViewController
@property (nonatomic, copy) void (^onCancel)(void);
@property (nonatomic, copy) void (^onQuitShortcut)(void);
@end

@implementation MicMirrorPopoverViewController

- (void)cancelOperation:(id)sender {
    (void)sender;
    if (self.onCancel) {
        self.onCancel();
    }
}

- (BOOL)performKeyEquivalent:(NSEvent *)event {
    if ((event.modifierFlags & NSEventModifierFlagCommand) &&
        [[event.charactersIgnoringModifiers lowercaseString] isEqualToString:@"q"]) {
        if (self.onQuitShortcut) {
            self.onQuitShortcut();
        }
        return YES;
    }
    return [super performKeyEquivalent:event];
}

@end

@interface MicMirrorMenuController : NSObject <NSPopoverDelegate, NSApplicationDelegate>
@property (nonatomic, strong) NSStatusItem *statusItem;
@property (nonatomic, strong) NSPopover *popover;
@property (nonatomic, strong) id outsideClickMonitor;
@property (nonatomic, strong) GreenSwitch *toggleSwitch;
@property (nonatomic, strong) NSSlider *bufferSlider;
@property (nonatomic, strong) NSTextField *bufferLabel;
@property (nonatomic, strong) NSSlider *inputVolumeSlider;
@property (nonatomic, strong) NSTextField *inputVolumeLabel;
@property (nonatomic, strong) NSSlider *reverbSlider;
@property (nonatomic, strong) NSTextField *reverbLabel;
@property (nonatomic, strong) NSSlider *humFilterSlider;
@property (nonatomic, strong) NSTextField *humFilterLabel;
@property (nonatomic, strong) NSTextField *statusLabel;
@property (nonatomic, strong) PopoverRowButton *aboutButton;
@property (nonatomic, strong) PopoverRowButton *quitButton;
@property (nonatomic, strong) NSImage *activeStatusImage;
@property (nonatomic, strong) NSImage *inactiveStatusImage;
@property (nonatomic, copy) dispatch_block_t pendingPresetBlock;
@property (nonatomic, assign) int lastCommittedPresetIdx;
@property (nonatomic, assign) uint32_t detectedMainsHz;
@property (nonatomic, assign) int lastCommittedHumFilterMode;
@property (nonatomic, assign) AppCallbacks callbacks;
@property (nonatomic, assign) BOOL isLocked;
@property (nonatomic, assign) BOOL isActive;
@property (nonatomic, assign) BOOL isQuitting;
@property (nonatomic, copy) NSString *currentDeviceDisplayName;
@end

@implementation MicMirrorMenuController

- (instancetype)initWithCallbacks:(AppCallbacks)callbacks
               initialPresetIndex:(uint32_t)presetIdx
                  initialInputVol:(float)initialVol
                 initialReverbWet:(float)initialWet
             initialHumFilterMode:(uint32_t)initialHumMode
                   initialMainsHz:(uint32_t)initialMainsHz
                    initialActive:(BOOL)initialActive {
    self = [super init];
    if (self) {
        _callbacks = callbacks;
        _isLocked = YES;
        _isActive = initialActive;
        _isQuitting = NO;
        _lastCommittedPresetIdx = (presetIdx <= 6) ? (int)presetIdx : 2;
        _detectedMainsHz = (initialMainsHz == 50) ? 50 : 60;
        _lastCommittedHumFilterMode = (initialHumMode <= 4) ? (int)initialHumMode : 0;
        _currentDeviceDisplayName = @"";

        _activeStatusImage = [self createStatusBarBadgeImageActive:YES];
        _inactiveStatusImage = [self createStatusBarBadgeImageActive:NO];

        [self setupUIWithPresetIndex:presetIdx
                          initialVol:initialVol
                          initialWet:initialWet
                  initialHumFilterMode:(uint32_t)_lastCommittedHumFilterMode
                              active:initialActive];

        // Subscribe to macOS sleep/wake so CoreAudio streams pause and re-sync cleanly
        NSNotificationCenter *wsCenter = [[NSWorkspace sharedWorkspace] notificationCenter];
        [wsCenter addObserver:self
                     selector:@selector(handleSystemWillSleep:)
                         name:NSWorkspaceWillSleepNotification
                       object:nil];
        [wsCenter addObserver:self
                     selector:@selector(handleSystemDidWake:)
                         name:NSWorkspaceDidWakeNotification
                       object:nil];
    }
    return self;
}

- (void)handleSystemWillSleep:(NSNotification *)notification {
    (void)notification;
    if (self.isQuitting) return;
    if (self.callbacks.on_system_sleep) {
        self.callbacks.on_system_sleep();
    }
}

- (void)handleSystemDidWake:(NSNotification *)notification {
    (void)notification;
    if (self.isQuitting) return;
    if (self.callbacks.on_system_wake) {
        self.callbacks.on_system_wake();
    }
}

- (NSString *)formatReverbLabel:(float)val {
    int pct = (int)lroundf(val * 100.0f);
    if (pct <= 0) {
        return @"Vocal Reverb: Off";
    } else if (pct < 25) {
        return [NSString stringWithFormat:@"Vocal Reverb: %d%% [Small Room]", pct];
    } else if (pct < 50) {
        return [NSString stringWithFormat:@"Vocal Reverb: %d%% [Studio]", pct];
    } else if (pct < 75) {
        return [NSString stringWithFormat:@"Vocal Reverb: %d%% [Large Hall]", pct];
    } else if (pct < 95) {
        return [NSString stringWithFormat:@"Vocal Reverb: %d%% [Concert Hall]", pct];
    } else {
        return [NSString stringWithFormat:@"Vocal Reverb: %d%% [Cathedral]", pct];
    }
}

- (NSImage *)createStatusBarBadgeImageActive:(BOOL)active {
    NSSize size = NSMakeSize(22.0, 22.0);

    NSImage *baseSymbol = [NSImage imageWithSystemSymbolName:@"headphones" accessibilityDescription:@"MicMirror"];
    if (!baseSymbol) {
        baseSymbol = [NSImage imageWithSystemSymbolName:@"waveform.and.mic" accessibilityDescription:@"MicMirror"];
    }
    NSImage *configuredSymbol = nil;
    if (baseSymbol) {
        NSImageSymbolConfiguration *sizeCfg = [NSImageSymbolConfiguration configurationWithPointSize:12.0 weight:NSFontWeightMedium];
        NSImageSymbolConfiguration *colorCfg = [NSImageSymbolConfiguration configurationWithPaletteColors:@[[NSColor whiteColor]]];
        NSImageSymbolConfiguration *combined = [sizeCfg configurationByApplyingConfiguration:colorCfg];
        configuredSymbol = [baseSymbol imageWithSymbolConfiguration:combined] ?: baseSymbol;
    }

    NSImage *image = [NSImage imageWithSize:size flipped:NO drawingHandler:^BOOL(NSRect dstRect) {
        NSRect bgRect = NSInsetRect(dstRect, 1.0, 1.0);
        NSBezierPath *path = [NSBezierPath bezierPathWithRoundedRect:bgRect xRadius:6.0 yRadius:6.0];

        if (active) {
            NSColor *purpleColor = [NSColor colorWithCalibratedRed:0.58 green:0.20 blue:0.92 alpha:1.0];
            [purpleColor setFill];
        } else {
            NSColor *grayColor = [NSColor colorWithCalibratedWhite:0.45 alpha:0.65];
            [grayColor setFill];
        }
        [path fill];

        if (configuredSymbol) {
            NSSize symSize = configuredSymbol.size;
            CGFloat targetW = 14.0;
            CGFloat targetH = (symSize.width > 0.0) ? (targetW * (symSize.height / symSize.width)) : 14.0;
            if (targetH > 15.0) {
                targetH = 15.0;
                targetW = (symSize.height > 0.0) ? (targetH * (symSize.width / symSize.height)) : 14.0;
            }
            NSRect symbolRect = NSMakeRect((size.width - targetW) * 0.5, (size.height - targetH) * 0.5, targetW, targetH);
            [configuredSymbol drawInRect:symbolRect fromRect:NSZeroRect operation:NSCompositingOperationSourceOver fraction:1.0];
        }
        return YES;
    }];

    image.template = NO;
    return image;
}

- (void)updateStatusItemIcon {
    NSStatusBarButton *button = self.statusItem.button;
    if (button) {
        BOOL isFullyActive = self.isActive && !self.isLocked;
        button.image = isFullyActive ? self.activeStatusImage : self.inactiveStatusImage;
    }
}

- (NSString *)formatBufferLabel:(uint32_t)index {
    if (index > 6) index = 2;
    BufferPreset p = BUFFER_PRESETS[index];
    return [NSString stringWithFormat:@"Buffer: %u frames [%s]", p.in_frames, p.tag];
}

- (NSString *)formatHumFilterLabel:(uint32_t)mode {
    switch (mode) {
        case 1:
            return @"Hum Filter: Low-Cut [80 Hz]";
        case 2:
            return [NSString stringWithFormat:@"Hum Filter: Auto [%u Hz]", (self.detectedMainsHz == 50) ? 50u : 60u];
        case 3:
            return @"Hum Filter: 50 Hz";
        case 4:
            return @"Hum Filter: 60 Hz";
        case 0:
        default:
            return @"Hum Filter: Off";
    }
}

- (void)setupUIWithPresetIndex:(uint32_t)presetIdx
                    initialVol:(float)initialVol
                    initialWet:(float)initialWet
          initialHumFilterMode:(uint32_t)initialHumMode
                        active:(BOOL)initialActive {
    // 1. Status Bar Item
    self.statusItem = [[NSStatusBar systemStatusBar] statusItemWithLength:NSSquareStatusItemLength];
    [self updateStatusItemIcon];
    NSStatusBarButton *button = self.statusItem.button;
    if (button) {
        button.target = self;
        button.action = @selector(togglePopover:);
        [button sendActionOn:(NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp)];
    }

    // 2. Popover and Custom Card Container
    CGFloat viewWidth = 280.0;
    CGFloat viewHeight = 284.0;
    CGFloat footerHeight = 62.0;
    CGFloat totalHeight = viewHeight + footerHeight;

    NSView *containerView = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, viewWidth, totalHeight)];
    NSView *cardView = [[NSView alloc] initWithFrame:NSMakeRect(0, footerHeight, viewWidth, viewHeight)];
    [containerView addSubview:cardView];

    // --- Header Section (Row 1) ---
    NSTextField *titleLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(46, viewHeight - 27, 170, 18)];
    titleLabel.stringValue = @"MicMirror";
    titleLabel.font = [NSFont systemFontOfSize:13.5 weight:NSFontWeightSemibold];
    titleLabel.textColor = [NSColor labelColor];
    titleLabel.bezeled = NO;
    titleLabel.drawsBackground = NO;
    titleLabel.editable = NO;
    titleLabel.selectable = NO;
    [cardView addSubview:titleLabel];

    NSTextField *subLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(46, viewHeight - 42, 170, 14)];
    subLabel.stringValue = @"Zero-Latency Sidetone";
    subLabel.font = [NSFont systemFontOfSize:10.5 weight:NSFontWeightRegular];
    subLabel.textColor = [NSColor secondaryLabelColor];
    subLabel.bezeled = NO;
    subLabel.drawsBackground = NO;
    subLabel.editable = NO;
    subLabel.selectable = NO;
    [cardView addSubview:subLabel];

    NSImageView *iconView = [[NSImageView alloc] initWithFrame:NSMakeRect(14, viewHeight - 39, 24, 24)];
    NSImage *appIcon = [NSImage imageWithSystemSymbolName:@"waveform.circle.fill" accessibilityDescription:@"Logo"];
    if (appIcon) {
        [appIcon setTemplate:YES];
        iconView.image = appIcon;
    }
    [cardView addSubview:iconView];

    self.toggleSwitch = [[GreenSwitch alloc] initWithFrame:NSMakeRect(viewWidth - 52, viewHeight - 38, 38, 22)];
    self.toggleSwitch.isLocked = self.isLocked;
    self.toggleSwitch.enabled = !self.isLocked;
    self.toggleSwitch.state = (initialActive && !self.isLocked) ? NSControlStateValueOn : NSControlStateValueOff;
    [self.toggleSwitch updateSwitchAnimated:NO];
    self.toggleSwitch.target = self;
    self.toggleSwitch.action = @selector(switchToggled:);
    [cardView addSubview:self.toggleSwitch];

    self.statusLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(46, viewHeight - 61, 220, 14)];
    self.statusLabel.stringValue = @"Checking audio devices...";
    self.statusLabel.font = [NSFont systemFontOfSize:10.5 weight:NSFontWeightMedium];
    self.statusLabel.textColor = [NSColor secondaryLabelColor];
    self.statusLabel.bezeled = NO;
    self.statusLabel.drawsBackground = NO;
    self.statusLabel.editable = NO;
    self.statusLabel.selectable = NO;
    [cardView addSubview:self.statusLabel];

    NSBox *sep1 = [[NSBox alloc] initWithFrame:NSMakeRect(14, viewHeight - 72, viewWidth - 28, 1)];
    sep1.boxType = NSBoxSeparator;
    [cardView addSubview:sep1];

    // --- Row 2: Buffer Preset ---
    self.bufferLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(14, viewHeight - 94, viewWidth - 28, 16)];
    self.bufferLabel.stringValue = [self formatBufferLabel:presetIdx];
    self.bufferLabel.font = [NSFont monospacedDigitSystemFontOfSize:11.5 weight:NSFontWeightMedium];
    self.bufferLabel.textColor = [NSColor labelColor];
    self.bufferLabel.bezeled = NO;
    self.bufferLabel.drawsBackground = NO;
    self.bufferLabel.editable = NO;
    self.bufferLabel.selectable = NO;
    [cardView addSubview:self.bufferLabel];

    self.bufferSlider = [[NSSlider alloc] initWithFrame:NSMakeRect(14, viewHeight - 116, viewWidth - 28, 18)];
    self.bufferSlider.minValue = 0.0;
    self.bufferSlider.maxValue = 6.0;
    self.bufferSlider.numberOfTickMarks = 7;
    self.bufferSlider.allowsTickMarkValuesOnly = YES;
    self.bufferSlider.intValue = (int)((presetIdx <= 6) ? presetIdx : 2);
    self.bufferSlider.continuous = YES;
    self.bufferSlider.target = self;
    self.bufferSlider.action = @selector(bufferSliderChanged:);
    [cardView addSubview:self.bufferSlider];

    NSBox *sep2 = [[NSBox alloc] initWithFrame:NSMakeRect(14, viewHeight - 124, viewWidth - 28, 1)];
    sep2.boxType = NSBoxSeparator;
    [cardView addSubview:sep2];

    // --- Row 3: Input Volume ---
    int volPercent = (int)lroundf(initialVol * 100.0f);
    self.inputVolumeLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(14, viewHeight - 146, viewWidth - 28, 16)];
    self.inputVolumeLabel.stringValue = [NSString stringWithFormat:@"Input volume: %d%%", volPercent];
    self.inputVolumeLabel.font = [NSFont systemFontOfSize:11.5 weight:NSFontWeightRegular];
    self.inputVolumeLabel.textColor = [NSColor labelColor];
    self.inputVolumeLabel.bezeled = NO;
    self.inputVolumeLabel.drawsBackground = NO;
    self.inputVolumeLabel.editable = NO;
    self.inputVolumeLabel.selectable = NO;
    [cardView addSubview:self.inputVolumeLabel];

    NSImageView *micLow = [[NSImageView alloc] initWithFrame:NSMakeRect(14, viewHeight - 168, 14, 14)];
    NSImage *imgLow = [NSImage imageWithSystemSymbolName:@"mic" accessibilityDescription:nil];
    if (imgLow) { [imgLow setTemplate:YES]; micLow.image = imgLow; }
    [cardView addSubview:micLow];

    self.inputVolumeSlider = [[NSSlider alloc] initWithFrame:NSMakeRect(32, viewHeight - 170, viewWidth - 66, 18)];
    self.inputVolumeSlider.minValue = 0.0;
    self.inputVolumeSlider.maxValue = 1.0;
    self.inputVolumeSlider.floatValue = initialVol;
    self.inputVolumeSlider.continuous = YES;
    self.inputVolumeSlider.target = self;
    self.inputVolumeSlider.action = @selector(volumeSliderChanged:);
    [cardView addSubview:self.inputVolumeSlider];

    NSImageView *micHigh = [[NSImageView alloc] initWithFrame:NSMakeRect(viewWidth - 28, viewHeight - 168, 14, 14)];
    NSImage *imgHigh = [NSImage imageWithSystemSymbolName:@"mic.fill" accessibilityDescription:nil];
    if (imgHigh) { [imgHigh setTemplate:YES]; micHigh.image = imgHigh; }
    [cardView addSubview:micHigh];

    NSBox *sep3 = [[NSBox alloc] initWithFrame:NSMakeRect(14, viewHeight - 176, viewWidth - 28, 1)];
    sep3.boxType = NSBoxSeparator;
    [cardView addSubview:sep3];

    // --- Row 4: Vocal Reverb ---
    self.reverbLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(14, viewHeight - 198, viewWidth - 28, 16)];
    self.reverbLabel.stringValue = [self formatReverbLabel:initialWet];
    self.reverbLabel.font = [NSFont systemFontOfSize:11.5 weight:NSFontWeightRegular];
    self.reverbLabel.textColor = [NSColor labelColor];
    self.reverbLabel.bezeled = NO;
    self.reverbLabel.drawsBackground = NO;
    self.reverbLabel.editable = NO;
    self.reverbLabel.selectable = NO;
    [cardView addSubview:self.reverbLabel];

    NSImageView *verbLow = [[NSImageView alloc] initWithFrame:NSMakeRect(14, viewHeight - 220, 14, 14)];
    NSImage *imgVerbLow = [NSImage imageWithSystemSymbolName:@"sparkles" accessibilityDescription:nil];
    if (imgVerbLow) { [imgVerbLow setTemplate:YES]; verbLow.image = imgVerbLow; }
    [cardView addSubview:verbLow];

    self.reverbSlider = [[NSSlider alloc] initWithFrame:NSMakeRect(32, viewHeight - 222, viewWidth - 46, 18)];
    self.reverbSlider.minValue = 0.0;
    self.reverbSlider.maxValue = 1.0;
    self.reverbSlider.floatValue = initialWet;
    self.reverbSlider.continuous = YES;
    self.reverbSlider.target = self;
    self.reverbSlider.action = @selector(reverbSliderChanged:);
    [cardView addSubview:self.reverbSlider];

    NSBox *sep4 = [[NSBox alloc] initWithFrame:NSMakeRect(14, viewHeight - 228, viewWidth - 28, 1)];
    sep4.boxType = NSBoxSeparator;
    [cardView addSubview:sep4];

    // --- Row 5: Hum Filter ---
    uint32_t clampedHumMode = (initialHumMode <= 4) ? initialHumMode : 0;
    self.humFilterLabel = [[NSTextField alloc] initWithFrame:NSMakeRect(14, viewHeight - 250, viewWidth - 28, 16)];
    self.humFilterLabel.stringValue = [self formatHumFilterLabel:clampedHumMode];
    self.humFilterLabel.font = [NSFont monospacedDigitSystemFontOfSize:11.5 weight:NSFontWeightMedium];
    self.humFilterLabel.textColor = [NSColor labelColor];
    self.humFilterLabel.bezeled = NO;
    self.humFilterLabel.drawsBackground = NO;
    self.humFilterLabel.editable = NO;
    self.humFilterLabel.selectable = NO;
    [cardView addSubview:self.humFilterLabel];

    self.humFilterSlider = [[NSSlider alloc] initWithFrame:NSMakeRect(14, viewHeight - 272, viewWidth - 28, 18)];
    self.humFilterSlider.minValue = 0.0;
    self.humFilterSlider.maxValue = 4.0;
    self.humFilterSlider.numberOfTickMarks = 5;
    self.humFilterSlider.allowsTickMarkValuesOnly = YES;
    self.humFilterSlider.intValue = (int)clampedHumMode;
    self.humFilterSlider.continuous = YES;
    self.humFilterSlider.target = self;
    self.humFilterSlider.action = @selector(humFilterSliderChanged:);
    [cardView addSubview:self.humFilterSlider];

    // Footer Separator + About + Quit rows
    NSBox *footerSep = [[NSBox alloc] initWithFrame:NSMakeRect(14, footerHeight - 4.0, viewWidth - 28, 1)];
    footerSep.boxType = NSBoxSeparator;
    [containerView addSubview:footerSep];

    self.aboutButton = [[PopoverRowButton alloc] initWithFrame:NSMakeRect(6, 31, viewWidth - 12, 24)
                                                         title:@"About MicMirror..."
                                                      shortcut:@""];
    self.aboutButton.target = self;
    self.aboutButton.action = @selector(aboutClicked:);
    [containerView addSubview:self.aboutButton];

    self.quitButton = [[PopoverRowButton alloc] initWithFrame:NSMakeRect(6, 5, viewWidth - 12, 24)
                                                        title:@"Quit MicMirror"
                                                     shortcut:@"⌘Q"];
    self.quitButton.target = self;
    self.quitButton.action = @selector(quitClicked:);
    [containerView addSubview:self.quitButton];

    MicMirrorPopoverViewController *vc = [[MicMirrorPopoverViewController alloc] init];
    vc.view = containerView;
    __weak typeof(self) weakSelf = self;
    vc.onCancel = ^{
        __strong typeof(weakSelf) strongSelf = weakSelf;
        if (strongSelf) {
            [strongSelf closePopoverIfShown];
        }
    };
    vc.onQuitShortcut = ^{
        __strong typeof(weakSelf) strongSelf = weakSelf;
        if (strongSelf) {
            [strongSelf quitClicked:nil];
        }
    };

    self.popover = [[NSPopover alloc] init];
    self.popover.contentViewController = vc;
    self.popover.contentSize = NSMakeSize(viewWidth, totalHeight);
    self.popover.behavior = NSPopoverBehaviorApplicationDefined;
    self.popover.animates = YES;
    self.popover.delegate = self;
}

- (void)closePopoverIfShown {
    if (self.popover && self.popover.isShown) {
        [self.popover performClose:nil];
    }
}

- (void)togglePopover:(id)sender {
    (void)sender;
    if (self.isQuitting) return;
    if (self.popover.isShown) {
        [self closePopoverIfShown];
    } else {
        NSStatusBarButton *button = self.statusItem.button;
        if (button) {
            if (@available(macOS 14.0, *)) {
                [NSApp activate];
            } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
                [NSApp activateIgnoringOtherApps:YES];
#pragma clang diagnostic pop
            }
            [self.popover showRelativeToRect:button.bounds ofView:button preferredEdge:NSRectEdgeMinY];
        }
    }
}

- (void)installOutsideClickMonitor {
    [self removeOutsideClickMonitor];
    __weak typeof(self) weakSelf = self;
    NSEventMask mask = NSEventMaskLeftMouseDown | NSEventMaskRightMouseDown | NSEventMaskOtherMouseDown;
    self.outsideClickMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:mask
                                                                      handler:^(NSEvent *event) {
        (void)event;
        __strong typeof(weakSelf) strongSelf = weakSelf;
        if (!strongSelf || strongSelf.isQuitting) return;
        [strongSelf closePopoverIfShown];
    }];
}

- (void)removeOutsideClickMonitor {
    if (self.outsideClickMonitor) {
        [NSEvent removeMonitor:self.outsideClickMonitor];
        self.outsideClickMonitor = nil;
    }
}

- (void)applicationDidResignActive:(NSNotification *)notification {
    (void)notification;
    if (!self.isQuitting) {
        [self closePopoverIfShown];
    }
}

// NSPopoverDelegate: Called every time popover is about to show
- (void)popoverWillShow:(NSNotification *)notification {
    (void)notification;
    self.aboutButton.isHovered = NO;
    self.quitButton.isHovered = NO;
    [self.aboutButton setNeedsDisplay:YES];
    [self.quitButton setNeedsDisplay:YES];

    self.toggleSwitch.isLocked = self.isLocked;
    if (self.isLocked) {
        self.toggleSwitch.state = NSControlStateValueOff;
        self.toggleSwitch.enabled = NO;
    } else {
        self.toggleSwitch.state = self.isActive ? NSControlStateValueOn : NSControlStateValueOff;
        self.toggleSwitch.enabled = YES;
    }
    [self.toggleSwitch updateSwitchAnimated:NO];
    [self installOutsideClickMonitor];
}

- (void)popoverDidClose:(NSNotification *)notification {
    (void)notification;
    [self removeOutsideClickMonitor];
}

- (void)switchToggled:(GreenSwitch *)sender {
    if (self.isQuitting) return;
    if (self.isLocked) {
        sender.state = NSControlStateValueOff;
        return;
    }
    BOOL active = (sender.state == NSControlStateValueOn);
    self.isActive = active;
    [self updateStatusItemIcon];

    if (self.callbacks.on_toggle_active) {
        self.callbacks.on_toggle_active(active);
    }
}

- (void)cancelPendingPresetCommit {
    if (self.pendingPresetBlock) {
        dispatch_block_cancel(self.pendingPresetBlock);
        self.pendingPresetBlock = nil;
    }
}

- (void)commitBufferPreset:(int)idx {
    if (self.isQuitting) return;
    if (idx == self.lastCommittedPresetIdx) return;
    self.lastCommittedPresetIdx = idx;
    if (self.callbacks.on_buffer_preset_changed) {
        self.callbacks.on_buffer_preset_changed((uint32_t)idx);
    }
}

- (void)bufferSliderChanged:(NSSlider *)sender {
    if (self.isQuitting) return;
    int idx = sender.intValue;
    if (idx < 0) idx = 0;
    if (idx > 6) idx = 6;

    self.bufferLabel.stringValue = [self formatBufferLabel:(uint32_t)idx];

    NSEvent *event = [NSApp currentEvent];
    if (event && (event.type == NSEventTypeLeftMouseDown || event.type == NSEventTypeLeftMouseDragged)) {
        // Never tear down / restart CoreAudio while user is actively dragging
        [self cancelPendingPresetCommit];
        return;
    }

    if (event && event.type == NSEventTypeLeftMouseUp) {
        [self cancelPendingPresetCommit];
        [self commitBufferPreset:idx];
        return;
    }

    // Keyboard or programmatic adjustment: debounce 150ms
    [self cancelPendingPresetCommit];
    __weak typeof(self) weakSelf = self;
    dispatch_block_t block = dispatch_block_create(0, ^{
        __strong typeof(weakSelf) strongSelf = weakSelf;
        if (!strongSelf) return;
        strongSelf.pendingPresetBlock = nil;
        [strongSelf commitBufferPreset:idx];
    });
    self.pendingPresetBlock = block;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(150 * NSEC_PER_MSEC)), dispatch_get_main_queue(), block);
}

- (void)volumeSliderChanged:(NSSlider *)sender {
    if (self.isQuitting) return;
    float val = sender.floatValue;
    if (!isfinite(val)) return;
    if (val < 0.0f) val = 0.0f;
    if (val > 1.0f) val = 1.0f;

    int pct = (int)lroundf(val * 100.0f);
    self.inputVolumeLabel.stringValue = [NSString stringWithFormat:@"Input volume: %d%%", pct];

    if (self.callbacks.on_input_volume_changed) {
        self.callbacks.on_input_volume_changed(val);
    }
}

- (void)reverbSliderChanged:(NSSlider *)sender {
    if (self.isQuitting) return;
    float val = sender.floatValue;
    if (!isfinite(val)) return;
    if (val < 0.0f) val = 0.0f;
    if (val > 1.0f) val = 1.0f;

    self.reverbLabel.stringValue = [self formatReverbLabel:val];

    if (self.callbacks.on_reverb_changed) {
        self.callbacks.on_reverb_changed(val);
    }
}

- (void)humFilterSliderChanged:(NSSlider *)sender {
    if (self.isQuitting) return;
    int mode = sender.intValue;
    if (mode < 0) mode = 0;
    if (mode > 4) mode = 4;

    self.humFilterLabel.stringValue = [self formatHumFilterLabel:(uint32_t)mode];

    if (mode != self.lastCommittedHumFilterMode) {
        self.lastCommittedHumFilterMode = mode;
        if (self.callbacks.on_hum_filter_changed) {
            self.callbacks.on_hum_filter_changed((uint32_t)mode);
        }
    }
}

- (void)aboutClicked:(id)sender {
    (void)sender;
    [self closePopoverIfShown];
    [[NSWorkspace sharedWorkspace] openURL:[NSURL URLWithString:@"https://github.com/hubert17/MicMirror"]];
}

- (void)performImmediateUITeardown {
    [self cancelPendingPresetCommit];
    [[[NSWorkspace sharedWorkspace] notificationCenter] removeObserver:self];
    [self removeOutsideClickMonitor];

    if (self.popover) {
        self.popover.animates = NO;
        if (self.popover.isShown) {
            [self.popover close];
        }
    }

    if (self.statusItem) {
        [[NSStatusBar systemStatusBar] removeStatusItem:self.statusItem];
        self.statusItem = nil;
    }
}

- (void)quitClicked:(id)sender {
    (void)sender;
    if (self.isQuitting) return;
    self.isQuitting = YES;

    [self performImmediateUITeardown];

    if (self.callbacks.on_begin_shutdown) {
        self.callbacks.on_begin_shutdown();
    }

    // Hard 1.5s fail-safe exit in case AppKit termination ever stalls
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1500 * NSEC_PER_MSEC)),
                   dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        _exit(0);
    });

    AppCallbacks cb = self.callbacks;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        if (cb.on_wait_shutdown) {
            cb.on_wait_shutdown(400);
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            [NSApp terminate:nil];
        });
    });
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    (void)notification;
    if (self.isQuitting) return;
    self.isQuitting = YES;

    [self performImmediateUITeardown];

    if (self.callbacks.on_begin_shutdown) {
        self.callbacks.on_begin_shutdown();
    }
    if (self.callbacks.on_wait_shutdown) {
        self.callbacks.on_wait_shutdown(250);
    }
}

- (void)applyHeadphoneState:(BOOL)connected deviceName:(NSString *)dName {
    if (self.isQuitting) return;

    self.isLocked = !connected;
    self.currentDeviceDisplayName = dName ?: @"";
    self.toggleSwitch.isLocked = !connected;

    if (connected) {
        NSString *display = (dName.length > 0) ? dName : @"3.5mm Headphone Jack";
        self.statusLabel.stringValue = [NSString stringWithFormat:@"● %@", display];
        self.statusLabel.textColor = [NSColor systemGreenColor];
        self.toggleSwitch.enabled = YES;
        self.toggleSwitch.state = self.isActive ? NSControlStateValueOn : NSControlStateValueOff;
    } else {
        if (dName.length > 0) {
            self.statusLabel.stringValue = [NSString stringWithFormat:@"⚠️ %@", dName];
        } else {
            self.statusLabel.stringValue = @"⚠️ Auto-Muted (Plug in 3.5mm)";
        }
        self.statusLabel.textColor = [NSColor systemRedColor];
        self.toggleSwitch.state = NSControlStateValueOff;
        self.toggleSwitch.enabled = NO;
    }
    [self.toggleSwitch updateSwitchAnimated:NO];
    [self updateStatusItemIcon];
}

- (void)applyActive:(BOOL)active {
    if (self.isQuitting) return;
    self.isActive = active;
    if (!self.isLocked) {
        self.toggleSwitch.state = active ? NSControlStateValueOn : NSControlStateValueOff;
        [self.toggleSwitch updateSwitchAnimated:NO];
    }
    [self updateStatusItemIcon];
}

- (void)applyDetectedMainsHz:(uint32_t)hz {
    if (self.isQuitting) return;
    self.detectedMainsHz = (hz == 50) ? 50 : 60;
    if (self.lastCommittedHumFilterMode == 2) {
        self.humFilterLabel.stringValue = [self formatHumFilterLabel:2];
    }
}

@end

static MicMirrorMenuController *g_menuController = nil;

void micmirror_ui_init(
    AppCallbacks callbacks,
    uint32_t initial_preset_idx,
    float initial_input_vol,
    float initial_reverb_wet,
    uint32_t initial_hum_filter_mode,
    uint32_t initial_mains_hz,
    bool initial_active
) {
    [NSApplication sharedApplication];
    [NSApp setActivationPolicy:NSApplicationActivationPolicyAccessory];

    g_menuController = [[MicMirrorMenuController alloc] initWithCallbacks:callbacks
                                                       initialPresetIndex:initial_preset_idx
                                                          initialInputVol:initial_input_vol
                                                         initialReverbWet:initial_reverb_wet
                                                     initialHumFilterMode:initial_hum_filter_mode
                                                           initialMainsHz:initial_mains_hz
                                                            initialActive:initial_active];
    [NSApp setDelegate:g_menuController];
}

bool micmirror_platform_has_internal_battery(void) {
    bool has_battery = false;
    CFTypeRef info = IOPSCopyPowerSourcesInfo();
    if (!info) {
        return false;
    }
    CFArrayRef list = IOPSCopyPowerSourcesList(info);
    if (list) {
        CFIndex count = CFArrayGetCount(list);
        for (CFIndex i = 0; i < count; i++) {
            CFTypeRef ps = CFArrayGetValueAtIndex(list, i);
            CFDictionaryRef desc = IOPSGetPowerSourceDescription(info, ps);
            if (desc) {
                CFTypeRef type = CFDictionaryGetValue(desc, CFSTR(kIOPSTypeKey));
                if (type && CFGetTypeID(type) == CFStringGetTypeID() &&
                    CFEqual(type, CFSTR(kIOPSInternalBatteryType))) {
                    has_battery = true;
                    break;
                }
            }
        }
        CFRelease(list);
    }
    CFRelease(info);
    return has_battery;
}

void micmirror_platform_region_code(char * _Nonnull out_buf, size_t buf_len) {
    if (!out_buf || buf_len == 0) return;
    out_buf[0] = '\0';

    @autoreleasepool {
        NSLocale *locale = [NSLocale currentLocale];
        NSString *code = nil;
        if (@available(macOS 14.0, *)) {
            code = locale.regionCode;
        } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
            code = [locale objectForKey:NSLocaleCountryCode];
#pragma clang diagnostic pop
        }
        if (code && code.length > 0) {
            const char *utf8 = code.UTF8String;
            if (utf8) {
                strncpy(out_buf, utf8, buf_len - 1);
                out_buf[buf_len - 1] = '\0';
            }
        }
    }
}

void micmirror_ui_set_detected_mains_hz(uint32_t hz) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_menuController) {
            [g_menuController applyDetectedMainsHz:hz];
        }
    });
}

void micmirror_ui_set_headphone_state(bool connected, const char* _Nullable device_name) {
    // Copy C string synchronously before dispatching to main queue
    NSString *nameCopy = nil;
    if (device_name != NULL && device_name[0] != '\0') {
        nameCopy = [NSString stringWithUTF8String:device_name];
    }
    BOOL isConnected = connected ? YES : NO;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_menuController) {
            [g_menuController applyHeadphoneState:isConnected deviceName:nameCopy];
        }
    });
}

void micmirror_ui_set_active(bool active) {
    BOOL isActive = active ? YES : NO;
    dispatch_async(dispatch_get_main_queue(), ^{
        if (g_menuController) {
            [g_menuController applyActive:isActive];
        }
    });
}

void micmirror_ui_run(void) {
    [NSApp run];
}
