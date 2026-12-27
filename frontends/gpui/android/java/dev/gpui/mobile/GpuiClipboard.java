package dev.gpui.mobile;

import android.app.Activity;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.Context;
import android.os.PersistableBundle;

/**
 * The clipboard of the system for {@code src/android/clipboard.rs}.
 *
 * <p>A failure goes back as text, so that its reason reaches the person: an exception that
 * crosses JNI is only "Java exception was thrown" on the Rust side.</p>
 */
public final class GpuiClipboard {

    /** Returns {@code null}, or why the text was not taken. */
    public static String setText(Activity activity, String text, boolean sensitive) {
        try {
            ClipData clip = ClipData.newPlainText("text", text);
            PersistableBundle extras = new PersistableBundle();
            extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, sensitive);
            clip.getDescription().setExtras(extras);
            manager(activity).setPrimaryClip(clip);
            return null;
        } catch (RuntimeException e) {
            return e.toString();
        }
    }

    /** Returns "+" and the text, "-" and why this app may not read it, or null for no text. */
    public static String getText(Activity activity) {
        try {
            // For an app without the focus the system answers as if the clipboard were empty.
            if (!activity.hasWindowFocus()) {
                return "-Android gives the clipboard only to the app in front";
            }
            ClipData clip = manager(activity).getPrimaryClip();
            if (clip == null) return null;
            StringBuilder text = null;
            for (int i = 0; i < clip.getItemCount(); i++) {
                CharSequence part = clip.getItemAt(i).getText();
                if (part == null) continue;
                if (text == null) text = new StringBuilder("+");
                else text.append('\n');
                text.append(part);
            }
            return text == null ? null : text.toString();
        } catch (RuntimeException e) {
            return "-" + e;
        }
    }

    private static ClipboardManager manager(Activity activity) {
        return (ClipboardManager) activity.getSystemService(Context.CLIPBOARD_SERVICE);
    }

    private GpuiClipboard() {}
}
