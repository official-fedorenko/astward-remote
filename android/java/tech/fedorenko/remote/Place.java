package tech.fedorenko.remote;

import android.Manifest;
import android.content.Context;
import android.content.pm.PackageManager;
import android.location.Location;
import android.location.LocationListener;
import android.location.LocationManager;
import android.os.Build;
import android.os.Bundle;
import android.os.Looper;
import android.os.SystemClock;
import java.util.List;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;
import org.json.JSONException;
import org.json.JSONObject;

/** Где телефон. Ищет, только когда спросили. */
final class Place {
    private static final long LIMIT_MS = 30_000;
    /** Точнее ждать незачем. */
    private static final float GOOD_M = 50;
    /** Если грубое место уже есть, точного ждём недолго. */
    private static final long ROUGH_MS = 12_000;

    private Place() {}

    static boolean isAllowed(Context c) {
        boolean fine = has(c, Manifest.permission.ACCESS_FINE_LOCATION);
        return (fine || has(c, Manifest.permission.ACCESS_COARSE_LOCATION))
                && (Build.VERSION.SDK_INT < 29
                        || has(c, Manifest.permission.ACCESS_BACKGROUND_LOCATION));
    }

    static boolean has(Context c, String permission) {
        return c.checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED;
    }

    static JSONObject find(Context c) throws Refusal, JSONException {
        if (!isAllowed(c)) {
            throw Refusal.notAllowed("Место на карте");
        }
        LocationManager m = c.getSystemService(LocationManager.class);
        List<String> providers = m.getProviders(true);
        providers.remove(LocationManager.PASSIVE_PROVIDER);
        if (providers.isEmpty()) {
            throw new Refusal("off", "На телефоне выключено определение места");
        }
        BlockingQueue<Location> found = new LinkedBlockingQueue<>();
        LocationListener listener = new Listener(found);
        Location best = null;
        try {
            for (String p : providers) {
                m.requestLocationUpdates(p, 0, 0, listener, Looper.getMainLooper());
            }
            long start = SystemClock.elapsedRealtime();
            while (best == null || best.getAccuracy() > GOOD_M) {
                long limit = best == null ? LIMIT_MS : ROUGH_MS;
                long left = start + limit - SystemClock.elapsedRealtime();
                Location next = left <= 0 ? null : found.poll(left, TimeUnit.MILLISECONDS);
                if (next == null) {
                    break;
                }
                if (best == null || next.getAccuracy() < best.getAccuracy()) {
                    best = next;
                }
            }
        } catch (InterruptedException e) {
            // Отдаём то, что успели узнать.
        } finally {
            m.removeUpdates(listener);
        }
        if (best != null) {
            providers.clear();
        }
        for (String p : providers) {
            Location last = m.getLastKnownLocation(p);
            if (last != null && (best == null || last.getTime() > best.getTime())) {
                best = last;
            }
        }
        if (best == null) {
            throw new Refusal("not_found", "Место определить не удалось");
        }
        long age = SystemClock.elapsedRealtimeNanos() - best.getElapsedRealtimeNanos();
        return new JSONObject()
                .put("latitude", best.getLatitude())
                .put("longitude", best.getLongitude())
                .put("accuracy_m", Math.round(best.getAccuracy()))
                .put("age_s", Math.max(0, age / 1_000_000_000L));
    }

    /** Все методы свои: до Android 11 у них не было тела по умолчанию. */
    private static final class Listener implements LocationListener {
        private final BlockingQueue<Location> to;

        Listener(BlockingQueue<Location> to) {
            this.to = to;
        }

        @Override
        public void onLocationChanged(Location l) {
            to.offer(l);
        }

        @Override
        @SuppressWarnings("deprecation")
        public void onStatusChanged(String provider, int status, Bundle extras) {}

        @Override
        public void onProviderEnabled(String provider) {}

        @Override
        public void onProviderDisabled(String provider) {}
    }
}
