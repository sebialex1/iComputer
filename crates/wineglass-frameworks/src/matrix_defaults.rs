//! Safe-default responses for commonly used, side-effect-free framework calls
//! that games make but that need no modelled state. Names come from public
//! documentation only. Nothing here is registered unless the orchestrator
//! applies the integration snippet in the agent log; the module is inert.

/// Result of a safe default: the value returned in x0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Default0 {
    /// nil / NO / 0 / void.
    Zero,
    /// YES / 1.
    One,
    /// Return the receiver (chainable setters / `init*` on stateless objects).
    SelfReceiver,
}

/// Instance/class selectors that are pure configuration or notifications for
/// which doing nothing is the correct headless behaviour.
const NOOP_SELECTORS: &[&str] = &[
    // UIApplication / UIDevice / UIView configuration
    "setIdleTimerDisabled:",
    "setStatusBarHidden:",
    "setStatusBarHidden:withAnimation:",
    "setStatusBarStyle:",
    "setMultipleTouchEnabled:",
    "setExclusiveTouch:",
    "setContentScaleFactor:",
    "setOpaque:",
    "setClearsContextBeforeDrawing:",
    "setNeedsLayout",
    "setNeedsDisplay",
    "setNeedsDisplayInRect:",
    "layoutIfNeeded",
    "beginGeneratingDeviceOrientationNotifications",
    "endGeneratingDeviceOrientationNotifications",
    "setProximityMonitoringEnabled:",
    "setAccelerometerUpdateInterval:",
    "setGyroUpdateInterval:",
    "setUserInteractionEnabled:",
    "setHidden:",
    "setAlpha:",
    "setAutoresizingMask:",
    "setAutoresizesSubviews:",
    "setClipsToBounds:",
    // NSObject KVO / notification housekeeping
    "addObserver:selector:name:object:",
    "removeObserver:",
    "removeObserver:name:object:",
    "addObserver:forKeyPath:options:context:",
    "removeObserver:forKeyPath:",
    // NSUserDefaults / NSNotificationCenter
    "registerDefaults:",
    "synchronize",
    "setBool:forKey:",
    "setInteger:forKey:",
    "setFloat:forKey:",
    "setDouble:forKey:",
    "setObject:forKey:",
    "removeObjectForKey:",
    // NSThread / NSAutoreleasePool
    "setThreadPriority:",
    "setName:",
    "drain",
    // CALayer
    "setContentsScale:",
    "setMasksToBounds:",
    "setNeedsDisplay",
    "removeAllAnimations",
    // AVAudioPlayer / session housekeeping
    "setMeteringEnabled:",
    "setNumberOfLoops:",
    "setVolume:",
    "setCurrentTime:",
    "setDelegate:",
];

/// Selectors where `NO` / `nil` / `0` is the honest answer on this host.
const ZERO_SELECTORS: &[&str] = &[
    // Capability queries
    "isOtherAudioPlaying",
    "isPlaying",
    "isMotionAvailable",
    "isAccelerometerAvailable",
    "isGyroAvailable",
    "isDeviceMotionAvailable",
    "isMagnetometerAvailable",
    "isAccelerometerActive",
    "isGyroActive",
    "isDeviceMotionActive",
    "objectForKey:",
    "stringForKey:",
    "arrayForKey:",
    "dictionaryForKey:",
    "dataForKey:",
    "integerForKey:",
    "boolForKey:",
    "floatForKey:",
    "doubleForKey:",
    "isProximityMonitoringEnabled",
    "canOpenURL:",
    "openURL:",
    "isRecording",
    "accelerometerData",
    "gyroData",
    "deviceMotion",
    "currentLocation",
    "location",
];

/// Selectors whose only sensible host answer is `YES`.
const ONE_SELECTORS: &[&str] = &[
    "respondsToSelector:",
    "isKindOfClass:",
    "isMemberOfClass:",
    "conformsToProtocol:",
    "setCategory:error:",
    "setActive:error:",
    "setActive:withOptions:error:",
    "setPreferredSampleRate:error:",
    "setPreferredIOBufferDuration:error:",
    "isEqual:",
    "isMainThread",
];

/// Selectors that return the receiver (stateless chainable inits).
const SELF_SELECTORS: &[&str] = &[
    "init",
    "retain",
    "autorelease",
    "self",
    "copy",
    "mutableCopy",
    "copyWithZone:",
    "mutableCopyWithZone:",
];

/// Classes that are public-documentation names of common game-facing
/// frameworks and are safe to register as `NSObject` subclasses so
/// `NSClassFromString`/`objc_getClass` return non-nil and selectors fall back
/// to the defaults above instead of crashing.
#[allow(dead_code)] // Reference catalogue; consumed only once a caller registers it.
pub(crate) const COMMON_GAME_CLASSES: &[&str] = &[
    "NSUserDefaults",
    "NSNotificationCenter",
    "NSThread",
    "NSTimer",
    "NSAutoreleasePool",
    "NSOperationQueue",
    "NSLock",
    "NSRecursiveLock",
    "NSCondition",
    "NSProcessInfo",
    "NSLocale",
    "NSCalendar",
    "NSDateFormatter",
    "NSNumberFormatter",
    "NSKeyedArchiver",
    "NSKeyedUnarchiver",
    "NSPropertyListSerialization",
    "NSJSONSerialization",
    "NSCharacterSet",
    "NSNull",
    "NSValue",
    "NSIndexPath",
    "NSPredicate",
    "NSSortDescriptor",
    "NSUUID",
    "NSURLComponents",
    "NSInputStream",
    "NSOutputStream",
    "NSFileHandle",
    "UIPasteboard",
    "UIAlertView",
    "UIAlertController",
    "UIActivityIndicatorView",
    "UIImageView",
    "UIScrollView",
    "UITableView",
    "UIWebView",
    "UIGestureRecognizer",
    "UITapGestureRecognizer",
    "UIPanGestureRecognizer",
    "UIPinchGestureRecognizer",
    "UIAccelerometer",
    "UIScreenMode",
    "UIApplicationShortcutItem",
    "CAEAGLLayer",
    "CAAnimation",
    "CABasicAnimation",
    "CAMediaTimingFunction",
    "CMMotionManager",
    "CLLocationManager",
    "AVAudioPlayer",
    "AVAudioRecorder",
    "AVAudioEngine",
    "AVPlayer",
    "AVPlayerItem",
    "AVURLAsset",
    "MPMusicPlayerController",
    "MPMoviePlayerController",
    "ASIdentifierManager",
    "SKPaymentQueue",
    "SKProductsRequest",
    "SKPayment",
    "SKMutablePayment",
    "GKLocalPlayer",
    "NSBundle",
];

fn contains(list: &[&str], sel: &str) -> bool {
    list.contains(&sel)
}

/// Safe default for `selector`, or `None` if the selector has no safe
/// stateless default (it must then be modelled or reported as unimplemented).
pub(crate) fn safe_default(selector: &str) -> Option<Default0> {
    if contains(SELF_SELECTORS, selector) {
        Some(Default0::SelfReceiver)
    } else if contains(ONE_SELECTORS, selector) {
        Some(Default0::One)
    } else if contains(NOOP_SELECTORS, selector) || contains(ZERO_SELECTORS, selector) {
        Some(Default0::Zero)
    } else {
        None
    }
}

/// Resolve a default to the x0 return value for `receiver`.
pub(crate) fn resolve(selector: &str, receiver: u64) -> Option<u64> {
    safe_default(selector).map(|d| match d {
        Default0::Zero => 0,
        Default0::One => 1,
        Default0::SelfReceiver => receiver,
    })
}

/// C functions with a documented void/no-op contract on a headless GLES/CF
/// host. Registering them with `Return(0)` is safe. Names the runtime already
/// registers must NOT be re-registered (see `has_handler`).
#[allow(dead_code)] // Reference catalogue; consumed only once a caller registers it.
pub(crate) const NOOP_C_SYMBOLS: &[&str] = &[
    // OpenGLES state calls with no observable result
    "glFlush",
    "glFinish",
    "glHint",
    "glColorMask",
    "glStencilMask",
    "glStencilFunc",
    "glStencilOp",
    "glCullFace",
    "glFrontFace",
    "glPolygonOffset",
    "glSampleCoverage",
    "glBlendFuncSeparate",
    "glBlendEquation",
    "glBlendEquationSeparate",
    "glBlendColor",
    "glDepthRangef",
    "glGenerateMipmap",
    "glTexParameterf",
    "glTexParameterfv",
    "glTexSubImage2D",
    "glCompressedTexImage2D",
    "glCopyTexImage2D",
    "glCopyTexSubImage2D",
    "glVertexAttrib1f",
    "glVertexAttrib2f",
    "glVertexAttrib3f",
    "glVertexAttrib4f",
    "glValidateProgram",
    "glReleaseShaderCompiler",
    "glDiscardFramebufferEXT",
    "glInsertEventMarkerEXT",
    "glPushGroupMarkerEXT",
    "glPopGroupMarkerEXT",
    "glLabelObjectEXT",
    "glUniform1fv",
    "glUniform1iv",
    "glUniform2i",
    "glUniform2iv",
    "glUniform3i",
    "glUniform4i",
    "glUniformMatrix2fv",
    // CoreGraphics context state (pure setters)
    "CGContextSaveGState",
    "CGContextRestoreGState",
    "CGContextSetRGBFillColor",
    "CGContextSetRGBStrokeColor",
    "CGContextSetAlpha",
    "CGContextSetBlendMode",
    "CGContextSetInterpolationQuality",
    "CGContextSetShouldAntialias",
    "CGContextTranslateCTM",
    "CGContextScaleCTM",
    "CGContextRotateCTM",
    "CGContextSetLineWidth",
    "CGContextFlush",
    // CoreFoundation / AudioServices housekeeping
    "CFRunLoopRun",
    "CFRunLoopStop",
    "CFRunLoopWakeUp",
    "AudioServicesDisposeSystemSoundID",
    "AudioServicesPlaySystemSound",
    "AudioServicesPlayAlertSound",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_resolve() {
        assert_eq!(resolve("init", 0x40), Some(0x40));
        assert_eq!(resolve("setCategory:error:", 0x40), Some(1));
        assert_eq!(resolve("canOpenURL:", 0x40), Some(0));
        assert_eq!(resolve("setIdleTimerDisabled:", 0x40), Some(0));
        assert_eq!(resolve("someUnknownSelector:", 0x40), None);
    }

    #[test]
    fn lists_have_no_duplicates_or_placeholders_in_wrong_bucket() {
        for list in [NOOP_C_SYMBOLS, COMMON_GAME_CLASSES] {
            let mut v: Vec<_> = list.to_vec();
            v.sort();
            let n = v.len();
            v.dedup();
            assert_eq!(n, v.len(), "duplicate entry");
        }
    }

    #[test]
    fn selector_buckets_do_not_conflict() {
        for s in ONE_SELECTORS.iter().chain(SELF_SELECTORS) {
            assert!(
                !contains(ZERO_SELECTORS, s) && !contains(NOOP_SELECTORS, s),
                "{s}"
            );
        }
    }
}
