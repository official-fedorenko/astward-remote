package tech.fedorenko.remote;

import android.app.Notification;
import android.os.Bundle;
import android.service.notification.NotificationListenerService;
import android.service.notification.StatusBarNotification;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Читает уведомления, когда просит панель. Сама ничего не запоминает. */
public final class Notices extends NotificationListenerService {
    private static final int MAX_TEXT = 1_000;
    private static volatile Notices current;

    static boolean isOn() {
        return current != null;
    }

    static Notices get() throws Refusal {
        Notices n = current;
        if (n == null) {
            throw Refusal.notAllowed("Уведомления");
        }
        return n;
    }

    @Override
    public void onListenerConnected() {
        current = this;
    }

    @Override
    public void onListenerDisconnected() {
        current = null;
    }

    @Override
    public void onDestroy() {
        current = null;
        super.onDestroy();
    }

    JSONObject list() throws JSONException {
        JSONArray all = new JSONArray();
        int size = 0;
        StatusBarNotification[] active = getActiveNotifications();
        boolean isCut = false;
        for (StatusBarNotification n : active == null ? new StatusBarNotification[0] : active) {
            Notification about = n.getNotification();
            boolean isSummary = (about.flags & Notification.FLAG_GROUP_SUMMARY) != 0;
            if (isSummary || n.getPackageName().equals(getPackageName())) {
                continue;
            }
            Bundle b = about.extras;
            CharSequence big = b.getCharSequence(Notification.EXTRA_BIG_TEXT);
            CharSequence text = big == null ? b.getCharSequence(Notification.EXTRA_TEXT) : big;
            JSONObject o =
                    new JSONObject()
                            .put("key", n.getKey())
                            .put("app", Tricks.label(this, n.getPackageName()))
                            .put("title", cut(b.getCharSequence(Notification.EXTRA_TITLE)))
                            .put("text", cut(text))
                            .put("at", n.getPostTime() / 1000)
                            .put("clearable", n.isClearable());
            size += Agent.bytes(o.toString()).length + 1;
            if (size > Tricks.MAX_LIST) {
                isCut = true;
                break;
            }
            all.put(o);
        }
        return new JSONObject().put("notifications", all).put("cut", isCut);
    }

    private static String cut(CharSequence s) {
        String text = s == null ? "" : s.toString();
        return text.length() <= MAX_TEXT ? text : text.substring(0, MAX_TEXT) + "…";
    }

    void dismiss(String key) {
        cancelNotification(key);
    }
}
