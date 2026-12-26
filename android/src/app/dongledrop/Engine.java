package app.dongledrop;

import android.Manifest;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.bluetooth.BluetoothAdapter;
import android.bluetooth.BluetoothManager;
import android.bluetooth.le.AdvertiseCallback;
import android.bluetooth.le.AdvertiseData;
import android.bluetooth.le.AdvertiseSettings;
import android.bluetooth.le.BluetoothLeAdvertiser;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.content.pm.PackageManager;
import android.content.res.XmlResourceParser;
import android.database.Cursor;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbDeviceConnection;
import android.hardware.usb.UsbManager;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.net.LocalSocketAddress;
import android.net.Uri;
import android.os.Build;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.system.Os;
import android.system.OsConstants;

import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.DataOutputStream;
import java.io.File;
import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.FileWriter;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.nio.charset.StandardCharsets;
import java.security.SecureRandom;
import java.text.SimpleDateFormat;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Date;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import org.xmlpull.v1.XmlPullParser;
import org.xmlpull.v1.XmlPullParserException;

/**
 * Runs AirDrop on the USB Wi-Fi adapter, for whichever of the app's windows are open (sharing a
 * file from another app opens a second one), and keeps what they show. One of it per process.
 *
 * - Receive and send: wirdrop-cli (packaged as libwirdrop.so) runs the AWDL link and AirDrop on a
 *   TCP/IP stack inside the process, and starts usbfwd (libusbfwd.so), the adapter's driver, which
 *   takes the adapter's usbfs fd from its stdin. While a send looks for receivers, this sends the
 *   AirDrop BLE advert that wakes nearby Apple devices (the engine has no Bluetooth here).
 * - Hop tests: hopbench (the radio crate's receive-only hop timer).
 *
 * Android gives an app a usbfs file descriptor for a device once the user allows access. A child
 * process doesn't inherit an app's descriptors (ProcessBuilder closes all but 0-2), so the fd is
 * put on this process's stdin (normally /dev/null) just long enough to start the child with stdin
 * inherited, and the child is told to use fd 0. The engine's output goes to the log on screen and
 * to Android/data/app.dongledrop/files/ for adb pull.
 *
 * Jobs run one after another on one thread, as there is one adapter; starting one stops the one
 * before it. The state below belongs to the UI thread.
 */
final class Engine {
    private static final String ACTION_PERMISSION = "app.dongledrop.USB_PERMISSION";
    /** From the notification: the answer to a request (extras REQUEST and ACCEPT). */
    static final String ACTION_ANSWER = "app.dongledrop.ANSWER", REQUEST = "request", ACCEPT = "accept";
    /** The adapter this is tested with, a TP-Link Archer T3U Nano: vendor and product ID. */
    private static final int TESTED = 0x2357012e;
    /** Apple's Bluetooth company ID, the key of the AirDrop advert's manufacturer data. */
    private static final int APPLE = 0x004c;
    private static final int LOG_LINES = 400;
    private static final int RESULTS = 20;
    /** What the engine is still writing, in the folder of received files. */
    private static final String STAGING = ".owly-staging-";
    /** Log files kept, the newest. */
    private static final int LOG_FILES = 30;
    /** A stopped engine ends within seconds (5 s at most for its shutdown); then it is killed. */
    private static final long KILL_AFTER_MS = 10_000;

    enum Job { RECEIVE, SEND, HOPS, HOPS_SPIN }

    /** The Bluetooth advert that wakes Apple devices for a send: on (or not needed), or why it isn't. */
    enum Wake { ON, NOT_ALLOWED, OFF, FAILED }

    interface Watcher {
        /** Something to show changed. */
        void changed();

        /** A line for the log. */
        void logged(String line);
    }

    /** An Apple device to send to. */
    static final class Receiver {
        final String id, name, model;

        Receiver(String id, String name, String model) {
            this.id = id;
            this.name = name;
            this.model = model;
        }
    }

    /** A result as shown: what came of a transfer, and where its files were saved. */
    static final class Shown {
        final TransferStatus.Result result;
        String detail;
        /** Received files another app can open. */
        List<Saver.Saved> files = Collections.emptyList();

        Shown(TransferStatus.Result result) {
            this.result = result;
            detail = result.detail;
        }
    }

    private static Engine it;

    /** The one engine; from the UI thread. */
    static Engine get(Context c) {
        if (it == null) it = new Engine(c.getApplicationContext());
        return it;
    }

    private final Context c;
    private final UsbManager usb;
    private final Set<Integer> adapters;
    private final Handler ui = new Handler(Looper.getMainLooper());
    private final ExecutorService jobs = Executors.newSingleThreadExecutor(r -> new Thread(r, "job"));
    private final ExecutorService saves = Executors.newSingleThreadExecutor(r -> new Thread(r, "save"));
    private final List<Watcher> watchers = new ArrayList<>();
    /** Windows on screen: with one, a result needs no notification. */
    private int visible;

    /** What happens now, or null when nothing does. */
    TransferStatus.Now now;
    /** The receivers found, while a send looks for one. */
    final Map<String, Receiver> receivers = new LinkedHashMap<>();
    /** What came of the transfers since the app started, newest first. */
    final ArrayDeque<Shown> results = new ArrayDeque<>();
    final ArrayDeque<String> log = new ArrayDeque<>();
    /** The answered request's ID, until the engine says that it took the answer. */
    String answered;
    /** Whether nearby Apple devices are being woken, for a send. */
    Wake wake = Wake.ON;
    /** Android refused the background service: the transfer lasts only while the screen is on. */
    boolean needsScreen;
    /** Extra options for the engine, from the test tools. */
    String options = "";
    String hopArgs = "--channels 44,149 --bw 80 --hops 100 --dwell-ms 50 --mode full,fast,lean,lean+xtal,lean+rxpsel,lean+igi,lean+cck --interleave --dump";

    /** The newest job, running, waiting for the one before it, or for access to the adapter. */
    private Run current;
    private Run awaitingAccess;
    private List<Uri> lastSent = Collections.emptyList();

    private BluetoothLeAdvertiser advertiser;
    private AdvertiseCallback advertising;

    private static final class Run {
        final Job job;
        final List<Uri> uris;
        final String options, hopArgs;
        /** Handed to the jobs thread. */
        boolean launched;
        int service;
        volatile boolean stopped;
        volatile Process process;

        Run(Job job, List<Uri> uris, String options, String hopArgs) {
            this.job = job;
            this.uris = uris;
            this.options = options;
            this.hopArgs = hopArgs;
        }

        boolean airdrop() {
            return job == Job.RECEIVE || job == Job.SEND;
        }

        boolean sending() {
            return job == Job.SEND;
        }

        /** The options don't name the receiver (--to), so the person picks it in the app. */
        boolean picking() {
            return sending() && !split(options).contains("--to");
        }

        TransferStatus.Again again() {
            return job == Job.SEND ? TransferStatus.Again.SEND : job == Job.RECEIVE ? TransferStatus.Again.RECEIVE : TransferStatus.Again.NO;
        }
    }

    private Engine(Context c) {
        this.c = c;
        usb = c.getSystemService(UsbManager.class);
        adapters = adapters(c);
        IntentFilter f = new IntentFilter(ACTION_PERMISSION);
        f.addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED);
        f.addAction(UsbManager.ACTION_USB_DEVICE_DETACHED);
        f.addAction(BluetoothAdapter.ACTION_STATE_CHANGED);
        f.addAction(ACTION_ANSWER);
        c.registerReceiver(new BroadcastReceiver() {
            @Override
            public void onReceive(Context x, Intent i) {
                if (ACTION_PERMISSION.equals(i.getAction())) access(i);
                else if (ACTION_ANSWER.equals(i.getAction())) answer(i.getStringExtra(REQUEST), i.getBooleanExtra(ACCEPT, false));
                else if (BluetoothAdapter.ACTION_STATE_CHANGED.equals(i.getAction())) wakeAgain();
                else changed();
            }
        }, f, Context.RECEIVER_NOT_EXPORTED);
        UsbDevice d = adapter();
        rescue();
        ReceiveTile.refresh(c, this);
        say(d == null ? "No adapter plugged in." : "Adapter: " + String.format(Locale.ROOT, "%04x:%04x", d.getVendorId(), d.getProductId()));
    }

    // Watching.

    void watch(Watcher w) {
        watchers.add(w);
    }

    void unwatch(Watcher w) {
        watchers.remove(w);
    }

    void onScreen(boolean shown) {
        visible += shown ? 1 : -1;
        TransferService.offer(c, visible == 0 && answered == null ? now : null);
    }

    private void changed() {
        for (Watcher w : new ArrayList<>(watchers)) w.changed();
        ReceiveTile.refresh(c, this);
    }

    void say(String s) {
        ui.post(() -> {
            log.add(s);
            if (log.size() > LOG_LINES) log.poll();
            for (Watcher w : new ArrayList<>(watchers)) w.logged(s);
        });
    }

    private void show(Shown s) {
        results.addFirst(s);
        if (results.size() > RESULTS) results.removeLast();
        if (visible == 0) TransferService.result(c, s.result.what, s.detail.replace('\n', ' '));
        changed();
    }

    void clearResults() {
        results.clear();
        changed();
    }

    // What the windows ask for.

    /** The adapter, if it is plugged in. */
    UsbDevice adapter() {
        UsbDevice found = null;
        for (UsbDevice d : usb.getDeviceList().values()) {
            if (adapters.contains(id(d)) && (found == null || tested(d))) found = d;
        }
        return found;
    }

    static boolean tested(UsbDevice d) {
        return id(d) == TESTED;
    }

    private static int id(UsbDevice d) {
        return d.getVendorId() << 16 | d.getProductId();
    }

    /** The adapters in device_filter.xml, which also has Android open the app for them. */
    private static Set<Integer> adapters(Context c) {
        Set<Integer> all = new HashSet<>();
        try (XmlResourceParser p = c.getResources().getXml(R.xml.device_filter)) {
            while (p.next() != XmlPullParser.END_DOCUMENT) {
                if (p.getEventType() != XmlPullParser.START_TAG || !p.getName().equals("usb-device")) continue;
                all.add(p.getAttributeIntValue(null, "vendor-id", 0) << 16 | p.getAttributeIntValue(null, "product-id", 0));
            }
        } catch (IOException | XmlPullParserException e) {
            throw new IllegalStateException(e);
        }
        return all;
    }

    /** Files are on their way, or a person is being asked, here or on the other device. */
    boolean transferring() {
        return now != null && (now.phase == TransferStatus.Phase.MOVING || now.phase == TransferStatus.Phase.ASKING
                || now.phase == TransferStatus.Phase.OFFERED);
    }

    /** Receiving is on, or starting. */
    boolean receiving() {
        return current != null && current.job == Job.RECEIVE && !current.stopped;
    }

    /** Nothing to ask before receiving is turned on, and no screen of ours needed once it is. */
    boolean canReceiveUnseen() {
        UsbDevice d = adapter();
        return d != null && usb.hasPermission(d) && canAsk();
    }

    /** A notification can ask about what someone sends, with no screen of ours up. */
    boolean canAsk() {
        return c.getSystemService(NotificationManager.class).areNotificationsEnabled();
    }

    /** Android is asking whether the app may use the adapter. */
    boolean awaitingAccess() {
        return awaitingAccess != null;
    }

    void receive() {
        begin(new Run(Job.RECEIVE, Collections.emptyList(), options, hopArgs));
    }

    void send(List<Uri> uris) {
        lastSent = new ArrayList<>(uris);
        begin(new Run(Job.SEND, lastSent, options, hopArgs));
    }

    void test(boolean spin) {
        begin(new Run(spin ? Job.HOPS_SPIN : Job.HOPS, Collections.emptyList(), options, hopArgs));
    }

    /** "Try again" on a result, which goes away. */
    void again(Shown s) {
        results.remove(s);
        if (s.result.again == TransferStatus.Again.SEND) send(lastSent);
        else if (s.result.again == TransferStatus.Again.RECEIVE) receive();
    }

    /** Ends what runs now. */
    void stop() {
        Run r = current;
        if (r == null || r.stopped) return;
        r.stopped = true;
        if (awaitingAccess == r) awaitingAccess = null;
        if (!r.launched) {
            // It waits for access to the adapter.
            ended(r);
            return;
        }
        say("Stopping...");
        now = new TransferStatus.Now(TransferStatus.Phase.STOPPING, "Stopping", "", "", TransferStatus.MOVING);
        TransferService.show(c, now.heading, "", TransferService.MOVING);
        Process p = r.process;
        if (r.airdrop()) {
            try {
                stopFile().createNewFile();
            } catch (IOException e) {
                say("error: " + e);
            }
            ui.postDelayed(() -> {
                Process q = r.process;
                if (q != null && q.isAlive()) q.destroyForcibly();
            }, KILL_AFTER_MS);
        } else if (p != null) {
            p.destroy();
        }
        changed();
    }

    /** Sends to a receiver from the list: its ID goes to the engine in a file (--pick-file). */
    void pick(Receiver to) {
        if (now == null || now.phase != TransferStatus.Phase.LOOKING) return;
        // Written whole, then renamed into place.
        File tmp = new File(c.getCacheDir(), "airdrop.pick.tmp");
        try (FileWriter w = new FileWriter(tmp)) {
            w.write(to.id + "\n");
        } catch (IOException e) {
            say("error: " + e);
            return;
        }
        if (!tmp.renameTo(pickFile())) {
            say("Couldn't pass the choice to the engine.");
            return;
        }
        // The engine reads it within half a second and then says so itself.
        now = new TransferStatus.Now(TransferStatus.Phase.ASKING, "Connecting to " + to.name, now.detail, "", TransferStatus.MOVING);
        changed();
    }

    /** Accepts or declines a request: the engine finds the answer as a file (--answers). */
    void answer(String request, boolean accept) {
        // Not one that is over: its notification may still be up for a moment.
        if (request == null || now == null || !request.equals(now.request) || request.equals(answered) || accept && !now.fits) return;
        try {
            if (!new File(answersDir(), (accept ? "accept-" : "decline-") + request).createNewFile()) return;
        } catch (IOException e) {
            say("error: " + e);
            return;
        }
        answered = request;
        TransferService.offer(c, null);
        changed();
    }

    // Running one.

    private void begin(Run r) {
        UsbDevice d = adapter();
        if (d == null) {
            show(new Shown(TransferStatus.Result.failed("No USB adapter", "Plug in the USB Wi-Fi adapter, then try again.", r.again())));
            return;
        }
        stop();
        current = r;
        receivers.clear();
        starting(r, "Starting the adapter");
        if (usb.hasPermission(d)) {
            launch(r, d);
        } else {
            say("Asking for USB access...");
            awaitingAccess = r;
            Intent i = new Intent(ACTION_PERMISSION).setPackage(c.getPackageName());
            usb.requestPermission(d, PendingIntent.getBroadcast(c, 0, i, PendingIntent.FLAG_MUTABLE | PendingIntent.FLAG_UPDATE_CURRENT));
        }
    }

    private void starting(Run r, String what) {
        answered = null;
        wake = Wake.ON;
        now = r.airdrop() ? new TransferStatus.Now(TransferStatus.Phase.STARTING, what, "This takes a few seconds.", "", TransferStatus.MOVING)
                : new TransferStatus.Now(TransferStatus.Phase.TEST, "Hop test running", "The log is under Test tools and log.", "", TransferStatus.MOVING);
        changed();
    }

    /** The user's answer to requestPermission. */
    private void access(Intent i) {
        Run r = awaitingAccess;
        awaitingAccess = null;
        if (r == null || r != current) return;
        UsbDevice d = i.getParcelableExtra(UsbManager.EXTRA_DEVICE, UsbDevice.class);
        if (d != null && i.getBooleanExtra(UsbManager.EXTRA_PERMISSION_GRANTED, false)) {
            say("USB access allowed.");
            launch(r, d);
        } else {
            say("USB access was not allowed.");
            ended(r);
            show(new Shown(TransferStatus.Result.failed("No access to the adapter", "Android asks whether DongleDrop may use it: tap OK there.", r.again())));
        }
    }

    private void launch(Run r, UsbDevice d) {
        if (r.airdrop()) {
            // Here, on the UI thread: the app is in the foreground and may use the adapter, as
            // the service's type needs. Without it, the transfer lasts only while the screen does.
            r.service = TransferService.start(c, r.sending() ? "Sending" : "Receiving");
            needsScreen = r.service == 0;
            if (needsScreen) say("Android didn't let the transfer run in the background.");
        }
        r.launched = true;
        changed();
        jobs.execute(() -> run(r, d));
    }

    /** The job is over (or never ran). */
    private void ended(Run r) {
        TransferService.stop(c, r.service);
        if (r.sending()) stopWake();
        if (r.job == Job.RECEIVE) rescue();
        if (current != r) return;
        TransferService.offer(c, null);
        current = null;
        now = null;
        needsScreen = false;
        receivers.clear();
        changed();
    }

    private TransferStatus.Sink sink(Run r) {
        return new TransferStatus.Sink() {
            @Override
            public void now(TransferStatus.Now n) {
                ui.post(() -> {
                    if (current != r || r.stopped) return;
                    now = n;
                    if (n.request == null || !n.request.equals(answered)) answered = null;
                    TransferService.show(c, n.heading, n.figures.isEmpty() ? n.detail.replace('\n', ' ') : n.figures, n.percent);
                    TransferService.offer(c, visible == 0 && answered == null ? n : null);
                    changed();
                });
            }

            @Override
            public void result(TransferStatus.Result res) {
                ui.post(() -> {
                    Shown s = new Shown(res);
                    if (res.paths.isEmpty()) show(s);
                    else if (res.paths.stream().allMatch(p -> inside(savedTo(), p))) save(s);
                    else {
                        say("error: the engine named a file outside its folder: " + res.paths);
                        fail(r, TransferStatus.UNKNOWN);
                    }
                });
            }
        };
    }

    /** Moves received files to where other apps see them, then shows the result. */
    private void save(Shown s) {
        s.detail += "\nSaving...";
        results.addFirst(s);
        changed();
        saves.execute(() -> {
            List<Saver.Saved> files = new ArrayList<>();
            String where = null, problem = null;
            for (String p : s.result.paths) {
                try {
                    files.addAll(Saver.save(c, new File(p)));
                } catch (Exception e) {
                    problem = "Couldn't save it to the phone's storage." + (String.valueOf(e.getMessage()).contains("ENOSPC") ? " There is no room left." : "");
                    say("error: saving " + p + ": " + e);
                }
            }
            if (!files.isEmpty()) where = "Saved in " + files.get(0).folder;
            String note = problem != null ? problem : where;
            ui.post(() -> {
                s.files = files;
                s.detail = s.result.detail + (note != null ? "\n" + note : "");
                // Shown again, with a notification if no window is open.
                results.remove(s);
                show(s);
            });
        });
    }

    /**
     * Saves what an earlier run received and didn't save: the app was closed, or there was no room.
     * What is being saved now is gone from here by its turn.
     */
    private void rescue() {
        File[] left = savedTo().listFiles((d, n) -> !n.startsWith(STAGING));
        if (left == null || left.length == 0) return;
        saves.execute(() -> {
            List<Saver.Saved> files = new ArrayList<>();
            for (File f : left) {
                try {
                    if (f.exists() && inside(savedTo(), f.getPath())) files.addAll(Saver.save(c, f));
                } catch (Exception e) {
                    say("error: saving " + f + ": " + e);
                }
            }
            if (files.isEmpty()) return;
            String what = files.size() == 1 ? files.get(0).name : files.size() + " files";
            Shown s = new Shown(new TransferStatus.Result(true, "Saved from an earlier transfer",
                    what + "\nSaved in " + files.get(0).folder, TransferStatus.Again.NO, Collections.emptyList()));
            s.files = files;
            ui.post(() -> show(s));
        });
    }

    private void fail(Run r, String why) {
        say("error: " + why);
        ui.post(() -> show(new Shown(TransferStatus.Result.failed(r.sending() ? "Sending failed" : r.airdrop() ? "Receiving failed" : "The test failed",
                why, r.again()))));
    }

    /** What the engine keeps from one run to the next (its --state). */
    private static File stateDir(Context c) {
        return new File(c.getFilesDir(), "state");
    }

    /** The devices someone accepted from, as the engine remembers them. It looks each time, so this can be deleted. */
    static File acceptedDevices(Context c) {
        return new File(stateDir(c), "accepted-devices");
    }

    private File stopFile() {
        return new File(c.getCacheDir(), "airdrop.stop");
    }

    /** Where the engine puts what it receives, until it is saved. */
    private File savedTo() {
        return new File(c.getExternalFilesDir(null), "AirDrop");
    }

    /**
     * Whether path is in dir. The engine reports a received file by its path, which Saver then
     * moves to where every app sees it: never one of our own files, whatever the engine says.
     */
    static boolean inside(File dir, String path) {
        try {
            return new File(path).getCanonicalFile().toPath().startsWith(dir.getCanonicalFile().toPath())
                    && !new File(path).getCanonicalFile().equals(dir.getCanonicalFile());
        } catch (IOException e) {
            return false;
        }
    }

    /** Where the answers to requests go for the engine (its --answers), which empties it as it starts. */
    private File answersDir() {
        return new File(c.getCacheDir(), "airdrop.answers");
    }

    /** Where a tapped receiver's ID goes for the engine (its --pick-file). */
    private File pickFile() {
        return new File(c.getCacheDir(), "airdrop.pick");
    }

    private void run(Run r, UsbDevice d) {
        List<Outgoing> files = new ArrayList<>();
        UsbDeviceConnection conn = null;
        LocalServerSocket server = null;
        String socket = "";
        AtomicBoolean handOverEnded = new AtomicBoolean();
        try {
            // In this order: a stop from now on makes a file the engine sees.
            stopFile().delete();
            pickFile().delete();
            tidy();
            if (r.stopped) return;
            if (r.sending()) {
                try {
                    open(r.uris, files);
                } catch (SecurityException e) {
                    fail(r, "Android no longer lets the app read those files. Choose them again.");
                    return;
                } catch (Exception e) {
                    say("error: reading the files: " + e);
                    fail(r, "Couldn't read the files. Choose them again.");
                    return;
                }
            }
            conn = usb.openDevice(d);
            if (conn == null) {
                fail(r, "Couldn't open the adapter. Unplug it, plug it back in and try again.");
                return;
            }
            if (r.sending()) {
                byte[] tag = new byte[16];
                new SecureRandom().nextBytes(tag);
                StringBuilder name = new StringBuilder("wirdrop-files-");
                for (byte t : tag) name.append(String.format(Locale.ROOT, "%02x", t));
                socket = name.toString();
                server = new LocalServerSocket(socket);
                LocalServerSocket sv = server;
                new Thread(() -> handOver(sv, files, handOverEnded), "handoff").start();
            }
            drive(r, conn, socket);
        } catch (Exception e) {
            say("error: " + e);
            if (!r.stopped) fail(r, TransferStatus.UNKNOWN);
        } finally {
            if (conn != null) conn.close();
            if (server != null) endHandOver(server, socket, handOverEnded);
            closeAll(files);
            ui.post(() -> ended(r));
        }
    }

    /** Deletes old logs, and what a receiving engine that was killed left half written. */
    private void tidy() {
        File[] logs = c.getExternalFilesDir(null).listFiles((d, n) -> n.matches("(send|airdrop|hopbench)-[0-9]{8}-[0-9]{6}\\.txt"));
        if (logs != null && logs.length >= LOG_FILES) {
            // By the time in their names; one more is about to be written.
            Arrays.sort(logs, (a, b) -> stamp(b).compareTo(stamp(a)));
            for (int k = LOG_FILES - 1; k < logs.length; k++) logs[k].delete();
        }
        File[] left = savedTo().listFiles((d, n) -> n.startsWith(STAGING));
        if (left != null) for (File f : left) delete(f);
    }

    private static String stamp(File log) {
        return log.getName().substring(log.getName().indexOf('-'));
    }

    private static void delete(File f) {
        File[] in = f.listFiles();
        if (in != null) for (File g : in) delete(g);
        f.delete();
    }

    /** Runs the job's program on the adapter and reads what it says until it ends. */
    private void drive(Run r, UsbDeviceConnection conn, String socket) throws Exception {
        TransferStatus status = r.airdrop() ? new TransferStatus(r.sending(), r.picking(), sink(r)) : null;
        String stamp = new SimpleDateFormat("yyyyMMdd-HHmmss", Locale.ROOT).format(new Date());
        File out = new File(c.getExternalFilesDir(null), (r.sending() ? "send-" : r.airdrop() ? "airdrop-" : "hopbench-") + stamp + ".txt");
        List<String> cmd = command(r, socket);
        String cmdLine = "$ " + new File(cmd.get(0)).getName() + " " + String.join(" ", cmd.subList(1, cmd.size()));
        say(cmdLine);
        Process p = null;
        try (ParcelFileDescriptor pfd = ParcelFileDescriptor.fromFd(conn.getFileDescriptor());
             FileWriter w = new FileWriter(out)) {
            w.write(cmdLine + "\n");
            FileDescriptor devnull = Os.open("/dev/null", OsConstants.O_RDONLY, 0);
            Os.dup2(pfd.getFileDescriptor(), 0);
            try {
                ProcessBuilder pb = new ProcessBuilder(cmd)
                        .redirectInput(ProcessBuilder.Redirect.INHERIT)
                        .redirectErrorStream(true);
                // The engine's stop file and temporary files go in our cache, not /data/local/tmp.
                pb.environment().put("TMPDIR", c.getCacheDir().getAbsolutePath());
                // Each AirDrop connection and request, to see why a send from an iPhone fails.
                pb.environment().put("RUST_LOG", "info,owly_airdrop::driver::receiver=debug,wirdrop::usernet=debug");
                p = pb.start();
                r.process = p;
            } finally {
                Os.dup2(devnull, 0);
                Os.close(devnull);
            }
            // Stopped while it started: hopbench has no stop file to look for.
            if (r.stopped && !r.airdrop()) p.destroy();
            if (r.sending()) ui.post(() -> {
                if (current == r && !r.stopped) startWake();
            });
            try (BufferedReader in = new BufferedReader(new InputStreamReader(p.getInputStream()))) {
                String line;
                while ((line = in.readLine()) != null) {
                    w.write(line + "\n");
                    w.flush();
                    if (r.picking() && listed(r, line)) continue;
                    if (status != null) status.line(line);
                    // Packet traces go to the file only: on screen they slowed it down.
                    if (!line.contains(" DEBUG ")) say(line);
                }
            }
            int code = p.waitFor();
            if (status != null && !r.stopped) status.end(code);
            else if (status != null) status.end(0);
            w.write("exit " + code + "\n");
            say("exit " + code + ". Log saved to " + out.getAbsolutePath());
        } finally {
            if (p != null && p.isAlive()) {
                p.destroy();
                if (!p.waitFor(2, TimeUnit.SECONDS)) p.destroyForcibly();
            }
        }
    }

    /** Keeps the list of receivers from the engine's lines for it: true if line is one. */
    private boolean listed(Run r, String line) {
        String[] f = line.split("\t", -1);
        if (line.startsWith("receiver\t") && f.length >= 3) {
            Receiver to = new Receiver(f[1], f[2], f.length > 3 ? f[3] : "");
            ui.post(() -> {
                if (current != r) return;
                receivers.put(to.id, to);
                changed();
            });
            return true;
        }
        if (line.startsWith("receiver-lost\t")) {
            ui.post(() -> {
                if (current == r && receivers.remove(f[1]) != null) changed();
            });
            return true;
        }
        return false;
    }

    /** What people chose in Settings. */
    static SharedPreferences settings(Context c) {
        return c.getSharedPreferences("settings", Context.MODE_PRIVATE);
    }

    /** Whether to look for devices on channel 6 too, from the next time the engine starts. */
    static boolean channel6(Context c) {
        return settings(c).getBoolean("channel_6", false);
    }

    static void setChannel6(Context c, boolean on) {
        settings(c).edit().putBoolean("channel_6", on).apply();
    }

    private List<String> command(Run r, String socket) {
        String lib = c.getApplicationInfo().nativeLibraryDir;
        List<String> cmd = new ArrayList<>();
        if (!r.airdrop()) {
            cmd.add(lib + "/libhopbench.so");
            cmd.addAll(Arrays.asList(r.hopArgs.trim().split("\\s+")));
            if (r.job == Job.HOPS_SPIN) cmd.add("--spin");
            cmd.addAll(Arrays.asList("--fd", "0"));
            return cmd;
        }
        cmd.add(lib + "/libwirdrop.so");
        if (r.sending()) {
            cmd.addAll(Arrays.asList("send", "--files-socket", socket));
            // Picking from the list takes the person time: look for up to 5 minutes then.
            if (r.picking()) cmd.addAll(Arrays.asList("--pick-file", pickFile().getAbsolutePath()));
            cmd.addAll(Arrays.asList("--wake-external", "--wait", r.picking() ? "300" : "90"));
        } else {
            cmd.addAll(Arrays.asList("receive", "--answers", answersDir().getAbsolutePath()));
        }
        cmd.addAll(Arrays.asList("--fd-stdin",
                "--usbfwd", lib + "/libusbfwd.so",
                "--state", stateDir(c).getAbsolutePath(),
                "--save", savedTo().getAbsolutePath(),
                "--name", Build.MODEL,
                "--stop-file", stopFile().getAbsolutePath()));
        if (channel6(c)) cmd.add("--channel-6");
        cmd.addAll(split(r.options));
        return cmd;
    }

    /** Splits options on spaces, keeping "quoted words" (a device name) together. */
    private static List<String> split(String s) {
        List<String> out = new ArrayList<>();
        Matcher m = Pattern.compile("\"([^\"]*)\"|(\\S+)").matcher(s);
        while (m.find()) out.add(m.group(1) != null ? m.group(1) : m.group(2));
        return out;
    }

    // The files of a send.

    /** A file to send: the name it arrives as, and the file, open for reading. */
    private static final class Outgoing {
        final String name;
        final ParcelFileDescriptor file;

        Outgoing(String name, ParcelFileDescriptor file) {
            this.name = name;
            this.file = file;
        }
    }

    /**
     * Opens the files to send into files. The engine reads them through what we opened, so nothing
     * is copied first (a 2.3 GB video took 10 s, with nothing on screen) unless a file isn't a
     * plain file (one streamed from the cloud, say).
     */
    private void open(List<Uri> uris, List<Outgoing> files) throws IOException {
        File dir = new File(c.getCacheDir(), "outgoing");
        File[] old = dir.listFiles();
        if (old != null) for (File f : old) f.delete();
        List<String> names = new ArrayList<>();
        for (Uri u : uris) {
            String name = uniqueName(names, displayName(u));
            names.add(name);
            ParcelFileDescriptor f = c.getContentResolver().openFileDescriptor(u, "r");
            if (f == null) throw new IOException("can't open " + name);
            if (f.getStatSize() < 0) {
                f.close();
                f = copied(u, new File(dir, name));
            }
            files.add(new Outgoing(name, f));
        }
    }

    /** Copies what u holds into f, and opens the copy. */
    private ParcelFileDescriptor copied(Uri u, File f) throws IOException {
        f.getParentFile().mkdirs();
        say("Copying " + f.getName() + " first (it isn't a plain file)...");
        try (InputStream in = c.getContentResolver().openInputStream(u);
             OutputStream out = new FileOutputStream(f)) {
            if (in == null) throw new IOException("can't open " + f.getName());
            in.transferTo(out);
        }
        return ParcelFileDescriptor.open(f, ParcelFileDescriptor.MODE_READ_ONLY);
    }

    private static void closeAll(List<Outgoing> list) {
        for (Outgoing o : list) {
            try {
                o.file.close();
            } catch (IOException ignored) {
            }
        }
        list.clear();
    }

    private String displayName(Uri u) {
        try (Cursor q = c.getContentResolver().query(u, new String[]{OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (q != null && q.moveToFirst() && !q.isNull(0)) {
                String n = q.getString(0).replaceAll("[/\\\\\\x00]", "_").trim();
                if (!n.isEmpty() && !n.equals(".") && !n.equals("..")) return n;
            }
        } catch (Exception ignored) {
        }
        String last = u.getLastPathSegment();
        return last == null || last.isEmpty() ? "file" : last.replaceAll("[/\\\\\\x00:]", "_");
    }

    /** name, or "name (2)" and so on if taken already holds it. */
    private static String uniqueName(List<String> taken, String name) {
        if (!taken.contains(name)) return name;
        int dot = name.lastIndexOf('.');
        String base = dot > 0 ? name.substring(0, dot) : name, ext = dot > 0 ? name.substring(dot) : "";
        for (int k = 2; ; k++) {
            String n = base + " (" + k + ")" + ext;
            if (!taken.contains(n)) return n;
        }
    }

    /**
     * Gives the engine the files to send, open, on the socket it connects to (see
     * wirdrop::handoff): "WDF1", the number of files, and each one's name, with their
     * descriptors attached. Only a process of ours may take them.
     */
    private void handOver(LocalServerSocket server, List<Outgoing> files, AtomicBoolean ended) {
        try (LocalSocket s = server.accept()) {
            // The job ended without the engine asking (and woke us up to say so).
            if (ended.get()) return;
            if (s.getPeerCredentials().getUid() != android.os.Process.myUid()) {
                say("Something other than the engine asked for the files; not sending them.");
                return;
            }
            ByteArrayOutputStream b = new ByteArrayOutputStream();
            DataOutputStream d = new DataOutputStream(b);
            d.writeBytes("WDF1");
            d.writeInt(files.size());
            FileDescriptor[] fds = new FileDescriptor[files.size()];
            for (int k = 0; k < files.size(); k++) {
                byte[] name = files.get(k).name.getBytes(StandardCharsets.UTF_8);
                d.writeInt(name.length);
                d.write(name);
                fds[k] = files.get(k).file.getFileDescriptor();
            }
            s.setFileDescriptorsForSend(fds);
            // The descriptors travel with the message, which stays for the engine to read
            // after we close our end.
            OutputStream out = s.getOutputStream();
            out.write(b.toByteArray());
            out.flush();
        } catch (IOException e) {
            if (!ended.get()) say("Couldn't hand the files to the engine: " + e);
        }
    }

    /** Ends handOver if the engine never asked: wakes its accept, then closes the socket. */
    private static void endHandOver(LocalServerSocket server, String name, AtomicBoolean ended) {
        ended.set(true);
        try (LocalSocket wake = new LocalSocket()) {
            wake.connect(new LocalSocketAddress(name));
        } catch (IOException ignored) {
        }
        try {
            server.close();
        } catch (IOException ignored) {
        }
    }

    // Waking Apple devices.

    /**
     * Starts the AirDrop BLE advert: Apple's manufacturer data, an AirDrop TLV (type 5, 18 bytes) with
     * a random 3-byte tag and zero contact hashes, which wakes Apple devices in "Everyone" mode
     * (owly-airdrop proto::ble). Every 100 ms, as Apple devices expect.
     */
    private void startWake() {
        if (advertising != null) return;
        wake = advertise();
        changed();
    }

    /** Bluetooth was turned on or off, or allowed: a send that still looks for devices tries again. */
    void wakeAgain() {
        if (current == null || !current.sending() || current.stopped || current.process == null) return;
        BluetoothAdapter a = bluetooth();
        if (a == null || !a.isEnabled()) stopWake();
        startWake();
    }

    private BluetoothAdapter bluetooth() {
        BluetoothManager bm = c.getSystemService(BluetoothManager.class);
        return bm == null ? null : bm.getAdapter();
    }

    private Wake advertise() {
        if (c.checkSelfPermission(Manifest.permission.BLUETOOTH_ADVERTISE) != PackageManager.PERMISSION_GRANTED) {
            say("No Bluetooth access: only an Apple device whose AirDrop is already awake will be found.");
            return Wake.NOT_ALLOWED;
        }
        BluetoothAdapter a = bluetooth();
        if (a == null || !a.isEnabled()) {
            say("Bluetooth is off: turn it on so Apple devices nearby wake up for AirDrop.");
            return Wake.OFF;
        }
        advertiser = a.getBluetoothLeAdvertiser();
        if (advertiser == null) {
            say("This phone can't send a Bluetooth advert right now.");
            return Wake.FAILED;
        }
        byte[] tag = new byte[3];
        new SecureRandom().nextBytes(tag);
        byte[] payload = {0x05, 0x12, 0x40, tag[0], tag[1], tag[2], 0, 0, 0, 0, 0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0};
        AdvertiseSettings settings = new AdvertiseSettings.Builder()
                .setAdvertiseMode(AdvertiseSettings.ADVERTISE_MODE_LOW_LATENCY)
                .setTxPowerLevel(AdvertiseSettings.ADVERTISE_TX_POWER_HIGH)
                .setConnectable(false)
                .setTimeout(0)
                .build();
        AdvertiseData data = new AdvertiseData.Builder()
                .setIncludeDeviceName(false)
                .setIncludeTxPowerLevel(false)
                .addManufacturerData(APPLE, payload)
                .build();
        advertising = new AdvertiseCallback() {
            @Override
            public void onStartSuccess(AdvertiseSettings s) {
                say("Bluetooth wake advert on: Apple devices nearby in Everyone mode should turn AirDrop on.");
            }

            @Override
            public void onStartFailure(int code) {
                say("Bluetooth wake advert failed (code " + code + ").");
                if (advertising != this) return;
                advertising = null;
                wake = Wake.FAILED;
                Engine.this.changed();
            }
        };
        try {
            advertiser.startAdvertising(settings, data, advertising);
        } catch (SecurityException e) {
            say("Bluetooth wake advert not allowed: " + e.getMessage());
            advertising = null;
            return Wake.NOT_ALLOWED;
        } catch (IllegalStateException e) {
            // Turned off just now.
            say("Bluetooth wake advert failed: " + e.getMessage());
            advertising = null;
            return Wake.OFF;
        }
        return Wake.ON;
    }

    private void stopWake() {
        try {
            if (advertiser != null && advertising != null) advertiser.stopAdvertising(advertising);
        } catch (SecurityException | IllegalStateException ignored) {
            // Not allowed any more, or Bluetooth is off: either way it has stopped.
        }
        advertising = null;
    }
}
