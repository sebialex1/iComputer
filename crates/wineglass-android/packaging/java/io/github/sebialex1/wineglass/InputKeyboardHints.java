package io.github.sebialex1.wineglass;

import android.text.InputType;
import android.view.inputmethod.EditorInfo;

/**
 * Maps a guest UIKeyboardType raw value (0..12, or 100 for secure entry) to
 * Android input types. Pure functions, no state.
 */
final class InputKeyboardHints {
    private InputKeyboardHints() {}

    static int inputType(int hint) {
        int base;
        switch (hint) {
            case 100: // secure text entry
                return InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_PASSWORD
                        | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
            case 3: // numberPad
            case 4: // phonePad
            case 5: // namePhonePad
                base = hint == 3 ? InputType.TYPE_CLASS_NUMBER : InputType.TYPE_CLASS_PHONE;
                return base;
            case 8: // decimalPad
                return InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL;
            case 2: // URL
                return InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI;
            case 7: // emailAddress
                return InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS;
            default:
                return InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS;
        }
    }

    static int imeOptions() {
        return EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN
                | EditorInfo.IME_ACTION_DONE;
    }
}
