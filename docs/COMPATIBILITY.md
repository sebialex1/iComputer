# Compatibility

Wineglass is experimental. It supports selected ARM64 iPhoneOS apps and APIs, not every IPA. Test results are specific to the app build, host, and behavior tested.

## Verified on Windows x86-64

| Target | Observed | Not established |
|---|---|---|
| Project-owned Mach-O fixtures | Headless guest execution and the native guest calculator scene; the calculator uses real guest callbacks. | General application or device compatibility. |
| External StandardCalculator | An independently built unsigned ARM64 Release app opens and accepts calculator input. Addition, clear, and editing have focused regression coverage. | The older Debug dylib layout, Apple's Calculator, or Linux interactive parity. See the [target audit](targets/standardcalculator-imports.md). |
| Geometry Dash 2.208 | The local menu and gameplay render, and test runs produced audio. A user playtest reached the end of Stereo Madness. | The fix for a crash after level clear has unit and smoke coverage only, not a verified full replay. Occasional loading stalls and audio gaps remain; icon-menu audio and full editor behavior need testing. Windows save-and-reopen retained progress in a live user test. |

The Geometry Dash **Featured** screen remains blank in online testing. The transfer fails before connecting. A visible menu, PCM output, or a passing API test is not evidence that every screen, audio path, or server feature works.

## Unsupported or incomplete

- **Encrypted and protected app binaries:** rejected. Wineglass does not decrypt apps, bypass DRM, or implement platform attestation or private entitlements.
- **Apple system apps and private services:** not supported targets. Device services such as cellular, push notifications, protected data, and sensors are not generally available.
- **Framework coverage:** incomplete Objective-C, Swift, UIKit and system APIs. Arbitrary embedded dynamic loading and compiled UIKit assets are not supported. An unsupported instruction or a called import can stop the app.
- **Graphics:** partial OpenGL ES support. Some shaders, effects, and device functions are missing. Metal is not a supported rendering path.
- **Audio, input, and filesystem:** only selected APIs and paths. A single supported app flow does not establish microphone, controller, background, or general save support.
- **Host differences:** Windows and Linux x86-64 are release targets. Linux AppImage staging has been tested; a clean Linux launch and live gameplay are unverified. Windows tests do not establish Linux app compatibility.

## Testing an app

Use an authorized, trusted, unencrypted ARM64 iPhoneOS device build. A parse or load plan is only the first test. Check the first genuine app frame, relevant input, and the specific behavior you need. Test sound, close/reopen, and online functionality separately if those matter.

Fixture tests verify that supported atomic `NSData` writes and normal-close resign/background callbacks behave as intended. A Windows Geometry Dash save-and-reopen test retained progress. Do not rely on an experimental build as your only copy of important app data.

Wineglass does not distribute iOS system files or third-party IPA files and does not provide a security sandbox for untrusted apps. See [Launcher settings](LAUNCHER-SETTINGS.md) for local controls and [Performance](PERFORMANCE.md) for diagnostics.
