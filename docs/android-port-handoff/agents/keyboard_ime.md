# keyboard_ime (#17)

## Scope
Audit of the host IME overlay (WineglassActivity keyboard section + intent.rs), additive fixes in owned files.
Note: no Input*.java existed; keyboard code lives in WineglassActivity.java (owned by another agent), so Java wiring is a requested integration.

## Audit
- Back/dismiss: OK in design (insets listener -> nativeKeyboardDismissed; imeSeenVisible guard). Not re-verified.
- Done action: dismisses; guest never sees Return. GAP -> fixed host-side (queue), Java wiring requested.
- Composition: NO_SUGGESTIONS, full-text diff; Gboard predictive off by design, swipe commits text so diff works. Not device-verified.
- Hardware keys / Backspace on empty field: GAP, no text change so nothing sent. New key queue added.
- Insets resize: field is 1px, guest surface not resized (no adjustResize logic in code). Not verified; manifest softInputMode not checked.
- Secure/keyboard type: GAP, always TYPE_CLASS_TEXT. Hint plumbing + mapping added.
- Focus loss on pause: GAP, no onPause/onWindowFocusChanged handler; keyboardActive stays true.

## Files changed
- crates/wineglass-android/src/intent.rs: KeyboardKey, take_keyboard_keys, key_from_android, nativeKeyboardKey JNI, set_keyboard_hint, nativeKeyboardHint JNI, 2 unit tests.
- packaging/java/.../InputKeyboardHints.java (new): UIKeyboardType -> InputType map.

## Commands / results
- /tmp/wg-build.sh ndk ... check --locked: FAILED, but only in wineglass-runtime (missing cpu/pthreads/dispatch.rs, sync_extra.rs: another agent's in-progress work). My crate not reached; NOT compile-checked. javac not installed, Java not compiled. Unit tests not run.

## Requested integration (WineglassActivity.java, platform.rs)
1. Declare `public native void nativeKeyboardKey(int keyCode); public native int nativeKeyboardHint();`
2. In showKeyboard before requestFocus: `keyboardField.setInputType(InputKeyboardHints.inputType(nativeKeyboardHint()));` then restartInput via imm.restartInput(keyboardField).
3. Override dispatchKeyEvent: if keyboardActive and ACTION_DOWN and keyCode in {ENTER, DEL} (or any when hardware), call nativeKeyboardKey(code); for DEL only when keyboardField text is empty.
4. In onEditorAction call nativeKeyboardKey(KeyEvent.KEYCODE_ENTER) before dismissKeyboard().
5. onPause / onWindowFocusChanged(false): if keyboardActive -> dismissKeyboard().
6. platform.rs: drain crate::intent::take_keyboard_keys() per frame and forward to guest; call set_keyboard_hint(type, secure) before set_keyboard(true).

## Blockers
Runtime crate currently does not compile; guest-side consumption of keys/hints needs the framework owner.

## Next step
Orchestrator applies items 1-6, rebuilds via CI, verify on phone: Return in a text field, back dismiss, pause with keyboard open.
Nothing here is device-verified.
