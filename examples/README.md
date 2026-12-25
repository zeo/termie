# termie examples

## hello-plugin

`hello-plugin/` is a minimal plugin. It announces `ready`, declares a text widget, and updates it every second with a counter and the current focus and tab. It is written in Python with no dependencies, but any language that can read stdin and write stdout will do. The protocol is newline-delimited JSON, defined in `src/plugin/proto.rs`.

To try it, copy the folder into termie's plugins folder and restart termie. The widget appears in the side dock.

- Windows: `%APPDATA%\termie\plugins\`
- Linux: `~/.local/share/termie/plugins/`

Keep the folder name, because it has to match the `id` in the manifest.

The manifest names the Python interpreter by absolute path, since a relative `cmd` is looked up inside the plugin folder. `/usr/bin/python3` works as shipped on Linux. On Windows, set `cmd` to your `python.exe`, with doubled backslashes:

    "cmd": "C:\\Program Files\\Python313\\python.exe"

The Windows sandbox can only run a Python installed for all users under `C:\Program Files`. If yours is elsewhere, set `plugin_sandbox=off` while you develop.

## acrylic.md

[Notes on the `acrylic=true` setting](acrylic.md), which turns on the Mica backdrop in Windows 11.
