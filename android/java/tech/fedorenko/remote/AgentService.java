package tech.fedorenko.remote;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.pm.ServiceInfo;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.wifi.WifiManager;
import android.os.BatteryManager;
import android.os.Build;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.PowerManager;
import android.util.Log;
import org.json.JSONException;
import org.json.JSONObject;

/** Держит процесс живым, пока агент на связи, и сообщает ему то, чего из Rust не узнать. */
public final class AgentService extends Service {
    private static final String CHANNEL = "link";
    private static final int NOTIFICATION = 1;
    private static final long TICK_MS = 60_000;

    private final Handler main = new Handler(Looper.getMainLooper());
    private PowerManager.WakeLock wakeLock;
    private WifiManager.WifiLock wifiLock;
    /** Видна ли служба системе. Меняется и читается только в главном потоке. */
    private static boolean isForeground;
    private boolean isListening;
    /** Меняется только в главном потоке. */
    private String network = "none";
    private int shown = R.string.state_connecting;
    /** Работающая служба. Только в главном потоке. */
    private static AgentService current;
    /** Строка о том, что на экран смотрят, или 0. */
    private static int watched;

    private final Runnable tick =
            new Runnable() {
                @Override
                public void run() {
                    main.postDelayed(this, TICK_MS);
                    if (!isForeground) {
                        // Систему могли успеть уговорить: например, владелец снял ограничения.
                        goForeground();
                    }
                    // Работающему агенту это безразлично, а неудачный запуск повторится.
                    startAgent();
                    tell();
                    refresh();
                }
            };

    private final Runnable refresh = this::refresh;

    private final BroadcastReceiver power =
            new BroadcastReceiver() {
                @Override
                public void onReceive(Context context, Intent intent) {
                    tell();
                }
            };

    private final ConnectivityManager.NetworkCallback networks =
            new ConnectivityManager.NetworkCallback() {
                @Override
                public void onAvailable(Network n) {
                    changed();
                }

                @Override
                public void onLost(Network n) {
                    setNetwork("none");
                    changed();
                }

                /** Приходит и при каждом изменении уровня сигнала. */
                @Override
                public void onCapabilitiesChanged(Network n, NetworkCapabilities c) {
                    setNetwork(kind(c));
                }

                @Override
                public void onBlockedStatusChanged(Network n, boolean blocked) {
                    if (!blocked) {
                        changed();
                    }
                }
            };

    static boolean isForeground() {
        return isForeground;
    }

    /** Из любого потока. */
    static void setWatched(int text) {
        new Handler(Looper.getMainLooper())
                .post(
                        () -> {
                            boolean isNew = watched != text;
                            watched = text;
                            if (isNew && current != null && isForeground) {
                                current.publish();
                            }
                        });
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public void onCreate() {
        super.onCreate();
        current = this;
        NotificationChannel channel =
                new NotificationChannel(
                        CHANNEL, getString(R.string.channel), NotificationManager.IMPORTANCE_LOW);
        channel.setShowBadge(false);
        getSystemService(NotificationManager.class).createNotificationChannel(channel);
    }

    /** intent равен null, когда система перезапустила службу сама (START_STICKY). */
    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        // Сначала это, даже перед остановкой: за молчание после startForegroundService убивают.
        goForeground();
        if (!Agent.shouldRun(this)) {
            leave();
            return START_NOT_STICKY;
        }
        listen();
        ReviveJob.schedule(this);
        main.removeCallbacks(tick);
        main.post(tick);
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        main.removeCallbacksAndMessages(null);
        isForeground = false;
        current = null;
        if (isListening) {
            isListening = false;
            unregisterReceiver(power);
            getSystemService(ConnectivityManager.class).unregisterNetworkCallback(networks);
        }
        if (wakeLock != null && wakeLock.isHeld()) {
            wakeLock.release();
        }
        if (wifiLock != null && wifiLock.isHeld()) {
            wifiLock.release();
        }
        super.onDestroy();
    }

    /** У specialUse предела времени нет, но промолчавшую службу система завершит с ошибкой. */
    @Override
    public void onTimeout(int startId) {
        leave();
    }

    @Override
    public void onTimeout(int startId, int type) {
        leave();
    }

    private void startAgent() {
        Agent.run(
                () -> {
                    // Проверка здесь, а не при постановке в очередь: владелец мог уже нажать
                    // «Остановить», и агент не должен подняться снова.
                    if (!Agent.shouldRun(this)) {
                        return;
                    }
                    String problem = Agent.text(Native.start(Agent.dir(this), Agent.info(this)));
                    if (!problem.isEmpty()) {
                        Log.w(Agent.TAG, problem);
                    }
                    Hands.start(this);
                });
    }

    private void leave() {
        stopForeground(STOP_FOREGROUND_REMOVE);
        isForeground = false;
        stopSelf();
    }

    private void goForeground() {
        Notification n = notification(shown);
        try {
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(NOTIFICATION, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE);
            } else {
                startForeground(NOTIFICATION, n);
            }
            isForeground = true;
        } catch (IllegalStateException | SecurityException e) {
            // ForegroundServiceStartNotAllowedException: система подняла службу из фона сама.
            // Работаем так, пока не закроют, и каждую минуту пробуем снова.
            Log.w(Agent.TAG, "служба без уведомления", e);
        }
    }

    @SuppressWarnings("deprecation")
    private void listen() {
        if (wakeLock == null) {
            wakeLock =
                    getSystemService(PowerManager.class)
                            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "AstwardRemote:link");
            wakeLock.setReferenceCounted(false);
            // С Android 14 этот вид действует только при включённом экране, раньше и во сне.
            wifiLock =
                    getApplicationContext()
                            .getSystemService(WifiManager.class)
                            .createWifiLock(
                                    WifiManager.WIFI_MODE_FULL_HIGH_PERF, "AstwardRemote:link");
            wifiLock.setReferenceCounted(false);
        }
        wakeLock.acquire();
        wifiLock.acquire();
        if (isListening) {
            return;
        }
        isListening = true;
        IntentFilter filter = new IntentFilter(Intent.ACTION_POWER_CONNECTED);
        filter.addAction(Intent.ACTION_POWER_DISCONNECTED);
        registerReceiver(power, filter);
        getSystemService(ConnectivityManager.class).registerDefaultNetworkCallback(networks, main);
    }

    private static String kind(NetworkCapabilities c) {
        if (c.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) {
            return "wifi";
        }
        if (c.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR)) {
            return "cell";
        }
        return c.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) ? "ethernet" : "other";
    }

    private void setNetwork(String kind) {
        if (!kind.equals(network)) {
            network = kind;
            tell();
        }
    }

    private void changed() {
        Agent.run(Native::network);
        // Уведомление должно догнать новое состояние раньше, чем через минуту.
        main.removeCallbacks(refresh);
        main.postDelayed(refresh, 3_000);
        main.postDelayed(refresh, 15_000);
    }

    /** Заряд хранит система: приёмник для него не нужен. */
    private void tell() {
        Intent b = registerReceiver(null, new IntentFilter(Intent.ACTION_BATTERY_CHANGED));
        JSONObject o = new JSONObject();
        try {
            o.put("network", network);
            if (b != null) {
                int level = b.getIntExtra(BatteryManager.EXTRA_LEVEL, -1);
                int scale = b.getIntExtra(BatteryManager.EXTRA_SCALE, -1);
                if (level >= 0 && scale > 0) {
                    o.put("battery", Math.min(100, level * 100 / scale));
                }
                int heat = b.getIntExtra(BatteryManager.EXTRA_TEMPERATURE, Integer.MIN_VALUE);
                if (heat != Integer.MIN_VALUE) {
                    o.put("temperature", heat / 10.0);
                }
                o.put("charging", b.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0);
            }
        } catch (JSONException e) {
            return;
        }
        byte[] json = Agent.bytes(o.toString());
        Agent.run(() -> Native.facts(json));
    }

    private void refresh() {
        Agent.run(
                () -> {
                    int title = Agent.title(Agent.state(this));
                    main.post(() -> show(title));
                });
    }

    private void show(int title) {
        if (title != shown && isForeground) {
            shown = title;
            publish();
        }
    }

    private void publish() {
        getSystemService(NotificationManager.class).notify(NOTIFICATION, notification(shown));
    }

    private Notification notification(int title) {
        PendingIntent open =
                PendingIntent.getActivity(
                        this,
                        0,
                        new Intent(this, MainActivity.class),
                        PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification.Builder b =
                new Notification.Builder(this, CHANNEL)
                        .setSmallIcon(R.drawable.ic_status)
                        .setColor(getColor(R.color.icon))
                        .setContentTitle(getString(title))
                        .setContentIntent(open)
                        .setOngoing(true)
                        .setShowWhen(false);
        if (watched != 0) {
            b.setContentText(getString(watched));
        }
        if (Build.VERSION.SDK_INT >= 31) {
            b.setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE);
        }
        return b.build();
    }
}
