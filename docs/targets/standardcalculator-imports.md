# StandardCalculator Import & Launch-Blocker Audit

- **Upstream:** [`everettjf/copyapp`](https://github.com/everettjf/copyapp)
- **Pinned commit:** `a889d3773b7e9b6e0196376e0cc0e871136f5646` (Apache-2.0)
- **Target path:** `examples/rebuild/StandardCalculator/` (`CopyAppStandardCalculator`)
- **Build target:** unsigned `iphoneos` `arm64`, deployment target iOS 17.0, Swift 5.0
- **Source files audited:** `Sources/AppDelegate.swift`, `Sources/CalculatorViewController.swift`, `project.yml`

> **Honest status note:** This dev environment is Linux (CachyOS), so we cannot
> invoke Xcode locally. `.github/workflows/build-standard-calculator.yml` builds
> the unsigned `iphoneos` `arm64` `.app` on `macos-latest`, runs
> `wineglass inspect` on the real Mach-O binary, and uploads both
> `CopyAppStandardCalculator-arm64-unsigned` and `standardcalculator-inspect` as
> CI artifacts. Once downloaded from GitHub Actions, run:
>
> ```sh
> cargo run -p wineglass-cli -- inspect CopyAppStandardCalculator.app/CopyAppStandardCalculator
> ```
>
> to populate the exact compiled symbol ordinals and chained-fixups table below.

## 1. Mach-O Structure (expected for `iphoneos` arm64, iOS 17.0)

| Field | Value |
|---|---|
| Slices | Thin `arm64` (`CPU_TYPE_ARM64 = 0x0100000C`, `ARCHS=arm64`) |
| Entry point | `LC_MAIN` → Swift `@main` synthesized `main` calling `UIApplicationMain` |
| Fixups | `LC_DYLD_CHAINED_FIXUPS` (`DYLD_CHAINED_PTR_64_OFFSET` / ARM64E userland on iOS 17+); decoded by `wineglass-macho` |
| Linked libraries (expected) | `/System/Library/Frameworks/UIKit.framework/UIKit`, `/System/Library/Frameworks/Foundation.framework/Foundation`, `/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics`, `/usr/lib/libobjc.A.dylib`, `/usr/lib/libSystem.B.dylib`, `/usr/lib/swift/libswiftCore.dylib`, `/usr/lib/swift/libswiftFoundation.dylib`, `/usr/lib/swift/libswiftUIKit.dylib`, `/usr/lib/swift/libswiftCoreGraphics.dylib` |
| Exact `wineglass inspect` dump | Pending download of `standardcalculator-inspect` artifact from `build-standard-calculator.yml` |

## 2. Chained Fixups / Binds Summary

- `wineglass-macho` decodes `LC_DYLD_CHAINED_FIXUPS` headers, `DYLD_CHAINED_IMPORT`, `DYLD_CHAINED_IMPORT_ADDEND`, `DYLD_CHAINED_IMPORT_ADDEND64`, and pointer formats `PTR_64`, `PTR_64_OFFSET`, and ARM64E variants.
- `wineglass-loader` applies internal rebases and writes synthetic stub addresses into every bind slot before execution.
- Exact bind/rebase counts will be appended once the `standardcalculator-inspect` artifact is inspected.

## 3. Objective-C Classes & Selectors Referenced by Source

| Class | Selectors used | Status in `wineglass-frameworks` |
|---|---|---|
| `UIResponder` | superclass of `AppDelegate` | **Add in Task 4** |
| `UIApplication` | `UIApplicationMain`, `LaunchOptionsKey` | Implemented |
| `UIScreen` | `mainScreen`, `bounds` | **Add in Task 4** |
| `UIWindow` | `initWithFrame:`, `setRootViewController:`, `makeKeyAndVisible` | Implemented |
| `UIViewController` | `viewDidLoad`, `view` | Implemented |
| `UIView` | `setBackgroundColor:`, `addSubview:`, `setTranslatesAutoresizingMaskIntoConstraints:`, `safeAreaLayoutGuide`, `leadingAnchor`, `trailingAnchor`, `topAnchor`, `bottomAnchor`, `widthAnchor`, `heightAnchor`, `setClipsToBounds:`, `setTintColor:`, `layer` | **Partial → expand in Task 4** |
| `UILayoutGuide` | `leadingAnchor`, `trailingAnchor`, `topAnchor`, `bottomAnchor` | **Add in Task 4** |
| `NSLayoutAnchor` | `constraintEqualToAnchor:constant:`, `constraintEqualToAnchor:multiplier:`, `constraintEqualToConstant:` | **Add in Task 4** |
| `NSLayoutConstraint` | `activateConstraints:`, `setActive:` | **Add in Task 4** |
| `UIStackView` | `setAxis:`, `setSpacing:`, `setDistribution:`, `setAlignment:`, `addArrangedSubview:` | **Add in Task 4** |
| `UILabel` | `setText:`, `setTextColor:`, `setFont:`, `setTextAlignment:`, `setAdjustsFontSizeToFitWidth:`, `setMinimumScaleFactor:` | **Partial → expand in Task 4** |
| `UIButton` | `buttonWithType:`, `setTitle:forState:`, `setTitleColor:forState:`, `titleLabel`, `setImage:forState:`, `setPreferredSymbolConfiguration:forImageIn:`, `setContentHorizontalAlignment:`, `addAction:forControlEvents:`, `setBackgroundColor:`, `setTintColor:`, `layer` | **Partial → expand in Task 4** |
| `UIAction` | `actionWithTitle:image:identifier:handler:` (Swift closure block) | **Add in Task 4** |
| `UIImage` | `systemImageNamed:` (`list.bullet`, `delete.left`) | **Add in Task 4** (fallback glyph) |
| `UIImageSymbolConfiguration` | `configurationWithPointSize:weight:` | **Add in Task 4** |
| `UIColor` | `blackColor`, `whiteColor`, `colorWithWhite:alpha:`, `colorWithRed:green:blue:alpha:` | **Partial → add `colorWithWhite:alpha:`** |
| `UIFont` | `systemFontOfSize:weight:` | **Partial → add `weight:` variant** |
| `CALayer` | `setCornerRadius:` | Implemented |
| `NSDecimalNumber` | `decimalNumberWithDecimal:`, `stringValue` | **Add in Task 4** |

## 4. Swift Symbols Grouped by Area

*(Exact mangled `$s…` names come from the `standardcalculator-inspect` CI artifact.)*

- **Swift Runtime (`libswiftCore`):**
  - `swift_retain`, `swift_release`, `swift_allocObject`, `swift_deallocObject`
  - `swift_bridgeObjectRetain`, `swift_bridgeObjectRelease`
  - `swift_getInitializedObjCClass`, `swift_getObjCClassFromMetadata`
  - `swift_once`, `swift_beginAccess`, `swift_endAccess`
  - `swift_initStackObject`, `swift_arrayInitWithCopy`, `swift_release_n`, `swift_retain_n`
  - Witness tables & protocol conformance lookup (`swift_conformsToProtocol`, `swift_getWitnessTable`)
- **Swift Foundation (`libswiftFoundation`):**
  - `Decimal` (`init?(string:)`, `+`, `-`, `*`, `/`, equality, zero check)
  - `NSDecimalNumber(decimal:).stringValue`
  - `String` bridging (`_bridgeToObjectiveC`, `init(_:)` from `NSString`)
- **Swift UIKit (`libswiftUIKit`):**
  - `@main` `AppDelegate` launch via `UIApplicationMain`
  - `UIAction` closure-to-block trampoline for button taps
  - `UIColor`, `UIFont.Weight`, `UIButton.Type`, `UIControl.Event`, `UIControl.State`
  - `UIImage(systemName:)`, `UIImage.SymbolConfiguration`
  - `NSLayoutConstraint.activate(_:)`

## 5. Missing APIs Blocking Launch (Sorted by Launch Order)

1. **Swift runtime entry / ARC / metadata** (`swift_getInitializedObjCClass`, `swift_retain`/`release`, `swift_allocObject`, `swift_once`, `swift_beginAccess`/`endAccess`, `objc_opt_self`).
2. **`UIApplicationMain` → `AppDelegate.application(_:didFinishLaunchingWithOptions:)`** (calling the app delegate method on launch and reading `self.window`).
3. **`UIScreen.main.bounds`** (frame passed to `UIWindow(frame:)`).
4. **`UIResponder` base class** (superclass for `AppDelegate` and `UIView`).
5. **`UIColor(white:alpha:)` & `UIFont.systemFont(ofSize:weight:)`**.
6. **Auto Layout & `UIStackView`** (`safeAreaLayoutGuide`, anchors, `NSLayoutConstraint.activate`, `UIStackView.addArrangedSubview`) to produce actual non-zero frames for the display label and keypad grid.
7. **`UIButton` modern APIs** (`titleLabel`, `setImage:forState:`, `UIImage(systemName:)` fallback, `UIAction` handler registration).
8. **`Foundation.Decimal` / `NSDecimalNumber`** for exact arithmetic and display formatting.
9. **Dynarmic JIT** (only if profiling shows interpreter speed blocks interaction on i3-8100).
