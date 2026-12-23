package app.dongledrop;

import android.app.PendingIntent;
import android.app.StatusBarManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.Icon;
import android.os.Build;
import android.service.quicksettings.Tile;
import android.service.quicksettings.TileService;
import android.widget.Toast;

/**
 * The switch in Quick Settings: a tap turns receiving on or off without opening the app, and a
 * long press opens it (Android sends that to MainActivity).
 *
 * Where Android has something to ask first, AskActivity has it ask, with nothing else on screen. A
 * tap never cuts a transfer short.
 */
public class ReceiveTile extends TileService implements Engine.Watcher {
    private Engine engine;
    /** What the tile shows, to change it only when it changes: progress comes four times a second. */
    private String shown = "";

    /** Quick Settings is open, or about to be. */
    @Override
    public void onStartListening() {
        engine = Engine.get(this);
        shown = "";
        engine.unwatch(this);
        engine.watch(this);
        changed();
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

    @Override
    public void onClick() {
        engine = Engine.get(this);
        if (engine.adapter() == null) {
            changed();
        } else if (engine.transferring()) {
            Toast.makeText(this, R.string.tile_transfer, Toast.LENGTH_LONG).show();
        } else if (engine.receiving()) {
            engine.stop();
        } else if (isLocked()) {
            // Whoever holds a locked phone can't make it visible to others.
            unlockAndRun(this::receive);
        } else {
            receive();
        }
    }

    private void receive() {
        // Something may have started while the phone was being unlocked.
        if (engine.receiving() || engine.transferring()) return;
        if (engine.canReceiveUnseen()) {
            engine.receive();
            if (!engine.needsScreen) return;
        }
        ask();
    }

    /** Closes Quick Settings and turns receiving on from AskActivity. */
    void ask() {
        Intent i = new Intent(this, AskActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK);
        if (Build.VERSION.SDK_INT >= 34) startActivityAndCollapse(PendingIntent.getActivity(this, 4, i, PendingIntent.FLAG_IMMUTABLE));
        else startActivityAndCollapse(i);
    }

    @Override
    public void logged(String line) {
    }

    @Override
    public void changed() {
        Tile t = getQsTile();
        if (t == null) return;
        TransferStatus.Now n = engine.now;
        boolean plugged = engine.adapter() != null;
        int state = engine.receiving() ? Tile.STATE_ACTIVE : plugged ? Tile.STATE_INACTIVE : Tile.STATE_UNAVAILABLE;
        String now = n != null ? now(n) : getString(plugged ? R.string.tile_off : R.string.tile_no_adapter);
        if (shown.equals(state + now)) return;
        shown = state + now;
        t.setState(state);
        t.setLabel(getString(R.string.app_name));
        t.setSubtitle(now);
        t.updateTile();
    }

    private String now(TransferStatus.Now n) {
        switch (n.phase) {
            case STARTING:
                return getString(R.string.tile_starting);
            case READY:
                return getString(R.string.tile_on);
            case OFFERED:
                return getString(R.string.tile_asked);
            case MOVING:
                return n.percent >= 0 ? getString(engine.receiving() ? R.string.tile_receiving : R.string.tile_sending, Math.min(n.percent, 100)) : n.heading;
            case STOPPING:
                return getString(R.string.tile_stopping);
            default:
                return getString(R.string.tile_busy);
        }
    }

    /** Has Android offer to put the switch in Quick Settings, which only the person can do. */
    static void add(Context c) {
        c.getSystemService(StatusBarManager.class).requestAddTileService(new ComponentName(c, ReceiveTile.class),
                c.getString(R.string.app_name), Icon.createWithResource(c, R.drawable.ic_notify), c.getMainExecutor(), said -> {
                    if (said == StatusBarManager.TILE_ADD_REQUEST_RESULT_TILE_ALREADY_ADDED) Toast.makeText(c, R.string.tile_there, Toast.LENGTH_LONG).show();
                    else if (said >= StatusBarManager.TILE_ADD_REQUEST_ERROR_MISMATCHED_PACKAGE) Toast.makeText(c, R.string.tile_by_hand, Toast.LENGTH_LONG).show();
                });
    }
}
