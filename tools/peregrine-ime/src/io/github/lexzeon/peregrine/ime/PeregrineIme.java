package io.github.lexzeon.peregrine.ime;

import android.inputmethodservice.InputMethodService;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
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
 *   <li>主机 → 安卓：{@code 'C'} 上屏的文字（UTF-8）；{@code 'P'} 正在拼写的文字（UTF-8，空表示清掉）。
 *   <li>安卓 → 主机：{@code 'F'} 输入框焦点（1 字节 0/1，再 4 字节 inputType）；
 *       {@code 'R'} 光标位置（3 个 4 字节整数：横坐标、上沿、下沿，屏幕像素）。
 * </ul>
 */
public final class PeregrineIme extends InputMethodService {
    private static final String TAG = "PeregrineIme";
    private static final String SOCKET = "peregrine_ime";
    /** adbd 以 shell（2000）身份运行，userdebug 上 adb root 以后是 root（0）。别的应用不许连进来往输入框里塞字。 */
    private static final int SHELL_UID = 2000;
    private static final int MAX_MESSAGE = 1 << 20;

    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final CopyOnWriteArrayList<DataOutputStream> CLIENTS = new CopyOnWriteArrayList<DataOutputStream>();
    private static final Object LOCK = new Object();
    /** 套接字跟着进程走、只监听一次：切换输入法时服务会销毁重建，进程一般还在，重新绑定同名套接字会失败。 */
    private static boolean serving;
    private static volatile PeregrineIme current;
    private static volatile boolean editing;
    private static volatile int inputType;

    @Override
    public void onCreate() {
        super.onCreate();
        current = this;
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
            // 新连上的一方先知道现在是不是在输入框里。
            sendFocus(out);
            while (true) {
                final int type = in.readUnsignedByte();
                int length = in.readInt();
                if (length < 0 || length > MAX_MESSAGE) {
                    break;
                }
                byte[] payload = new byte[length];
                in.readFully(payload);
                final String text = new String(payload, StandardCharsets.UTF_8);
                MAIN.post(new Runnable() {
                    @Override
                    public void run() {
                        apply(type, text);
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
