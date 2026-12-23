package app.dongledrop;

import android.Manifest;
import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.widget.Toast;

/**
 * Turns receiving on for the switch in Quick Settings where Android has something to ask first:
 * whether the app may use the adapter, or post notifications. It is see-through, so only
 * Android's question shows, and it goes away once that is answered.
 */
public class AskActivity extends Activity implements Engine.Watcher {
    private static final int ASK_NOTIFICATIONS = 1;

    private Engine engine;
    private boolean asking, begun, up;

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        engine = Engine.get(this);
        // Made anew while Android asks about notifications (the phone was turned, say).
        asking = b != null && b.getBoolean("asking");
        begun = b != null && b.getBoolean("begun");
        if (!asking && !begun && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            asking = true;
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, ASK_NOTIFICATIONS);
        }
    }

    @Override
    protected void onSaveInstanceState(Bundle b) {
        super.onSaveInstanceState(b);
        b.putBoolean("asking", asking);
        b.putBoolean("begun", begun);
    }

    @Override
    public void onRequestPermissionsResult(int req, String[] perms, int[] grants) {
        super.onRequestPermissionsResult(req, perms, grants);
        asking = false;
        if (up) begin();
    }

    @Override
    protected void onResume() {
        super.onResume();
        up = true;
        engine.watch(this);
        if (!asking) begin();
    }

    @Override
    protected void onPause() {
        up = false;
        engine.unwatch(this);
        super.onPause();
    }

    private void begin() {
        if (!begun) {
            if (!engine.transferring()) engine.receive();
            begun = true;
        }
        changed();
    }

    /** Done once Android's question about the adapter is answered, or there was none. */
    @Override
    public void changed() {
        if (!begun || isFinishing() || engine.awaitingAccess()) return;
        if (engine.needsScreen) {
            startActivity(new Intent(this, MainActivity.class).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
        } else if (engine.receiving() && !engine.canReceiveUnseen()) {
            Toast.makeText(this, R.string.tile_silent, Toast.LENGTH_LONG).show();
        }
        finish();
    }

    @Override
    public void logged(String line) {
    }
}
