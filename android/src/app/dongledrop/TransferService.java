package app.dongledrop;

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
import android.os.IBinder;
import android.os.PowerManager;
import android.util.Log;

import java.util.concurrent.atomic.AtomicInteger;

/**
 * Keeps an AirDrop transfer going while the app is in the background or the screen is off.
 *
 * The transfer still runs where Engine starts it (the engine's process and the thread that reads
 * it). While this service is in the foreground, Android neither freezes nor kills the app's
 * process, or the engine it started; its partial wake lock keeps the CPU awake, which the radio's
 * 16 ms AWDL slots need even when nothing is being sent. Its notification says how the transfer
 * goes and has a Stop button.
 *
 * Type connectedDevice: it drives the USB Wi-Fi adapter, which the user allowed the app to use
 * (UsbManager.requestPermission is one of that type's prerequisites).
 */
public class TransferService extends Service {
    private static final String TAG = "TransferService";
    private static final String CHANNEL = "transfers";
    private static final String CHANNEL_RESULTS = "results";
    private static final String CHANNEL_REQUESTS = "requests";
    private static final int ONGOING = 1, OFFER = 2;
    private static final String ACTION_STOP = "app.dongledrop.STOP_TRANSFER";
    /** A wake lock never outlasts this, should the service somehow not be stopped. */
    private static final long WAKE_MAX_MS = 6 * 60 * 60 * 1000L;
    /** For show: a bar that just moves (no figure yet), or no bar at all (nothing to show). */
    static final int MOVING = TransferStatus.MOVING, NO_BAR = TransferStatus.NO_BAR;

    private static volatile String title = "AirDrop";
    private static volatile String text = "";
    /** 0 to 100, MOVING or NO_BAR. */
    private static volatile int percent = MOVING;
    private static volatile boolean running;
    /**
     * Asked for, but not in the foreground yet; and to stop once it is. Stopping it before then
     * crashes the app: Android holds it to the promise that startForegroundService makes. Both
     * are the UI thread's.
     */
    private static boolean starting, stopOnceStarted;
    /** Which start the service now runs for: a window's stop for an older one leaves it be. */
    private static final AtomicInteger starts = new AtomicInteger();
    private static final AtomicInteger results = new AtomicInteger(100);
    /** The request the notification asks about, if it is up; the UI thread's. */
    private static String offered;

    private PowerManager.WakeLock wake;

    private final BroadcastReceiver stopper = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            Engine.get(c).stop();
        }
    };

    /**
     * Starts the service for a transfer, after the user allowed the app to use the adapter (the
     * prerequisite of its type) and while the app is in the foreground (Android doesn't let a
     * background app start one), from the UI thread. Returns what to pass to stop, or 0 if Android refused.
     */
    static int start(Context c, String what) {
        channels(c);
        title = what;
        text = "Starting the radio...";
        percent = MOVING;
        int token = starts.incrementAndGet();
        try {
            c.startForegroundService(new Intent(c, TransferService.class));
            starting = true;
            stopOnceStarted = false;
            return token;
        } catch (RuntimeException e) {
            Log.w(TAG, "can't start", e);
            return 0;
        }
    }

    static boolean isRunning() {
        return running;
    }

    /** What the notification says now, and how far along the bar is (0 to 100, MOVING or NO_BAR). */
    static void show(Context c, String heading, String now, int pct) {
        title = heading;
        text = now;
        percent = pct;
        if (!running) return;
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        try {
            nm.notify(ONGOING, build(c));
        } catch (RuntimeException e) {
            Log.w(TAG, "can't update", e);
        }
    }

    /** Stops the service, unless another start came after token's. From the UI thread. */
    static void stop(Context c, int token) {
        if (token == 0 || token != starts.get()) return;
        if (starting) {
            stopOnceStarted = true;
            return;
        }
        running = false;
        c.stopService(new Intent(c, TransferService.class));
    }

    /** A notification that stays after the transfer: what came of it. */
    static void result(Context c, String what, String detail) {
        channels(c);
        Notification n = new Notification.Builder(c, CHANNEL_RESULTS)
                .setSmallIcon(R.drawable.ic_notify)
                .setContentTitle(what)
                .setContentText(detail)
                .setStyle(new Notification.BigTextStyle().bigText(detail))
                .setContentIntent(openApp(c))
                .setAutoCancel(true)
                .build();
        try {
            c.getSystemService(NotificationManager.class).notify(results.getAndIncrement(), n);
        } catch (RuntimeException e) {
            Log.w(TAG, "can't post the result", e);
        }
    }

    /**
     * Asks the person about a request, if that is what now says, with Accept and Decline; else
     * takes the question away. From the UI thread.
     */
    static void offer(Context c, TransferStatus.Now now) {
        String id = now == null ? null : now.request;
        if (id == null ? offered == null : id.equals(offered)) return;
        offered = id;
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        try {
            if (id == null) {
                nm.cancel(OFFER);
                return;
            }
            channels(c);
            String text = now.caution.isEmpty() ? now.detail : now.caution + "\n" + now.detail;
            Notification.Builder b = new Notification.Builder(c, CHANNEL_REQUESTS)
                    .setSmallIcon(R.drawable.ic_notify)
                    .setContentTitle(now.heading)
                    .setContentText(text.replace('\n', ' '))
                    .setStyle(new Notification.BigTextStyle().bigText(text))
                    .setContentIntent(openApp(c))
                    .setCategory(Notification.CATEGORY_MESSAGE)
                    .addAction(answer(c, "Decline", id, false));
            if (now.fits) b.addAction(answer(c, "Accept", id, true));
            nm.notify(OFFER, b.build());
        } catch (RuntimeException e) {
            Log.w(TAG, "can't ask", e);
        }
    }

    private static Notification.Action answer(Context c, String label, String request, boolean accept) {
        Intent i = new Intent(Engine.ACTION_ANSWER).setPackage(c.getPackageName())
                .putExtra(Engine.REQUEST, request).putExtra(Engine.ACCEPT, accept);
        return new Notification.Action.Builder(null, label, PendingIntent.getBroadcast(c, accept ? 3 : 2, i,
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT)).build();
    }

    private static void channels(Context c) {
        NotificationManager nm = c.getSystemService(NotificationManager.class);
        NotificationChannel ongoing = new NotificationChannel(CHANNEL, "AirDrop transfers", NotificationManager.IMPORTANCE_LOW);
        ongoing.setDescription("Shows a transfer while it runs, so it keeps going in the background.");
        nm.createNotificationChannel(ongoing);
        NotificationChannel done = new NotificationChannel(CHANNEL_RESULTS, "AirDrop results", NotificationManager.IMPORTANCE_DEFAULT);
        done.setDescription("Says when a file was sent or received, or a transfer failed.");
        nm.createNotificationChannel(done);
        NotificationChannel ask = new NotificationChannel(CHANNEL_REQUESTS, "AirDrop requests", NotificationManager.IMPORTANCE_HIGH);
        ask.setDescription("Asks whether to accept what someone sends you.");
        nm.createNotificationChannel(ask);
    }

    private static PendingIntent openApp(Context c) {
        // What the launcher sends: brings the app's window back as it was.
        Intent i = new Intent(c, MainActivity.class)
                .setAction(Intent.ACTION_MAIN)
                .addCategory(Intent.CATEGORY_LAUNCHER)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        return PendingIntent.getActivity(c, 0, i, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
    }

    private static Notification build(Context c) {
        PendingIntent stop = PendingIntent.getBroadcast(c, 1,
                new Intent(ACTION_STOP).setPackage(c.getPackageName()),
                PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        Notification.Builder b = new Notification.Builder(c, CHANNEL)
                .setSmallIcon(R.drawable.ic_notify)
                .setContentTitle(title)
                .setContentText(text)
                .setContentIntent(openApp(c))
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setCategory(Notification.CATEGORY_PROGRESS)
                .setForegroundServiceBehavior(Notification.FOREGROUND_SERVICE_IMMEDIATE)
                .addAction(new Notification.Action.Builder(null, "Stop", stop).build());
        int p = percent;
        if (p >= 0) b.setProgress(100, Math.min(p, 100), false);
        else if (p == MOVING) b.setProgress(0, 0, true);
        return b.build();
    }

    @Override
    public void onCreate() {
        super.onCreate();
        registerReceiver(stopper, new IntentFilter(ACTION_STOP), Context.RECEIVER_NOT_EXPORTED);
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        try {
            startForeground(ONGOING, build(this), ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
            starting = false;
            running = !stopOnceStarted;
        } catch (RuntimeException e) {
            Log.w(TAG, "can't go to the foreground", e);
            starting = false;
            stopSelf();
            return START_NOT_STICKY;
        }
        if (stopOnceStarted) {
            stopOnceStarted = false;
            stopSelf();
            return START_NOT_STICKY;
        }
        if (wake == null) {
            PowerManager pm = getSystemService(PowerManager.class);
            wake = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "dongledrop:transfer");
            wake.setReferenceCounted(false);
            wake.acquire(WAKE_MAX_MS);
        }
        // Not restarted by Android if it ever kills us: the transfer it kept going is gone then.
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        running = false;
        if (wake != null && wake.isHeld()) wake.release();
        wake = null;
        unregisterReceiver(stopper);
        stopForeground(STOP_FOREGROUND_REMOVE);
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
