package tech.fedorenko.remote;

import android.content.Context;
import android.os.Handler;
import android.os.Looper;
import android.util.Log;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import org.json.JSONException;
import org.json.JSONObject;

/** Выполняет просьбы агента (docs/android.md, раздел 3): берёт из Rust и возвращает ответ. */
final class Hands {
    /** Картинка, касания и обычное действие идут одновременно, и место ищется долго. */
    private static final int COUNT = 4;

    private static final int WAIT_MS = 60_000;
    private static final Handler MAIN = new Handler(Looper.getMainLooper());
    private static boolean isStarted;

    /** Ответ: сведения и, если есть, картинка. */
    static final class Answer {
        final JSONObject ok;
        final byte[] blob;

        Answer(JSONObject ok, byte[] blob) {
            this.ok = ok;
            this.blob = blob;
        }
    }

    private Hands() {}

    /** Потоки живут до конца процесса: остановленный агент ничего не просит. */
    static synchronized void start(Context c) {
        if (isStarted) {
            return;
        }
        isStarted = true;
        Context app = c.getApplicationContext();
        for (int i = 0; i < COUNT; i++) {
            Thread t = new Thread(() -> work(app), "hands-" + i);
            t.setDaemon(true);
            t.start();
        }
    }

    private static void work(Context c) {
        while (true) {
            String ask = Agent.text(Native.next(WAIT_MS));
            if (!ask.isEmpty()) {
                answer(c, ask);
            }
        }
    }

    private static void answer(Context c, String text) {
        long id = -1;
        JSONObject reply = new JSONObject();
        byte[] blob = null;
        try {
            JSONObject ask = new JSONObject(text);
            id = ask.getLong("id");
            JSONObject args = ask.optJSONObject("args");
            try {
                Answer a = perform(c, ask.getString("do"), args == null ? new JSONObject() : args);
                reply.put("ok", a.ok);
                blob = a.blob;
            } catch (Refusal r) {
                fail(reply, r.code, r.getMessage());
            } catch (SecurityException e) {
                Log.w(Agent.TAG, "система запретила", e);
                fail(reply, "no_privilege", "Android это запретил");
            } catch (RuntimeException | OutOfMemoryError e) {
                Log.w(Agent.TAG, "просьба не выполнена", e);
                fail(reply, "internal", e.getClass().getSimpleName());
            }
        } catch (JSONException e) {
            Log.w(Agent.TAG, "непонятная просьба", e);
        }
        Native.reply(id, Agent.bytes(reply.toString()), blob);
    }

    private static void fail(JSONObject to, String code, String message) throws JSONException {
        to.put("fail", new JSONObject().put("code", code).put("message", message));
    }

    private static Answer perform(Context c, String what, JSONObject args)
            throws Refusal, JSONException {
        switch (what) {
            case "ready":
                TouchService.get();
                return done();
            case "screen":
                return new Answer(Screen.about(c), null);
            case "shot":
                return Screen.shot(TouchService.get(), args);
            case "watch":
                Screen.watch(c, args);
                return done();
            case "touch":
                TouchService.get().touch(args.getJSONArray("strokes"));
                return done();
            case "key":
                TouchService.get().key(args.getString("key"));
                return done();
            case "text":
                TouchService.get().type(args.getString("text"));
                return done();
            case "erase":
                TouchService.get().erase(args.getInt("count"));
                return done();
            case "notifications":
                return new Answer(Notices.get().list(), null);
            case "dismiss":
                Notices.get().dismiss(args.getString("key"));
                return done();
            case "locate":
                return new Answer(Place.find(c), null);
            default:
                return new Answer(Tricks.perform(c, what, args), null);
        }
    }

    private static Answer done() {
        return new Answer(new JSONObject(), null);
    }

    /** Часть вызовов Android понимает только из главного потока. */
    static <T> T onMain(Callable<T> f) throws Refusal {
        FutureTask<T> task = new FutureTask<>(f);
        MAIN.post(task);
        try {
            return task.get(5, TimeUnit.SECONDS);
        } catch (ExecutionException e) {
            if (e.getCause() instanceof Refusal) {
                throw (Refusal) e.getCause();
            }
            Log.w(Agent.TAG, "в главном потоке", e.getCause());
            throw new Refusal("internal", e.getCause().getClass().getSimpleName());
        } catch (InterruptedException | TimeoutException e) {
            task.cancel(false);
            throw new Refusal("timeout", "Телефон занят");
        }
    }
}
