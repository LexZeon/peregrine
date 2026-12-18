package android.hardware.display;

import android.os.Handler;
import android.view.Display;

public final class DisplayManager {
    public interface DisplayListener {
        void onDisplayAdded(int displayId);
        void onDisplayRemoved(int displayId);
        void onDisplayChanged(int displayId);
    }
    public Display getDisplay(int displayId) { throw new RuntimeException("Stub!"); }
    public void registerDisplayListener(DisplayListener listener, Handler handler) { throw new RuntimeException("Stub!"); }
    public void unregisterDisplayListener(DisplayListener listener) { throw new RuntimeException("Stub!"); }
}
