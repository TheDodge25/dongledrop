package app.dongledrop;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertFalse;
import static org.junit.Assert.assertNotNull;
import static org.junit.Assert.assertNull;
import static org.junit.Assert.assertTrue;
import static org.junit.Assert.fail;

import android.app.Application;
import android.app.Notification;
import android.app.NotificationManager;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothManager;
import android.content.Context;
import android.content.Intent;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbManager;
import android.net.Uri;
import android.view.View;
import android.widget.ListAdapter;
import android.widget.ListView;
import android.widget.Switch;
import android.widget.TextView;

import org.junit.Before;
import org.junit.Test;
import org.junit.runner.RunWith;
import org.robolectric.Robolectric;
import org.robolectric.RobolectricTestRunner;
import org.robolectric.RuntimeEnvironment;
import org.robolectric.Shadows;
import org.robolectric.annotation.Config;
import org.robolectric.shadows.ShadowLooper;
import org.robolectric.shadows.ShadowToast;

import java.io.File;
import java.io.RandomAccessFile;
import java.lang.reflect.Field;
import java.nio.file.Files;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.function.BooleanSupplier;

/** Drives Engine through transfers, with a shell script in the engine's place. */
@RunWith(RobolectricTestRunner.class)
@Config(sdk = 37)
public class Flow {
    /** Reads the options a script needs. */
    private static final String OPTIONS = "#!/bin/sh\nwhile [ $# -gt 0 ]; do case $1 in "
            + "--stop-file) stop=$2;; --save) save=$2;; --pick-file) pick=$2;; --answers) answers=$2; mkdir -p \"$2\";; esac; shift; done\n";
    /** Runs until stopped, as the real one does. */
    private static final String UNTIL_STOPPED = "while [ ! -e \"$stop\" ]; do sleep 0.05; done\n";
    /** The same, taking a moment to stop: for tests that look at the app meanwhile. */
    private static final String UNTIL_STOPPED_SLOWLY = UNTIL_STOPPED + "sleep 0.5\n";

    private Engine e;
    private MainActivity a;
    private UsbDevice adapter;
    private File lib;
    /** Every state shown, one after another. */
    private final List<String> seen = new ArrayList<>();

    /** As a new process: Engine is one per process. */
    static void forget() throws Exception {
        Field f = Engine.class.getDeclaredField("it");
        f.setAccessible(true);
        f.set(null, null);
        f = ReceiveTile.class.getDeclaredField("told");
        f.setAccessible(true);
        f.set(null, null);
    }

    @Before
    public void fresh() throws Exception {
        forget();
        lib = Files.createTempDirectory("lib").toFile();
        RuntimeEnvironment.getApplication().getApplicationInfo().nativeLibraryDir = lib.getPath();
        adapter = Adapter.make();
    }

    private void open() {
        a = Robolectric.buildActivity(MainActivity.class).create().start().resume().visible().get();
        e = Engine.get(a);
        e.watch(new Engine.Watcher() {
            @Override
            public void changed() {
                String s = e.now == null ? "-" : e.now.phase + " " + e.now.heading;
                if (seen.isEmpty() || !seen.get(seen.size() - 1).equals(s)) seen.add(s);
            }

            @Override
            public void logged(String line) {
            }
        });
    }

    private void plug(boolean allowed) {
        UsbManager usb = (UsbManager) RuntimeEnvironment.getApplication().getSystemService(Context.USB_SERVICE);
        Shadows.shadowOf(usb).addOrUpdateUsbDevice(adapter, allowed);
    }

    private void engine(String script) throws Exception {
        File f = new File(lib, "libwirdrop.so");
        Files.writeString(f.toPath(), OPTIONS + script);
        assertTrue(f.setExecutable(true));
    }

    private void until(String what, BooleanSupplier b) throws Exception {
        long end = System.currentTimeMillis() + 10_000;
        while (!b.getAsBoolean()) {
            ShadowLooper.idleMainLooper();
            Thread.sleep(10);
            if (System.currentTimeMillis() > end) fail("never " + what + "; saw " + seen);
        }
    }

    private boolean in(TransferStatus.Phase p) {
        return e.now != null && e.now.phase == p;
    }

    private TransferStatus.Result last() {
        return e.results.peek().result;
    }

    @Test
    public void receivesAFileThenStops() throws Exception {
        plug(true);
        open();
        engine("echo 'ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x'\n"
                + request(1, "0.01", "", "a.txt")
                + "while [ ! -e \"$answers/accept-1\" ]; do sleep 0.05; done\necho 'accepted 1'\n"
                + "mkdir -p \"$save\"; echo hi > \"$save/a.txt\"\n"
                + "echo '2026-01-01T00:00:00Z DEBUG a line of the log'\n" + saved(1, "$save/a.txt")
                + "echo '2026-01-01T00:00:00Z DEBUG another'\n" + RECEIVED + UNTIL_STOPPED);
        e.receive();
        until("asked", () -> in(TransferStatus.Phase.OFFERED));
        assertTrue(e.transferring());
        assertTrue(a.findViewById(R.id.accept).isShown());
        a.findViewById(R.id.accept).performClick();
        assertFalse("answered once", a.findViewById(R.id.accept).isEnabled());
        until("saved", () -> !e.results.isEmpty() && !e.results.peek().files.isEmpty());
        assertEquals(List.of("STARTING Starting the adapter", "READY Ready to receive", "OFFERED iPad wants to send you a file",
                "MOVING Receiving from iPad", "READY Ready to receive"), seen);
        assertEquals("a.txt\n10 KB in 0.2 s\nSaved in Download/DongleDrop", e.results.peek().detail);
        e.stop();
        assertTrue(in(TransferStatus.Phase.STOPPING));
        until("stopped", () -> e.now == null);
        assertEquals(1, e.results.size());
    }

    /** The engine's line for a request for one file. */
    private static String request(int id, String mb, String free, String name) {
        return request(id, mb, free, name, "");
    }

    private static String request(int id, String mb, String free, String name, String standing) {
        return "printf 'request\\t" + id + "\\tfiles\\t1\\t" + mb + "\\t" + free + "\\tiPad\\tiPad\\t" + name + "\\t" + standing + "\\n'\n";
    }

    private static final String RECEIVED = "echo 'received 1: 1 file(s), 0.01 MB in 0.2 s (1 Mbit/s)'\n";

    /** The engine's line for where a received file is. */
    private static String saved(int id, String path) {
        return "printf 'saved\\t" + id + "\\t%s\\n' \"" + path + "\"\n";
    }

    private ReceiveTile tile() {
        ReceiveTile t = Robolectric.buildService(ReceiveTile.class).create().get();
        t.onStartListening();
        e = Engine.get(t);
        return t;
    }

    /** What the switch shows: 2 is on, 1 off. */
    private static String says(ReceiveTile t) {
        return t.getQsTile().getState() + " " + t.getQsTile().getSubtitle();
    }

    /** What Android does for a tap: it starts the activity that the tile named. */
    private static SwitchActivity tap(ReceiveTile t) {
        Intent i = Shadows.shadowOf(t.getQsTile().getActivityLaunchForClick()).getSavedIntent();
        assertEquals(SwitchActivity.class.getName(), i.getComponent().getClassName());
        return Robolectric.buildActivity(SwitchActivity.class, i).setup().get();
    }

    private static void allowNotifications() {
        Shadows.shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.POST_NOTIFICATIONS);
    }

    private static void appStayedClosed() {
        assertNull(Shadows.shadowOf(RuntimeEnvironment.getApplication()).getNextStartedActivity());
    }

    private static final String READY = "echo 'ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x'\n";
    /** The same, taking a moment to start. */
    private static final String READY_SLOWLY = "sleep 0.5\n" + READY;

    @Test
    public void theSwitchTurnsReceivingOnAndOff() throws Exception {
        allowNotifications();
        ReceiveTile t = tile();
        assertEquals("1 No adapter", says(t));
        assertTrue(tap(t).isFinishing());
        assertEquals("Plug in the USB Wi-Fi adapter first.", ShadowToast.getTextOfLatestToast());
        assertNull(e.now);
        plug(true);
        t.sendBroadcast(new Intent(UsbManager.ACTION_USB_DEVICE_ATTACHED));
        until("plugged in", () -> says(t).equals("1 Receiving off"));
        engine(READY_SLOWLY + UNTIL_STOPPED_SLOWLY);
        assertTrue(tap(t).isFinishing());
        assertTrue(e.receiving());
        assertEquals("Receiving is turning on.", ShadowToast.getTextOfLatestToast());
        assertEquals("2 Starting", says(t));
        until("ready", () -> says(t).equals("2 Ready to receive"));
        assertTrue(tap(t).isFinishing());
        assertEquals("Receiving is off.", ShadowToast.getTextOfLatestToast());
        assertEquals("1 Stopping", says(t));
        until("off", () -> says(t).equals("1 Receiving off"));
        assertNull(e.now);
        // On, off, and on again before it is off.
        tap(t);
        until("ready again", () -> says(t).equals("2 Ready to receive"));
        tap(t);
        tap(t);
        assertEquals("2 Starting", says(t));
        until("ready once more", () -> says(t).equals("2 Ready to receive"));
        tap(t);
        until("off", () -> says(t).equals("1 Receiving off"));
        assertTrue(e.results.isEmpty());
        appStayedClosed();
    }

    /** Between its turns Android isn't connected, and hears of a change once it is again. */
    @Test
    public void theSwitchIsRightAfterAChangeItMissed() throws Exception {
        plug(true);
        ReceiveTile t = tile();
        t.onStopListening();
        engine(READY + UNTIL_STOPPED);
        e.receive();
        until("ready", () -> in(TransferStatus.Phase.READY));
        assertEquals("1 Receiving off", says(t));
        t.onStartListening();
        assertEquals("2 Ready to receive", says(t));
        e.stop();
        until("off", () -> says(t).equals("1 Receiving off"));
    }

    /** A tap during a transfer, or with a question open, stops nothing. */
    @Test
    public void theSwitchNeverCutsATransferShort() throws Exception {
        allowNotifications();
        plug(true);
        ReceiveTile t = tile();
        engine(READY + request(1, "0.01", "", "a.txt") + "while [ ! -e \"$answers/accept-1\" ]; do sleep 0.05; done\necho 'accepted 1'\n"
                + "echo 'receiving 1: 40% (0.01 MB) at 0.1 s'\n" + UNTIL_STOPPED);
        tap(t);
        until("asked", () -> says(t).equals("2 Accept or decline?"));
        assertNotNull("a notification asks", Shadows.shadowOf(t.getSystemService(NotificationManager.class)).getNotification(2));
        assertTrue(tap(t).isFinishing());
        e.answer("1", true);
        until("receiving", () -> says(t).equals("2 Receiving a file"));
        assertTrue(tap(t).isFinishing());
        assertTrue(ShadowToast.getTextOfLatestToast().startsWith("A transfer is running."));
        assertEquals("2 Receiving a file", says(t));
        assertTrue(in(TransferStatus.Phase.MOVING));
        e.stop();
        until("stopped", () -> e.now == null);
        appStayedClosed();
    }

    /** A search for a device to send to gives way: the tap is for receiving. */
    @Test
    @Config(shadows = NoSocket.class)
    public void theSwitchTakesOverFromASearch() throws Exception {
        allowNotifications();
        plug(true);
        ReceiveTile t = tile();
        File photo = new File(lib, "photo.jpg");
        Files.writeString(photo.toPath(), "hello");
        engine("echo 'to send: photo.jpg (0.01 MB)'\necho 'looking for receivers (300 s)'\n" + UNTIL_STOPPED);
        e.send(Collections.singletonList(Uri.fromFile(photo)));
        until("looking", () -> in(TransferStatus.Phase.LOOKING));
        assertEquals("1 Adapter in use", says(t));
        engine(READY + UNTIL_STOPPED);
        tap(t);
        until("ready", () -> says(t).equals("2 Ready to receive"));
        tap(t);
        until("off", () -> e.now == null);
    }

    /** Where Android must ask something first, only its question shows, not the app. */
    @Test
    public void theSwitchHasAndroidAskFirst() throws Exception {
        plug(false);
        ReceiveTile t = tile();
        engine(READY + UNTIL_STOPPED);
        Application app = RuntimeEnvironment.getApplication();
        SwitchActivity ask = tap(t);
        assertFalse("stays while Android asks about notifications", ask.isFinishing());
        assertNull("not before that is answered", e.now);
        allowNotifications();
        ask.onRequestPermissionsResult(1, new String[]{android.Manifest.permission.POST_NOTIFICATIONS}, new int[]{0});
        assertTrue(e.awaitingAccess());
        assertFalse("stays while Android asks about the adapter", ask.isFinishing());
        plug(true);
        app.sendBroadcast(new Intent("app.dongledrop.USB_PERMISSION").setPackage(app.getPackageName())
                .putExtra(UsbManager.EXTRA_DEVICE, adapter).putExtra(UsbManager.EXTRA_PERMISSION_GRANTED, true));
        until("ready", () -> says(t).equals("2 Ready to receive"));
        assertTrue(ask.isFinishing());
        tap(t);
        until("off", () -> e.now == null);

        // With notifications off it still turns on, and says where to accept.
        Shadows.shadowOf(app.getSystemService(NotificationManager.class)).setNotificationsEnabled(false);
        assertTrue(tap(t).isFinishing());
        assertTrue(e.receiving());
        assertTrue(ShadowToast.getTextOfLatestToast().startsWith("Receiving is on."));
        e.stop();
        until("stopped", () -> e.now == null);
    }

    /** Counts what goes on to SwitchActivity: Robolectric can't start an activity from a tile. */
    public static class Tile extends ReceiveTile {
        int opened;

        @Override
        void open() {
            opened++;
        }
    }

    /** With Quick Settings kept open, a tap comes to the tile, and opens nothing unless there is a question. */
    @Test
    public void theSwitchCanLeaveQuickSettingsOpen() throws Exception {
        allowNotifications();
        Tile t = Robolectric.buildService(Tile.class).create().get();
        t.onStartListening();
        e = Engine.get(t);
        assertNotNull("closes, unless told otherwise", t.getQsTile().getActivityLaunchForClick());
        t.onClick();
        assertEquals(1, t.opened);

        Switch closes = Robolectric.buildActivity(SettingsActivity.class).setup().get().findViewById(R.id.tile_closes);
        assertTrue(closes.isChecked());
        closes.performClick();
        t.onStartListening();
        assertNull("the tap comes to the tile", t.getQsTile().getActivityLaunchForClick());
        t.onClick();
        assertEquals("1 No adapter", says(t));
        assertNull(e.now);

        plug(true);
        engine(READY_SLOWLY + request(1, "0.01", "", "a.txt") + "while [ ! -e \"$answers/accept-1\" ]; do sleep 0.05; done\necho 'accepted 1'\n"
                + "echo 'receiving 1: 40% (0.01 MB) at 0.1 s'\n" + UNTIL_STOPPED);
        t.onClick();
        assertEquals("2 Starting", says(t));
        until("asked", () -> says(t).equals("2 Accept or decline?"));
        e.answer("1", true);
        until("receiving", () -> says(t).equals("2 Receiving a file"));
        t.onClick();
        assertEquals("a transfer goes on", "2 Receiving a file", says(t));
        assertTrue(in(TransferStatus.Phase.MOVING));
        e.stop();
        until("off", () -> says(t).equals("1 Receiving off"));

        engine(READY_SLOWLY + UNTIL_STOPPED_SLOWLY);
        t.onClick();
        until("ready", () -> says(t).equals("2 Ready to receive"));
        t.onClick();
        assertEquals("1 Stopping", says(t));
        until("off", () -> says(t).equals("1 Receiving off"));
        assertEquals(1, t.opened);

        // Android must ask about the adapter first, over the closed Quick Settings.
        plug(false);
        t.onClick();
        assertEquals(2, t.opened);
        assertNull(e.now);

        closes = Robolectric.buildActivity(SettingsActivity.class).setup().get().findViewById(R.id.tile_closes);
        assertFalse("kept", closes.isChecked());
        closes.performClick();
        t.onStartListening();
        assertNotNull(t.getQsTile().getActivityLaunchForClick());
        appStayedClosed();
    }

    /** Off unless chosen, and for the engine to know the next time it starts. */
    @Test
    public void channel6IsAChoice() throws Exception {
        plug(true);
        open();
        engine(READY + UNTIL_STOPPED);
        for (boolean on : new boolean[]{false, true, false}) {
            Switch six = Robolectric.buildActivity(SettingsActivity.class).setup().get().findViewById(R.id.channel_6);
            if (six.isChecked() != on) six.performClick();
            e.log.clear();
            e.receive();
            until("ready", () -> in(TransferStatus.Phase.READY));
            assertEquals(on, e.log.stream().anyMatch(l -> l.startsWith("$ ") && l.contains(" --channel-6")));
            e.stop();
            until("stopped", () -> e.now == null);
        }
        assertFalse(Engine.channel6(a));
    }

    /** A long press on the tile: Android looks for who answers this, and it is the app's screen. */
    @Test
    public void aLongPressOnTheTileOpensTheApp() {
        Application app = RuntimeEnvironment.getApplication();
        Intent i = new Intent("android.service.quicksettings.action.QS_TILE_PREFERENCES").setPackage(app.getPackageName());
        assertEquals(MainActivity.class.getName(), app.getPackageManager().resolveActivity(i, 0).activityInfo.name);
    }

    /** Any name: the engine writes what would break its lines as %XX. */
    @Test
    public void savesFilesWithOddNames() throws Exception {
        plug(true);
        open();
        engine("mkdir -p \"$save\"; printf hi > \"$save/$(printf 'a\\tb + 5%%.txt')\"\n" + saved(1, "$save/a%09b + 5%25.txt") + RECEIVED + UNTIL_STOPPED);
        e.receive();
        until("saved", () -> !e.results.isEmpty() && !e.results.peek().files.isEmpty());
        assertEquals("a\tb + 5%.txt", e.results.peek().files.get(0).name);
        e.stop();
        until("stopped", () -> e.now == null);
    }

    /** What an earlier run left is saved when the app starts; what is half written isn't. */
    @Test
    public void savesWhatWasLeftBehind() throws Exception {
        File in = new File(RuntimeEnvironment.getApplication().getExternalFilesDir(null), "AirDrop");
        assertTrue(new File(in, ".owly-staging-1").mkdirs());
        Files.writeString(new File(in, "film.mp4").toPath(), "film");
        open();
        until("saved", () -> !e.results.isEmpty());
        assertEquals("Saved from an earlier transfer", last().what);
        assertEquals("film.mp4\nSaved in Movies/DongleDrop", e.results.peek().detail);
        assertEquals(1, e.results.peek().files.size());
        assertFalse(new File(in, "film.mp4").exists());
        assertTrue(new File(in, ".owly-staging-1").exists());
    }

    private Notification question() {
        NotificationManager nm = a.getSystemService(NotificationManager.class);
        return Shadows.shadowOf(nm).getNotification(2);
    }

    /** With no window open (the phone locked, say), a notification asks. */
    @Test
    public void declinesFromTheNotification() throws Exception {
        plug(true);
        open();
        engine("echo 'ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x'\n" + request(1, "0.01", "", "a.txt")
                + "while [ ! -e \"$answers/decline-1\" ]; do sleep 0.05; done\necho 'declined 1'\n"
                + request(2, "0.01", "", "b.txt") + "echo 'withdrawn 2'\n" + UNTIL_STOPPED);
        e.receive();
        until("asked", () -> in(TransferStatus.Phase.OFFERED));
        assertNull("no notification while the app shows the question", question());
        e.onScreen(false);
        Notification n = question();
        assertEquals("iPad wants to send you a file", n.extras.getString(Notification.EXTRA_TITLE));
        assertEquals(2, n.actions.length);
        assertEquals("Decline", n.actions[0].title.toString());
        n.actions[0].actionIntent.send();
        until("declined, then missed", () -> !e.results.isEmpty());
        assertNull(question());
        assertEquals("Missed from iPad", last().what);
        until("ready", () -> in(TransferStatus.Phase.READY));
        // One that is over changes nothing.
        e.answer("2", true);
        e.answer("1", true);
        assertNull(e.answered);
        e.onScreen(true);
        e.stop();
        until("stopped", () -> e.now == null);
    }

    @Test
    public void whatDoesNotFitCantBeAccepted() throws Exception {
        plug(true);
        open();
        engine("echo 'ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x'\n" + request(1, "4300.00", "912.00", "film.mov") + UNTIL_STOPPED);
        e.receive();
        until("asked", () -> in(TransferStatus.Phase.OFFERED));
        assertEquals("film.mov\n4.30 GB. That doesn't fit: this phone has room for 912 MB.", e.now.detail);
        assertFalse(a.findViewById(R.id.accept).isShown());
        assertTrue(a.findViewById(R.id.decline).isShown());
        e.answer("1", true);
        assertNull(e.answered);
        e.stop();
        until("stopped", () -> e.now == null);
    }

    /** A device that uses an accepted one's name is still for the person to judge, but never without a warning. */
    @Test
    public void warnsOfAnotherDeviceWithTheSameName() throws Exception {
        plug(true);
        open();
        engine(READY + request(1, "0.01", "", "a.txt", "other") + "while [ ! -e \"$answers/decline-1\" ]; do sleep 0.05; done\necho 'declined 1'\n"
                + request(2, "0.01", "", "b.txt", "unproven") + "while [ ! -e \"$answers/decline-2\" ]; do sleep 0.05; done\necho 'declined 2'\n"
                + request(3, "0.01", "", "c.txt", "known") + UNTIL_STOPPED);
        e.receive();
        until("asked", () -> in(TransferStatus.Phase.OFFERED));
        TextView caution = a.findViewById(R.id.caution);
        assertTrue(caution.isShown());
        assertTrue(caution.getText().toString(), caution.getText().toString().endsWith("belongs to a different Apple account."));
        assertTrue(a.findViewById(R.id.accept).isShown());
        e.onScreen(false);
        for (String key : new String[]{Notification.EXTRA_TEXT, Notification.EXTRA_BIG_TEXT}) {
            assertTrue(key, question().extras.getCharSequence(key).toString().startsWith("Careful: "));
        }
        e.onScreen(true);
        e.answer("1", false);
        until("asked again", () -> in(TransferStatus.Phase.OFFERED) && "2".equals(e.now.request));
        assertTrue(caution.getText().toString(), caution.isShown() && caution.getText().toString().endsWith("doesn't prove that it's the same."));
        e.answer("2", false);
        until("asked by a known one", () -> in(TransferStatus.Phase.OFFERED) && "3".equals(e.now.request));
        assertFalse(caution.isShown());
        assertEquals("c.txt\n10 KB\nYou've accepted files from it before.", e.now.detail);
        e.stop();
        until("stopped", () -> e.now == null);
        assertFalse(caution.isShown());
    }

    @Test
    public void forgetsAcceptedDevices() throws Exception {
        assertFalse(Robolectric.buildActivity(SettingsActivity.class).setup().get().findViewById(R.id.forget).isShown());
        File kept = Engine.acceptedDevices(RuntimeEnvironment.getApplication());
        assertTrue(kept.getParentFile().mkdirs());
        Files.writeString(kept.toPath(), "x y\n");
        View forget = Robolectric.buildActivity(SettingsActivity.class).setup().get().findViewById(R.id.forget);
        assertTrue(forget.isShown());
        forget.performClick();
        assertFalse(kept.exists() || forget.isShown());
    }

    /** Another adapter with the chip can be used, with a word of warning, unless the tested one is there too. */
    @Test
    public void saysWhenTheAdapterIsUntested() throws Exception {
        UsbManager usb = (UsbManager) RuntimeEnvironment.getApplication().getSystemService(Context.USB_SERVICE);
        Shadows.shadowOf(usb).addOrUpdateUsbDevice(Adapter.make(0x0bda, 0x1a2b, "/dev/bus/usb/001/003"), true);
        open();
        assertNull("not one of these adapters", e.adapter());
        assertFalse(a.findViewById(R.id.receive).isEnabled());
        UsbDevice other = Adapter.make(0x7392, 0xb822, "/dev/bus/usb/001/004");
        Shadows.shadowOf(usb).addOrUpdateUsbDevice(other, true);
        a.changed();
        TextView says = a.findViewById(R.id.adapter);
        assertTrue(says.getText().toString(), says.getText().toString().contains("hasn't been tested"));
        assertTrue(a.findViewById(R.id.receive).isEnabled());
        plug(true);
        a.changed();
        assertEquals(adapter, e.adapter());
        assertEquals("USB adapter connected", says.getText().toString());
    }

    /** Said once for all the requests the engine declines by itself. */
    @Test
    public void aDeviceThatKeepsAskingIsNamedOnce() throws Exception {
        plug(true);
        open();
        engine("echo 'ready: receiving as Pixel 8 Pro on [fe80::1]:8771 into /x'\n"
                + "echo 'ignored 6: iPad'\necho 'ignored 7: iPad'\n" + request(8, "0.01", "", "a.txt") + UNTIL_STOPPED);
        e.receive();
        until("asked", () -> in(TransferStatus.Phase.OFFERED));
        assertEquals(1, e.results.size());
        assertEquals("iPad keeps asking", last().what);
        e.stop();
        until("stopped", () -> e.now == null);
    }

    /** What the screen says when the engine says this. */
    private static String told(boolean sending, String... lines) {
        List<TransferStatus.Result> all = new ArrayList<>();
        TransferStatus s = new TransferStatus(sending, true, new TransferStatus.Sink() {
            @Override
            public void now(TransferStatus.Now n) {
            }

            @Override
            public void result(TransferStatus.Result r) {
                all.add(r);
            }
        });
        for (String l : lines) s.line(l);
        assertEquals(1, all.size());
        assertFalse(all.get(0).ok);
        return all.get(0).what + "\n" + all.get(0).detail;
    }

    private static String receiving(String why) {
        return told(false, "request\t1\tfiles\t1\t46.03\t\tAnna's iPad\tiPad\ta.mp4\t", "accepted 1", "failed 1: " + why);
    }

    private static String sending(String outcome) {
        return told(true, "to send: a.mp4 (46.03 MB)", "sending to Anna's iPad", "accepted after 1.0 s", "outcome: Failed(\"" + outcome + "\") after 9.0 s");
    }

    /** Why a transfer failed is said for people; the engine's own words stay in the log. */
    @Test
    public void saysInPlainWordsWhatWentWrong() {
        String eof = "peer closed connection without sending TLS close_notify: https://docs.rs/rustls/latest/rustls/manual/_03_howto/index.html#unexpected-eof";
        assertEquals("Anna's iPad stopped sending\na.mp4\nIt was probably cancelled there.", receiving(eof));
        assertEquals("Anna's iPad stopped sending\na.mp4\nIt was probably cancelled there.", receiving("HTTP message truncated"));
        assertEquals("Anna's iPad stopped receiving\na.mp4 wasn't sent. It was probably cancelled there.", sending("connection closed before a response"));
        String lost = "The connection was lost. Try again with the two closer together.";
        for (String why : new String[]{"upload too slow", "the sender stopped sending", "timed out"}) {
            assertEquals("Receiving from Anna's iPad failed\n" + lost + "\nThe other device can send it again.", receiving(why));
        }
        assertEquals("Sending to Anna's iPad failed\n" + lost, sending("timed out"));
        assertEquals("Sending to Anna's iPad failed\nNobody accepted it in time.", sending("acceptance timed out"));
        assertTrue(receiving("No space left on device (os error 28)").contains("This phone has no room left."));
        assertEquals("Sending failed\na.mp4 is too large: AirDrop's archive holds files up to 8.5 GB.",
                told(true, "error: a.mp4 is too large: AirDrop's archive holds files up to 8.5 GB"));
        assertEquals("Receiving stopped\nUnknown option --colour.", told(false, "error: unknown option --colour"));
        assertTrue(told(true, "error: TCP up, no TLS answer").startsWith("Sending failed\nNo Apple device answered."));
        assertTrue(told(true, "error: tcp connect failed").startsWith("Sending failed\nNo Apple device answered."));
        assertTrue(told(false, "error: usbfwd did not bring the radio up in time").contains("The USB adapter isn't working."));
        // Anything else, whatever it is.
        for (String why : new String[]{"bad CPIO header: mode", "archive entry \"x\" wasn't in the /Ask", "malformed HTTP: chunk", "awdl0 closed", "upload refused with 500"}) {
            for (String said : new String[]{receiving(why), sending(why.replace("\"", "\\\"")), told(true, "error: " + why)}) {
                assertFalse(said, said.matches("(?s).*(CPIO|HTTP|/Ask|awdl|500|archive).*"));
            }
        }
    }

    /** Each screen behind the menu says what it is, and its arrow goes back. */
    @Test
    public void theArrowGoesBack() {
        Map<Class<? extends SubScreen>, String> all = Map.of(SettingsActivity.class, "Settings",
                ToolsActivity.class, "Test tools and log", LicencesActivity.class, "Version and licences");
        all.forEach((c, title) -> {
            SubScreen s = Robolectric.buildActivity(c).setup().get();
            assertEquals(title, ((TextView) s.findViewById(R.id.screen)).getText().toString());
            assertFalse(s.isFinishing());
            assertTrue(s.findViewById(R.id.back).performClick());
            assertTrue(title, s.isFinishing());
        });
    }

    /** Everything the app is built from, each with its text, and laid out for a narrow screen. */
    @Test
    public void showsTheLicences() {
        LicencesActivity l = Robolectric.buildActivity(LicencesActivity.class).create().start().resume().visible().get();
        ListAdapter all = ((ListView) l.findViewById(R.id.list)).getAdapter();
        TextView version = l.findViewById(R.id.text);
        assertTrue(version.getText().toString(), version.getText().toString().matches("DongleDrop [0-9.]+\n(?s).*"));
        StringBuilder titles = new StringBuilder();
        for (int i = 1; i < all.getCount(); i++) {
            String[] s = all.getItem(i).toString().split("\n", 2);
            assertTrue(s[0], s[1].length() > 400);
            titles.append(s[0]).append('\n');
        }
        for (String name : new String[]{"WirDrop", "rtw88", "Realtek firmware", "owly", "smoltcp", "tokio-smoltcp", "Rust standard", "ring", "rustls"}) {
            assertTrue(name, titles.toString().contains(name));
        }
        assertEquals("One line.\n\n* a point\n* another point\n\nCopyright", LicencesActivity.flow("\n# One\nline.\n\n* a\n  point\n* another\n  point\n\nCopyright\n"));
    }

    /** Only files the engine received are moved to where every app sees them. */
    @Test
    public void neverSavesOneOfTheAppsOwnFiles() throws Exception {
        plug(true);
        open();
        File key = new File(a.getFilesDir(), "key");
        Files.writeString(key.toPath(), "secret");
        for (String path : new String[]{key.getPath(), "$save/../../files/key", "$save"}) {
            engine("mkdir -p \"$save\"\n" + saved(1, path) + RECEIVED);
            e.clearResults();
            e.receive();
            until("ended", () -> e.now == null && !e.results.isEmpty());
            assertFalse(path, last().ok);
            assertTrue(key.exists());
        }
        File dir = new File(lib, "in");
        assertTrue(dir.mkdirs());
        assertTrue(Engine.inside(dir, dir + "/a/b.jpg"));
        assertFalse(Engine.inside(dir, dir + "/../lib"));
        Files.createSymbolicLink(new File(dir, "link").toPath(), key.toPath());
        assertFalse(Engine.inside(dir, dir + "/link"));
    }

    /** Another app may share what a provider hands out, not a path: that could be a file of ours. */
    @Test
    public void anotherAppCantHaveUsSendOurOwnFiles() throws Exception {
        plug(true);
        File key = new File(RuntimeEnvironment.getApplication().getFilesDir(), "key");
        Files.writeString(key.toPath(), "secret");
        for (String u : new String[]{"file://" + key, "FILE://" + key, key.getPath(), "android.resource://app.dongledrop/1", "http://x/y"}) {
            assertFalse(u, MainActivity.shareable(Uri.parse(u)));
            Intent i = new Intent(Intent.ACTION_SEND).setType("*/*").putExtra(Intent.EXTRA_STREAM, Uri.parse(u));
            MainActivity m = Robolectric.buildActivity(MainActivity.class, i).create().start().resume().get();
            assertNull(u, Engine.get(m).now);
            ArrayList<Uri> two = new ArrayList<>(List.of(Uri.parse(u), Uri.parse(u)));
            i = new Intent(Intent.ACTION_SEND_MULTIPLE).setType("*/*").putParcelableArrayListExtra(Intent.EXTRA_STREAM, two);
            m = Robolectric.buildActivity(MainActivity.class, i).create().start().resume().get();
            assertNull(u, Engine.get(m).now);
        }
        assertFalse(MainActivity.shareable(null));
        assertTrue(MainActivity.shareable(Uri.parse("content://media/external/images/media/1")));
    }

    @Test
    public void movesALargeFilePieceByPiece() throws Exception {
        byte[] all = new byte[100_003];
        new java.util.Random(1).nextBytes(all);
        for (int size : new int[]{0, 1, 4096, 8192, all.length}) {
            File from = new File(lib, "from"), to = new File(lib, "to");
            Files.write(from.toPath(), java.util.Arrays.copyOf(all, size));
            to.delete();
            try (RandomAccessFile in = new RandomAccessFile(from, "rw"); RandomAccessFile out = new RandomAccessFile(to, "rw")) {
                Saver.move(in.getChannel(), out.getChannel(), 4096);
            }
            assertEquals(0, from.length());
            org.junit.Assert.assertArrayEquals(java.util.Arrays.copyOf(all, size), Files.readAllBytes(to.toPath()));
        }
    }

    @Test
    public void keepsOnlyTheNewestLogs() throws Exception {
        plug(true);
        open();
        File dir = a.getExternalFilesDir(null), left = new File(dir, "AirDrop/.owly-staging-x");
        for (int k = 10; k < 60; k++) Files.writeString(new File(dir, (k % 2 == 0 ? "send-202001" : "airdrop-202001") + k + "-000000.txt").toPath(), "x");
        Files.writeString(new File(dir, "keep.txt").toPath(), "x");
        assertTrue(left.mkdirs());
        Files.writeString(new File(left, "half").toPath(), "x");
        engine("exit 0\n");
        e.receive();
        until("ended", () -> e.now == null);
        String[] logs = dir.list((d, n) -> n.matches(".*-[0-9]{8}-[0-9]{6}\\.txt"));
        assertEquals(30, logs.length);
        assertTrue(new File(dir, "airdrop-20200159-000000.txt").exists());
        assertFalse(new File(dir, "send-20200110-000000.txt").exists());
        assertTrue(new File(dir, "keep.txt").exists());
        assertFalse(left.exists());
    }

    /** A send whose Bluetooth is off says so where it is seen, and stops saying so once it is on. */
    @Test
    @Config(shadows = NoSocket.class)
    public void saysThatBluetoothIsOff() throws Exception {
        plug(true);
        open();
        File photo = new File(lib, "photo.jpg");
        Files.writeString(photo.toPath(), "hello");
        engine("echo 'to send: photo.jpg (0.01 MB)'\necho 'looking for receivers (300 s)'\n" + UNTIL_STOPPED);
        BluetoothAdapter bt = a.getSystemService(BluetoothManager.class).getAdapter();
        e.send(Collections.singletonList(Uri.fromFile(photo)));
        until("not allowed", () -> in(TransferStatus.Phase.LOOKING) && e.wake == Engine.Wake.NOT_ALLOWED);
        assertTrue(a.findViewById(R.id.fix).isShown());
        Shadows.shadowOf(RuntimeEnvironment.getApplication()).grantPermissions(android.Manifest.permission.BLUETOOTH_ADVERTISE);
        Shadows.shadowOf(bt).setState(BluetoothAdapter.STATE_OFF);
        e.wakeAgain();
        assertEquals(Engine.Wake.OFF, e.wake);
        assertTrue(a.findViewById(R.id.warning).isShown());
        Shadows.shadowOf(bt).setState(BluetoothAdapter.STATE_ON);
        a.sendBroadcast(new Intent(BluetoothAdapter.ACTION_STATE_CHANGED));
        until("on", () -> e.wake == Engine.Wake.ON);
        assertFalse(a.findViewById(R.id.warning).isShown());
        e.stop();
        until("stopped", () -> e.now == null);
    }

    @Test
    @Config(shadows = NoSocket.class)
    public void sendsToTheDevicePicked() throws Exception {
        plug(true);
        open();
        File photo = new File(lib, "photo.jpg");
        Files.writeString(photo.toPath(), "hello");
        engine("echo 'to send: photo.jpg (0.01 MB)'\necho 'looking for receivers (300 s)'\n"
                + "printf 'receiver\\tid-1\\tiPad\\tiPad13,8\\ttrue\\n'\nprintf 'receiver\\tid-2\\tMac\\t\\ttrue\\n'\nprintf 'receiver-lost\\tid-2\\n'\n"
                + "while [ ! -e \"$pick\" ]; do sleep 0.05; done\n[ \"$(cat \"$pick\")\" = id-1 ] || exit 5\n"
                + "echo 'sending to iPad'\necho 'accepted after 0.1 s'\necho 'sent 100% (0.01 MB) at 0.2 s'\necho 'outcome: Delivered after 0.3 s'\n");
        e.send(Collections.singletonList(Uri.fromFile(photo)));
        until("found just the iPad", () -> e.receivers.size() == 1 && e.receivers.containsKey("id-1"));
        e.pick(e.receivers.get("id-1"));
        until("ended", () -> e.now == null);
        assertTrue(last().ok);
        assertEquals("Delivered to iPad", last().what);
    }

    @Test
    public void saysWhyTheEngineFailedAndTriesAgain() throws Exception {
        plug(true);
        open();
        engine("echo 'error: the USB adapter was unplugged or stopped working'\nexit 1\n");
        e.receive();
        until("ended", () -> e.now == null);
        assertEquals("The USB adapter was unplugged or stopped working.", last().detail);
        engine("exit 3\n");
        e.again(e.results.peek());
        assertTrue(e.results.isEmpty());
        until("ended again", () -> e.now == null && !e.results.isEmpty());
        assertEquals(TransferStatus.Again.RECEIVE, last().again);
    }

    @Test
    public void aNewJobStopsTheOneBefore() throws Exception {
        plug(true);
        open();
        engine("echo 'ready: receiving as One on [fe80::1]:8771 into /x'\n" + UNTIL_STOPPED + "sleep 0.3\n");
        e.receive();
        until("ready", () -> in(TransferStatus.Phase.READY));
        engine("echo 'ready: receiving as Two on [fe80::1]:8771 into /x'\n" + UNTIL_STOPPED);
        e.receive();
        until("ready again", () -> in(TransferStatus.Phase.READY) && e.now.detail.contains("Two"));
        assertTrue(e.results.isEmpty());
        e.stop();
        until("stopped", () -> e.now == null);
    }

    @Test
    public void stopsBeforeItStarted() throws Exception {
        plug(true);
        open();
        engine(UNTIL_STOPPED);
        e.receive();
        e.stop();
        until("stopped", () -> e.now == null);
        assertTrue(e.results.isEmpty());
    }

    @Test
    public void accessRefused() throws Exception {
        plug(false);
        open();
        e.receive();
        assertTrue(in(TransferStatus.Phase.STARTING));
        e.stop();
        assertNull(e.now);
        e.receive();
        a.sendBroadcast(new Intent("app.dongledrop.USB_PERMISSION").setPackage(a.getPackageName())
                .putExtra(UsbManager.EXTRA_DEVICE, adapter).putExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false));
        until("refused", () -> e.now == null);
        assertEquals("No access to the adapter", last().what);
    }

    @Test
    public void noAdapter() {
        open();
        assertFalse(a.findViewById(R.id.send).isEnabled());
        e.receive();
        assertNull(e.now);
        assertEquals("No USB adapter", last().what);
    }

    /** Android crashes an app that stops a foreground service it hasn't shown yet. */
    @Test
    public void theServiceStopsOnlyOnceItHasStarted() {
        Application app = RuntimeEnvironment.getApplication();
        int first = TransferService.start(app, "x");
        TransferService.stop(app, first);
        assertNull(Shadows.shadowOf(app).getNextStoppedService());
        TransferService s = Robolectric.buildService(TransferService.class).create().startCommand(0, 1).get();
        assertFalse(TransferService.isRunning());
        assertTrue(Shadows.shadowOf(s).isStoppedBySelf());

        int second = TransferService.start(app, "x");
        s = Robolectric.buildService(TransferService.class).create().startCommand(0, 1).get();
        assertTrue(TransferService.isRunning());
        assertFalse(Shadows.shadowOf(s).isStoppedBySelf());
        TransferService.stop(app, first);
        assertNull(Shadows.shadowOf(app).getNextStoppedService());
        TransferService.stop(app, second);
        assertNotNull(Shadows.shadowOf(app).getNextStoppedService());
    }
}
