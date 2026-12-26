package app.dongledrop;

import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

/**
 * Turns the engine's output (wirdrop-cli's lines) into what the screen and the notification say
 * while a transfer runs, and a result for each file sent or received or each failure. Called on
 * the thread that reads the engine. Nothing of Android in here, so it runs on real logs anywhere.
 *
 * What the engine says of a failure is for whoever reads its log, which has it; people get plain
 * words (see plain).
 */
final class TransferStatus {
    private static final Pattern TO_SEND = Pattern.compile("^to send: (.*) \\(([0-9.]+) MB\\)$");
    private static final Pattern FOUND = Pattern.compile("^found (.+) \\((?:Some\\(.*\\)|None), verified: (?:true|false)\\) at \\S+$");
    private static final Pattern SENDING_TO = Pattern.compile("^sending to (.+)$");
    private static final Pattern ACCEPTED = Pattern.compile("^accepted after ([0-9.]+) s$");
    private static final Pattern SENT = Pattern.compile("^sent ([0-9]+)% \\(([0-9.]+) MB\\) at ([0-9.]+) s$");
    private static final Pattern OUTCOME = Pattern.compile("^outcome: (Delivered|Declined|Failed\\((.*)\\)) after ([0-9.]+) s$");
    private static final Pattern READY = Pattern.compile("^ready: receiving as (.+) on \\S+ into .*$");
    private static final Pattern ACCEPTED_REQUEST = Pattern.compile("^accepted ([0-9]+)$");
    private static final Pattern DECLINED = Pattern.compile("^declined ([0-9]+)$");
    private static final Pattern URLS = Pattern.compile("^urls ([0-9]+): (.*)$");
    private static final Pattern RECEIVING = Pattern.compile("^receiving ([0-9]+): ([0-9]+)% \\(([0-9.]+) MB\\) at ([0-9.]+) s$");
    private static final Pattern RECEIVED = Pattern.compile("^received ([0-9]+): ([0-9]+) file\\(s\\), ([0-9.]+) MB in ([0-9.]+) s .*$");
    private static final Pattern FAILED = Pattern.compile("^failed ([0-9]+): (.*)$");
    private static final Pattern IGNORED = Pattern.compile("^ignored [0-9]+: (.*)$");
    private static final Pattern WITHDRAWN = Pattern.compile("^withdrawn ([0-9]+)$");

    enum Phase {
        /** The adapter and AirDrop are coming up. */
        STARTING,
        /** Waiting for someone to send to us. */
        READY,
        /** Looking for receivers; the person picks one (or the options name it). */
        LOOKING,
        /** The other device asks its person whether to accept. */
        ASKING,
        /** Someone wants to send to us: the person here accepts or declines. */
        OFFERED,
        MOVING,
        STOPPING,
        /** A test (hopbench), not a transfer. */
        TEST
    }

    /** For a percentage: a bar that just moves (no figure yet), or no bar at all. */
    static final int MOVING = -1, NO_BAR = -2;

    /** What happens now. */
    static final class Now {
        final Phase phase;
        final String heading, detail, figures;
        /** 0 to 100, MOVING or NO_BAR. */
        final int percent;
        /** OFFERED: which request the answer is for, whether what it offers fits, and what to be careful about, if anything. */
        final String request, caution;
        final boolean fits;

        Now(Phase phase, String heading, String detail, String figures, int percent) {
            this(phase, heading, detail, figures, percent, null, true, "");
        }

        Now(Phase phase, String heading, String detail, String figures, int percent, String request, boolean fits, String caution) {
            this.request = request;
            this.caution = caution;
            this.fits = fits;
            this.phase = phase;
            this.heading = heading;
            this.detail = detail;
            this.figures = figures;
            this.percent = percent;
        }
    }

    /** What a "Try again" on a result does. */
    enum Again { NO, SEND, RECEIVE }

    /** What came of a transfer. */
    static final class Result {
        final boolean ok;
        final String what, detail;
        final Again again;
        /** Received: where the engine put the files. */
        final List<String> paths;

        Result(boolean ok, String what, String detail, Again again, List<String> paths) {
            this.ok = ok;
            this.what = what;
            this.detail = detail;
            this.again = again;
            this.paths = paths;
        }

        static Result failed(String what, String why, Again again) {
            return new Result(false, what, why, again, Collections.emptyList());
        }
    }

    interface Sink {
        void now(Now n);

        void result(Result r);
    }

    private final Sink sink;
    private final boolean sending;
    /** Sending: whether the person picks the receiver in the app (else the options name it). */
    private final boolean listing;

    private final List<String> files = new ArrayList<>();
    private double totalMb;
    private String target;
    private String lastFound;
    private double acceptedAt = -1;
    private final Speed speed = new Speed();

    /** Receiving: the name Apple devices see; the requests under way, by the engine's ID. */
    private String visibleAs = "this phone";
    private final Map<String, Incoming> incoming = new LinkedHashMap<>();
    /** Whose request was declined without asking, last. */
    private String ignored;
    /** Where the files of a request are, by its ID: said before "received". */
    private final Map<String, List<String>> saved = new HashMap<>();
    /** A result already said how the transfer ended (or failed). */
    private boolean told;

    private static final class Incoming {
        final String sender, files;
        final boolean links;
        final double mb;
        final Speed speed = new Speed();
        /** The person here hasn't answered yet. */
        boolean offered = true;
        /** As shown last, for when another transfer ends first. */
        Now now;

        /** From the engine's line: request, ID, files or links, how many, MB, MB free if short, sender, model, names, whether it knows the sender. */
        Incoming(String[] f) {
            links = f[2].equals("links");
            int count = Integer.parseInt(f[3]);
            mb = Double.parseDouble(f[4]);
            sender = name(f[6]);
            String names = shorten(f[8], 80);
            files = count == 1 ? names : count + (links ? " links: " : " files: ") + names;
            String detail = names + (count > 5 ? ", ..." : "") + (links ? "" : "\n" + mb(mb));
            boolean fits = f[5].isEmpty();
            if (!fits) detail += ". That doesn't fit: this phone has room for " + mb(Double.parseDouble(f[5])) + ".";
            if (f[9].equals("known")) detail += "\nYou've accepted files from it before.";
            String caution = f[9].equals("other") ? "Careful: you've accepted files from a device with this name before, but this one belongs to a different Apple account."
                    : f[9].equals("unproven") ? "Careful: you've accepted files from a device with this name before, but this one doesn't prove that it's the same."
                    : "";
            now = new Now(Phase.OFFERED, sender + " wants to send you " + (links ? count == 1 ? "a link" : "links" : count == 1 ? "a file" : count + " files"),
                    detail, "", NO_BAR, f[1], fits, caution);
        }

        void accepted() {
            offered = false;
            now = new Now(Phase.MOVING, "Receiving from " + sender, files, links ? "" : mb(mb), MOVING);
        }
    }

    /** MB/s over the last few seconds, so it follows the link instead of averaging the start in. */
    private static final class Speed {
        private static final double WINDOW = 3;
        private final ArrayDeque<double[]> last = new ArrayDeque<>();

        /** MB/s now that done MB have gone, secs after the start; 0 while it's too early to say. */
        double at(double done, double secs) {
            if (last.isEmpty()) last.add(new double[]{0, 0});
            last.add(new double[]{done, secs});
            while (last.size() > 2 && secs - last.peek()[1] > WINDOW) last.poll();
            double[] from = last.peek();
            double t = secs - from[1];
            return t < 0.4 ? 0 : (done - from[0]) / t;
        }
    }

    TransferStatus(boolean sending, boolean listing, Sink sink) {
        this.sending = sending;
        this.listing = listing;
        this.sink = sink;
    }

    void line(String line) {
        if (sending) sendLine(line);
        else receiveLine(line);
        if (line.startsWith("error: ")) {
            told = true;
            sink.result(broken(plain(line.substring("error: ".length()))));
        }
    }

    /** The engine has ended with this exit code. */
    void end(int code) {
        if (code != 0 && !told) sink.result(broken(UNKNOWN));
    }

    private Result broken(String why) {
        return sending ? Result.failed("Sending failed", why, Again.SEND)
                : Result.failed("Receiving stopped", why, Again.RECEIVE);
    }

    private void sendLine(String line) {
        Matcher m;
        if ((m = TO_SEND.matcher(line)).matches()) {
            files.add(m.group(1));
            totalMb += Double.parseDouble(m.group(2));
        } else if (line.startsWith("looking for receivers")) {
            looking(listing ? "Choose a device" : "Looking for the Apple device");
        } else if (line.startsWith("that receiver is no longer there")) {
            looking("That device left. Choose another");
        } else if ((m = FOUND.matcher(line)).matches()) {
            lastFound = m.group(1);
            // Named in the options: the engine asks it at once.
            if (!listing) asking(lastFound);
        } else if ((m = SENDING_TO.matcher(line)).matches()) {
            asking(m.group(1));
        } else if ((m = ACCEPTED.matcher(line)).matches()) {
            if (target == null) target = lastFound;
            acceptedAt = Double.parseDouble(m.group(1));
            moving(progress(speed, 0, totalMb, 0), 0);
        } else if ((m = SENT.matcher(line)).matches()) {
            double done = Double.parseDouble(m.group(2)), at = Double.parseDouble(m.group(3));
            moving(progress(speed, done, totalMb, at - Math.max(acceptedAt, 0)), Integer.parseInt(m.group(1)));
        } else if (line.startsWith("stopped during the upload")) {
            told = true;
            sink.result(Result.failed("Sending stopped", what() + " wasn't sent.", Again.SEND));
        } else if ((m = OUTCOME.matcher(line)).matches()) {
            told = true;
            if (m.group(1).equals("Delivered")) {
                sink.result(new Result(true, "Delivered to " + to(), what() + "\n" + mb(totalMb) + " in " + m.group(3) + " s",
                        Again.NO, Collections.emptyList()));
            } else if (m.group(1).equals("Declined")) {
                sink.result(Result.failed(to() + " declined", what() + " wasn't sent.", Again.SEND));
            } else {
                String why = unquote(m.group(2));
                sink.result(ended(why) ? Result.failed(to() + " stopped receiving", what() + " wasn't sent. " + CANCELLED, Again.SEND)
                        : Result.failed("Sending to " + to() + " failed", plain(why), Again.SEND));
            }
        }
    }

    private void looking(String heading) {
        sink.now(new Now(Phase.LOOKING, heading, "Sending " + what() + ", " + mb(totalMb), "", MOVING));
    }

    private void asking(String name) {
        target = name;
        sink.now(new Now(Phase.ASKING, "Waiting for " + name + " to accept", what() + ", " + mb(totalMb), "", MOVING));
    }

    private void moving(String figures, int pct) {
        sink.now(new Now(Phase.MOVING, "Sending to " + to(), what(), figures, pct));
    }

    private void receiveLine(String line) {
        Matcher m;
        if ((m = READY.matcher(line)).matches()) {
            visibleAs = m.group(1);
            ready();
        } else if (line.startsWith("request\t")) {
            String[] f = line.split("\t", -1);
            if (f.length != 10) return;
            incoming.put(f[1], new Incoming(f));
            ready();
        } else if (line.startsWith("saved\t")) {
            String[] f = line.split("\t", 3);
            if (f.length == 3) saved.computeIfAbsent(f[1], id -> new ArrayList<>()).add(path(f[2]));
        } else if ((m = ACCEPTED_REQUEST.matcher(line)).matches()) {
            Incoming in = incoming.get(m.group(1));
            if (in == null) return;
            in.accepted();
            ignored = null;
            ready();
        } else if ((m = DECLINED.matcher(line)).matches()) {
            incoming.remove(m.group(1));
            ready();
        } else if ((m = URLS.matcher(line)).matches()) {
            Incoming in = incoming.remove(m.group(1));
            sink.result(new Result(true, "Link" + (in != null ? " from " + in.sender : ""), m.group(2).replace('\t', '\n'),
                    Again.NO, Collections.emptyList()));
            ready();
        } else if ((m = RECEIVING.matcher(line)).matches()) {
            Incoming in = incoming.get(m.group(1));
            if (in == null) return;
            double done = Double.parseDouble(m.group(3)), at = Double.parseDouble(m.group(4));
            in.now = new Now(Phase.MOVING, in.now.heading, in.files, progress(in.speed, done, in.mb, at), Integer.parseInt(m.group(2)));
            ready();
        } else if ((m = RECEIVED.matcher(line)).matches()) {
            Incoming in = incoming.remove(m.group(1));
            List<String> paths = saved.remove(m.group(1));
            sink.result(new Result(true, "Received" + (in != null ? " from " + in.sender : ""),
                    (in != null ? in.files : m.group(2) + " files") + "\n" + mb(Double.parseDouble(m.group(3))) + " in " + m.group(4) + " s",
                    Again.NO, paths != null ? paths : Collections.emptyList()));
            ready();
        } else if ((m = FAILED.matcher(line)).matches()) {
            Incoming in = incoming.remove(m.group(1));
            String why = m.group(2);
            sink.result(in != null && ended(why) ? Result.failed(in.sender + " stopped sending", in.files + "\n" + CANCELLED, Again.NO)
                    : Result.failed("Receiving" + (in != null ? " from " + in.sender : "") + " failed",
                            plain(why) + "\nThe other device can send it again.", Again.NO));
            ready();
        } else if ((m = IGNORED.matcher(line)).matches()) {
            // Said once, or this would be the nuisance.
            if (m.group(1).equals(ignored)) return;
            ignored = m.group(1);
            sink.result(Result.failed(name(ignored) + " keeps asking",
                    "5 of its requests weren't accepted, so new ones are declined for a few minutes.", Again.NO));
        } else if ((m = WITHDRAWN.matcher(line)).matches()) {
            Incoming in = incoming.remove(m.group(1));
            // Worth knowing if it came while nobody looked. (An accepted one ends so when its
            // sender was tapped twice, and sends on its other request.)
            if (in != null && in.offered) {
                sink.result(Result.failed("Missed from " + in.sender, in.files + "\nNobody accepted it in time, or it was cancelled there.", Again.NO));
            }
            ready();
        }
    }

    /** A path as the engine writes it: %XX for what would break the line. */
    private static String path(String s) {
        return URLDecoder.decode(s.replace("+", "%2B"), StandardCharsets.UTF_8);
    }

    /** A request to answer, else the transfer under way, else waiting for a sender. */
    private void ready() {
        Incoming next = null;
        for (Incoming in : incoming.values()) {
            if (next == null || in.offered && !next.offered) next = in;
        }
        sink.now(next != null ? next.now : new Now(Phase.READY, "Ready to receive",
                "Apple devices nearby see this phone as " + visibleAs + ". You'll be asked before anything is received.", "", NO_BAR));
    }

    /** "12 of 270 MB · 14.2 MB/s · 18 s left". */
    private static String progress(Speed speed, double done, double total, double secs) {
        String s = (total < 0.1 ? mb(done) : total < 1000 ? num(done) : String.format(Locale.ROOT, "%.2f", done / 1000)) + " of " + mb(total);
        double rate = speed.at(done, secs);
        if (rate < 0.05) return s;
        s += String.format(Locale.ROOT, " · %.1f MB/s", rate);
        if (total > done) s += " · " + left((total - done) / rate) + " left";
        return s;
    }

    private static String left(double secs) {
        long s = Math.max(1, Math.round(secs));
        return s < 90 ? s + " s" : (s + 30) / 60 + " min";
    }

    private String to() {
        return target != null ? target : "the Apple device";
    }

    private String what() {
        if (files.isEmpty()) return "Files";
        return files.size() == 1 ? files.get(0) : files.size() + " files";
    }

    private static String mb(double mb) {
        if (mb < 0.1) return String.format(Locale.ROOT, "%.0f KB", mb == 0 ? 0 : Math.max(mb * 1000, 1));
        return mb < 1000 ? num(mb) + " MB" : String.format(Locale.ROOT, "%.2f GB", mb / 1000);
    }

    private static String num(double mb) {
        return String.format(Locale.ROOT, mb < 10 ? "%.1f" : "%.0f", mb);
    }

    private static String name(String sender) {
        return sender.isBlank() ? "An Apple device" : shorten(sender.trim(), 40);
    }

    private static String shorten(String s, int most) {
        return s.length() > most ? s.substring(0, most - 3) + "..." : s;
    }

    private static final String CANCELLED = "It was probably cancelled there.";
    static final String UNKNOWN = "Something went wrong. The log says more: it is in the menu, under Test tools and log.";

    /**
     * Whether the other device ended the connection itself, as it does when its person cancels. A
     * link that is lost says nothing, and times out.
     */
    private static boolean ended(String why) {
        return has(why, "close_notify", "connection closed", "message truncated", "connection reset", "broken pipe", "end of file");
    }

    /** Why something failed, from the engine's words for it, in words for people. */
    static String plain(String why) {
        if (has(why, "no receiver found", "tcp answer", "tls answer", "tls failed", "/discover answer", "connection refused", "connect failed")) {
            return "No Apple device answered. Is its AirDrop set to Everyone, with its screen on?";
        }
        if (has(why, "acceptance timed out")) return "Nobody accepted it in time.";
        if (has(why, "timed out", "too slow", "stopped sending", "stopped reading") || ended(why)) {
            return "The connection was lost. Try again with the two closer together.";
        }
        if (has(why, "no space left", "enospc")) return "This phone has no room left.";
        if (has(why, "usbfwd", "radio")) return "The USB adapter isn't working. Unplug it, plug it back in and try again.";
        if (has(why, "upload refused")) return "The Apple device refused it.";
        if (has(why, "shrank")) return "The file changed while it was being sent.";
        if (has(why, "more than 200 files")) return "At most 200 files can be sent at once.";
        // It starts with the file's name.
        if (has(why, "archive holds files up to")) return why + ".";
        // Said for people as it is, or about an option that someone typed under Test tools.
        if (has(why, "usb adapter was unplugged", "unknown option", "needs a value") || why.startsWith("--")) return sentence(why) + ".";
        return UNKNOWN;
    }

    private static boolean has(String why, String... any) {
        String s = why.toLowerCase(Locale.ROOT);
        for (String a : any) if (s.contains(a)) return true;
        return false;
    }

    /** The engine's reasons start in lower case. */
    private static String sentence(String s) {
        return s.isEmpty() ? s : s.substring(0, 1).toUpperCase(Locale.ROOT) + s.substring(1);
    }

    /** Failed("reason") prints the reason as a Rust string literal. */
    private static String unquote(String s) {
        if (s == null) return "";
        if (s.length() >= 2 && s.startsWith("\"") && s.endsWith("\"")) s = s.substring(1, s.length() - 1);
        return s.replace("\\\"", "\"").replace("\\\\", "\\");
    }
}
