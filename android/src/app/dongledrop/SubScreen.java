package app.dongledrop;

import android.app.Activity;
import android.graphics.Insets;
import android.view.WindowInsets;
import android.widget.TextView;

/** A screen behind the menu. The arrow at its top goes back, as the phone's own way back does. */
abstract class SubScreen extends Activity {
    /** Shows layout, which has res/layout/top.xml in it, under this title. */
    void show(int layout, int title) {
        setContentView(layout);
        setTitle(title);
        ((TextView) findViewById(R.id.screen)).setText(title);
        findViewById(R.id.back).setOnClickListener(v -> finish());
        findViewById(R.id.root).setOnApplyWindowInsetsListener((v, in) -> {
            Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
            v.setPadding(s.left, s.top, s.right, s.bottom);
            return WindowInsets.CONSUMED;
        });
    }
}
