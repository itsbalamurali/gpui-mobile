package dev.gpui.mobile;

import android.content.ContentProvider;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.database.Cursor;
import android.database.MatrixCursor;
import android.net.Uri;
import android.os.ParcelFileDescriptor;
import android.provider.OpenableColumns;
import android.webkit.MimeTypeMap;
import java.io.File;
import java.io.FileNotFoundException;
import java.util.Locale;
import java.util.UUID;
import java.util.concurrent.ConcurrentHashMap;

/**
 * Opens URLs and files in other apps. Called from Rust.
 *
 * <p>Files are served by this provider under a random name, read-only, and only to the app the user
 * opens them with. Nothing else in the app's storage can be reached through it.
 */
public final class GpuiOpener extends ContentProvider {
    private static final ConcurrentHashMap<String, File> OPENED = new ConcurrentHashMap<>();

    public static void openUrl(Context context, String url) {
        context.startActivity(
                new Intent(Intent.ACTION_VIEW, Uri.parse(url))
                        .addFlags(Intent.FLAG_ACTIVITY_NEW_TASK));
    }

    public static void openFile(Context context, String path) {
        File file = new File(path);
        Uri uri = uriFor(context, file);
        context.startActivity(
                new Intent(Intent.ACTION_VIEW)
                        .setDataAndType(uri, mimeType(file))
                        .addFlags(
                                Intent.FLAG_ACTIVITY_NEW_TASK
                                        | Intent.FLAG_GRANT_READ_URI_PERMISSION));
    }

    /** A URI that lets another app read {@code file}, once an intent grants it. */
    public static Uri uriFor(Context context, File file) {
        String name = UUID.randomUUID().toString();
        OPENED.put(name, file);
        return new Uri.Builder()
                .scheme("content")
                .authority(context.getPackageName() + ".gpui.opener")
                .appendPath(name)
                .appendPath(file.getName())
                .build();
    }

    private static String mimeType(File file) {
        String name = file.getName();
        String extension = name.substring(name.lastIndexOf('.') + 1).toLowerCase(Locale.ROOT);
        String type = MimeTypeMap.getSingleton().getMimeTypeFromExtension(extension);
        return type == null ? "application/octet-stream" : type;
    }

    private static File opened(Uri uri) throws FileNotFoundException {
        File file =
                uri.getPathSegments().isEmpty() ? null : OPENED.get(uri.getPathSegments().get(0));
        if (file == null) {
            throw new FileNotFoundException(uri.toString());
        }
        return file;
    }

    @Override
    public boolean onCreate() {
        return true;
    }

    @Override
    public ParcelFileDescriptor openFile(Uri uri, String mode) throws FileNotFoundException {
        if (!"r".equals(mode)) {
            throw new FileNotFoundException("read-only");
        }
        return ParcelFileDescriptor.open(opened(uri), ParcelFileDescriptor.MODE_READ_ONLY);
    }

    @Override
    public String getType(Uri uri) {
        try {
            return mimeType(opened(uri));
        } catch (FileNotFoundException e) {
            return null;
        }
    }

    @Override
    public Cursor query(
            Uri uri, String[] projection, String selection, String[] args, String order) {
        MatrixCursor cursor =
                new MatrixCursor(new String[] {OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE});
        try {
            File file = opened(uri);
            cursor.addRow(new Object[] {file.getName(), file.length()});
        } catch (FileNotFoundException e) {
            // An empty cursor.
        }
        return cursor;
    }

    @Override
    public Uri insert(Uri uri, ContentValues values) {
        throw new UnsupportedOperationException();
    }

    @Override
    public int delete(Uri uri, String selection, String[] args) {
        throw new UnsupportedOperationException();
    }

    @Override
    public int update(Uri uri, ContentValues values, String selection, String[] args) {
        throw new UnsupportedOperationException();
    }
}
