package app.dongledrop;

import android.app.PendingIntent;
import android.app.StatusBarManager;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.graphics.drawable.Icon;
import android.service.quicksettings.Tile;
import android.service.quicksettings.TileService;
import android.widget.Toast;

/**
 * The switch in Quick Settings that turns receiving on and off without opening the app.
 *
 * It opens the app instead where the app is needed: Android has to ask for access to the adapter,
 * notifications are off (nothing else could ask about a request then), or Android doesn't let the
 * transfer start in the background. A tap never cuts a transfer short: that opens the app too.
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
        if (engine.now != null) {
            if (engine.receiving() && !engine.transferring()) engine.stop();
            else if (engine.now.phase != TransferStatus.Phase.STOPPING) openApp();
        } else if (engine.adapter() == null) {
            changed();
        } else if (isLocked()) {
            // Whoever holds a locked phone can't make it visible to others.
            unlockAndRun(this::receive);
        } else {
            receive();
        }
    }

    private void receive() {
        // Something else may have started while the phone was being unlocked.
        if (engine.now != null || engine.adapter() == null) return;
        if (engine.canReceiveUnseen()) {
            engine.receive();
            if (!engine.needsScreen) return;
        }
        engine.receiveOnceShown();
        openApp();
    }

    /** Closes Quick Settings and brings the app's main screen up. */
    void openApp() {
        Intent i = new Intent(this, MainActivity.class)
                .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TOP | Intent.FLAG_ACTIVITY_SINGLE_TOP);
        PendingIntent p = PendingIntent.getActivity(this, 4, i, PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT);
        if (android.os.Build.VERSION.SDK_INT >= 34) startActivityAndCollapse(p);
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
        int state = n != null ? Tile.STATE_ACTIVE : engine.adapter() != null ? Tile.STATE_INACTIVE : Tile.STATE_UNAVAILABLE;
        String now = n != null ? now(n) : getString(state == Tile.STATE_INACTIVE ? R.string.tile_off : R.string.tile_no_adapter);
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
