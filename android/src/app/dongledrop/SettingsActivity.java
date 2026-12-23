package app.dongledrop;

import android.os.Bundle;
import android.widget.Switch;

/** What people can choose about the app. Each choice counts at once, and is kept. */
public class SettingsActivity extends SubScreen {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        show(R.layout.settings, R.string.settings);
        Switch closes = findViewById(R.id.tile_closes);
        closes.setChecked(ReceiveTile.closes(this));
        closes.setOnCheckedChangeListener((v, on) -> ReceiveTile.setCloses(this, on));
    }
}
