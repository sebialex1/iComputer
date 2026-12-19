# StandardCalculator import audit

This page records an early **Debug** artifact and its historical blockers. It is
not the compatibility status of the unsigned **Release** fixture now used for
Windows testing. The [fixture workflow](../../.github/workflows/build-standard-calculator.yml)
disables debug dylibs and previews for the Release build. That app opens on
Windows and its calculator input is covered by the external-fixture regression.
See [Compatibility](../COMPATIBILITY.md) for what has been verified.

- **Upstream:** [`everettjf/copyapp`](https://github.com/everettjf/copyapp)
- **Pinned commit:** `a889d3773b7e9b6e0196376e0cc0e871136f5646` (Apache-2.0)
- **Target path:** `examples/rebuild/StandardCalculator/` (`CopyAppStandardCalculator`)
- **Historical Debug CI build:** https://github.com/sebialex1/iComputer/actions/runs/50405822582
- **Artifacts downloaded (not committed):**
  - `CopyAppStandardCalculator-arm64-unsigned` (`CopyAppStandardCalculator` 72,688 B + `CopyAppStandardCalculator.debug.dylib` 204,728 B + `__preview.dylib` 16,456 B + `Info.plist`)
  - `standardcalculator-inspect` (`standardcalculator-inspect.txt`)

## 1. Real Launcher Executable (`CopyAppStandardCalculator`)

Modern Xcode Debug builds split the app into a small launcher trampoline (`CopyAppStandardCalculator`, `72,688` bytes) and the actual compiled Swift code (`CopyAppStandardCalculator.debug.dylib`, `204,728` bytes).

| Field | Value |
|---|---|
| Architecture | Thin `arm64` (`cputype=0x0100000c`, `subtype=0x0`) |
| Entry point | `0x100004000` |
| Encryption | `cryptid=0` (unencrypted) |
| Chained fixups | `true` (`LC_DYLD_CHAINED_FIXUPS` decoded cleanly by `wineglass-macho`) |
| Linked libraries | `@rpath/CopyAppStandardCalculator.debug.dylib`, `/usr/lib/libSystem.B.dylib` |
| Unique bound imports | `31` (all in `/usr/lib/libSystem.B.dylib`, all `stubbed`) |

### Actual launch trace (`wineglass run CopyAppStandardCalculator --headless`)

After adding the missing `libSystem.B.dylib` stubs (`os_log_create`, `os_log_type_enabled`, `_os_log_impl`, `_os_log_error_impl`, `strchr`, `fwrite`, `freopen`, `__stderrp`, `localtime`, `_dyld_*`, `getsectiondata`, `dlopen`, `dlsym`, `dlerror`), the launcher runs **310 real ARM64 instructions with 0 missing imports and 0 unsupported instructions**:

```text
[wineglass:os_log] os_log_create("com.apple.Previews.StubExecutor", "PreviewsAgentExecutorLibrary")
[wineglass:stub] getenv("__PREVIEWS_AGENT_STUB_EXECUTOR_STDERR_REDIRECT") -> NULL
[wineglass:dlsym] dlsym("__previews_injection_jit_link_entrypoint") -> NULL
[wineglass:stub] getenv("__PREVIEWS_JIT_LINK") -> NULL
[wineglass:dlopen] dlopen("@rpath/CopyAppStandardCalculator.debug.dylib") -> not yet loaded (dynamic dylib chaining pending)
[wineglass:stub] abort() call_site=0x100005ae4
[wineglass:runtime] exited code=134 steps=310 stubs=22 missing=[]
```

## 2. Actual App Binary (`CopyAppStandardCalculator.debug.dylib`)

| Field | Value |
|---|---|
| Architecture | Thin `arm64` (`cputype=0x0100000c`, `subtype=0x0`) |
| File size | `204,728` bytes |
| Encryption | `cryptid=0` (unencrypted) |
| Chained fixups | `true` (all `677` import entries / **`159` unique bound symbols** decoded) |
| Segments | `__TEXT` (`0x0+0x18000`), `__DATA_CONST` (`0x18000+0x4000`), `__DATA` (`0x1c000+0x4000`), `__LINKEDIT` (`0x20000+0x14000`) |

### Unique bound imports grouped by library (`159` total)

| Library | Count | Key symbols |
|---|---|---|
| `/System/Library/Frameworks/Foundation.framework/Foundation` | 18 | `Locale`, `String`/`Array`/`Dictionary` ObjC bridging, `NSDecimal` (`+`, `-`, `*`, `/`, `==`, `string:locale:`, `integerLiteral:`), `_NSStringFromClass`, `_OBJC_CLASS_$_NSLayoutConstraint`, `_OBJC_CLASS_$_NSDecimalNumber` |
| `/System/Library/Frameworks/UIKit.framework/UIKit` | 19 | `_$s5UIKit17UIApplicationMain...`, `_$sSo8UIActionC5UIKitE5title...`, `_UIFontWeightLight/Regular/UltraLight`, `_OBJC_CLASS_$_UIWindow/UIScreen/UILabel/UIColor/UIFont/UIButton/UIImage/UIStackView/UIAction/UIImageSymbolConfiguration/UIResponder/UIViewController`, `_OBJC_METACLASS_$_UIResponder/UIViewController` |
| `/usr/lib/libSystem.B.dylib` | 17 | `___chkstk_darwin`, `___stack_chk_fail/guard`, `__availability_version_check`, `_dispatch_once_f`, `_dlsym`, `_exit`, `_fopen/_fread/_fclose/_fseek/_ftell/_rewind`, `_free/_malloc/_memcpy`, `_sscanf` |
| `/usr/lib/libobjc.A.dylib` | 10 | `_objc_allocWithZone`, `_objc_autoreleaseReturnValue`, `_objc_msgSend`, `_objc_msgSendSuper2`, `_objc_opt_self`, `_objc_release/_retain/_retainAutoreleasedReturnValue`, `__objc_empty_cache`, `_OBJC_METACLASS_$_NSObject` |
| `/usr/lib/swift/libswiftObjectiveC.dylib` | 1 | `_$s10ObjectiveC22_convertBoolToObjCBoolyAA0eF0VSbF` |
| `/usr/lib/swift/libswiftCore.dylib` | 94 | `String`, `Character`, `Substring`, `Array`, `Optional`, protocol witness tables (`SH`, `SQ`, `SK`, `Sl`, `Sm`, `Sy`, `TextOutputStreamable`, `CustomStringConvertible`), ARC/metadata helpers |

## 3. Blockers found in this Debug artifact

1. **Multi-image `dlopen` / `dlsym` loader** for `@rpath/CopyAppStandardCalculator.debug.dylib` (map sibling `.debug.dylib`, resolve its chained fixups, return `__debug_main_executable_dylib_entry_point` from `dlsym`).
2. **Data-symbol GOT resolution** for `_OBJC_CLASS_$_*`, `_OBJC_METACLASS_$_*`, and `_UIFontWeight*` constants (the Debug test at the time saw synthetic instruction-trap addresses instead of guest-readable struct/double pointers).
3. **`libswiftCore.dylib` (94 symbols)** — `String`, `Character`, `Array`, `Substring`, `DefaultStringInterpolation`, and witness tables (either clean-room shims for the 94 exact symbols or dynamic loading of a clean-room Swift stdlib).
4. **`Foundation` `NSDecimal` operators + `NSString`/`NSArray`/`NSDictionary` bridging (18 symbols)**.
5. **`UIKit` Swift shims** (`_$s5UIKit17UIApplicationMain...`, `UIAction` closure-handler initializer).

## Reproduction

The commands below are for reproducing the **historical Debug** inspect trace.
For the Release regression, download the unsigned Release artifact from
the fixture workflow and point `STANDARD_CALCULATOR` to the executable inside
the `.app` bundle, not to the app directory. Run:

```sh
STANDARD_CALCULATOR="/path/to/CopyAppStandardCalculator.app/CopyAppStandardCalculator" \
  cargo test --locked -p wineglass-tests --test standard_calculator -- --ignored
```

On PowerShell, set `$env:STANDARD_CALCULATOR` to the same executable path
before running `cargo test`. The test guest is intentionally not committed.

### Historical Debug reproduction

```sh
# Download the historical Debug build from:
# https://github.com/sebialex1/iComputer/actions/runs/50405822582
DEBUG_APP="/path/to/CopyAppStandardCalculator.app"
cargo run --locked -p wineglass-cli -- inspect "$DEBUG_APP/CopyAppStandardCalculator"
cargo run --locked -p wineglass-cli -- inspect "$DEBUG_APP/CopyAppStandardCalculator.debug.dylib"
cargo run --locked -p wineglass-cli -- run "$DEBUG_APP/CopyAppStandardCalculator" --headless
```
