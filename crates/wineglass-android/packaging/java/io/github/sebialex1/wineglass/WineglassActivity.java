package io.github.sebialex1.wineglass;

import android.app.NativeActivity;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.ContentResolver;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.net.Uri;
import android.provider.DocumentsContract;
import android.provider.OpenableColumns;
import android.text.Editable;
import android.text.InputType;
import android.text.TextWatcher;
import android.util.Log;
import android.view.ViewGroup;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;

import java.io.File;
import java.io.FileOutputStream;
import java.io.InputStream;
import java.io.OutputStream;

/**
 * The activity the manifest names instead of {@code android.app.NativeActivity}
 * directly.
 *
 * <p>Everything about the runtime is still native: this class only exists so
 * Java can own the pieces the platform will not hand to native code — the
 * Storage Access Framework document picker, the clipboard and the share
 * sheet. The native library is the same one the manifest declares through
 * {@code android.app.lib_name}, and the callbacks at the bottom are the exact
 * symbols the Rust side exports.
 *
 * <p>A picked document is never used in place. Its bytes are copied into the
 * app's own drop folder under {@code files/import}, which is the directory the
 * Rust launcher scans, and that copy needs no storage permission and survives
 * the provider revoking access. Nothing outside the app's directories is
 * written, and no broad storage permission is requested.
 */
public class WineglassActivity extends NativeActivity {

    private static final String TAG = "Wineglass";

    /** Stable request code for the document picker ("WI" in ASCII). */
    private static final int REQUEST_PICK_IPA = 0x5749;

    /** Stable request code for the folder picker ("WF" in ASCII). */
    private static final int REQUEST_PICK_FOLDER = 0x5746;

    private static final String CLIP_LABEL = "Wineglass log";

    static {
        // The platform loads the library for NativeActivity itself, but this
        // class declares native methods, so make sure the library is bound to
        // this class loader as well. Loading an already-loaded library is a
        // no-op apart from that association.
        System.loadLibrary("wineglass_android");
    }

    /** Import folder from the last pick, in case the intent extra is lost. */
    private String pendingImportDir;

    /** Import folder for the folder picker, same reason. */
    private String pendingFolderImportDir;

    // ------------------------------------------------------------ native side

    /** Resolves to the Rust export of the same name in libwineglass_android. */
    public native void nativePickResult(String pathOrNull);

    /** Resolves to the Rust export of the same name in libwineglass_android. */
    public native void nativeShareResult();

    /** Extra callback: the picker or the copy failed; the reason is logged. */
    public native void nativePickError(String message);

    /** Called when a chosen folder finished importing its IPAs. */
    public native void nativeFolderResult(
            int imported, int failed, String label, String tree, String detail);

    /** Extra callback: the share chooser could not be started. */
    public native void nativeShareError(String message);

    /** Called with the full text of the input view after every keyboard edit. */
    public native void nativeKeyboardText(String text);

    /** Extra callback: the keyboard could not be shown; the reason is logged. */
    public native void nativeKeyboardError(String message);

    // ------------------------------------------------------ called from Rust

    /**
     * Opens the system document picker for one IPA.
     *
     * @param importDir absolute path of the app's drop folder, as resolved by
     *                  the Rust side; the picked bytes are copied there.
     */
    public void startIpaPicker(final String importDir) {
        final Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT);
        intent.addCategory(Intent.CATEGORY_OPENABLE);
        // Ask for everything: providers report .ipa files as
        // application/octet-stream, application/zip or their own type, and a
        // narrower filter hides files that would otherwise work. The copy step
        // checks the extension and adds .ipa when the provider omits it.
        intent.setType("*/*");
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        intent.addFlags(Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        pendingImportDir = importDir;
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    startActivityForResult(intent, REQUEST_PICK_IPA);
                } catch (Exception error) {
                    Log.e(TAG, "cannot open the document picker", error);
                    nativePickError("cannot open the document picker: " + error);
                }
            }
        });
    }

    /**
     * Opens the system folder picker and imports every IPA inside it.
     *
     * @param importDir absolute path of the app's drop folder, as resolved by
     *                  the Rust side; every found IPA is copied there.
     */
    public void startFolderPicker(final String importDir) {
        final Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION);
        intent.addFlags(Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        pendingFolderImportDir = importDir;
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    startActivityForResult(intent, REQUEST_PICK_FOLDER);
                } catch (Exception error) {
                    Log.e(TAG, "cannot open the folder picker", error);
                    nativePickError("cannot open the folder picker: " + error);
                }
            }
        });
    }

    /** Copies the log text to the clipboard. Throws on failure, which the
     * caller sees as a JNI exception. */
    public void copyToClipboard(String text) {
        ClipboardManager clipboard =
                (ClipboardManager) getSystemService(Context.CLIPBOARD_SERVICE);
        if (clipboard == null) {
            throw new IllegalStateException("this device has no clipboard service");
        }
        clipboard.setPrimaryClip(ClipData.newPlainText(CLIP_LABEL, text));
    }

    /** Opens the system share chooser with the log text as plain text. */
    public void shareText(final String text) {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    Intent send = new Intent(Intent.ACTION_SEND);
                    send.setType("text/plain");
                    send.putExtra(Intent.EXTRA_SUBJECT, CLIP_LABEL);
                    send.putExtra(Intent.EXTRA_TEXT, text);
                    startActivity(Intent.createChooser(send, "Share log"));
                    nativeShareResult();
                } catch (Exception error) {
                    Log.e(TAG, "cannot open the share sheet", error);
                    nativeShareError("cannot open the share sheet: " + error);
                }
            }
        });
    }

    // -------------------------------------------------------------- keyboard

    /**
     * Hidden text view that owns the input connection for guest text fields. A
     * NativeActivity has no input connection of its own, so typing needs a real
     * editable view somewhere in the window.
     */
    private EditText keyboardField;

    /**
     * Brings up the system keyboard because a guest text field took focus.
     *
     * <p>The field is one pixel and transparent, so it never covers the guest's
     * surface; it only exists to receive input method events. Every change is
     * echoed to the native side as the whole string, which is exactly what the
     * guest view needs to show.
     */
    public void showKeyboard() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    ensureKeyboardField();
                    keyboardField.setText("");
                    keyboardField.requestFocus();
                    InputMethodManager imm = (InputMethodManager)
                            getSystemService(Context.INPUT_METHOD_SERVICE);
                    if (imm == null) {
                        throw new IllegalStateException("this device has no input method service");
                    }
                    imm.showSoftInput(keyboardField, InputMethodManager.SHOW_IMPLICIT);
                } catch (Exception error) {
                    Log.e(TAG, "cannot show the keyboard", error);
                    nativeKeyboardError("cannot show the keyboard: " + error);
                }
            }
        });
    }

    /** Takes the system keyboard away once no guest field wants it. */
    public void hideKeyboard() {
        runOnUiThread(new Runnable() {
            @Override
            public void run() {
                try {
                    if (keyboardField == null) {
                        return;
                    }
                    InputMethodManager imm = (InputMethodManager)
                            getSystemService(Context.INPUT_METHOD_SERVICE);
                    if (imm != null) {
                        imm.hideSoftInputFromWindow(keyboardField.getWindowToken(), 0);
                    }
                    keyboardField.clearFocus();
                } catch (Exception error) {
                    Log.e(TAG, "cannot hide the keyboard", error);
                    nativeKeyboardError("cannot hide the keyboard: " + error);
                }
            }
        });
    }

    private void ensureKeyboardField() {
        if (keyboardField != null) {
            return;
        }
        EditText field = new EditText(this);
        field.setAlpha(0f);
        field.setBackground(null);
        field.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE);
        field.setSingleLine(false);
        field.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {
            }

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {
            }

            @Override
            public void afterTextChanged(Editable s) {
                nativeKeyboardText(s == null ? "" : s.toString());
            }
        });
        addContentView(field, new ViewGroup.LayoutParams(1, 1));
        keyboardField = field;
    }

    // -------------------------------------------------- picker result plumbing

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode == REQUEST_PICK_FOLDER) {
            onFolderPicked(resultCode, data);
            return;
        }
        if (requestCode != REQUEST_PICK_IPA) {
            return;
        }
        if (resultCode != RESULT_OK || data == null || data.getData() == null) {
            Log.i(TAG, "document picker cancelled");
            nativePickResult(null);
            return;
        }

        final Uri uri = data.getData();
        final int flags = data.getFlags();
        if ((flags & Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION) != 0) {
            try {
                getContentResolver().takePersistableUriPermission(
                        uri, Intent.FLAG_GRANT_READ_URI_PERMISSION);
            } catch (Exception error) {
                // Not fatal: the copy below reads the stream while the
                // temporary grant is still valid.
                Log.w(TAG, "cannot persist read access to " + uri, error);
            }
        }

        String importDir = pendingImportDir;
        if (importDir == null || importDir.isEmpty()) {
            Log.e(TAG, "no import directory for the picked document");
            nativePickError("no import directory was provided with the picker request");
            return;
        }
        final String targetDir = importDir;

        // Copying a large IPA off the UI thread; the callback is called from
        // this thread, which JNI attaches automatically.
        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                copyPicked(uri, targetDir);
            }
        }, "wineglass-ipa-import");
        worker.start();
    }

    /** Copies the document behind {@code uri} into the drop folder. */
    private void copyPicked(Uri uri, String importDirPath) {
        File directory = new File(importDirPath);
        if (!directory.isDirectory() && !directory.mkdirs()) {
            fail("cannot create the import folder " + directory);
            return;
        }

        String name = sanitiseName(displayName(uri));
        File target = uniqueTarget(directory, name);
        long total = 0;
        try {
            ContentResolver resolver = getContentResolver();
            InputStream input = resolver.openInputStream(uri);
            if (input == null) {
                fail("the provider returned no data for " + uri);
                return;
            }
            try {
                OutputStream output = new FileOutputStream(target);
                try {
                    byte[] buffer = new byte[64 * 1024];
                    int read;
                    while ((read = input.read(buffer)) != -1) {
                        output.write(buffer, 0, read);
                        total += read;
                    }
                    output.flush();
                } finally {
                    output.close();
                }
            } finally {
                input.close();
            }
        } catch (Exception error) {
            Log.e(TAG, "cannot copy " + uri + " to " + target, error);
            if (target.exists() && !target.delete()) {
                Log.w(TAG, "cannot remove partial copy " + target);
            }
            fail("cannot copy the picked file: " + error);
            return;
        }
        Log.i(TAG, "copied " + total + " bytes from " + uri + " to " + target);
        nativePickResult(target.getAbsolutePath());
    }

    /** Handles the folder picker result and imports every IPA it contains. */
    private void onFolderPicked(int resultCode, Intent data) {
        if (resultCode != RESULT_OK || data == null || data.getData() == null) {
            Log.i(TAG, "folder picker cancelled");
            nativePickResult(null);
            return;
        }
        final Uri tree = data.getData();
        final int flags = data.getFlags();
        if ((flags & Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION) != 0) {
            try {
                getContentResolver().takePersistableUriPermission(
                        tree, Intent.FLAG_GRANT_READ_URI_PERMISSION);
            } catch (Exception error) {
                Log.w(TAG, "cannot persist read access to " + tree, error);
            }
        }
        String importDir = pendingFolderImportDir;
        if (importDir == null || importDir.isEmpty()) {
            Log.e(TAG, "no import directory for the chosen folder");
            nativePickError("no import directory was provided with the folder request");
            return;
        }
        final String targetDir = importDir;
        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                importFolder(tree, targetDir);
            }
        }, "wineglass-folder-import");
        worker.start();
    }

    /**
     * Re-checks a folder the user picked earlier, importing anything new.
     *
     * @param treeUri       the persisted SAF tree URI returned by the picker
     * @param importDirPath the app's drop folder, resolved by the Rust side
     */
    public void scanFolder(final String treeUri, final String importDirPath) {
        final Uri tree;
        try {
            tree = Uri.parse(treeUri);
        } catch (Exception error) {
            nativePickError("the saved folder link could not be read: " + error);
            return;
        }
        Thread worker = new Thread(new Runnable() {
            @Override
            public void run() {
                importFolder(tree, importDirPath);
            }
        }, "wineglass-folder-scan");
        worker.start();
    }

    /** Copies every {@code .ipa} under {@code tree} into the drop folder. */
    private void importFolder(Uri tree, String importDirPath) {
        File directory = new File(importDirPath);
        if (!directory.isDirectory() && !directory.mkdirs()) {
            nativePickError("cannot create the import folder " + directory);
            return;
        }
        int imported = 0;
        int failed = 0;
        StringBuilder detail = new StringBuilder();
        try {
            Uri children = DocumentsContract.buildChildDocumentsUriUsingTree(
                    tree, DocumentsContract.getTreeDocumentId(tree));
            Cursor cursor = getContentResolver().query(children, new String[]{
                    DocumentsContract.Document.COLUMN_DOCUMENT_ID,
                    DocumentsContract.Document.COLUMN_DISPLAY_NAME,
                    DocumentsContract.Document.COLUMN_MIME_TYPE,
            }, null, null, null);
            if (cursor == null) {
                nativePickError("the provider returned no listing for the chosen folder");
                return;
            }
            try {
                while (cursor.moveToNext()) {
                    String id = cursor.getString(0);
                    String name = cursor.getString(1);
                    String mime = cursor.getString(2);
                    if (DocumentsContract.Document.MIME_TYPE_DIR.equals(mime)) {
                        continue;
                    }
                    if (name == null || !name.toLowerCase().endsWith(".ipa")) {
                        continue;
                    }
                    Uri document = DocumentsContract.buildDocumentUriUsingTree(tree, id);
                    File existing = new File(directory, sanitiseName(name));
                    if (existing.isFile() && existing.length() > 0) {
                        // The folder is checked again whenever the app comes
                        // back, so a file that is already imported is left
                        // alone instead of being copied twice.
                        continue;
                    }
                    String outcome = copyOne(document, directory);
                    if (outcome == null) {
                        imported++;
                    } else {
                        failed++;
                        if (detail.length() < 200) {
                            if (detail.length() > 0) {
                                detail.append("; ");
                            }
                            detail.append(name).append(": ").append(outcome);
                        }
                    }
                }
            } finally {
                cursor.close();
            }
        } catch (Exception error) {
            Log.e(TAG, "cannot list the chosen folder " + tree, error);
            nativePickError("cannot read the chosen folder: " + error);
            return;
        }
        if (imported == 0 && failed == 0) {
            detail.append("no new .ipa files in that folder");
        }
        nativeFolderResult(imported, failed, folderLabel(tree), tree.toString(), detail.toString());
    }

    /** The display name of a picked tree, for showing which folder is in use. */
    private String folderLabel(Uri tree) {
        try {
            Uri document = DocumentsContract.buildDocumentUriUsingTree(
                    tree, DocumentsContract.getTreeDocumentId(tree));
            Cursor cursor = getContentResolver().query(document,
                    new String[]{DocumentsContract.Document.COLUMN_DISPLAY_NAME},
                    null, null, null);
            if (cursor != null) {
                try {
                    if (cursor.moveToFirst() && cursor.getString(0) != null) {
                        return cursor.getString(0);
                    }
                } finally {
                    cursor.close();
                }
            }
        } catch (Exception error) {
            Log.w(TAG, "cannot read the folder name of " + tree, error);
        }
        String path = tree.getLastPathSegment();
        if (path == null || path.isEmpty()) {
            return "that folder";
        }
        int colon = path.indexOf(':');
        String tail = colon >= 0 ? path.substring(colon + 1) : path;
        int slash = tail.lastIndexOf('/');
        return slash >= 0 ? tail.substring(slash + 1) : tail;
    }

    /** Copies one document into {@code directory}; returns null or the reason. */
    private String copyOne(Uri document, File directory) {
        File target = uniqueTarget(directory, sanitiseName(displayName(document)));
        try {
            InputStream input = getContentResolver().openInputStream(document);
            if (input == null) {
                return "the provider returned no data";
            }
            try {
                OutputStream output = new FileOutputStream(target);
                try {
                    byte[] buffer = new byte[64 * 1024];
                    int read;
                    while ((read = input.read(buffer)) != -1) {
                        output.write(buffer, 0, read);
                    }
                    output.flush();
                } finally {
                    output.close();
                }
            } finally {
                input.close();
            }
        } catch (Exception error) {
            Log.e(TAG, "cannot copy " + document + " to " + target, error);
            if (target.exists() && !target.delete()) {
                Log.w(TAG, "cannot remove partial copy " + target);
            }
            return String.valueOf(error);
        }
        return null;
    }

    private void fail(String message) {
        Log.e(TAG, message);
        nativePickError(message);
    }

    /** The provider's display name, falling back to the URI's last segment. */
    private String displayName(Uri uri) {
        Cursor cursor = null;
        try {
            cursor = getContentResolver().query(
                    uri, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null);
            if (cursor != null && cursor.moveToFirst()) {
                int column = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME);
                if (column >= 0 && !cursor.isNull(column)) {
                    String value = cursor.getString(column);
                    if (value != null && !value.trim().isEmpty()) {
                        return value;
                    }
                }
            }
        } catch (Exception error) {
            Log.w(TAG, "cannot read the display name of " + uri, error);
        } finally {
            if (cursor != null) {
                cursor.close();
            }
        }
        String last = uri.getLastPathSegment();
        if (last == null || last.trim().isEmpty()) {
            return "imported.ipa";
        }
        return last;
    }

    /** Makes a display name safe as a single file name ending in .ipa. */
    private static String sanitiseName(String raw) {
        StringBuilder cleaned = new StringBuilder(raw.length());
        for (int i = 0; i < raw.length(); i++) {
            char c = raw.charAt(i);
            boolean unsafe = c == '/' || c == '\\' || c == ':' || c == '*'
                    || c == '?' || c == '"' || c == '<' || c == '>' || c == '|'
                    || c < 0x20 || c == 0x7f;
            cleaned.append(unsafe ? '_' : c);
        }
        String name = cleaned.toString().trim();
        // No hidden files, and nothing that could still mean "..".
        while (name.startsWith(".")) {
            name = name.substring(1);
        }
        if (name.isEmpty()) {
            name = "imported.ipa";
        }
        if (name.length() > 96) {
            String extension = "";
            int dot = name.lastIndexOf('.');
            if (dot > 0 && name.length() - dot <= 16) {
                extension = name.substring(dot);
            }
            name = name.substring(0, Math.max(1, 96 - extension.length())) + extension;
        }
        // The launcher only indexes *.ipa; keep a provider that dropped the
        // extension from making the copy invisible.
        boolean hasIpa = name.length() >= 4
                && name.regionMatches(true, name.length() - 4, ".ipa", 0, 4);
        if (!hasIpa) {
            name = name + ".ipa";
        }
        return name;
    }

    /** Picks a name in {@code directory} that does not overwrite anything. */
    private static File uniqueTarget(File directory, String name) {
        File candidate = new File(directory, name);
        if (!candidate.exists()) {
            return candidate;
        }
        String base = name;
        String extension = "";
        int dot = name.lastIndexOf('.');
        if (dot > 0) {
            base = name.substring(0, dot);
            extension = name.substring(dot);
        }
        for (int i = 1; i < 1000; i++) {
            candidate = new File(directory, base + "-" + i + extension);
            if (!candidate.exists()) {
                return candidate;
            }
        }
        return new File(directory, base + "-" + System.currentTimeMillis() + extension);
    }
}
