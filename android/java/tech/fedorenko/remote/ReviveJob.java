package tech.fedorenko.remote;

import android.app.job.JobInfo;
import android.app.job.JobParameters;
import android.app.job.JobScheduler;
import android.app.job.JobService;
import android.content.ComponentName;
import android.content.Context;
import android.util.Log;

/**
 * Раз в 15 минут поднимает службу, если система её закрыла: START_STICKY не помогает, когда
 * startForeground из фона запрещён. Самой задаче запуск разрешён, только если с приложения сняты
 * ограничения батареи.
 */
public final class ReviveJob extends JobService {
    private static final int ID = 1;
    /** Чаще Android не позволяет. */
    private static final long PERIOD_MS = 15 * 60_000;

    static void schedule(Context c) {
        JobScheduler jobs = c.getSystemService(JobScheduler.class);
        // Повторная постановка начинала бы отсчёт заново.
        if (jobs.getPendingJob(ID) != null) {
            return;
        }
        JobInfo job =
                new JobInfo.Builder(ID, new ComponentName(c, ReviveJob.class))
                        .setPeriodic(PERIOD_MS)
                        .setPersisted(true)
                        .build();
        if (jobs.schedule(job) != JobScheduler.RESULT_SUCCESS) {
            Log.w(Agent.TAG, "периодическая проверка не поставлена");
        }
    }

    static void cancel(Context c) {
        c.getSystemService(JobScheduler.class).cancel(ID);
    }

    @Override
    public boolean onStartJob(JobParameters params) {
        if (Agent.shouldRun(this) && !AgentService.isForeground()) {
            Agent.startService(this);
        }
        return false;
    }

    @Override
    public boolean onStopJob(JobParameters params) {
        return false;
    }
}
