package dev.gpui.mobile;

import android.app.NativeActivity;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.text.Editable;
import android.text.InputFilter;
import android.text.InputType;
import android.text.Selection;
import android.text.TextWatcher;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.ViewTreeObserver;
import android.view.accessibility.AccessibilityManager;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputConnectionWrapper;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;

/** NativeActivity with a UI-thread InputConnection for multistage IMEs. */
public class GpuiInputActivity extends NativeActivity {
    private InputProxy input;

    /**
     * Tells Rust whether an accessibility client (a screen reader, or UiAutomation, which
     * is what {@code uiautomator dump} and Appium use) is connected. AccessKit's Android
     * adapter never learns that one left, and GPUI rebuilds its whole accessibility tree on
     * every frame until told otherwise, so Rust stops building it when this says false.
     * AccessibilityManager's enabled state is true while a service or UiAutomation is bound.
     */
    private final AccessibilityManager.AccessibilityStateChangeListener a11yListener =
            enabled -> nativeA11yClients(enabled);

    @Override protected void onCreate(Bundle state) {
        // NativeActivity's dlopen alone does not register JNI native methods.
        try {
            String library = getPackageManager().getActivityInfo(getComponentName(),
                    PackageManager.GET_META_DATA).metaData.getString("android.app.lib_name");
            if (library != null) {
                System.loadLibrary(library);
                nativeEnableImeMirror();
            }
        } catch (PackageManager.NameNotFoundException error) {
            throw new IllegalStateException(error);
        }
        super.onCreate(state);
        getWindow().getDecorView().setOnApplyWindowInsetsListener((view, insets) -> {
            nativeInsetsChanged();
            return view.onApplyWindowInsets(insets);
        });
        AccessibilityManager manager = (AccessibilityManager) getSystemService(ACCESSIBILITY_SERVICE);
        if (manager != null) manager.addAccessibilityStateChangeListener(a11yListener);
    }

    @Override protected void onDestroy() {
        if (a11yHost != null && a11yHostLayout != null) {
            ViewTreeObserver observer = a11yHost.getViewTreeObserver();
            if (observer.isAlive()) observer.removeOnGlobalLayoutListener(a11yHostLayout);
            a11yHost = null;
            a11yHostLayout = null;
        }
        AccessibilityManager manager = (AccessibilityManager) getSystemService(ACCESSIBILITY_SERVICE);
        if (manager != null) manager.removeAccessibilityStateChangeListener(a11yListener);
        super.onDestroy();
    }

    /**
     * The leaf view NativeActivity draws its surface into: Rust attaches the accessibility
     * adapter (AccessKit) to it, so assistive technology and UiAutomator see GPUI's node
     * tree under it. The content is a stack of wrappers over that view, and the soft-keyboard
     * proxy is added after it, so child 0 is always the way down.
     */
    public View gpuiA11yHost() {
        View view = findViewById(android.R.id.content);
        if (view == null) return null;
        while (view instanceof ViewGroup && ((ViewGroup) view).getChildCount() > 0) {
            view = ((ViewGroup) view).getChildAt(0);
        }
        final View host = view;
        runOnUiThread(() -> trackA11yHostOffset(host));
        return view;
    }

    private View a11yHost;
    private ViewTreeObserver.OnGlobalLayoutListener a11yHostLayout;
    private int a11yHostX = Integer.MIN_VALUE;
    private int a11yHostY = Integer.MIN_VALUE;

    /**
     * Tells Rust where the accessibility host view sits in the window, now and after every
     * layout pass that moves it (rotation, the status bar showing or hiding). GPUI's node
     * bounds are relative to the window, but AccessKit places them relative to the host view,
     * which is laid out below the status bar when the window is not edge to edge.
     */
    private void trackA11yHostOffset(View host) {
        if (a11yHostLayout != null) return;
        a11yHost = host;
        a11yHostLayout = () -> reportA11yHostOffset(host);
        host.getViewTreeObserver().addOnGlobalLayoutListener(a11yHostLayout);
        reportA11yHostOffset(host);
    }

    private void reportA11yHostOffset(View host) {
        int[] location = new int[2];
        host.getLocationInWindow(location);
        if (location[0] == a11yHostX && location[1] == a11yHostY) return;
        a11yHostX = location[0];
        a11yHostY = location[1];
        nativeA11yHostOffset(a11yHostX, a11yHostY);
    }

    public void gpuiShowKeyboard(int keyboardType, long session) {
        runOnUiThread(() -> {
            if (input == null) {
                input = new InputProxy();
                input.setAlpha(0f);
                input.setPadding(0, 0, 0, 0);
                addContentView(input, new ViewGroup.LayoutParams(1, 1));
            }
            input.reset(session);
            int type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
            switch (keyboardType) {
                case 1: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_EMAIL_ADDRESS; break;
                case 2: type = InputType.TYPE_CLASS_PHONE; break;
                case 3: type = InputType.TYPE_CLASS_NUMBER; break;
                case 4: type = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI; break;
                case 5: type = InputType.TYPE_CLASS_NUMBER | InputType.TYPE_NUMBER_FLAG_DECIMAL; break;
            }
            input.setInputType(type);
            input.setImeOptions(EditorInfo.IME_FLAG_NO_EXTRACT_UI);
            input.requestFocus();
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            // A proxy added and focused in this same pass has not been laid out, and the IME
            // does not treat it as the served view yet, so restarting input and showing the
            // keyboard right away are ignored: the first text field never got a keyboard on
            // some phones. Do both on the proxy's next turn of the UI loop, unless a hide (which
            // clears focus) came in first. The user tapped a text field, so ask explicitly:
            // some keyboards ignore SHOW_IMPLICIT.
            final InputProxy proxy = input;
            proxy.post(() -> {
                if (!proxy.hasFocus()) return;
                imm.restartInput(proxy);
                imm.showSoftInput(proxy, 0);
            });
        });
    }

    public void gpuiHideKeyboard(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            InputMethodManager imm = (InputMethodManager) getSystemService(INPUT_METHOD_SERVICE);
            imm.hideSoftInputFromWindow(input.getWindowToken(), 0);
            input.clearFocus();
        });
    }

    public void gpuiResetComposition(long session) {
        runOnUiThread(() -> {
            if (input == null) return;
            input.reset(session);
            ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(input);
        });
    }

    /** The field changed by other means than the keyboard, or has text when it opens. */
    public void gpuiSyncInput(long session, long seq, long sync, String text, int start, int end) {
        runOnUiThread(() -> {
            if (input != null) input.sync(session, seq, sync, text, start, end);
        });
    }

    /**
     * A copy of the focused field, for the keyboard to read and edit. GPUI's field is the
     * original: edits of the copy go there as differences, and gpuiSyncInput brings every
     * other change back. Gboard sends finished letters and suggests words only if it can
     * read them back from here.
     *
     * Until the first gpuiSyncInput of a session, and for good if the app takes text without
     * a GPUI input handler, this only passes text on and empties itself.
     */
    private final class InputProxy extends EditText {
        private long session;
        private int depth;
        private boolean mirrored;
        // Unfinished text was passed on. Only while not mirrored.
        private boolean marked;
        // Edits sent in this session, and the last state taken over from GPUI.
        private long seq, sync;
        // What GPUI knows of the copy.
        private String sent = "";
        private int sentStart, sentEnd, sentMarkedStart = -1, sentMarkedEnd = -1;

        InputProxy() {
            super(GpuiInputActivity.this);
            addTextChangedListener(new TextWatcher() {
                public void beforeTextChanged(CharSequence s, int start, int count, int after) {}
                public void onTextChanged(CharSequence s, int start, int before, int count) {}
                public void afterTextChanged(Editable text) {
                    // Hardware keyboards edit the widget directly, outside its InputConnection.
                    // IME mutations are batched by depth below.
                    if (depth == 0) report();
                }
            });
        }

        @Override protected void onSelectionChanged(int start, int end) {
            super.onSelectionChanged(start, end);
            if (mirrored && depth == 0) report();
        }

        @Override public boolean onKeyDown(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_DEL && getText().length() == 0 && !marked) {
                nativeIme(session, 3, "", 1, 0);
                return true;
            }
            return super.onKeyDown(code, event);
        }

        void reset(long nextSession) {
            session = nextSession;
            seq = sync = 0;
            mirrored = marked = false;
            replace("", 0, 0);
        }

        void sync(long forSession, long afterSeq, long nextSync, String text, int start, int end) {
            // After a newer edit this state is outdated: GPUI sees that from the edit and sends another.
            if (forSession != session || afterSeq != seq) return;
            sync = nextSync;
            mirrored = true;
            marked = false;
            if (replace(text, start, end) && hasFocus()) {
                // The keyboard may hold on to the old text or to a word in progress.
                ((InputMethodManager) getSystemService(INPUT_METHOD_SERVICE)).restartInput(this);
            }
        }

        /** Takes over a state without reporting it. Returns whether more than the selection changed. */
        private boolean replace(String text, int start, int end) {
            depth = 1;
            Editable copy = getText();
            boolean changed = BaseInputConnection.getComposingSpanStart(copy) >= 0;
            BaseInputConnection.removeComposingSpans(copy);
            if (!text.contentEquals(copy)) {
                changed = true;
                // A number pad's filter would refuse what it cannot type.
                InputFilter[] filters = copy.getFilters();
                copy.setFilters(new InputFilter[0]);
                copy.replace(0, copy.length(), text);
                copy.setFilters(filters);
            }
            Selection.setSelection(copy, Math.min(start, copy.length()), Math.min(end, copy.length()));
            sent = text;
            sentStart = start;
            sentEnd = end;
            sentMarkedStart = sentMarkedEnd = -1;
            depth = 0;
            return changed;
        }

        private boolean splitsPair(CharSequence text, int at) {
            return at > 0 && at < text.length() && Character.isHighSurrogate(text.charAt(at - 1))
                    && Character.isLowSurrogate(text.charAt(at));
        }

        private void endEdit() {
            if (--depth == 0) report();
        }

        private void passOn() {
            Editable text = getText();
            boolean composing = BaseInputConnection.getComposingSpanStart(text) >= 0;
            if (composing || marked || text.length() > 0) {
                nativeIme(session, composing ? 0 : 1, text.toString(),
                        Math.max(0, Selection.getSelectionStart(text)),
                        Math.max(0, Selection.getSelectionEnd(text)));
                marked = composing;
                if (!composing) {
                    depth++;
                    text.clear();
                    depth--;
                }
            }
        }

        /** Sends GPUI the difference to what it knows. */
        private void report() {
            if (!mirrored) {
                passOn();
                return;
            }
            Editable copy = getText();
            int a = Math.max(0, Selection.getSelectionStart(copy));
            int b = Math.max(0, Selection.getSelectionEnd(copy));
            int start = Math.min(a, b), end = Math.max(a, b);
            a = BaseInputConnection.getComposingSpanStart(copy);
            b = BaseInputConnection.getComposingSpanEnd(copy);
            int markedStart = a == b ? -1 : Math.min(a, b), markedEnd = a == b ? -1 : Math.max(a, b);
            String text = copy.toString();
            if (text.equals(sent) && start == sentStart && end == sentEnd
                    && markedStart == sentMarkedStart && markedEnd == sentMarkedEnd) return;

            // Never split a surrogate pair.
            int shared = Math.min(text.length(), sent.length()), before = 0, after = 0;
            while (before < shared && text.charAt(before) == sent.charAt(before)) before++;
            if (before > 0 && Character.isHighSurrogate(text.charAt(before - 1))) before--;
            while (after < shared - before
                    && text.charAt(text.length() - 1 - after) == sent.charAt(sent.length() - 1 - after)) after++;
            if (after > 0 && Character.isLowSurrogate(text.charAt(text.length() - after))) after--;

            nativeImeEdit(session, ++seq, sync, before, sent.length() - after,
                    text.substring(before, text.length() - after), start, end, markedStart, markedEnd);
            sent = text;
            sentStart = start;
            sentEnd = end;
            sentMarkedStart = markedStart;
            sentMarkedEnd = markedEnd;
        }

        @Override public boolean onKeyPreIme(int code, KeyEvent event) {
            if (code == KeyEvent.KEYCODE_BACK && event.getAction() == KeyEvent.ACTION_UP) {
                nativeIme(session, 4, "", 0, 0);
            }
            return super.onKeyPreIme(code, event);
        }

        @Override public InputConnection onCreateInputConnection(EditorInfo info) {
            InputConnection connection = super.onCreateInputConnection(info);
            if (connection == null) return null;
            final long connectionSession = session;
            return new InputConnectionWrapper(connection, false) {
                @Override public boolean beginBatchEdit() {
                    if (connectionSession != session) return false;
                    depth++;
                    return super.beginBatchEdit();
                }
                @Override public boolean endBatchEdit() {
                    if (connectionSession != session) return false;
                    boolean result = super.endBatchEdit();
                    if (depth > 0) endEdit();
                    return result;
                }
                @Override public boolean setComposingText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setComposingRegion(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setComposingRegion(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean finishComposingText() {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.finishComposingText(); }
                    finally { endEdit(); }
                }
                @Override public boolean commitText(CharSequence text, int cursor) {
                    if (connectionSession != session) return false;
                    // Gboard corrects the word in the same batch. Enter goes on its own, so that a
                    // field can tell it from text.
                    if (mirrored && "\n".contentEquals(text)) report();
                    depth++;
                    try { return super.commitText(text, cursor); }
                    finally { endEdit(); }
                }
                @Override public boolean setSelection(int start, int end) {
                    if (connectionSession != session) return false;
                    depth++;
                    try { return super.setSelection(start, end); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingText(int before, int after) {
                    if (connectionSession != session) return false;
                    if (getText().length() == 0 && !marked) {
                        nativeIme(session, 2, "", before, after);
                        return true;
                    }
                    Editable copy = getText();
                    int start = Math.min(Selection.getSelectionStart(copy), Selection.getSelectionEnd(copy));
                    int end = Math.max(Selection.getSelectionStart(copy), Selection.getSelectionEnd(copy));
                    int marked = BaseInputConnection.getComposingSpanStart(copy);
                    if (marked >= 0) {
                        start = Math.min(start, marked);
                        end = Math.max(end, BaseInputConnection.getComposingSpanEnd(copy));
                    }
                    // Never split a surrogate pair.
                    if (splitsPair(copy, start - before)) before++;
                    if (splitsPair(copy, end + after)) after++;
                    depth++;
                    try { return super.deleteSurroundingText(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean deleteSurroundingTextInCodePoints(int before, int after) {
                    if (connectionSession != session) return false;
                    if (getText().length() == 0 && !marked) {
                        nativeIme(session, 3, "", before, after);
                        return true;
                    }
                    depth++;
                    try { return super.deleteSurroundingTextInCodePoints(before, after); }
                    finally { endEdit(); }
                }
                @Override public boolean sendKeyEvent(KeyEvent event) {
                    if (connectionSession != session) return false;
                    if (event.getKeyCode() == KeyEvent.KEYCODE_DEL) {
                        // Deletes the selection, or a whole character. Not through super: it
                        // would queue the key, and letters typed after it could arrive first.
                        if (event.getAction() == KeyEvent.ACTION_DOWN) {
                            InputProxy.this.onKeyDown(event.getKeyCode(), event);
                        }
                        return true;
                    }
                    if (event.getKeyCode() == KeyEvent.KEYCODE_ENTER) {
                        if (event.getAction() == KeyEvent.ACTION_DOWN) commitText("\n", 1);
                        return true;
                    }
                    return super.sendKeyEvent(event);
                }
                @Override public boolean performEditorAction(int action) {
                    if (connectionSession != session) return false;
                    if (action == EditorInfo.IME_ACTION_DONE) {
                        finishComposingText();
                        nativeIme(session, 4, "", 0, 0);
                        return true;
                    }
                    return commitText("\n", 1);
                }
            };
        }
    }

    private static native void nativeIme(long session, int kind, String text, int start, int end);

    private static native void nativeEnableImeMirror();

    private static native void nativeImeEdit(long session, long seq, long sync, int start, int end,
            String text, int selectionStart, int selectionEnd, int markedStart, int markedEnd);

    private static native void nativeInsetsChanged();

    private static native void nativeA11yClients(boolean connected);

    private static native void nativeA11yHostOffset(int x, int y);
}
