package app.dongledrop;

import android.app.Activity;
import android.content.pm.PackageManager;
import android.graphics.Insets;
import android.os.Bundle;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.widget.BaseAdapter;
import android.widget.ListView;
import android.widget.TextView;

import java.io.IOException;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;

/** The app's version, and the licences of everything in it (android/licences.sh gathers them). */
public class LicencesActivity extends Activity {
    @Override
    protected void onCreate(Bundle b) {
        super.onCreate(b);
        setContentView(R.layout.licences);
        ListView list = findViewById(R.id.list);
        list.setOnApplyWindowInsetsListener((v, in) -> {
            Insets s = in.getInsets(WindowInsets.Type.systemBars() | WindowInsets.Type.displayCutout());
            v.setPadding(s.left, s.top, s.right, s.bottom);
            return WindowInsets.CONSUMED;
        });
        View top = getLayoutInflater().inflate(R.layout.licence, list, false);
        fill(top, getString(R.string.licences), getString(R.string.version, version()));
        list.addHeaderView(top, null, false);
        String[] sections = read().split("\f");
        list.setAdapter(new BaseAdapter() {
            @Override
            public int getCount() {
                return sections.length;
            }

            @Override
            public Object getItem(int i) {
                return sections[i];
            }

            @Override
            public long getItemId(int i) {
                return i;
            }

            @Override
            public boolean areAllItemsEnabled() {
                return false;
            }

            @Override
            public boolean isEnabled(int i) {
                return false;
            }

            @Override
            public View getView(int i, View old, ViewGroup parent) {
                View v = old != null ? old : getLayoutInflater().inflate(R.layout.licence, parent, false);
                String[] s = sections[i].split("\n", 2);
                fill(v, s[0], s.length > 1 ? flow(s[1]) : "");
                return v;
            }
        });
    }

    private static void fill(View v, String title, String text) {
        ((TextView) v.findViewById(R.id.title)).setText(title);
        ((TextView) v.findViewById(R.id.text)).setText(text);
    }

    /** Joins lines broken for a wide page; paragraphs and lists stay apart, and headings lose their #. */
    static String flow(String text) {
        return text.strip().replaceAll("(?m)^#+ ", "").replaceAll("(?<=\\S)[ \\t]*\\n[ \\t]*(?=[^\\s*=\\-(0-9])", " ");
    }

    private String version() {
        try {
            return getPackageManager().getPackageInfo(getPackageName(), 0).versionName;
        } catch (PackageManager.NameNotFoundException e) {
            return "";
        }
    }

    private String read() {
        try (InputStream in = getAssets().open("licences.txt")) {
            return new String(in.readAllBytes(), StandardCharsets.UTF_8);
        } catch (IOException e) {
            throw new IllegalStateException("the app was built without its licences", e);
        }
    }
}
