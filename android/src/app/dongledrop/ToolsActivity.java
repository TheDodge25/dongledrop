package app.dongledrop;

import android.app.Activity;
import android.graphics.Insets;
import android.os.Bundle;
import android.text.TextUtils;
import android.view.WindowInsets;
import android.widget.EditText;
import android.widget.ScrollView;
import android.widget.TextView;

/** For testing: extra engine options, the hop tests, and the engine's log. */
public class ToolsActivity extends Activity implements Engine.Watcher {
    /** Every line redraws all of the log, so it keeps about this many. */
    private static final int LOG_LINES = 400;

    private Engine engine;
    private EditText options, hopArgs;
    private TextView log;
    private ScrollView scroll;
    private int lines;

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        engine = Engine.get(this);
        setContentView(R.layout.tools);
        findViewById(R.id.root).setOnApplyWindowInsetsListener((v, in) -> {
            Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout() | WindowInsets.Type.ime());
            v.setPadding(s.left, s.top, s.right, s.bottom);
            return WindowInsets.CONSUMED;
        });
        options = findViewById(R.id.options);
        options.setText(engine.options);
        hopArgs = findViewById(R.id.hop_args);
        hopArgs.setText(engine.hopArgs);
        log = findViewById(R.id.log);
        scroll = findViewById(R.id.scroll);
        findViewById(R.id.hop).setOnClickListener(v -> hop(false));
        findViewById(R.id.hop_spin).setOnClickListener(v -> hop(true));
    }

    private void hop(boolean spin) {
        keep();
        engine.test(spin);
    }

    private void keep() {
        engine.options = options.getText().toString().trim();
        engine.hopArgs = hopArgs.getText().toString().trim();
    }

    @Override
    protected void onStart() {
        super.onStart();
        log.setText(TextUtils.join("\n", engine.log));
        lines = engine.log.size();
        bottom();
        engine.watch(this);
        engine.onScreen(true);
        changed();
    }

    @Override
    protected void onStop() {
        keep();
        engine.onScreen(false);
        engine.unwatch(this);
        super.onStop();
    }

    @Override
    public void changed() {
        boolean free = !engine.transferring();
        findViewById(R.id.hop).setEnabled(free);
        findViewById(R.id.hop_spin).setEnabled(free);
    }

    @Override
    public void logged(String line) {
        log.append((lines == 0 ? "" : "\n") + line);
        if (++lines > LOG_LINES + LOG_LINES / 4) {
            CharSequence t = log.getText();
            int cut = 0;
            for (int k = 0; k < lines - LOG_LINES; k++) cut = TextUtils.indexOf(t, '\n', cut) + 1;
            log.setText(t.subSequence(cut, t.length()));
            lines = LOG_LINES;
        }
        bottom();
    }

    private void bottom() {
        scroll.post(() -> scroll.fullScroll(ScrollView.FOCUS_DOWN));
    }
}
