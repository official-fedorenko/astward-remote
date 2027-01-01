package tech.fedorenko.remote;

import android.Manifest;
import android.app.Activity;
import android.app.NotificationManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.os.PowerManager;
import android.provider.Settings;
import android.text.format.DateUtils;
import android.view.View;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.widget.Button;
import android.widget.EditText;
import android.widget.TextView;
import android.widget.Toast;
import java.util.Locale;
import org.json.JSONArray;
import org.json.JSONObject;

/** Единственный экран: подключение, состояние, настройки телефона и отчёт. */
public final class MainActivity extends Activity {
    private static final long REFRESH_MS = 2_000;
    private static final int MAX_EVENTS = 20;

    private final Handler main = new Handler(Looper.getMainLooper());
    /** Идёт подключение. Общее для всех экземпляров: экран могли пересоздать. */
    private static boolean isBusy;
    /** Владелец открыл форму, хотя телефон уже подключён. */
    private boolean wantsForm;
    private boolean isStarted;
    /** В APK вписано подключение: строка нужна только как запасной путь. */
    private static boolean hasSetup;
    /** Приложение уже само начинало подключение в этом процессе. */
    private static boolean isJoinTried;
    /** Начатое подключение ещё не закончилось: служба запустится, когда сервер примет телефон. */
    private static boolean isJoining;
    private boolean isPlaceAsked;

    private final Runnable refresh =
            new Runnable() {
                @Override
                public void run() {
                    main.postDelayed(this, REFRESH_MS);
                    load();
                }
            };

    @Override
    protected void onCreate(Bundle saved) {
        super.onCreate(saved);
        setContentView(R.layout.main);
        EditText line = findViewById(R.id.line);
        line.setOnEditorActionListener(
                (v, action, event) -> {
                    if (action == EditorInfo.IME_ACTION_DONE) {
                        connect();
                    }
                    return true;
                });
        click(R.id.connect, this::connect);
        click(
                R.id.again,
                () -> {
                    if (wantsForm) {
                        wantsForm = false;
                        showForm(false);
                    } else {
                        join();
                    }
                });
        click(R.id.join_again, this::join);
        click(
                R.id.join_line,
                () -> {
                    wantsForm = true;
                    showForm(true);
                    show(R.id.join, false);
                });
        click(R.id.battery, this::openBattery);
        click(R.id.autostart, this::openAutostart);
        click(R.id.notifications, this::openNotifications);
        click(R.id.allow_files, this::openFiles);
        click(R.id.allow_screen, this::openTouch);
        click(R.id.allow_notices, this::openNotices);
        click(R.id.allow_place, this::askPlace);
        click(R.id.allow_info, () -> openAppSettings(R.string.restricted_hint));
        if (Agent.shouldRun(this)) {
            startAgent();
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        main.post(refresh);
    }

    @Override
    protected void onPause() {
        main.removeCallbacks(refresh);
        super.onPause();
    }

    private void click(int id, Runnable action) {
        findViewById(id).setOnClickListener(v -> action.run());
    }

    private void show(int id, boolean visible) {
        findViewById(id).setVisibility(visible ? View.VISIBLE : View.GONE);
    }

    /** Пока видно поле со строкой, снимки экрана и карточка в недавних приложениях закрыты. */
    private void showForm(boolean visible) {
        if (visible) {
            getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        } else {
            getWindow().clearFlags(WindowManager.LayoutParams.FLAG_SECURE);
            this.<EditText>findViewById(R.id.line).setText("");
            show(R.id.problem, false);
        }
        show(R.id.form, visible);
    }

    private void connect() {
        EditText field = findViewById(R.id.line);
        String line = field.getText().toString().trim();
        if (isBusy) {
            return;
        }
        if (line.isEmpty()) {
            showProblem(getString(R.string.connect_empty));
            return;
        }
        setBusy(true);
        show(R.id.problem, false);
        Context app = getApplicationContext();
        Agent.run(
                () -> {
                    byte[] dir = Agent.dir(app);
                    byte[] info = Agent.info(app);
                    String problem = Agent.text(Native.connect(dir, info, Agent.bytes(line)));
                    if (problem.isEmpty()) {
                        Agent.setPaired(app);
                    }
                    main.post(() -> connected(problem));
                });
    }

    /** Подключение по настройкам из APK; ход виден в состоянии. */
    private void join() {
        isJoinTried = true;
        isJoining = true;
        Context app = getApplicationContext();
        Agent.run(
                () -> {
                    byte[] file = Agent.bytes(app.getPackageCodePath());
                    String r = Agent.text(Native.join(Agent.dir(app), Agent.info(app), file));
                    main.post(
                            () -> {
                                hasSetup = r.equals("1");
                                isJoining &= hasSetup;
                                // Настроек в файле нет: остаётся строка.
                                if (!hasSetup && !isDestroyed()) {
                                    wantsForm = true;
                                    showForm(true);
                                    if (!r.equals("0")) {
                                        showProblem(r);
                                    }
                                }
                                load();
                            });
                });
    }

    private void connected(String problem) {
        setBusy(false);
        if (!problem.isEmpty()) {
            showProblem(problem);
            return;
        }
        wantsForm = false;
        isJoining = false;
        showForm(false);
        if (Agent.shouldRun(this)) {
            startAgent();
        }
        askNotifications();
        load();
    }

    private void setBusy(boolean busy) {
        isBusy = busy;
        Button b = findViewById(R.id.connect);
        b.setEnabled(!busy);
        b.setText(busy ? R.string.connecting : R.string.connect);
        findViewById(R.id.line).setEnabled(!busy);
        // Конец подключения запускает агента и отменил бы нажатую тем временем остановку.
        findViewById(R.id.toggle).setEnabled(!busy);
        findViewById(R.id.again).setEnabled(!busy);
    }

    private void showProblem(String text) {
        this.<TextView>findViewById(R.id.problem).setText(text);
        show(R.id.problem, true);
    }

    private void startAgent() {
        // Раньше службы: если запустить её не дадут, задача попробует ещё раз.
        ReviveJob.schedule(this);
        if (!Agent.startService(this)) {
            toast(R.string.start_failed);
        }
    }

    private void toggle(boolean start) {
        if (isBusy) {
            return;
        }
        Agent.setStopped(this, !start);
        if (start) {
            startAgent();
        } else {
            ReviveJob.cancel(this);
            isJoining = false;
            Agent.run(Native::stop);
            stopService(new Intent(this, AgentService.class));
        }
        load();
    }

    private void askNotifications() {
        if (Build.VERSION.SDK_INT >= 33 && !areNotificationsOn()) {
            requestPermissions(new String[] {Manifest.permission.POST_NOTIFICATIONS}, 1);
        }
    }

    private boolean areNotificationsOn() {
        return getSystemService(NotificationManager.class).areNotificationsEnabled();
    }

    private boolean isUnlimited() {
        return getSystemService(PowerManager.class).isIgnoringBatteryOptimizations(getPackageName());
    }

    private static boolean isXiaomi() {
        String maker = Build.MANUFACTURER.toLowerCase(Locale.ROOT);
        return maker.contains("xiaomi") || maker.contains("redmi") || maker.contains("poco");
    }

    private void toast(int text) {
        Toast.makeText(this, text, Toast.LENGTH_LONG).show();
    }

    private boolean open(Intent intent) {
        try {
            startActivity(intent);
            return true;
        } catch (android.content.ActivityNotFoundException | SecurityException e) {
            return false;
        }
    }

    private Intent forApp(String action) {
        return new Intent(action, Uri.fromParts("package", getPackageName(), null));
    }

    /** Запасной путь для всех кнопок: сведения о приложении есть на любом телефоне. */
    private void openAppSettings(int hint) {
        boolean opened = open(forApp(Settings.ACTION_APPLICATION_DETAILS_SETTINGS));
        toast(opened ? hint : R.string.no_settings);
    }

    /** У Xiaomi свой запрет поверх системного: после первого нажатия кнопка ведёт к нему. */
    private void openBattery() {
        if (!isUnlimited()) {
            if (open(forApp(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS))
                    || open(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))) {
                return;
            }
        } else if (isXiaomi()) {
            Intent own =
                    new Intent()
                            .setComponent(
                                    new ComponentName(
                                            "com.miui.powerkeeper",
                                            "com.miui.powerkeeper.ui.HiddenAppsConfigActivity"))
                            .putExtra("package_name", getPackageName())
                            .putExtra("package_label", getString(R.string.app_name));
            if (open(own)) {
                return;
            }
        }
        openAppSettings(R.string.battery_hint);
    }

    private void openAutostart() {
        Intent list =
                new Intent()
                        .setComponent(
                                new ComponentName(
                                        "com.miui.securitycenter",
                                        "com.miui.permcenter.autostart"
                                                + ".AutoStartManagementActivity"));
        if (open(list) || open(new Intent("miui.intent.action.OP_AUTO_START"))) {
            toast(R.string.autostart_hint);
        } else {
            openAppSettings(R.string.autostart_hint);
        }
    }

    private void openNotifications() {
        Intent i = new Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS);
        if (!open(i.putExtra(Settings.EXTRA_APP_PACKAGE, getPackageName()))) {
            openAppSettings(R.string.notifications);
        }
    }

    private void openFiles() {
        if (Build.VERSION.SDK_INT < 30) {
            requestPermissions(
                    new String[] {
                        Manifest.permission.READ_EXTERNAL_STORAGE,
                        Manifest.permission.WRITE_EXTERNAL_STORAGE
                    },
                    2);
        } else if (!open(forApp(Settings.ACTION_MANAGE_APP_ALL_FILES_ACCESS_PERMISSION))
                && !open(new Intent(Settings.ACTION_MANAGE_ALL_FILES_ACCESS_PERMISSION))) {
            openAppSettings(R.string.allow_files);
        }
    }

    private void openTouch() {
        boolean opened = open(new Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS));
        toast(opened ? R.string.touch_hint : R.string.no_settings);
    }

    private void openNotices() {
        if (Build.VERSION.SDK_INT >= 30) {
            String name = new ComponentName(this, Notices.class).flattenToString();
            Intent own =
                    new Intent(Settings.ACTION_NOTIFICATION_LISTENER_DETAIL_SETTINGS)
                            .putExtra(Settings.EXTRA_NOTIFICATION_LISTENER_COMPONENT_NAME, name);
            if (open(own)) {
                return;
            }
        }
        boolean opened = open(new Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS));
        toast(opened ? R.string.notices_hint : R.string.no_settings);
    }

    /** Сначала обычное разрешение, вторым нажатием «всегда»: сразу оба Android не даёт. */
    private void askPlace() {
        boolean fine = Place.has(this, Manifest.permission.ACCESS_FINE_LOCATION);
        if (!fine && !Place.has(this, Manifest.permission.ACCESS_COARSE_LOCATION)) {
            if (isPlaceAsked) {
                // После двух отказов система молчит: остаются настройки.
                openAppSettings(R.string.place_hint);
                return;
            }
            isPlaceAsked = true;
            requestPermissions(
                    new String[] {
                        Manifest.permission.ACCESS_FINE_LOCATION,
                        Manifest.permission.ACCESS_COARSE_LOCATION
                    },
                    3);
        } else {
            openAppSettings(R.string.place_hint);
        }
    }

    /** Разрешённое остаётся видно, но нажимать его больше незачем. */
    private void allowed(int id, int name, boolean on) {
        Button b = findViewById(id);
        String text = getString(on ? R.string.allow_on : R.string.allow_off, getString(name));
        if (!b.getText().toString().equals(text)) {
            b.setText(text);
        }
        b.setEnabled(!on);
        b.setAlpha(on ? 0.6f : 1);
    }

    private void showAllowed() {
        boolean touch = TouchService.isOn();
        boolean notices = Notices.isOn();
        allowed(R.id.allow_files, R.string.allow_files, Tricks.hasFiles(this));
        allowed(R.id.allow_screen, R.string.allow_screen, touch);
        allowed(R.id.allow_notices, R.string.allow_notices, notices);
        allowed(R.id.allow_place, R.string.allow_place, Place.isAllowed(this));
        // «Ограниченные настройки» есть с Android 13 и касаются только этих двух.
        boolean restricted = Build.VERSION.SDK_INT >= 33 && (!touch || !notices);
        show(R.id.allow_restricted, restricted);
        show(R.id.allow_info, restricted);
    }

    private void load() {
        if (isBusy) {
            return;
        }
        Context app = getApplicationContext();
        Agent.run(
                () -> {
                    JSONObject state = Agent.state(app);
                    main.post(() -> show(state));
                });
    }

    private void show(JSONObject state) {
        if (isDestroyed() || isBusy) {
            return;
        }
        boolean paired = state.optBoolean("paired");
        isStarted = state.optBoolean("running");
        int title = Agent.title(state);
        TextView name = findViewById(R.id.state);
        name.setText(title);
        name.setTextColor(getColor(color(title)));
        String detail = detail(state, title);
        this.<TextView>findViewById(R.id.detail).setText(detail);
        show(R.id.detail, !detail.isEmpty());

        Button toggle = findViewById(R.id.toggle);
        toggle.setText(isStarted ? R.string.stop : R.string.start);
        toggle.setOnClickListener(v -> toggle(!isStarted));
        show(R.id.toggle, paired);
        show(R.id.again, paired && !isJoining);
        if (!paired && !isJoinTried) {
            join();
            return;
        }
        JSONObject join = state.optJSONObject("join");
        if (isJoining && join != null && !join.optBoolean("busy")) {
            isJoining = false;
            if (paired && join.optString("detail").isEmpty()) {
                // Служба нужна с этой минуты, и прежняя остановка больше не действует.
                Agent.setPaired(this);
                startAgent();
                askNotifications();
            }
        }
        showJoin(join);
        boolean form = wantsForm || (!paired && !hasSetup);
        if (form != (findViewById(R.id.form).getVisibility() == View.VISIBLE)) {
            showForm(form);
        }

        show(R.id.battery, isXiaomi() || !isUnlimited());
        show(R.id.autostart, isXiaomi());
        show(R.id.night_risk, !isUnlimited());
        show(R.id.night_xiaomi, isXiaomi());
        show(R.id.notifications, !areNotificationsOn());
        show(R.id.night, paired && (isXiaomi() || !isUnlimited() || !areNotificationsOn()));
        show(R.id.allow, paired);
        showAllowed();
        show(R.id.report, paired);
        if (paired) {
            showReport(state);
        }
    }

    private void showJoin(JSONObject join) {
        boolean busy = join != null && join.optBoolean("busy");
        String code = join == null ? "" : join.optString("code");
        String detail = join == null ? "" : join.optString("detail");
        show(R.id.join, !wantsForm && (busy || !detail.isEmpty()));
        this.<TextView>findViewById(R.id.join_title)
                .setText(
                        !code.isEmpty()
                                ? R.string.join_code
                                : busy ? R.string.state_connecting : R.string.join_failed);
        setText(R.id.join_pin, code);
        show(R.id.join_pin, !code.isEmpty());
        String text = detail.isEmpty() && !code.isEmpty() ? getString(R.string.join_help) : detail;
        setText(R.id.join_detail, text);
        show(R.id.join_detail, !text.isEmpty());
        show(R.id.join_again, !busy);
    }

    private static int color(int title) {
        if (title == R.string.state_online) {
            return R.color.good;
        }
        boolean bad =
                title == R.string.state_offline
                        || title == R.string.state_rejected
                        || title == R.string.state_failed;
        return bad ? R.color.bad : R.color.text;
    }

    private String detail(JSONObject state, int title) {
        String error = state.optString("error");
        JSONObject link = state.optJSONObject("link");
        if (!error.isEmpty() || link == null) {
            return error;
        }
        if (title == R.string.state_online) {
            return getString(R.string.since, time(link.optLong("since")));
        }
        if (title == R.string.state_stopped) {
            return getString(R.string.state_stopped_help);
        }
        if (title == R.string.state_rejected) {
            return link.optString("detail") + "\n" + getString(R.string.state_rejected_help);
        }
        boolean hasReason = title == R.string.state_offline || title == R.string.state_failed;
        return hasReason ? link.optString("detail") : "";
    }

    private String time(long unix) {
        int flags = DateUtils.FORMAT_SHOW_TIME;
        if (!DateUtils.isToday(unix * 1000)) {
            flags |= DateUtils.FORMAT_SHOW_DATE | DateUtils.FORMAT_ABBREV_MONTH;
        }
        return DateUtils.formatDateTime(this, unix * 1000, flags);
    }

    private String length(long s) {
        if (s < 60) {
            return getString(R.string.seconds, s);
        }
        if (s < 3600) {
            return getString(R.string.minutes, s / 60);
        }
        return getString(R.string.hours, s / 3600, s / 60 % 60);
    }

    private void showReport(JSONObject state) {
        JSONObject s = state.optJSONObject("summary");
        JSONArray events = state.optJSONArray("events");
        if (s == null || events == null || events.length() == 0) {
            return;
        }
        StringBuilder t = new StringBuilder();
        line(t, getString(R.string.report_from, time(s.optLong("from"))));
        String share = String.format(Locale.getDefault(), "%.1f", s.optDouble("online_pct", 0));
        line(t, getString(R.string.report_online, share));
        int breaks = s.optInt("breaks");
        line(
                t,
                breaks == 0
                        ? getString(R.string.report_no_breaks)
                        : getString(
                                R.string.report_breaks,
                                breaks,
                                length(s.optLong("longest_break_s"))));
        int restarts = s.optInt("restarts");
        line(
                t,
                restarts == 0
                        ? getString(R.string.report_no_restarts)
                        : getString(R.string.report_restarts, restarts));
        if (s.optInt("gaps") > 0) {
            String all = length(s.optLong("gaps_s"));
            line(t, getString(R.string.report_gaps, s.optInt("gaps"), all));
        }
        if (!s.isNull("battery_from") && !s.isNull("battery_to")) {
            int from = s.optInt("battery_from");
            line(t, getString(R.string.report_battery, from, s.optInt("battery_to")));
        }
        setText(R.id.summary, t);

        StringBuilder list = new StringBuilder();
        for (int i = events.length() - 1; i >= Math.max(0, events.length() - MAX_EVENTS); i--) {
            JSONObject e = events.optJSONObject(i);
            if (e != null) {
                line(list, time(e.optLong("t")) + "  " + event(e));
            }
        }
        setText(R.id.events, list);
    }

    private static void line(StringBuilder to, String text) {
        if (to.length() > 0) {
            to.append('\n');
        }
        to.append(text);
    }

    /** Одинаковый текст не ставится снова: иначе каждые 2 секунды слетало бы выделение. */
    private void setText(int id, CharSequence text) {
        TextView v = findViewById(id);
        if (!v.getText().toString().contentEquals(text)) {
            v.setText(text);
        }
    }

    private String event(JSONObject e) {
        switch (e.optString("e")) {
            case "start":
                boolean reboot = e.optBoolean("reboot");
                return getString(reboot ? R.string.event_reboot : R.string.event_start);
            case "stop":
                return getString(R.string.event_stop);
            case "online":
                return getString(R.string.event_online);
            case "offline":
                return getString(R.string.event_offline, e.optString("why"));
            case "battery":
                boolean charging = e.optBoolean("charging");
                return getString(
                        charging ? R.string.event_battery_charging : R.string.event_battery,
                        e.optInt("pct"));
            case "gap":
                return getString(R.string.event_gap, length(e.optLong("s")));
            default:
                return e.optString("e");
        }
    }
}
