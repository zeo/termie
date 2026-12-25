# Mica backdrop

On Windows 11 (build 22000 or later), termie can show the system's Mica backdrop behind the window. Add this to `%APPDATA%\termie\config`:

    acrylic=true

`mica=true` does the same. The backdrop only shows when `opacity` is below 100, because at full opacity the terminal paints over it. Windows picks the tint and updates it when the wallpaper changes.

On older Windows the setting has no effect: the window keeps its rounded corners and the opacity you set.

## Code

`apply_backdrop` in `src/win.rs` calls `DwmSetWindowAttribute` with `DWMSBT_MAINWINDOW` (2, Mica), or `DWMSBT_NONE` (1) to turn it off. The attribute number (38, `DWMWA_SYSTEMBACKDROP_TYPE`) is written out because not every windows-rs release exports it. The result is ignored, since a failure only costs the effect.

## Why Mica and not Acrylic

True Acrylic, with blur and tint, would also need `DwmExtendFrameIntoClientArea` with a negative margin and a fully transparent rendered background. The renderer's `bg_alpha` would then be applied a second time over the blurred texture, so the two modes could not share the `opacity` setting.
