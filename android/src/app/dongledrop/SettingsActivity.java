package app.dongledrop;

import android.os.Bundle;
import android.view.View;
import android.widget.Switch;
import android.widget.Toast;

/** What people can choose about the app. Each choice is kept. */
public class SettingsActivity extends SubScreen {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        show(R.layout.settings, R.string.settings);
        Switch closes = findViewById(R.id.tile_closes);
        closes.setChecked(ReceiveTile.closes(this));
        closes.setOnCheckedChangeListener((v, on) -> ReceiveTile.setCloses(this, on));
        Switch channel6 = findViewById(R.id.channel_6);
        channel6.setChecked(Engine.channel6(this));
        channel6.setOnCheckedChangeListener((v, on) -> Engine.setChannel6(this, on));
        View forget = findViewById(R.id.forget);
        forget.setVisibility(Engine.acceptedDevices(this).exists() ? View.VISIBLE : View.GONE);
        forget.setOnClickListener(v -> {
            if (!Engine.acceptedDevices(this).delete()) return;
            forget.setVisibility(View.GONE);
            Toast.makeText(this, R.string.forgotten, Toast.LENGTH_SHORT).show();
        });
    }
}
