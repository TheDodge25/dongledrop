package app.dongledrop;

import android.Manifest;
import android.app.Activity;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.os.Bundle;
import android.widget.Toast;

/**
 * A tap on the switch in Quick Settings: turns receiving on or off, says so, and goes away. It is
 * see-through, so where Android has something to ask first (whether the app may use the adapter,
 * or post notifications), only that question shows. A tap never cuts a transfer short.
 */
public class SwitchActivity extends Activity implements Engine.Watcher {
    private static final int ASK_NOTIFICATIONS = 1;

    private Engine engine;
    private boolean asking, begun, up;

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        engine = Engine.get(this);
        if (b != null) {
            // Made anew while Android asks something (the phone was turned, say).
            asking = b.getBoolean("asking");
            begun = b.getBoolean("begun");
        } else if (engine.transferring()) {
            done(R.string.tile_transfer);
        } else if (engine.receiving()) {
            engine.stop();
            done(R.string.tile_now_off);
        } else if (engine.adapter() == null) {
            done(R.string.tile_plug_in);
        } else if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            asking = true;
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, ASK_NOTIFICATIONS);
        }
    }

    private void done(int what) {
        Toast.makeText(this, what, Toast.LENGTH_SHORT).show();
        finish();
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
        if (isFinishing()) return;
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
            finish();
        } else if (engine.receiving()) {
            done(engine.canAsk() ? R.string.tile_now_on : R.string.tile_silent);
        } else {
            // Not allowed to use the adapter: a notification says so.
            finish();
        }
    }

    @Override
    public void logged(String line) {
    }
}
