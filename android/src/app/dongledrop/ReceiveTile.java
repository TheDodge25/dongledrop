package app.dongledrop;

import android.app.PendingIntent;
import android.app.StatusBarManager;
import android.content.BroadcastReceiver;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.service.quicksettings.Tile;
import android.service.quicksettings.TileService;
import android.util.Log;
import android.widget.Toast;

/**
 * The switch in Quick Settings: a tap turns receiving on or off, and a long press opens the app
 * (Android sends that to MainActivity).
 *
 * Android connects to three apps' tiles at a time, each for at least 5 s, and a tap on one that it
 * isn't connected to waits for its turn. So this doesn't rely on being connected: Android starts
 * SwitchActivity for a tap by itself, and keeps showing what it was last told, which refresh
 * renews when something changes (an "active tile").
 *
 * Starting an activity closes Quick Settings. Someone who would rather have it stay open can turn
 * that off in SettingsActivity: then a tap comes here, once it is this tile's turn.
 */
public class ReceiveTile extends TileService implements Engine.Watcher {
    /** What Android was last told, or asked to come and hear; the UI thread's. */
    private static String told;

    private Engine engine;

    /** Something may have changed: if so, has Android connect to hear it. From the UI thread. */
    static void refresh(Context c, Engine e) {
        String now = shown(c, e);
        if (now.equals(told)) return;
        told = now;
        try {
            requestListeningState(c, new ComponentName(c, ReceiveTile.class));
        } catch (RuntimeException x) {
            // A second user of the phone, say. The tile is late, no more.
            Log.w("ReceiveTile", "can't refresh", x);
        }
    }

    @Override
    public void onStartListening() {
        engine = Engine.get(this);
        engine.unwatch(this);
        engine.watch(this);
        tell();
    }

    @Override
    public void onStopListening() {
        if (engine != null) engine.unwatch(this);
    }

    @Override
    public void onDestroy() {
        if (engine != null) engine.unwatch(this);
        super.onDestroy();
    }

    /**
     * Where Android doesn't start SwitchActivity by itself: Quick Settings is to stay open, or this
     * is Android 13, or Android has just restarted.
     */
    @Override
    public void onClick() {
        engine = Engine.get(this);
        if (closes(this)) {
            open();
        } else if (engine.transferring()) {
            // Never cut short. The tile says what is going on; a toast would be behind it.
            return;
        } else if (engine.receiving()) {
            engine.stop();
        } else if (engine.adapter() != null) {
            if (isLocked()) unlockAndRun(this::receive);
            else receive();
        }
    }

    private void receive() {
        if (engine.transferring() || engine.receiving()) return;
        if (engine.canReceiveUnseen()) engine.receive();
        else open();
    }

    /** Hands the tap to SwitchActivity, which can have Android ask what it must first. */
    void open() {
        if (Build.VERSION.SDK_INT >= 34) startActivityAndCollapse(tap(this));
        else startActivityAndCollapse(tapped(this));
    }

    private static Intent tapped(Context c) {
        return new Intent(c, SwitchActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
    }

    private static PendingIntent tap(Context c) {
        return PendingIntent.getActivity(c, 4, tapped(c), PendingIntent.FLAG_IMMUTABLE);
    }

    @Override
    public void logged(String line) {
    }

    @Override
    public void changed() {
        if (!shown(this, engine).equals(told)) tell();
    }

    private void tell() {
        Tile t = getQsTile();
        if (t == null) return;
        t.setState(state(engine));
        t.setLabel(getString(R.string.app_name));
        t.setSubtitle(text(this, engine));
        if (Build.VERSION.SDK_INT >= 34) t.setActivityLaunchForClick(closes(this) ? tap(this) : null);
        t.updateTile();
        told = shown(this, engine);
    }

    /** All that Android is told, to see whether it changed. */
    private static String shown(Context c, Engine e) {
        return state(e) + text(c, e) + closes(c);
    }

    /** Never unavailable, which takes no taps: Android may show this long after it was true. */
    private static int state(Engine e) {
        return e.receiving() ? Tile.STATE_ACTIVE : Tile.STATE_INACTIVE;
    }

    private static String text(Context c, Engine e) {
        TransferStatus.Now n = e.now;
        if (n == null) return c.getString(e.adapter() != null ? R.string.tile_off : R.string.tile_no_adapter);
        switch (n.phase) {
            case STARTING:
                return c.getString(R.string.tile_starting);
            case READY:
                return c.getString(R.string.tile_on);
            case OFFERED:
                return c.getString(R.string.tile_asked);
            case MOVING:
                return c.getString(e.receiving() ? R.string.tile_receiving : R.string.tile_sending);
            case STOPPING:
                return c.getString(R.string.tile_stopping);
            default:
                return c.getString(R.string.tile_busy);
        }
    }

    private static SharedPreferences settings(Context c) {
        return c.getSharedPreferences("settings", MODE_PRIVATE);
    }

    /** Whether a tap closes Quick Settings, which is what lets it take effect at once. */
    static boolean closes(Context c) {
        return settings(c).getBoolean("tile_closes", true);
    }

    static void setCloses(Context c, boolean closes) {
        settings(c).edit().putBoolean("tile_closes", closes).apply();
        refresh(c, Engine.get(c));
    }

    /** Has Android offer to put the switch in Quick Settings, which only the person can do. */
    static void add(Context c) {
        c.getSystemService(StatusBarManager.class).requestAddTileService(new ComponentName(c, ReceiveTile.class),
                c.getString(R.string.app_name), Icon.createWithResource(c, R.drawable.ic_notify), c.getMainExecutor(), said -> {
                    if (said == StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ALREADY_ADDED) Toast.makeText(c, R.string.tile_there, Toast.LENGTH_LONG).show();
                    else if (said >= StatusBarManager.TILE_ADD_REQUEST_ERROR_MISMATCHED_PACKAGE) Toast.makeText(c, R.string.tile_by_hand, Toast.LENGTH_LONG).show();
                });
    }

    /**
     * While the app isn't running: the adapter came or went, or the app was updated. Engine tells
     * the tile how things are as it starts.
     */
    public static class Renew extends BroadcastReceiver {
        @Override
        public void onReceive(Context c, Intent i) {
            Engine.get(c);
        }
    }
}
