package android.inputmethodservice;

import android.view.inputmethod.CursorAnchorInfo;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;

public class InputMethodService {
    public void onCreate() { throw new RuntimeException("Stub!"); }
    public void onDestroy() { throw new RuntimeException("Stub!"); }
    public boolean onShowInputRequested(int flags, boolean configChange) { throw new RuntimeException("Stub!"); }
    public boolean onEvaluateInputViewShown() { throw new RuntimeException("Stub!"); }
    public boolean onEvaluateFullscreenMode() { throw new RuntimeException("Stub!"); }
    public void onStartInput(EditorInfo attribute, boolean restarting) { throw new RuntimeException("Stub!"); }
    public void onFinishInput() { throw new RuntimeException("Stub!"); }
    public void onUpdateCursorAnchorInfo(CursorAnchorInfo cursorAnchorInfo) { throw new RuntimeException("Stub!"); }
    public Object getSystemService(String name) { throw new RuntimeException("Stub!"); }
    public InputConnection getCurrentInputConnection() { throw new RuntimeException("Stub!"); }
}
