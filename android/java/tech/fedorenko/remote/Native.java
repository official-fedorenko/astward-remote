package tech.fedorenko.remote;

/** Мост к crates/android. Вызовы могут ждать секунды: только из потока {@link Agent#run}. */
final class Native {
    static {
        System.loadLibrary("homectl_android");
    }

    private Native() {}

    /** Пусто или причина отказа. */
    static native byte[] start(byte[] dir, byte[] info);

    static native byte[] connect(byte[] dir, byte[] info, byte[] line);

    /** Подключение по настройкам из самого APK: "1" началось, "0" настроек нет, иначе причина. */
    static native byte[] join(byte[] dir, byte[] info, byte[] apk);

    /** Остановка по воле владельца: в отчёте она не считается падением. */
    static native void stop();

    static native void facts(byte[] json);

    static native void network();

    static native byte[] state(byte[] dir);
}
