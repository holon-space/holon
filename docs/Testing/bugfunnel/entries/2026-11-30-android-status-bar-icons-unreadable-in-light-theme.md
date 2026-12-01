---
id: 2026-11-30-android-status-bar-icons-unreadable-in-light-theme
date: 2026-11-30
gap: ENVIRONMENT
secondary: PERCEPTION
status: FIXED
summary: >-
  On Android in a light Holon theme, the status bar clock and icons were white
  on a light bar and could not be read: nothing set the status bar style.
---

## Bug

Martin's Android screenshot (2026-11-30, holon-work #1590, part of #1603): in
holonLight the status bar showed white glyphs on a light background.

## Root cause

- The activity theme is `Theme.DeviceDefault.NoActionBar`, and no code set
  `windowLightStatusBar` or `setSystemBarsAppearance`.
- `GpuiNativeActivity` only loaded the native library. The gpui-mobile fork
  has `set_system_chrome`, but Holon never called it.
- So the platform kept light glyphs whatever Holon theme was applied.

## Missing piece

System chrome is outside every test wiring: the headless keystone and the
GPUI test platform have no status bar. No code chose a glyph colour, so no
host test could judge one.

## Remedy

FIXED.
- `status_bar_icons(background)` (`crates/holon-frontend/src/theme.rs`)
  picks dark glyphs iff black contrasts more with the theme background than
  white, through the one `contrast_pole` rule that `muted_on_selection` uses.
- On each theme change (`HolonApp::render`), Android calls
  `GpuiNativeActivity.applyStatusBar(rgb, darkIcons)`, which sets the bar
  colour and the glyph style on the UI thread. A JNI error or Java exception
  is logged with the method and the theme.
- Locked by `status_bar_icons_contrast_with_the_background`: an independent
  luminance crossover and a 4.5:1 floor over any colour, every builtin theme
  and the colours next to the crossover. The platform half is a device check.
