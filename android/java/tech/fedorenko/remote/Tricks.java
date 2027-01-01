package tech.fedorenko.remote;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.content.ActivityNotFoundException;
import android.content.ClipData;
import android.content.ClipboardManager;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.hardware.camera2.CameraAccessException;
import android.hardware.camera2.CameraCharacteristics;
import android.hardware.camera2.CameraManager;
import android.media.AudioAttributes;
import android.media.AudioManager;
import android.media.MediaPlayer;
import android.media.RingtoneManager;
import android.net.Uri;
import android.os.Build;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.StatFs;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.view.KeyEvent;
import java.io.IOException;
import java.util.Locale;
import java.util.TreeMap;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Действия модуля phone, которым не нужна отдельная служба. */
final class Tricks {
    /** Ответ задачи целиком не больше 32 КиБ. */
    static final int MAX_LIST = 28 * 1024;

    private static final String CHANNEL = "panel";
    private static final int RING_NOTICE = 2;
    private static final int MESSAGE_NOTICE = 3;
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static final Runnable QUIET = Tricks::quiet;

    /** Звонок «Найти телефон». Только в главном потоке. */
    private static MediaPlayer ringing;

    private static int volumeBefore;
    private static Context ringContext;

    private Tricks() {}

    static JSONObject perform(Context c, String what, JSONObject args)
            throws Refusal, JSONException {
        switch (what) {
            case "more":
                return more(c);
            case "files":
                return new JSONObject().put("allowed", hasFiles(c));
            case "apps":
                return apps(c);
            case "open":
                open(c, args.getString("package"));
                break;
            case "link":
                link(c, args.getString("url"));
                break;
            case "ring":
                int s = Math.max(5, Math.min(120, args.optInt("seconds", 30)));
                Hands.onMain(
                        () -> {
                            ring(c, s);
                            return null;
                        });
                break;
            case "quiet":
                Hands.onMain(
                        () -> {
                            quiet();
                            return null;
                        });
                break;
            case "message":
                message(c, args.getString("text"));
                break;
            case "clipboard":
                ClipData clip = ClipData.newPlainText("Astward Remote", args.getString("text"));
                Hands.onMain(
                        () -> {
                            c.getSystemService(ClipboardManager.class).setPrimaryClip(clip);
                            return null;
                        });
                break;
            case "torch":
                torch(c, args.getBoolean("on"));
                break;
            case "volume":
                volume(c, args.getString("stream"), args.getInt("percent"));
                break;
            case "media":
                media(c, args.getString("key"));
                break;
            default:
                throw new Refusal("unknown_action", what);
        }
        return new JSONObject();
    }

    static boolean hasFiles(Context c) {
        return Build.VERSION.SDK_INT >= 30
                ? Environment.isExternalStorageManager()
                : Place.has(c, android.Manifest.permission.WRITE_EXTERNAL_STORAGE);
    }

    private static JSONObject more(Context c) throws JSONException {
        StatFs disk = new StatFs(Environment.getDataDirectory().getPath());
        JSONObject allowed =
                new JSONObject()
                        .put("files", hasFiles(c))
                        .put("screen", TouchService.isOn())
                        .put("notifications", Notices.isOn())
                        .put("location", Place.isAllowed(c));
        return new JSONObject()
                .put("model", Build.MANUFACTURER + " " + Build.MODEL)
                .put("screen_on", Screen.isOn(c))
                .put("locked", Screen.isLocked(c))
                .put("storage_free", disk.getAvailableBytes())
                .put("storage_total", disk.getTotalBytes())
                .put("allowed", allowed);
    }

    static String label(Context c, String name) {
        PackageManager m = c.getPackageManager();
        try {
            return m.getApplicationLabel(m.getApplicationInfo(name, 0)).toString();
        } catch (PackageManager.NameNotFoundException e) {
            return name;
        }
    }

    private static JSONObject apps(Context c) throws JSONException {
        PackageManager m = c.getPackageManager();
        Intent main = new Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER);
        TreeMap<String, String> all = new TreeMap<>();
        for (ResolveInfo r : m.queryIntentActivities(main, 0)) {
            String name = r.activityInfo.packageName;
            // Имя пакета в ключе: у разных программ бывает одно название.
            String label = r.activityInfo.applicationInfo.loadLabel(m).toString();
            all.put(label.toLowerCase(Locale.getDefault()) + '\n' + name, label);
        }
        JSONArray list = new JSONArray();
        int size = 0;
        boolean isCut = false;
        for (TreeMap.Entry<String, String> e : all.entrySet()) {
            String name = e.getKey().substring(e.getKey().lastIndexOf('\n') + 1);
            JSONObject o = new JSONObject().put("package", name).put("name", e.getValue());
            size += Agent.bytes(o.toString()).length + 1;
            if (size > MAX_LIST) {
                isCut = true;
                break;
            }
            list.put(o);
        }
        return new JSONObject().put("apps", list).put("cut", isCut);
    }

    private static void open(Context c, String name) throws Refusal {
        Intent i = c.getPackageManager().getLaunchIntentForPackage(name);
        if (i == null) {
            throw new Refusal("not_found", "Такой программы на телефоне нет");
        }
        launch(i, name);
    }

    private static void link(Context c, String url) throws Refusal {
        Uri uri = Uri.parse(url);
        String scheme = uri.getScheme() == null ? "" : uri.getScheme().toLowerCase(Locale.ROOT);
        if (!scheme.equals("http") && !scheme.equals("https")) {
            throw new Refusal("bad_args", "url: нужен адрес http или https");
        }
        Intent i = new Intent(Intent.ACTION_VIEW, uri);
        ResolveInfo who =
                c.getPackageManager().resolveActivity(i, PackageManager.MATCH_DEFAULT_ONLY);
        launch(i, who == null ? "" : who.activityInfo.packageName);
    }

    /** Открывать окна из фона Android даёт только службе специальных возможностей. */
    private static void launch(Intent i, String name) throws Refusal {
        TouchService from = TouchService.get();
        if (!Screen.isOn(from)) {
            Screen.wake(from);
        }
        try {
            from.startActivity(i.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } catch (ActivityNotFoundException e) {
            throw new Refusal("not_found", "На телефоне нечем это открыть");
        }
        // «android» это окно выбора программы: что выберут, неизвестно.
        if (name.isEmpty() || name.equals("android")) {
            return;
        }
        for (int n = 0; n < 30; n++) {
            if (name.equals(from.front())) {
                return;
            }
            try {
                Thread.sleep(100);
            } catch (InterruptedException e) {
                break;
            }
        }
        if (Screen.isLocked(from)) {
            throw new Refusal("locked", "Телефон заблокирован: откроется, когда его разблокируют");
        }
        throw new Refusal(
                "not_opened",
                "Не видно, чтобы открылось. На Xiaomi разрешите приложению Astward Remote"
                        + " «Отображать всплывающие окна в фоновом режиме»");
    }

    private static PendingIntent quietButton(Context c) {
        return PendingIntent.getBroadcast(
                c, 0, new Intent(c, QuietReceiver.class), PendingIntent.FLAG_IMMUTABLE);
    }

    private static Notification.Builder notice(Context c) {
        NotificationChannel channel =
                new NotificationChannel(
                        CHANNEL,
                        c.getString(R.string.channel_panel),
                        NotificationManager.IMPORTANCE_HIGH);
        c.getSystemService(NotificationManager.class).createNotificationChannel(channel);
        return new Notification.Builder(c, CHANNEL)
                .setSmallIcon(R.drawable.ic_status)
                .setColor(c.getColor(R.color.icon))
                .setAutoCancel(true);
    }

    /** Мелодию могли не выбрать или удалить, поэтому пробуются все по очереди. */
    private static MediaPlayer player(Context c) throws Refusal {
        int[] kinds = {
            RingtoneManager.TYPE_ALARM,
            RingtoneManager.TYPE_RINGTONE,
            RingtoneManager.TYPE_NOTIFICATION
        };
        for (int kind : kinds) {
            MediaPlayer p = new MediaPlayer();
            try {
                p.setAudioAttributes(
                        new AudioAttributes.Builder()
                                .setUsage(AudioAttributes.USAGE_ALARM)
                                .build());
                p.setDataSource(c, RingtoneManager.getDefaultUri(kind));
                p.setLooping(true);
                p.prepare();
                p.start();
                return p;
            } catch (IOException | RuntimeException e) {
                p.release();
            }
        }
        throw new Refusal("not_found", "На телефоне не играет ни одна мелодия");
    }

    private static void ring(Context c, int seconds) throws Refusal {
        quiet();
        MediaPlayer p = player(c);
        AudioManager audio = c.getSystemService(AudioManager.class);
        int before = audio.getStreamVolume(AudioManager.STREAM_ALARM);
        ringing = p;
        ringContext = c;
        volumeBefore = before;
        MAIN.postDelayed(QUIET, seconds * 1000L);
        try {
            int max = audio.getStreamMaxVolume(AudioManager.STREAM_ALARM);
            audio.setStreamVolume(AudioManager.STREAM_ALARM, max, 0);
        } catch (SecurityException e) {
            // «Не беспокоить»: звучит с прежней громкостью.
        }
        long[] beat = {0, 600, 400};
        c.getSystemService(Vibrator.class).vibrate(VibrationEffect.createWaveform(beat, 0));
        Notification n =
                notice(c)
                        .setContentTitle(c.getString(R.string.ring_title))
                        .setContentText(c.getString(R.string.ring_text))
                        .setContentIntent(quietButton(c))
                        .setDeleteIntent(quietButton(c))
                        .setVisibility(Notification.VISIBILITY_PUBLIC)
                        .build();
        c.getSystemService(NotificationManager.class).notify(RING_NOTICE, n);
    }

    /** Из главного потока. */
    static void quiet() {
        MAIN.removeCallbacks(QUIET);
        if (ringing == null) {
            return;
        }
        ringing.release();
        ringing = null;
        ringContext.getSystemService(Vibrator.class).cancel();
        try {
            ringContext
                    .getSystemService(AudioManager.class)
                    .setStreamVolume(AudioManager.STREAM_ALARM, volumeBefore, 0);
        } catch (SecurityException e) {
            // Не дали поднять, не дадут и вернуть: она прежняя.
        }
        ringContext.getSystemService(NotificationManager.class).cancel(RING_NOTICE);
    }

    private static void message(Context c, String text) throws Refusal {
        NotificationManager m = c.getSystemService(NotificationManager.class);
        if (!m.areNotificationsEnabled()) {
            throw Refusal.notAllowed("Включить уведомление");
        }
        Notification n =
                notice(c)
                        .setContentTitle(c.getString(R.string.message_title))
                        .setContentText(text)
                        .setStyle(new Notification.BigTextStyle().bigText(text))
                        .build();
        m.notify(MESSAGE_NOTICE, n);
    }

    private static void torch(Context c, boolean on) throws Refusal {
        CameraManager m = c.getSystemService(CameraManager.class);
        try {
            for (String id : m.getCameraIdList()) {
                Boolean has =
                        m.getCameraCharacteristics(id)
                                .get(CameraCharacteristics.FLASH_INFO_AVAILABLE);
                if (Boolean.TRUE.equals(has)) {
                    m.setTorchMode(id, on);
                    return;
                }
            }
        } catch (CameraAccessException e) {
            throw new Refusal("internal", "Фонарик занят камерой");
        }
        throw new Refusal("not_found", "На телефоне нет фонарика");
    }

    private static void volume(Context c, String stream, int percent) throws Refusal {
        int kind;
        switch (stream) {
            case "media":
                kind = AudioManager.STREAM_MUSIC;
                break;
            case "ring":
                kind = AudioManager.STREAM_RING;
                break;
            case "alarm":
                kind = AudioManager.STREAM_ALARM;
                break;
            case "notification":
                kind = AudioManager.STREAM_NOTIFICATION;
                break;
            default:
                throw new Refusal("bad_args", "stream");
        }
        if (percent < 0 || percent > 100) {
            throw new Refusal("bad_args", "percent: от 0 до 100");
        }
        AudioManager m = c.getSystemService(AudioManager.class);
        int max = m.getStreamMaxVolume(kind);
        int min = Build.VERSION.SDK_INT >= 28 ? m.getStreamMinVolume(kind) : 0;
        try {
            m.setStreamVolume(kind, Math.max(min, Math.round(max * percent / 100f)), 0);
        } catch (SecurityException e) {
            throw new Refusal("no_privilege", "Телефон в режиме «Не беспокоить»");
        }
    }

    private static void media(Context c, String key) throws Refusal {
        int code;
        switch (key) {
            case "toggle":
                code = KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE;
                break;
            case "next":
                code = KeyEvent.KEYCODE_MEDIA_NEXT;
                break;
            case "previous":
                code = KeyEvent.KEYCODE_MEDIA_PREVIOUS;
                break;
            default:
                throw new Refusal("bad_args", "key");
        }
        AudioManager m = c.getSystemService(AudioManager.class);
        m.dispatchMediaKeyEvent(new KeyEvent(KeyEvent.ACTION_DOWN, code));
        m.dispatchMediaKeyEvent(new KeyEvent(KeyEvent.ACTION_UP, code));
    }
}
