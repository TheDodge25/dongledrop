package app.dongledrop;

import android.app.Activity;
import android.graphics.Insets;
import android.os.Bundle;
import android.view.WindowInsets;
import android.widget.Switch;

/** What people can choose about the app. Each choice counts at once, and is kept. */
public class SettingsActivity extends Activity {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        setContentView(R.layout.settings);
        findViewById(R.id.root).setOnApplyWindowInsetsListener((v, in) -> {
            Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            v.setPadding(s.left, s.top, s.right, s.bottom);
            return WindowInsets.CONSUMED;
        });
        Switch closes = findViewById(R.id.tile_closes);
        closes.setChecked(ReceiveTile.closes(this));
        closes.setOnCheckedChangeListener((v, on) -> ReceiveTile.setCloses(this, on));
    }
}
