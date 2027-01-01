package tech.fedorenko.remote;

import android.accessibilityservice.AccessibilityService;
import android.accessibilityservice.AccessibilityService.ScreenshotResult;
import android.accessibilityservice.AccessibilityService.TakeScreenshotCallback;
import android.app.KeyguardManager;
import android.content.Context;
import android.content.Intent;
import android.graphics.Bitmap;
import android.graphics.Color;
import android.graphics.Rect;
import android.hardware.HardwareBuffer;
import android.hardware.display.DisplayManager;
import android.os.Build;
import android.os.PowerManager;
import android.os.SystemClock;
import android.util.DisplayMetrics;
import android.view.Display;
import java.io.ByteArrayOutputStream;
import java.util.HashMap;
import java.util.Map;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Снимки экрана, в том числе для живого показа: отдаётся только то, что изменилось. */
final class Screen {
    /** Предел записи к браузеру 2 МиБ вместе с её заголовком. */
    private static final int MAX_JPEG = 2 * 1024 * 1024 - 1024;

    private static final long HOLD_MS = 10 * 60_000;
    private static final long RENEW_MS = 5 * 60_000;

    /** Прошлый снимок живого сеанса, точка за точкой. */
    private static int[] before = new int[0];

    private static long session;
    private static int beforeWidth;

    /** Сеансы, в которых сейчас смотрят: номер и можно ли управлять. */
    private static final Map<Long, Boolean> WATCHING = new HashMap<>();

    private static PowerManager.WakeLock awake;
    private static long renewed;

    private Screen() {}

    static boolean isOn(Context c) {
        return c.getSystemService(PowerManager.class).isInteractive();
    }

    static boolean isLocked(Context c) {
        return c.getSystemService(KeyguardManager.class).isKeyguardLocked();
    }

    @SuppressWarnings("deprecation")
    private static DisplayMetrics metrics(Context c) {
        DisplayMetrics m = new DisplayMetrics();
        c.getSystemService(DisplayManager.class)
                .getDisplay(Display.DEFAULT_DISPLAY)
                .getRealMetrics(m);
        return m;
    }

    static JSONObject about(Context c) throws JSONException {
        DisplayMetrics m = metrics(c);
        JSONObject d =
                new JSONObject()
                        .put("display", 1)
                        .put("width", m.widthPixels)
                        .put("height", m.heightPixels)
                        .put("primary", true);
        return new JSONObject()
                .put("displays", new JSONArray().put(d))
                .put("screen_on", isOn(c))
                .put("locked", isLocked(c))
                .put("allowed", TouchService.isOn());
    }

    static synchronized Hands.Answer shot(TouchService service, JSONObject args)
            throws Refusal, JSONException {
        int side = args.getInt("max_side");
        long id = args.getLong("session");
        synchronized (WATCHING) {
            // Со сроком, чтобы экран не горел вечно, если агент пропал посреди показа.
            if (Boolean.TRUE.equals(WATCHING.get(id))
                    && SystemClock.elapsedRealtime() - renewed > RENEW_MS) {
                hold(service, true);
            }
        }
        Bitmap full = isOn(service) ? take(service) : null;
        DisplayMetrics m = metrics(service);
        int realWidth = full == null ? m.widthPixels : full.getWidth();
        int realHeight = full == null ? m.heightPixels : full.getHeight();
        double scale = Math.min(1.0, (double) side / Math.max(realWidth, realHeight));
        int width = Math.max(1, (int) Math.round(realWidth * scale));
        int height = Math.max(1, (int) Math.round(realHeight * scale));
        Bitmap small;
        if (full == null) {
            // Экран погашен: снимать нечего, показываем чёрное.
            small = Bitmap.createBitmap(width, height, Bitmap.Config.ARGB_8888);
            small.eraseColor(Color.BLACK);
        } else {
            small = Bitmap.createScaledBitmap(full, width, height, true);
        }
        Rect place = new Rect(0, 0, width, height);
        if (id != 0) {
            int[] now = new int[width * height];
            small.getPixels(now, 0, width, 0, 0, width, height);
            boolean isSame = id == session && beforeWidth == width && before.length == now.length;
            if (isSame && !args.optBoolean("whole")) {
                place = changed(before, now, width, height);
            }
            before = now;
            beforeWidth = width;
            session = id;
        }
        JSONObject about =
                new JSONObject()
                        .put("real", new JSONArray().put(realWidth).put(realHeight))
                        .put("size", new JSONArray().put(width).put(height));
        if (place == null) {
            return new Hands.Answer(about, null);
        }
        JSONArray where =
                new JSONArray()
                        .put(place.left)
                        .put(place.top)
                        .put(place.width())
                        .put(place.height());
        return new Hands.Answer(about.put("place", where), jpeg(small, place));
    }

    /** Прямоугольник, в который попало всё изменившееся, или null. */
    private static Rect changed(int[] a, int[] b, int width, int height) {
        int top = -1;
        int bottom = -1;
        int left = width;
        int right = -1;
        for (int y = 0; y < height; y++) {
            int row = y * width;
            int x = 0;
            while (x < width && a[row + x] == b[row + x]) {
                x++;
            }
            if (x == width) {
                continue;
            }
            int end = width - 1;
            while (a[row + end] == b[row + end]) {
                end--;
            }
            top = top < 0 ? y : top;
            bottom = y;
            left = Math.min(left, x);
            right = Math.max(right, end);
        }
        return top < 0 ? null : new Rect(left, top, right + 1, bottom + 1);
    }

    private static byte[] jpeg(Bitmap all, Rect r) throws Refusal {
        Bitmap part = Bitmap.createBitmap(all, r.left, r.top, r.width(), r.height());
        for (int quality = 75; quality >= 15; quality -= 20) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            if (part.compress(Bitmap.CompressFormat.JPEG, quality, out) && out.size() <= MAX_JPEG) {
                return out.toByteArray();
            }
        }
        throw new Refusal("internal", "Снимок не сжимается");
    }

    private static Bitmap take(TouchService service) throws Refusal {
        if (Build.VERSION.SDK_INT < 30) {
            throw new Refusal("unsupported", "Снимать экран умеет только Android 11 и новее");
        }
        BlockingQueue<Object> result = new ArrayBlockingQueue<>(1);
        service.takeScreenshot(
                Display.DEFAULT_DISPLAY,
                Runnable::run,
                new TakeScreenshotCallback() {
                    @Override
                    public void onSuccess(ScreenshotResult r) {
                        // Буфер возвращается системе и тогда, когда ответа уже не ждут.
                        try (HardwareBuffer b = r.getHardwareBuffer()) {
                            Bitmap hard = Bitmap.wrapHardwareBuffer(b, r.getColorSpace());
                            Bitmap soft =
                                    hard == null
                                            ? null
                                            : hard.copy(Bitmap.Config.ARGB_8888, false);
                            result.offer(soft == null ? (Object) 0 : soft);
                        } catch (RuntimeException | OutOfMemoryError e) {
                            result.offer(0);
                        }
                    }

                    @Override
                    public void onFailure(int code) {
                        result.offer(code);
                    }
                });
        Object r;
        try {
            r = result.poll(4, TimeUnit.SECONDS);
        } catch (InterruptedException e) {
            r = null;
        }
        if (r instanceof Bitmap) {
            return (Bitmap) r;
        }
        if (r instanceof Integer
                && (Integer) r
                        == AccessibilityService.ERROR_TAKE_SCREENSHOT_INTERVAL_TIME_SHORT) {
            throw new Refusal("soon", "Слишком часто");
        }
        throw new Refusal("internal", "Снимок экрана не получился, код " + r);
    }

    /** На экран смотрят или перестали. */
    static void watch(Context c, JSONObject args) throws JSONException {
        long id = args.getLong("session");
        boolean isOn = args.getBoolean("on");
        boolean control = args.getBoolean("control");
        boolean any;
        boolean controlled;
        synchronized (WATCHING) {
            if (isOn) {
                WATCHING.put(id, control);
            } else {
                WATCHING.remove(id);
            }
            any = !WATCHING.isEmpty();
            controlled = WATCHING.containsValue(true);
            hold(c, controlled);
        }
        AgentService.setWatched(
                controlled ? R.string.controlled : any ? R.string.watched : 0);
        if (isOn && control && !isOn(c)) {
            wake(c);
        }
    }

    /** Пока экраном управляют, он не гаснет. */
    @SuppressWarnings("deprecation")
    private static void hold(Context c, boolean on) {
        if (awake == null) {
            awake =
                    c.getSystemService(PowerManager.class)
                            .newWakeLock(
                                    PowerManager.SCREEN_BRIGHT_WAKE_LOCK, "AstwardRemote:screen");
            awake.setReferenceCounted(false);
        }
        if (on) {
            awake.acquire(HOLD_MS);
            renewed = SystemClock.elapsedRealtime();
        } else if (awake.isHeld()) {
            awake.release();
        }
    }

    /** Зажечь экран. Замок остаётся: его открывает человек. */
    @SuppressWarnings("deprecation")
    static void wake(Context c) {
        PowerManager power = c.getSystemService(PowerManager.class);
        power.newWakeLock(
                        PowerManager.SCREEN_BRIGHT_WAKE_LOCK
                                | PowerManager.ACQUIRE_CAUSES_WAKEUP
                                | PowerManager.ON_AFTER_RELEASE,
                        "AstwardRemote:wake")
                .acquire(3_000);
        for (int i = 0; i < 5 && !power.isInteractive(); i++) {
            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                return;
            }
        }
        if (!power.isInteractive()) {
            // Новые версии Android могут не послушать блокировку, а окну это разрешено.
            c.startActivity(
                    new Intent(c, WakeActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        }
    }
}
