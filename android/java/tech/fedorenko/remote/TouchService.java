package tech.fedorenko.remote;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.GestureDescription;
import android.accessibilityservice.GestureDescription.StrokeDescription;
import android.accessibilityservice.InputMethod;
import android.accessibilityservice.InputMethod.AccessibilityInputConnection;
import android.graphics.Path;
import android.os.Build;
import android.os.Bundle;
import android.os.SystemClock;
import android.view.KeyEvent;
import android.view.accessibility.AccessibilityEvent;
import android.view.accessibility.AccessibilityNodeInfo;
import android.view.inputmethod.EditorInfo;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/**
 * Касания, кнопки, текст и снимки экрана. Включает её только владелец в «Специальных
 * возможностях». Что происходит на экране, она не слушает и не записывает.
 */
public final class TouchService extends AccessibilityService {
    private static volatile TouchService current;

    static boolean isOn() {
        return current != null;
    }

    static TouchService get() throws Refusal {
        TouchService s = current;
        if (s == null) {
            throw Refusal.notAllowed("Экран и нажатия");
        }
        return s;
    }

    @Override
    protected void onServiceConnected() {
        current = this;
    }

    @Override
    public void onDestroy() {
        if (current == this) {
            current = null;
        }
        super.onDestroy();
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {}

    @Override
    public void onInterrupt() {}

    /** Чьё окно сейчас впереди, или пусто. */
    String front() {
        AccessibilityNodeInfo root = getRootInActiveWindow();
        CharSequence name = root == null ? null : root.getPackageName();
        return name == null ? "" : name.toString();
    }

    /** Одно касание из частей, идущих подряд: палец между ними не отрывается. */
    void touch(JSONArray strokes) throws Refusal, JSONException {
        StrokeDescription last = null;
        for (int i = 0; i < strokes.length(); i++) {
            JSONObject s = strokes.getJSONObject(i);
            Path path = path(s.getJSONArray("points"));
            long ms = Math.max(1, s.getLong("ms"));
            boolean goesOn = i + 1 < strokes.length();
            last =
                    last == null
                            ? new StrokeDescription(path, 0, ms, goesOn)
                            : last.continueStroke(path, 0, ms, goesOn);
            dispatch(last, ms);
        }
    }

    private static Path path(JSONArray points) throws JSONException {
        Path path = new Path();
        for (int i = 0; i < points.length(); i++) {
            JSONArray p = points.getJSONArray(i);
            float x = Math.max(0, p.getInt(0));
            float y = Math.max(0, p.getInt(1));
            if (i == 0) {
                path.moveTo(x, y);
            }
            if (i > 0 || points.length() == 1) {
                path.lineTo(x, y);
            }
        }
        return path;
    }

    private void dispatch(StrokeDescription stroke, long ms) throws Refusal {
        BlockingQueue<Boolean> result = new ArrayBlockingQueue<>(1);
        GestureResultCallback done =
                new GestureResultCallback() {
                    @Override
                    public void onCompleted(GestureDescription g) {
                        result.offer(true);
                    }

                    @Override
                    public void onCancelled(GestureDescription g) {
                        result.offer(false);
                    }
                };
        GestureDescription g = new GestureDescription.Builder().addStroke(stroke).build();
        Boolean ok = null;
        try {
            ok = dispatchGesture(g, done, null) ? result.poll(ms + 3_000, TimeUnit.MILLISECONDS) : null;
        } catch (InterruptedException e) {
            // Ответа не будет: ниже это отказ.
        }
        if (!Boolean.TRUE.equals(ok)) {
            throw new Refusal("internal", "Касание прервано: возможно, телефон держат в руках");
        }
    }

    void key(String name) throws Refusal {
        switch (name) {
            case "back":
                global(GLOBAL_ACTION_BACK);
                break;
            case "home":
                global(GLOBAL_ACTION_HOME);
                break;
            case "recents":
                global(GLOBAL_ACTION_RECENTS);
                break;
            case "shade":
                global(GLOBAL_ACTION_NOTIFICATIONS);
                break;
            case "lock":
                if (Build.VERSION.SDK_INT < 28) {
                    throw new Refusal("unsupported", "Нужен Android 9 или новее");
                }
                global(GLOBAL_ACTION_LOCK_SCREEN);
                break;
            case "wake":
                Screen.wake(this);
                break;
            case "enter":
                enter();
                break;
            default:
                press(code(name), 1);
        }
    }

    private void global(int action) throws Refusal {
        if (!performGlobalAction(action)) {
            throw new Refusal("internal", "Телефон не выполнил кнопку");
        }
    }

    private static int code(String name) throws Refusal {
        switch (name) {
            case "tab":
                return KeyEvent.KEYCODE_TAB;
            case "start":
                return KeyEvent.KEYCODE_MOVE_HOME;
            case "end":
                return KeyEvent.KEYCODE_MOVE_END;
            case "left":
                return KeyEvent.KEYCODE_DPAD_LEFT;
            case "right":
                return KeyEvent.KEYCODE_DPAD_RIGHT;
            case "up":
                return KeyEvent.KEYCODE_DPAD_UP;
            case "down":
                return KeyEvent.KEYCODE_DPAD_DOWN;
            case "delete":
                return KeyEvent.KEYCODE_FORWARD_DEL;
            default:
                throw new Refusal("bad_args", "key");
        }
    }

    /** Связь с полем ввода: есть с Android 13 и только пока поле открыто. */
    private AccessibilityInputConnection field() {
        if (Build.VERSION.SDK_INT < 33) {
            return null;
        }
        InputMethod input = getInputMethod();
        return input == null ? null : input.getCurrentInputConnection();
    }

    void type(String text) throws Refusal {
        Hands.onMain(
                () -> {
                    AccessibilityInputConnection field = field();
                    if (field != null && Build.VERSION.SDK_INT >= 33) {
                        field.commitText(text, 1, null);
                    } else {
                        edit(text, 0);
                    }
                    return null;
                });
    }

    void erase(int count) throws Refusal {
        Hands.onMain(
                () -> {
                    if (field() != null) {
                        send(KeyEvent.KEYCODE_DEL, Math.min(count, 500));
                    } else {
                        edit("", count);
                    }
                    return null;
                });
    }

    private void press(int code, int count) throws Refusal {
        Hands.onMain(
                () -> {
                    if (field() == null) {
                        throw noField();
                    }
                    send(code, count);
                    return null;
                });
    }

    private void send(int code, int count) {
        AccessibilityInputConnection field = field();
        if (field == null || Build.VERSION.SDK_INT < 33) {
            return;
        }
        for (int i = 0; i < count; i++) {
            long now = SystemClock.uptimeMillis();
            field.sendKeyEvent(new KeyEvent(now, now, KeyEvent.ACTION_DOWN, code, 0));
            field.sendKeyEvent(new KeyEvent(now, now, KeyEvent.ACTION_UP, code, 0));
        }
    }

    /** «Найти», «Отправить» или новая строка: что положено в этом поле. */
    private void enter() throws Refusal {
        Hands.onMain(
                () -> {
                    AccessibilityInputConnection field = field();
                    if (field != null && Build.VERSION.SDK_INT >= 33) {
                        EditorInfo about = getInputMethod().getCurrentInputEditorInfo();
                        int options = about == null ? 0 : about.imeOptions;
                        int action = options & EditorInfo.IME_MASK_ACTION;
                        boolean isLine =
                                (options & EditorInfo.IME_FLAG_NO_ENTER_ACTION) != 0
                                        || action == EditorInfo.IME_ACTION_NONE
                                        || action == EditorInfo.IME_ACTION_UNSPECIFIED;
                        if (isLine) {
                            send(KeyEvent.KEYCODE_ENTER, 1);
                        } else {
                            field.performEditorAction(action);
                        }
                        return null;
                    }
                    AccessibilityNodeInfo node = focused();
                    boolean ok =
                            Build.VERSION.SDK_INT >= 30
                                    && node.performAction(
                                            AccessibilityNodeInfo.AccessibilityAction
                                                    .ACTION_IME_ENTER
                                                    .getId());
                    if (!ok) {
                        throw new Refusal("internal", "Поле не приняло Enter");
                    }
                    return null;
                });
    }

    private static Refusal noField() {
        return new Refusal("no_field", "На телефоне не открыто поле для ввода");
    }

    private AccessibilityNodeInfo focused() throws Refusal {
        AccessibilityNodeInfo node = findFocus(AccessibilityNodeInfo.FOCUS_INPUT);
        if (node == null || !node.isEditable()) {
            throw noField();
        }
        return node;
    }

    /** Без связи с полем: стирает {@code erase} знаков перед курсором и вставляет текст. */
    private void edit(String text, int erase) throws Refusal {
        AccessibilityNodeInfo node = focused();
        if (node.isPassword()) {
            // Вместо прежнего текста отдаются точки: дописать к нему нельзя.
            throw new Refusal("unsupported", "В поле пароля печатайте на самом телефоне");
        }
        boolean isHint = Build.VERSION.SDK_INT >= 26 && node.isShowingHintText();
        CharSequence had = isHint || node.getText() == null ? "" : node.getText();
        int from = node.getTextSelectionStart();
        int to = node.getTextSelectionEnd();
        if (from < 0 || to < 0 || Math.max(from, to) > had.length()) {
            from = had.length();
            to = from;
        }
        int start = Math.min(from, to);
        int end = Math.max(from, to);
        if (start == end) {
            start = Math.max(0, start - erase);
        }
        String now = had.subSequence(0, start) + text + had.subSequence(end, had.length());
        Bundle b = new Bundle();
        b.putCharSequence(AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, now);
        if (!node.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, b)) {
            throw new Refusal("internal", "Поле не приняло текст");
        }
        int at = start + text.length();
        Bundle cursor = new Bundle();
        cursor.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_START_INT, at);
        cursor.putInt(AccessibilityNodeInfo.ACTION_ARGUMENT_SELECTION_END_INT, at);
        node.performAction(AccessibilityNodeInfo.ACTION_SET_SELECTION, cursor);
    }
}
