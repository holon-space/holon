package dev.gpui.mobile;

import android.app.NativeActivity;
import android.view.WindowInsetsController;

/**
 * NativeActivity that loads the native library through the classloader.
 *
 * NativeActivity's own loadNativeCode() dlopens the library without registering
 * it with this class's classloader, so GpuiTextInputView's native methods would
 * not resolve. System.loadLibrary here registers it before any of them is called.
 */
public class GpuiNativeActivity extends NativeActivity {
    static {
        System.loadLibrary("holon_gpui");
    }

    /**
     * Paints the status bar in {@code rgb} with dark or light glyphs. Called from
     * the native thread; window calls must run on the UI thread.
     */
    public void applyStatusBar(final int rgb, final boolean darkIcons) {
        runOnUiThread(() -> {
            getWindow().setStatusBarColor(0xFF000000 | rgb);
            WindowInsetsController controller = getWindow().getInsetsController();
            if (controller == null) {
                throw new IllegalStateException("applyStatusBar: the window has no WindowInsetsController");
            }
            controller.setSystemBarsAppearance(
                    darkIcons ? WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS : 0,
                    WindowInsetsController.APPEARANCE_LIGHT_STATUS_BARS);
        });
    }
}
