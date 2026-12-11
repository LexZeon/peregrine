package android.view.inputmethod;

public interface InputConnection {
    int CURSOR_UPDATE_IMMEDIATE = 1;
    int CURSOR_UPDATE_MONITOR = 2;
    boolean commitText(CharSequence text, int newCursorPosition);
    boolean setComposingText(CharSequence text, int newCursorPosition);
    boolean finishComposingText();
    boolean requestCursorUpdates(int cursorUpdateMode);
}
