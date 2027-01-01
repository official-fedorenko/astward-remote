package tech.fedorenko.remote;

import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.os.Build;
import android.os.Environment;
import android.provider.Settings;
import android.util.Log;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import org.json.JSONException;
import org.json.JSONObject;

/** Общее для экрана, службы и приёмника. */
final class Agent {
    static final String TAG = "AstwardRemote";
    private static final String PAIRED = "paired";
    private static final String STOPPED = "stopped";
    /** Один поток на все вызовы моста: их порядок важен, а главный поток ждать не должен. */
    private static final ExecutorService WORKER = Executors.newSingleThreadExecutor();

    private Agent() {}

    static void run(Runnable task) {
        WORKER.execute(task);
    }

    private static SharedPreferences prefs(Context c) {
        return c.getSharedPreferences("app", Context.MODE_PRIVATE);
    }

    /** Подключён и владельцем не остановлен. */
    static boolean shouldRun(Context c) {
        SharedPreferences p = prefs(c);
        return p.getBoolean(PAIRED, false) && !p.getBoolean(STOPPED, false);
    }

    static void setPaired(Context c) {
        prefs(c).edit().putBoolean(PAIRED, true).putBoolean(STOPPED, false).commit();
    }

    /** commit, а не apply: процесс могут убить сразу после нажатия. */
    static void setStopped(Context c, boolean stopped) {
        prefs(c).edit().putBoolean(STOPPED, stopped).commit();
    }

    /** false: Android не разрешает запуск из фона. */
    static boolean startService(Context c) {
        try {
            c.startForegroundService(new Intent(c, AgentService.class));
            return true;
        } catch (IllegalStateException | SecurityException e) {
            Log.w(TAG, "служба не запущена", e);
            return false;
        }
    }

    static byte[] dir(Context c) {
        return bytes(c.getFilesDir().getAbsolutePath());
    }

    static byte[] bytes(String s) {
        return s.getBytes(StandardCharsets.UTF_8);
    }

    static String text(byte[] b) {
        return b == null ? "" : new String(b, StandardCharsets.UTF_8);
    }

    static byte[] info(Context c) {
        JSONObject o = new JSONObject();
        try {
            o.put("name", phoneName(c));
            o.put("android", Build.VERSION.RELEASE);
            o.put("app", version(c));
            o.put("storage", Environment.getExternalStorageDirectory().getAbsolutePath());
            JSONObject modules = new JSONObject();
            for (String name : new String[] {"phone", "files", "screen"}) {
                JSONObject m = new JSONObject();
                m.put("manifest", asset(c, name + "/manifest.json"));
                m.put("signature", asset(c, name + "/manifest.sig"));
                modules.put(name, m);
            }
            o.put("modules", modules);
        } catch (JSONException e) {
            Log.w(TAG, "сведения о телефоне", e);
        }
        return bytes(o.toString());
    }

    /** Имя из настроек телефона: Build.MODEL у Xiaomi это код вроде 23021RAAEG. */
    private static String phoneName(Context c) {
        String name = Settings.Global.getString(c.getContentResolver(), Settings.Global.DEVICE_NAME);
        if (name != null && !name.trim().isEmpty()) {
            return name;
        }
        return Build.MANUFACTURER + " " + Build.MODEL;
    }

    private static String version(Context c) {
        try {
            String v = c.getPackageManager().getPackageInfo(c.getPackageName(), 0).versionName;
            return v == null ? "" : v;
        } catch (android.content.pm.PackageManager.NameNotFoundException e) {
            return "";
        }
    }

    /** Подписи у пробной сборки нет, это не ошибка. */
    private static String asset(Context c, String name) {
        try (InputStream in = c.getAssets().open(name)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            for (int n; (n = in.read(buf)) > 0; ) {
                out.write(buf, 0, n);
            }
            return text(out.toByteArray());
        } catch (IOException e) {
            return "";
        }
    }

    /** Вызывать из потока {@link #run}. */
    static JSONObject state(Context c) {
        try {
            return new JSONObject(text(Native.state(dir(c))));
        } catch (JSONException e) {
            return new JSONObject();
        }
    }

    /** Строка состояния связи: одна и та же на экране и в уведомлении. */
    static int title(JSONObject state) {
        if (!state.optBoolean("paired")) {
            return R.string.state_none;
        }
        JSONObject link = state.optJSONObject("link");
        String now = link == null ? "" : link.optString("state");
        if (now.equals("failed")) {
            return R.string.state_failed;
        }
        if (!state.optBoolean("running")) {
            return R.string.state_stopped;
        }
        switch (now) {
            case "online":
                return R.string.state_online;
            case "offline":
                return R.string.state_offline;
            case "rejected":
                return R.string.state_rejected;
            default:
                return R.string.state_connecting;
        }
    }
}
