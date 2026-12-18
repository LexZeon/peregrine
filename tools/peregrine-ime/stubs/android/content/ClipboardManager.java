package android.content;

public class ClipboardManager {
    public interface OnPrimaryClipChangedListener {
        void onPrimaryClipChanged();
    }
    public void addPrimaryClipChangedListener(OnPrimaryClipChangedListener what) { throw new RuntimeException("Stub!"); }
    public void removePrimaryClipChangedListener(OnPrimaryClipChangedListener what) { throw new RuntimeException("Stub!"); }
    public ClipData getPrimaryClip() { throw new RuntimeException("Stub!"); }
    public void setPrimaryClip(ClipData clip) { throw new RuntimeException("Stub!"); }
}
