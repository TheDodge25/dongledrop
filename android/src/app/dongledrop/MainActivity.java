package app.dongledrop;

import android.Manifest;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.ActivityNotFoundException;
import android.content.ContentResolver;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.hardware.usb.UsbDevice;
import android.net.Uri;
import android.os.Bundle;
import android.provider.Settings;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.ImageView;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.ProgressBar;
import android.widget.TextView;
import android.widget.Toast;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * The app's screen: send or receive, how it goes, and what came of it. Engine does the work; this
 * shows its state, so every window (sharing a file from another app opens a second one) shows the
 * same transfer.
 *
 * Files to send are chosen here or shared to the app from any other. Behind the menu are
 * SettingsActivity, ToolsActivity (test options, the hop tests and the log) and LicencesActivity.
 */
public class MainActivity extends Activity implements Engine.Watcher {
    private static final int PICK_FILES = 1;
    /** Before a send: Bluetooth (the wake advert) and notifications, whichever isn't allowed yet. */
    private static final int ASK_SEND = 2;
    private static final int ASK_NOTIFICATIONS = 3;
    /** From the warning on a send that Bluetooth isn't allowed. */
    private static final int ASK_BLUETOOTH = 4;

    private Engine engine;
    private TextView adapter, heading, detail, figures, hint, warning, caution;
    private View idle, send, receive, busy, recent, offer, wake;
    private LinearLayout receivers, results;
    private ProgressBar bar;
    private Button stop, accept, decline, fix;
    /** What the two lists show now, to leave them be while it stays the same. */
    private String resultsShown = "";
    private List<Engine.Receiver> receiversShown = Collections.emptyList();
    /** Files chosen, while Android asks for the permissions a send wants. */
    private List<Uri> chosen = Collections.emptyList();

    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        engine = Engine.get(this);
        setContentView(R.layout.main);
        // targetSdk 35+ draws edge to edge: keep clear of the status bar, the camera cutout and
        // the navigation bar.
        findViewById(R.id.root).setOnApplyWindowInsetsListener((v, in) -> {
            Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            v.setPadding(s.left, s.top, s.right, s.bottom);
            return WindowInsets.CONSUMED;
        });
        adapter = findViewById(R.id.adapter);
        idle = findViewById(R.id.idle);
        busy = findViewById(R.id.busy);
        heading = findViewById(R.id.heading);
        detail = findViewById(R.id.detail);
        receivers = findViewById(R.id.receivers);
        bar = findViewById(R.id.bar);
        figures = findViewById(R.id.figures);
        hint = findViewById(R.id.hint);
        stop = findViewById(R.id.stop);
        offer = findViewById(R.id.offer);
        accept = findViewById(R.id.accept);
        decline = findViewById(R.id.decline);
        wake = findViewById(R.id.wake);
        warning = findViewById(R.id.warning);
        caution = findViewById(R.id.caution);
        fix = findViewById(R.id.fix);
        recent = findViewById(R.id.recent);
        results = findViewById(R.id.results);
        send = findViewById(R.id.send);
        receive = findViewById(R.id.receive);
        send.setOnClickListener(v -> pickFiles());
        receive.setOnClickListener(v -> engine.receive());
        findViewById(R.id.clear).setOnClickListener(v -> engine.clearResults());
        findViewById(R.id.more).setOnClickListener(this::menu);
        stop.setOnClickListener(v -> engine.stop());
        fix.setOnClickListener(v -> fixBluetooth());

        // The notification that shows a transfer in the background, and the one at its end. A
        // share asks along with Bluetooth, in send.
        boolean share = isShare(getIntent());
        if (b == null && !share && !allowed(Manifest.permission.POST_NOTIFICATIONS)) {
            requestPermissions(new String[]{Manifest.permission.POST_NOTIFICATIONS}, ASK_NOTIFICATIONS);
        }
        shared(getIntent());
    }

    @Override
    protected void onStart() {
        super.onStart();
        engine.watch(this);
        engine.onScreen(true);
        changed();
    }

    @Override
    protected void onStop() {
        engine.onScreen(false);
        engine.unwatch(this);
        super.onStop();
    }

    @Override
    protected void onDestroy() {
        // Without the service nothing keeps a transfer going once the screen is gone.
        if (isFinishing() && engine.needsScreen) engine.stop();
        super.onDestroy();
    }

    @Override
    protected void onNewIntent(Intent i) {
        super.onNewIntent(i);
        setIntent(i);
        shared(i);
    }

    private void menu(View at) {
        PopupMenu m = new PopupMenu(this, at);
        m.getMenu().add(R.string.tile_add).setOnMenuItemClickListener(i -> {
            ReceiveTile.add(this);
            return true;
        });
        m.getMenu().add(R.string.settings).setIntent(new Intent(this, SettingsActivity.class));
        m.getMenu().add(R.string.tools).setIntent(new Intent(this, ToolsActivity.class));
        m.getMenu().add(R.string.licences).setIntent(new Intent(this, LicencesActivity.class));
        m.show();
    }

    // Choosing what to send.

    private static boolean isShare(Intent i) {
        return i != null && (Intent.ACTION_SEND.equals(i.getAction()) || Intent.ACTION_SEND_MULTIPLE.equals(i.getAction()));
    }

    /**
     * Whether another app may have us send this: only what a content provider hands out. By a path
     * (file:) it could name one of our own files, which we can read and it can't.
     */
    static boolean shareable(Uri u) {
        return u != null && ContentResolver.SCHEME_CONTENT.equals(u.getScheme());
    }

    /** Files shared to us from another app's share menu: send them. */
    private void shared(Intent i) {
        if (!isShare(i)) return;
        List<Uri> uris = new ArrayList<>();
        if (Intent.ACTION_SEND.equals(i.getAction())) {
            Uri u = i.getParcelableExtra(Intent.EXTRA_STREAM, Uri.class);
            if (shareable(u)) uris.add(u);
        } else {
            ArrayList<Uri> us = i.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri.class);
            if (us != null) for (Uri u : us) if (shareable(u)) uris.add(u);
        }
        // Handled once: not again when the activity is recreated.
        i.setAction(Intent.ACTION_MAIN);
        if (uris.isEmpty()) {
            Toast.makeText(this, "Only files can be sent for now, not text or links.", Toast.LENGTH_LONG).show();
            return;
        }
        if (!engine.transferring()) {
            send(uris);
            return;
        }
        new AlertDialog.Builder(this)
                .setTitle(R.string.busy_title)
                .setMessage(R.string.busy_text)
                .setPositiveButton(R.string.busy_stop, (d, w) -> send(uris))
                .setNegativeButton(R.string.cancel, null)
                .show();
    }

    private void pickFiles() {
        Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT)
                .addCategory(Intent.CATEGORY_OPENABLE)
                .setType("*/*")
                .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        startActivityForResult(i, PICK_FILES);
    }

    @Override
    protected void onActivityResult(int req, int res, Intent data) {
        super.onActivityResult(req, res, data);
        if (req != PICK_FILES || res != RESULT_OK || data == null) return;
        List<Uri> uris = new ArrayList<>();
        if (data.getClipData() != null) {
            for (int k = 0; k < data.getClipData().getItemCount(); k++) uris.add(data.getClipData().getItemAt(k).getUri());
        } else if (data.getData() != null) {
            uris.add(data.getData());
        }
        if (!uris.isEmpty()) send(uris);
    }

    private boolean allowed(String permission) {
        return checkSelfPermission(permission) == PackageManager.PERMISSION_GRANTED;
    }

    /** Sends the files, after asking for what a send wants: it goes on without, less well. */
    private void send(List<Uri> uris) {
        List<String> ask = new ArrayList<>();
        // To wake nearby Apple devices.
        if (!allowed(Manifest.permission.BLUETOOTH_ADVERTISE)) ask.add(Manifest.permission.BLUETOOTH_ADVERTISE);
        if (!allowed(Manifest.permission.POST_NOTIFICATIONS)) ask.add(Manifest.permission.POST_NOTIFICATIONS);
        if (ask.isEmpty()) {
            engine.send(uris);
        } else {
            chosen = uris;
            requestPermissions(ask.toArray(new String[0]), ASK_SEND);
        }
    }

    @Override
    public void onRequestPermissionsResult(int req, String[] perms, int[] grants) {
        super.onRequestPermissionsResult(req, perms, grants);
        if (req == ASK_BLUETOOTH) {
            if (allowed(Manifest.permission.BLUETOOTH_ADVERTISE)) {
                engine.wakeAgain();
            } else if (perms.length > 0 && !shouldShowRequestPermissionRationale(Manifest.permission.BLUETOOTH_ADVERTISE)) {
                // Refused for good: Android no longer asks, so only its settings can allow it.
                go(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", getPackageName(), null)));
            }
            return;
        }
        if (req != ASK_SEND || chosen.isEmpty()) return;
        List<Uri> uris = chosen;
        chosen = Collections.emptyList();
        engine.send(uris);
    }

    /** The button on the warning that nearby devices aren't being woken. */
    private void fixBluetooth() {
        if (engine.wake == Engine.Wake.NOT_ALLOWED) requestPermissions(new String[]{Manifest.permission.BLUETOOTH_ADVERTISE}, ASK_BLUETOOTH);
        else go(new Intent(Settings.ACTION_BLUETOOTH_SETTINGS));
    }

    private void go(Intent i) {
        try {
            startActivity(i);
        } catch (ActivityNotFoundException e) {
            Toast.makeText(this, R.string.no_settings, Toast.LENGTH_LONG).show();
        }
    }

    // Showing the engine's state.

    @Override
    public void logged(String line) {
    }

    @Override
    public void changed() {
        UsbDevice d = engine.adapter();
        adapter.setText(d == null ? R.string.adapter_off : Engine.tested(d) ? R.string.adapter_on : R.string.adapter_untested);
        adapter.getCompoundDrawablesRelative()[0].mutate().setTint(getColor(d != null ? R.color.good : R.color.text_dim));
        for (View v : new View[]{send, receive}) {
            v.setEnabled(d != null);
            v.setAlpha(d != null ? 1 : 0.4f);
        }

        TransferStatus.Now n = engine.now;
        idle.setVisibility(n == null ? View.VISIBLE : View.GONE);
        busy.setVisibility(n == null ? View.GONE : View.VISIBLE);
        if (n != null) running(n);
        if (engine.needsScreen) getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        else getWindow().clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);

        recent.setVisibility(engine.results.isEmpty() ? View.GONE : View.VISIBLE);
        // Only when they changed: a transfer's progress comes four times a second, and a button
        // replaced under a finger misses the tap.
        StringBuilder key = new StringBuilder().append(n == null);
        for (Engine.Shown s : engine.results) key.append('\n').append(System.identityHashCode(s)).append(s.detail);
        if (!key.toString().equals(resultsShown)) {
            resultsShown = key.toString();
            results.removeAllViews();
            for (Engine.Shown s : engine.results) results.addView(result(s));
        }
    }

    private void running(TransferStatus.Now n) {
        boolean looking = n.phase == TransferStatus.Phase.LOOKING;
        text(heading, n.heading);
        text(detail, engine.needsScreen ? n.detail + "\n" + getString(R.string.keep_open) : n.detail);
        text(figures, n.figures);
        bar.setVisibility(n.percent == TransferStatus.NO_BAR ? View.GONE : View.VISIBLE);
        if (bar.isIndeterminate() != (n.percent == TransferStatus.MOVING)) bar.setIndeterminate(n.percent == TransferStatus.MOVING);
        if (n.percent >= 0) bar.setProgress(Math.min(n.percent, 100), true);

        receivers.setVisibility(looking && !engine.receivers.isEmpty() ? View.VISIBLE : View.GONE);
        List<Engine.Receiver> found = new ArrayList<>(engine.receivers.values());
        if (looking && !found.equals(receiversShown)) {
            receiversShown = found;
            receivers.removeAllViews();
            for (Engine.Receiver r : found) receivers.addView(receiver(r));
        }
        hint.setVisibility(looking && engine.receivers.isEmpty() ? View.VISIBLE : View.GONE);

        wake.setVisibility(looking && engine.wake != Engine.Wake.ON ? View.VISIBLE : View.GONE);
        text(warning, getString(engine.wake == Engine.Wake.NOT_ALLOWED ? R.string.bt_not_allowed
                : engine.wake == Engine.Wake.OFF ? R.string.bt_off : R.string.bt_failed));
        fix.setText(engine.wake == Engine.Wake.NOT_ALLOWED ? R.string.bt_allow : R.string.bt_settings);

        boolean offered = n.phase == TransferStatus.Phase.OFFERED;
        offer.setVisibility(offered ? View.VISIBLE : View.GONE);
        text(caution, n.caution);
        if (offered) {
            accept.setVisibility(n.fits ? View.VISIBLE : View.GONE);
            // The question on screen as it is tapped, not one that came up since.
            accept.setOnClickListener(v -> engine.answer(n.request, true));
            decline.setOnClickListener(v -> engine.answer(n.request, false));
            for (Button b : new Button[]{accept, decline}) {
                b.setEnabled(engine.answered == null);
                b.setAlpha(engine.answered == null ? 1 : 0.4f);
            }
        }

        stop.setText(n.phase == TransferStatus.Phase.READY ? R.string.stop : n.phase == TransferStatus.Phase.TEST ? R.string.stop_test : R.string.cancel);
        stop.setVisibility(n.phase == TransferStatus.Phase.STOPPING || offered ? View.GONE : View.VISIBLE);
    }

    /** Sets a text that isn't there when empty, and only when it changed (it may be read aloud). */
    private static void text(TextView v, String s) {
        v.setVisibility(s.isEmpty() ? View.GONE : View.VISIBLE);
        if (!s.contentEquals(v.getText())) v.setText(s);
    }

    private View receiver(Engine.Receiver r) {
        View v = getLayoutInflater().inflate(R.layout.receiver, receivers, false);
        ((TextView) v.findViewById(R.id.name)).setText(r.name);
        text(v.findViewById(R.id.model), r.model);
        v.setOnClickListener(x -> engine.pick(r));
        return v;
    }

    private View result(Engine.Shown s) {
        ViewGroup v = (ViewGroup) getLayoutInflater().inflate(R.layout.result, results, false);
        ImageView icon = v.findViewById(R.id.icon);
        icon.setImageResource(s.result.ok ? R.drawable.ic_check : R.drawable.ic_cross);
        icon.setContentDescription(s.result.ok ? "Done" : "Failed");
        ((TextView) v.findViewById(R.id.what)).setText(s.result.what);
        ((TextView) v.findViewById(R.id.detail)).setText(s.detail);
        Button act = v.findViewById(R.id.act);
        if (!s.files.isEmpty()) {
            act.setText(R.string.open);
            act.setVisibility(View.VISIBLE);
            act.setOnClickListener(x -> open(x, s.files));
        } else if (s.result.again != TransferStatus.Again.NO && engine.now == null) {
            act.setText(R.string.again);
            act.setVisibility(View.VISIBLE);
            act.setOnClickListener(x -> engine.again(s));
        }
        return v;
    }

    /** Opens a received file, or asks which one. */
    private void open(View at, List<Saver.Saved> files) {
        if (files.size() == 1) {
            open(files.get(0));
            return;
        }
        PopupMenu m = new PopupMenu(this, at);
        for (Saver.Saved f : files) {
            m.getMenu().add(f.name).setOnMenuItemClickListener(i -> {
                open(f);
                return true;
            });
        }
        m.show();
    }

    private void open(Saver.Saved f) {
        try {
            startActivity(new Intent(Intent.ACTION_VIEW)
                    .setDataAndType(f.uri, f.type)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION));
        } catch (ActivityNotFoundException e) {
            Toast.makeText(this, "No app here opens " + f.name + ". It's in " + f.folder + ".", Toast.LENGTH_LONG).show();
        }
    }
}
