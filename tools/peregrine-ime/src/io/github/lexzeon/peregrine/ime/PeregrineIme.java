package io.github.lexzeon.peregrine.ime;

import android.content.ClipData;
import android.content.ClipboardManager;
import android.hardware.display.DisplayManager;
import android.inputmethodservice.InputMethodService;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import android.view.Display;
import android.view.inputmethod.CursorAnchorInfo;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputConnection;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.CopyOnWriteArrayList;

/**
 * 「用电脑的输入法」：一个没有界面的安卓输入法。
 *
 * <p>主机（Peregrine 播放器、peregrine 命令行）经 adb 连到抽象套接字 {@code peregrine_ime}，把电脑上的输入法
 * 打出来的字交给它，它再交给当前有焦点的输入框；输入框得到、失去焦点和光标挪动时告诉主机，主机据此打开电脑的
 * 输入法、把候选窗放到光标旁边。中文、日文、韩文，电脑上装了什么输入法就能打什么字。
 *
 * <p>消息（两个方向一样）：1 字节类型、4 字节大端长度、内容。
 * <ul>
 *   <li>主机 → 安卓：{@code 'C'} 上屏的文字（UTF-8）；{@code 'P'} 正在拼写的文字（UTF-8，空表示清掉）；
 *       {@code 'K'} 把安卓的剪贴板设成这段文字（UTF-8）；{@code 'k'} 问安卓的剪贴板里是什么（内容为空）。
 *   <li>安卓 → 主机：{@code 'F'} 输入框焦点（1 字节 0/1，再 4 字节 inputType）；
 *       {@code 'R'} 光标位置（3 个 4 字节整数：横坐标、上沿、下沿，屏幕像素）；
 *       {@code 'K'} 剪贴板里的文字：安卓里有人复制了文字时发给所有连着的主机，回答 {@code 'k'} 时只发给问的那个；
 *       {@code 'O'} 屏幕方向（1 字节：0、1、2、3 对应转了 0°、90°、180°、270°），连上时和转了以后发。
 * </ul>
 *
 * <p>剪贴板放在输入法里做，是因为安卓 10 起只有当前的默认输入法（和前台应用）能在后台读剪贴板。
 */
public final class PeregrineIme extends InputMethodService {
    private static final String TAG = "PeregrineIme";
    private static final String SOCKET = "peregrine_ime";
    /** adbd 以 shell（2000）身份运行，userdebug 上 adb root 以后是 root（0）。别的应用不许连进来往输入框里塞字。 */
    private static final int SHELL_UID = 2000;
    private static final int MAX_MESSAGE = 1 << 20;
    /** 剪贴板发给主机时最多这么多字节（主机那边按 1 MiB 收）：再长的截掉，免得一次复制几十 MB 的文字卡住连接。 */
    private static final int MAX_CLIP = (1 << 20) - 16;

    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final CopyOnWriteArrayList<DataOutputStream> CLIENTS = new CopyOnWriteArrayList<DataOutputStream>();
    private static final Object LOCK = new Object();
    /** 套接字跟着进程走、只监听一次：切换输入法时服务会销毁重建，进程一般还在，重新绑定同名套接字会失败。 */
    private static boolean serving;
    private static volatile PeregrineIme current;
    private static volatile boolean editing;
    private static volatile int inputType;
    /** 主机刚设进剪贴板的文字：剪贴板随后报「变了」时认出是自己设的，不再发回去（不然两边来回传）。只在主线程用。 */
    private static String fromHost;
    private ClipboardManager clipboard;
    private DisplayManager displays;
    /** 主屏幕现在转了几个 90°；-1 是还不知道。主机据此把画面转正（安卓转屏时画面是侧着画进同一块屏的）。 */
    private static volatile int rotation = -1;
    private final DisplayManager.DisplayListener onDisplay = new DisplayManager.DisplayListener() {
        @Override
        public void onDisplayAdded(int displayId) {
        }

        @Override
        public void onDisplayRemoved(int displayId) {
        }

        @Override
        public void onDisplayChanged(int displayId) {
            if (displayId == 0) {
                updateRotation();
            }
        }
    };
    private final ClipboardManager.OnPrimaryClipChangedListener onClip = new ClipboardManager.OnPrimaryClipChangedListener() {
        @Override
        public void onPrimaryClipChanged() {
            String text = clipText();
            if (text == null) {
                return;
            }
            if (text.equals(fromHost)) {
                fromHost = null;
                return;
            }
            fromHost = null;
            for (DataOutputStream out : CLIENTS) {
                sendClip(out, text);
            }
        }
    };

    @Override
    public void onCreate() {
        super.onCreate();
        current = this;
        clipboard = (ClipboardManager) getSystemService("clipboard");
        if (clipboard != null) {
            clipboard.addPrimaryClipChangedListener(onClip);
        }
        displays = (DisplayManager) getSystemService("display");
        if (displays != null) {
            displays.registerDisplayListener(onDisplay, MAIN);
            updateRotation();
        }
        synchronized (LOCK) {
            if (!serving) {
                serving = true;
                Thread thread = new Thread(new Runnable() {
                    @Override
                    public void run() {
                        serve();
                    }
                }, "peregrine-ime");
                thread.setDaemon(true);
                thread.start();
            }
        }
    }

    @Override
    public void onDestroy() {
        if (clipboard != null) {
            clipboard.removePrimaryClipChangedListener(onClip);
        }
        if (displays != null) {
            displays.unregisterDisplayListener(onDisplay);
        }
        if (current == this) {
            current = null;
            setEditing(false, 0);
        }
        super.onDestroy();
    }

    /** 不显示任何键盘：字从电脑的键盘和输入法来。 */
    @Override
    public boolean onShowInputRequested(int flags, boolean configChange) {
        return false;
    }

    @Override
    public boolean onEvaluateInputViewShown() {
        return false;
    }

    @Override
    public boolean onEvaluateFullscreenMode() {
        return false;
    }

    @Override
    public void onStartInput(EditorInfo attribute, boolean restarting) {
        super.onStartInput(attribute, restarting);
        // inputType 为 0（TYPE_NULL）的是「不是输入框」：游戏画面、列表之类，按键照常当按键用。
        int type = attribute == null ? 0 : attribute.inputType;
        setEditing(type != 0, type);
        if (type != 0) {
            InputConnection connection = getCurrentInputConnection();
            if (connection != null) {
                connection.requestCursorUpdates(
                        InputConnection.CURSOR_UPDATE_IMMEDIATE | InputConnection.CURSOR_UPDATE_MONITOR);
            }
        }
    }

    @Override
    public void onFinishInput() {
        super.onFinishInput();
        setEditing(false, 0);
    }

    @Override
    public void onUpdateCursorAnchorInfo(CursorAnchorInfo info) {
        float x = info.getInsertionMarkerHorizontal();
        if (Float.isNaN(x)) {
            return;
        }
        // 光标在输入框自己的坐标里，矩阵把它换到屏幕上。
        float[] points = {x, info.getInsertionMarkerTop(), x, info.getInsertionMarkerBottom()};
        info.getMatrix().mapPoints(points);
        for (DataOutputStream out : CLIENTS) {
            sendCursor(out, Math.round(points[0]), Math.round(points[1]), Math.round(points[3]));
        }
    }

    private static void setEditing(boolean now, int type) {
        if (editing == now && inputType == type) {
            return;
        }
        editing = now;
        inputType = type;
        for (DataOutputStream out : CLIENTS) {
            sendFocus(out);
        }
    }

    private static void serve() {
        LocalServerSocket server;
        try {
            server = new LocalServerSocket(SOCKET);
        } catch (IOException e) {
            Log.e(TAG, "监听 " + SOCKET + " 失败", e);
            synchronized (LOCK) {
                serving = false;
            }
            return;
        }
        while (true) {
            final LocalSocket socket;
            try {
                socket = server.accept();
            } catch (IOException e) {
                Log.e(TAG, "accept 失败", e);
                sleep(1000);
                continue;
            }
            int uid = -1;
            try {
                uid = socket.getPeerCredentials().getUid();
            } catch (IOException ignored) {
                // 拿不到对方身份就当不认识。
            }
            if (uid != 0 && uid != SHELL_UID) {
                Log.w(TAG, "拒绝了 uid " + uid + " 的连接");
                close(socket);
                continue;
            }
            Thread thread = new Thread(new Runnable() {
                @Override
                public void run() {
                    talk(socket);
                }
            }, "peregrine-ime-client");
            thread.setDaemon(true);
            thread.start();
        }
    }

    private static void talk(LocalSocket socket) {
        DataOutputStream out = null;
        try {
            DataInputStream in = new DataInputStream(new BufferedInputStream(socket.getInputStream()));
            out = new DataOutputStream(new BufferedOutputStream(socket.getOutputStream()));
            CLIENTS.add(out);
            // 新连上的一方先知道现在是不是在输入框里（命令行连上后读的第一条就是它），再知道屏幕方向。
            sendFocus(out);
            sendRotation(out);
            while (true) {
                final int type = in.readUnsignedByte();
                int length = in.readInt();
                if (length < 0 || length > MAX_MESSAGE) {
                    break;
                }
                byte[] payload = new byte[length];
                in.readFully(payload);
                final String text = new String(payload, StandardCharsets.UTF_8);
                final DataOutputStream asker = out;
                MAIN.post(new Runnable() {
                    @Override
                    public void run() {
                        if (type == 'K') {
                            setClip(text);
                        } else if (type == 'k') {
                            String clip = clipText();
                            sendClip(asker, clip == null ? "" : clip);
                        } else {
                            apply(type, text);
                        }
                    }
                });
            }
        } catch (IOException ignored) {
            // 对方断开了。
        } finally {
            if (out != null) {
                CLIENTS.remove(out);
            }
            close(socket);
        }
    }

    private static void apply(int type, String text) {
        PeregrineIme ime = current;
        InputConnection connection = ime == null ? null : ime.getCurrentInputConnection();
        if (connection == null) {
            return;
        }
        if (type == 'C') {
            // 有正在拼写的文字时，上屏的文字替换掉它。
            connection.commitText(text, 1);
        } else if (type == 'P') {
            connection.setComposingText(text, 1);
            if (text.isEmpty()) {
                connection.finishComposingText();
            }
        }
    }

    /** 剪贴板里的文字；没有、不是文字或者读不到（不再是默认输入法）时是 null。只在主线程调。 */
    private static String clipText() {
        PeregrineIme ime = current;
        ClipboardManager manager = ime == null ? null : ime.clipboard;
        if (manager == null) {
            return null;
        }
        ClipData clip;
        try {
            clip = manager.getPrimaryClip();
        } catch (RuntimeException e) {
            return null;
        }
        if (clip == null || clip.getItemCount() == 0) {
            return null;
        }
        CharSequence text = clip.getItemAt(0).getText();
        return text == null ? null : text.toString();
    }

    private static void setClip(String text) {
        PeregrineIme ime = current;
        ClipboardManager manager = ime == null ? null : ime.clipboard;
        if (manager == null) {
            return;
        }
        String now = clipText();
        if (text.equals(now)) {
            return;
        }
        fromHost = text;
        try {
            manager.setPrimaryClip(ClipData.newPlainText("Peregrine", text));
        } catch (RuntimeException e) {
            fromHost = null;
            Log.w(TAG, "设剪贴板失败：" + e);
        }
    }

    private static void sendClip(DataOutputStream out, String text) {
        byte[] bytes = text.getBytes(StandardCharsets.UTF_8);
        int length = Math.min(bytes.length, MAX_CLIP);
        // 截断落在一个字的中间时退到这个字的开头，主机那边收到的还是合法的 UTF-8。
        while (length < bytes.length && length > 0 && (bytes[length] & 0xC0) == 0x80) {
            length--;
        }
        synchronized (out) {
            try {
                out.writeByte('K');
                out.writeInt(length);
                out.write(bytes, 0, length);
                out.flush();
            } catch (IOException e) {
                CLIENTS.remove(out);
            }
        }
    }

    private void updateRotation() {
        Display display = displays.getDisplay(0);
        if (display == null) {
            return;
        }
        int now = display.getRotation();
        if (now == rotation) {
            return;
        }
        rotation = now;
        for (DataOutputStream out : CLIENTS) {
            sendRotation(out);
        }
    }

    private static void sendRotation(DataOutputStream out) {
        int now = rotation;
        if (now < 0) {
            return;
        }
        synchronized (out) {
            try {
                out.writeByte('O');
                out.writeInt(1);
                out.writeByte(now);
                out.flush();
            } catch (IOException e) {
                CLIENTS.remove(out);
            }
        }
    }

    private static void sendFocus(DataOutputStream out) {
        synchronized (out) {
            try {
                out.writeByte('F');
                out.writeInt(5);
                out.writeByte(editing ? 1 : 0);
                out.writeInt(inputType);
                out.flush();
            } catch (IOException e) {
                CLIENTS.remove(out);
            }
        }
    }

    private static void sendCursor(DataOutputStream out, int x, int top, int bottom) {
        synchronized (out) {
            try {
                out.writeByte('R');
                out.writeInt(12);
                out.writeInt(x);
                out.writeInt(top);
                out.writeInt(bottom);
                out.flush();
            } catch (IOException e) {
                CLIENTS.remove(out);
            }
        }
    }

    private static void close(LocalSocket socket) {
        try {
            socket.close();
        } catch (IOException ignored) {
            // 已经关了。
        }
    }

    private static void sleep(long ms) {
        try {
            Thread.sleep(ms);
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
    }
}
