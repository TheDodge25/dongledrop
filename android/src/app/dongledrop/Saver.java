package app.dongledrop;

import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.net.Uri;
import android.os.Environment;
import android.os.FileUtils;
import android.os.ParcelFileDescriptor;
import android.provider.MediaStore;
import android.webkit.MimeTypeMap;

import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.RandomAccessFile;
import java.nio.channels.FileChannel;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;

/**
 * Moves received files from the app's own folder, which Android hides from other apps, to the
 * phone's shared storage: photos to Pictures/DongleDrop, videos to Movies/DongleDrop, anything
 * else to Download/DongleDrop. Adding files there needs no permission.
 */
final class Saver {
    private static final String FOLDER = "DongleDrop";

    /** A saved file: what another app opens it by. */
    static final class Saved {
        final Uri uri;
        final String name, type, folder;

        Saved(Uri uri, String name, String type, String folder) {
            this.uri = uri;
            this.name = name;
            this.type = type;
            this.folder = folder;
        }
    }

    /**
     * Free space to leave when a file is copied whole. With less, it is moved piece by piece, so
     * that a large file needs no second copy's space.
     */
    private static final long LEAVE = 128L << 20;
    private static final long PIECE = 32L << 20;

    private Saver() {
    }

    /** Saves f, or every file in it if it is a folder, and deletes it here. */
    static List<Saved> save(Context c, File f) throws IOException {
        List<Saved> out = new ArrayList<>();
        if (f.isDirectory()) folder(c, f, Environment.DIRECTORY_DOWNLOADS + "/" + FOLDER + "/" + f.getName(), out);
        else out.add(file(c, f, null));
        return out;
    }

    private static void folder(Context c, File dir, String to, List<Saved> out) throws IOException {
        File[] in = dir.listFiles();
        if (in == null) throw new IOException("can't read " + dir.getName());
        Arrays.sort(in);
        for (File f : in) {
            if (f.isDirectory()) folder(c, f, to + "/" + f.getName(), out);
            else out.add(file(c, f, to));
        }
        dir.delete();
    }

    private static Saved file(Context c, File f, String to) throws IOException {
        String type = type(f.getName());
        String folder;
        Uri collection;
        if (to == null && type != null && type.startsWith("image/")) {
            folder = Environment.DIRECTORY_PICTURES + "/" + FOLDER;
            collection = MediaStore.Images.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY);
        } else if (to == null && type != null && type.startsWith("video/")) {
            folder = Environment.DIRECTORY_MOVIES + "/" + FOLDER;
            collection = MediaStore.Video.Media.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY);
        } else {
            folder = to != null ? to : Environment.DIRECTORY_DOWNLOADS + "/" + FOLDER;
            collection = MediaStore.Downloads.getContentUri(MediaStore.VOLUME_EXTERNAL_PRIMARY);
        }
        ContentResolver r = c.getContentResolver();
        ContentValues v = new ContentValues();
        v.put(MediaStore.MediaColumns.DISPLAY_NAME, f.getName());
        if (type != null) v.put(MediaStore.MediaColumns.MIME_TYPE, type);
        v.put(MediaStore.MediaColumns.RELATIVE_PATH, folder);
        // Hidden from other apps until it is whole.
        v.put(MediaStore.MediaColumns.IS_PENDING, 1);
        Uri uri = r.insert(collection, v);
        if (uri == null) throw new IOException("Android refused " + f.getName());
        try (RandomAccessFile in = new RandomAccessFile(f, "rw");
             ParcelFileDescriptor out = r.openFileDescriptor(uri, "rw")) {
            if (out == null) throw new IOException("can't write " + f.getName());
            if (f.getUsableSpace() >= in.length() + LEAVE) FileUtils.copy(in.getFD(), out.getFileDescriptor());
            else move(in.getChannel(), new FileOutputStream(out.getFileDescriptor()).getChannel(), PIECE);
        } catch (IOException | RuntimeException e) {
            r.delete(uri, null, null);
            throw e;
        }
        v.clear();
        v.put(MediaStore.MediaColumns.IS_PENDING, 0);
        r.update(uri, v, null, null);
        f.delete();
        return new Saved(uri, f.getName(), type != null ? type : "application/octet-stream", folder);
    }

    /**
     * Moves in's content to out from the end, cutting each piece off in once out has it. If this
     * fails half way the file is gone, so only where a whole copy doesn't fit.
     */
    static void move(FileChannel in, FileChannel out, long piece) throws IOException {
        long end = in.size();
        while (end > 0) {
            long start = (end - 1) / piece * piece;
            for (long at = start; at < end; ) {
                long n = in.transferTo(at, end - at, out.position(at));
                if (n <= 0) throw new IOException("the copy stopped");
                at += n;
            }
            out.force(false);
            in.truncate(start);
            end = start;
        }
    }

    /** The MIME type by the name's extension, or null. */
    private static String type(String name) {
        int dot = name.lastIndexOf('.');
        return dot < 0 ? null : MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substring(dot + 1).toLowerCase(Locale.ROOT));
    }
}
