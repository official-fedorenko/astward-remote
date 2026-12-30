package tech.fedorenko.remote;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Запуск после перезагрузки телефона и обновления приложения. */
public final class BootReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        String action = intent.getAction();
        boolean known =
                Intent.ACTION_BOOT_COMPLETED.equals(action)
                        || Intent.ACTION_MY_PACKAGE_REPLACED.equals(action);
        if (known && Agent.shouldRun(context)) {
            Agent.startService(context);
        }
    }
}
