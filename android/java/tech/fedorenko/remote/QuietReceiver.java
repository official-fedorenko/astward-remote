package tech.fedorenko.remote;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Нажатие на уведомление «Телефон ищут» прекращает звонок. */
public final class QuietReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        Tricks.quiet();
    }
}
