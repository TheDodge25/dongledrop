package app.dongledrop;

import android.app.Activity;
import android.content.Context;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.hardware.usb.UsbManager;
import android.net.Uri;
import android.view.View;

import org.junit.Before;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.Shadows;
import org.robolectric.annotation.Config;
import org.robolectric.annotation.GraphicsMode;
import org.robolectric.shadows.ShadowLooper;

import java.io.File;
import java.io.FileOutputStream;
import java.util.Collections;

/** Draws every state of the screen, light, dark and with big text, to look at. */
@RunWith(RobolectricTestRunner.class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = 37, qualifiers = "w448dp-h997dp-440dpi")
public class Shots {
    private Engine e;
    private MainActivity a;

    @Before
    public void fresh() throws Exception {
        Flow.forget();
    }

    @Test
    public void light() throws Exception {
        draw("");
    }

    @Test
    @Config(qualifiers = "+night")
    public void dark() throws Exception {
        draw("-dark");
    }

    @Test
    @Config(fontScale = 1.6f)
    public void bigText() throws Exception {
        draw("-big");
    }

    private void draw(String kind) throws Exception {
        a = Robolectric.buildActivity(MainActivity.class).create().start().resume().visible().get();
        e = Engine.get(a);
        shot(a, "0-no-adapter" + kind);
        Shadows.shadowOf((UsbManager) a.getSystemService(Context.USB_SERVICE)).addOrUpdateUsbDevice(Adapter.make(), true);
        shot(a, "1-idle" + kind);

        TransferStatus s = status(true);
        say(s, "to send: Holiday.mp4 (85.12 MB)", "looking for receivers (300 s)");
        shot(a, "2-looking" + kind);
        e.wake = Engine.Wake.OFF;
        shot(a, "2b-bluetooth-off" + kind);
        e.wake = Engine.Wake.ON;
        e.receivers.put("1", new Engine.Receiver("1", "Living room iPad", "iPad13,8"));
        e.receivers.put("2", new Engine.Receiver("2", "Anna's iPhone", "iPhone17,1"));
        shot(a, "3-choose" + kind);
        say(s, "sending to Living room iPad");
        shot(a, "4-asking" + kind);
        say(s, "accepted after 1.3 s", "sent 5% (4.19 MB) at 1.5 s", "sent 24% (20.40 MB) at 2.8 s", "sent 47% (40.30 MB) at 4.2 s");
        shot(a, "5-sending" + kind);
        say(s, "outcome: Delivered after 7.1 s");
        say(status(true), "to send: Drawing.png (4.26 MB)", "sending to Living room iPad",
                "outcome: Failed(\"timed out\") after 9.0 s");

        s = status(false);
        say(s, "request\t9\tfiles\t1\t3.40\t\tLiving room iPad\tiPad\tDrawing 2.png\t", "accepted 9",
                "failed 9: peer closed connection without sending TLS close_notify: https://docs.rs/");
        say(s, "ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x");
        shot(a, "6-ready" + kind);
        say(s, "request\t1\tfiles\t1\t46.03\t\tLiving room iPad\tiPad\tGarden.mp4\tother");
        shot(a, "7-asked-careful" + kind);
        say(s, "declined 1", "request\t1\tfiles\t1\t46.03\t\tLiving room iPad\tiPad\tGarden.mp4\tknown");
        shot(a, "7-asked" + kind);
        say(s, "request\t2\tfiles\t3\t5230.00\t1840.00\tAnna's iPhone\tiPhone\tFilm.mov, Film 2.mov, Notes.pdf\t", "accepted 1");
        shot(a, "7b-no-room" + kind);
        say(s, "declined 2", "receiving 1: 20% (9.20 MB) at 1.2 s", "receiving 1: 62% (28.50 MB) at 3.3 s");
        shot(a, "7c-receiving" + kind);
        say(s, "saved\t1\t/x/Garden.mp4", "received 1: 1 file(s), 46.03 MB in 5.3 s (69.5 Mbit/s)");
        Engine.Shown r = e.results.peek();
        r.detail += "\nSaved in Movies/DongleDrop";
        r.files = Collections.singletonList(new Saver.Saved(Uri.parse("content://x/1"), "Garden.mp4", "video/mp4", "Movies/DongleDrop"));
        e.now = null;
        shot(a, "8-results" + kind);

        for (String l : new String[]{"$ libwirdrop.so receive --fd-stdin", "ready: receiving as Pixel 8 Pro", "exit 0"}) e.say(l);
        ShadowLooper.idleMainLooper();
        Engine.acceptedDevices(a).getParentFile().mkdirs();
        Engine.acceptedDevices(a).createNewFile();
        shot(Robolectric.buildActivity(SettingsActivity.class).create().start().resume().visible().get(), "9-settings" + kind);
        shot(Robolectric.buildActivity(ToolsActivity.class).create().start().resume().visible().get(), "9a-tools" + kind);
        shot(Robolectric.buildActivity(LicencesActivity.class).create().start().resume().visible().get(), "9b-licences" + kind);
    }

    private TransferStatus status(boolean sending) {
        return new TransferStatus(sending, true, new TransferStatus.Sink() {
            @Override
            public void now(TransferStatus.Now n) {
                e.now = n;
            }

            @Override
            public void result(TransferStatus.Result r) {
                e.now = null;
                e.results.addFirst(new Engine.Shown(r));
            }
        });
    }

    private static void say(TransferStatus s, String... lines) {
        for (String l : lines) s.line(l);
    }

    private static void shot(Activity on, String name) throws Exception {
        if (on instanceof MainActivity) ((MainActivity) on).changed();
        ShadowLooper.idleMainLooper();
        View v = on.getWindow().getDecorView();
        Bitmap b = Bitmap.createBitmap(v.getWidth(), v.getHeight(), Bitmap.Config.ARGB_8888);
        v.draw(new Canvas(b));
        try (FileOutputStream out = new FileOutputStream(new File(System.getProperty("screens"), name + ".png"))) {
            b.compress(Bitmap.CompressFormat.PNG, 100, out);
        }
    }
}
