# termie

A GPU-rendered terminal for Windows and Linux with tabs, split panes and sessions that come back after a restart.

![termie](shot.png)

- Download: [GitHub Releases](https://github.com/zeo/termie/releases) (Windows x64 installer, Linux x86-64 archive)
- Plugins: [`zeo/termie-plugins`](https://github.com/zeo/termie-plugins)
- License: MIT OR Apache-2.0

Termie is still at `0.x`. It runs on Windows, X11 and Wayland.

## Features

### Tabs, panes and windows

Split any pane vertically or horizontally, as many times as you like. Drag tabs to reorder them, drag a pane onto any side of another to dock it there, or pull either one out into its own window. A pane can also swap places with its neighbour, restart its shell in the same folder, or go read-only so stray keys and clicks don't reach it. Input can be broadcast to every pane in a tab.

Splits and "new tab here" open in the focused pane's folder. The command palette can open a tab with a particular shell: `pwsh`, `cmd` or `wsl` on Windows, `bash`, `zsh` or `fish` on Linux, or any profile you define. Right-clicking the pinned launcher offers the same choices, and so does `termie --shell bash` from a script.

New windows open inside the running app, whether they come from a shortcut, a shell or `Ctrl+Shift+N`, so live tabs and panes can be dragged between them. The shell keeps running and the title, color and status go with it. To merge a whole window into another, drag the square Termie badge at the far left of its title bar into the other window's tab strip. Dragging the `termie` wordmark next to it moves the window as usual. A window closes when its last tab leaves.

Termie keeps one shell started in advance so new tabs and splits open quickly. Set `warm_pool=false` in `config` and restart to save that memory. Later tabs and splits then take longer to open, most noticeably PowerShell with a profile.

### Finished commands and bells

When a command finishes in a background tab, the tab is marked green or red. A bell in a background tab adds a dot. A bell while the window is unfocused flashes the taskbar on Windows or sets the urgency hint on Linux. The status bar shows the focused pane's folder, a timer while a command runs, then its exit status and how long it took.

### Command palette

`Ctrl+P` searches every action and shows its shortcut. `tab search` lists the open tabs by number.

`bookmark current location` saves the focused folder, which then appears as an `open bookmark` action. Snippets come from `snippet.<name>=<text>` lines in `config` and from the nearest `.termie-snippets` file (`name = text` per line) at or above the focused folder. Choosing one types its text at the prompt without pressing Enter.

![the command palette](palette.gif)

### Commands, marks and search

With shell integration, the palette can act on the command in view: `copy command output`, `select command output`, `copy command` and `rerun command`. `add mark` and `clear marks` manage your own marks on the scrollbar.

Find (`Ctrl+Shift+F`) can use regular expressions (`.*` or `Alt+R`) and match case (`Aa` or `Alt+C`).

### Appearance

There are seven built-in themes: three of Termie's own, plus Catppuccin Mocha, Gruvbox, Tokyo Night and Nord. Maple Mono Nerd Font is bundled. The font picker checks that an installed font is really fixed-width and shows a sample before you select it. Font size, padding, cursor and opacity are adjustable, and `colors.conf` overrides individual colors.

`quake_key` sets a hotkey for a drop-down window on Windows, X11 and KDE Plasma Wayland.

### Terminal support

- alternate screen, scroll regions, mouse reporting, bracketed paste and reflow on resize
- the kitty keyboard protocol, so `Shift+Enter` can insert a newline in programs that support it
- OSC 7 working directory, OSC 8 hyperlinks, OSC 9;4 taskbar progress, OSC 4/10/11/12 color queries, and OSC 52 clipboard writes if you turn them on
- underline styles, strikethrough, blink, and DEC 2026 synchronized output
- images through sixel and the kitty graphics protocol (RGB, RGBA and PNG, z-index, scoped deletes, and unicode placeholders that work inside tmux)
- color emoji and IME composition

The ConPTY built into Windows strips sixel, so the Windows install ships a newer one from microsoft/terminal (`conpty.dll` and `OpenConsole.exe`, MIT).

### Session restore

Every window comes back with its tabs and splits, even after a crash. After a clean exit, each pane's last 5,000 lines come back too. `restore_contents=false` keeps only the layout.

### Default terminal

Run `default terminal` from the palette to make Termie the default. On Windows 11, console programs started from the Run box, the Start menu or a script then open in Termie. On KDE Plasma and desktops that use `xdg-terminal-exec`, terminal launchers and `Terminal=true` desktop entries do the same.

The action is a toggle: running it again restores your previous choice. See [Uninstall on Windows](#uninstall-on-windows) before removing Termie. On Linux, the archive's `uninstall.sh` restores the previous choice for you.

### Admin windows

"New admin window" opens the focused folder in an elevated shell. Windows shows its usual UAC prompt. On Linux only the shell is elevated, through Polkit, or `sudo` if Polkit is unavailable.

### Accessibility

Screen readers can read the tabs, title-bar buttons, menus, dialogs, palette, find and settings through AccessKit. They see the terminal as text with a caret, and new output is announced politely.

Tap `Alt` to move keyboard focus to the title bar, use the arrows or `Tab` to move, `Enter` to press and `Esc` to return. Menus and settings work entirely from the keyboard, including rebinding shortcuts.

The interface follows the system text size, and `ui_scale` (0.75 to 2) scales it further without changing the terminal font. Windows high contrast is supported. Finished and failed marks have a symbol as well as a color. With reduced motion on, animations become fades and the cursor stops blinking.

## Install

### Windows

Download `termie-<version>-setup.exe` from the [latest release](https://github.com/zeo/termie/releases/latest) and run it. It downloads the termie package, checks its minisign signature, and installs it to `%LOCALAPPDATA%\Programs\termie` without an admin prompt. For a machine with no connection, use `termie-<version>-offline-setup.exe`, which has the package inside.

The installer adds a Start menu shortcut, "Open in Termie" on folder right-click menus, and an entry in Add/Remove Programs. You can also start `termie` from the Run box. It does not change `PATH`, and it does not remove an old MSI install, so uninstall that first.

The files are signed with the project's own certificate, which Windows does not recognise, so SmartScreen may warn. Choose **More info**, then **Run anyway**.

### Linux

Download `termie-<version>-linux-x86_64.tar.gz`, extract it and run `./install.sh`. It installs to `~/.local`. Pass an absolute prefix such as `/usr/local` to install elsewhere, and give `./uninstall.sh` the same prefix later. Termie needs a working Vulkan or GL driver.

### Updates

Termie checks for a new release once a day and shows an `UPDATE` chip in the status bar when there is one. Nothing downloads until you click it or run `update termie` from the palette. It then checks the download against GitHub's sha256 digest and the project's minisign key (`RWQRQ/2x8ye761U+afRxVwfgmAO6Z8kWzoLiBuZ6Lrlm1KLuokQ/PA/8`), installs it, and restarts with your session restored.

Linux archive installs update in place. For package-manager and source builds, Termie opens the release page instead. `update_check=false` in `config` turns the check off.

### Uninstall on Windows

If Termie is still your default terminal, open its command palette (`Ctrl+P` by default), run `default terminal` once, and check for the message `termie is no longer the default terminal`. Then remove Termie from Add/Remove Programs.

If you already picked a different default terminal, skip the palette command. It's a toggle, so running it would select Termie again. If Termie no longer opens, [choose a different default terminal in Windows](https://support.microsoft.com/en-us/windows/apps/command-prompt-and-windows-powershell) before uninstalling.

## Keybindings

| key | action |
|---|---|
| `Ctrl+T` / `Ctrl+W` | new / close tab |
| `Ctrl+Shift+D` | duplicate tab (same shell and directory) |
| `Ctrl+Shift+N` | new window (same shell and directory) |
| `Ctrl+Tab` / `Ctrl+1`..`9` | next / nth tab |
| `Ctrl+Shift+PgUp` / `Ctrl+Shift+PgDn` | move tab left / right (tabs also drag to reorder) |
| `Ctrl+Shift+E` / `Ctrl+Shift+O` | split vertical / horizontal |
| `Ctrl+P` | command palette |
| `Ctrl+Shift+P` | pane mode (move / resize / zoom / close) |
| `Ctrl+Shift+M` | mark mode (arrows move, Ctrl+arrows jump words, Shift extends, Enter copies) |
| `Ctrl+Shift+H` | hints: label every link, path, git hash and IP address on screen; type a label to copy it, or Shift and the label to type it at the prompt |
| `Ctrl+Shift+A` | select all text in the focused pane |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | copy / paste (also `Ctrl+Insert` / `Shift+Insert`) |
| `Ctrl+Shift+F` | find in scrollback |
| `Ctrl+,` | settings |
| `Ctrl+Shift+B` | broadcast input to every pane |
| `Ctrl+Alt+A` | jump to the next pane that failed, rang, or finished |
| `Ctrl+Shift+W` | close pane |
| `Ctrl+Up` / `Ctrl+Down` | jump to previous / next prompt (marked on the scrollbar) |
| `Shift+PgUp` / `Shift+PgDn` | scroll a page of history |
| `Ctrl+Shift+Home` / `Ctrl+Shift+End` | scroll to the top / bottom |
| `F11` | fullscreen |
| `Ctrl`+wheel | font zoom |

Every shortcut can be changed or removed in `keybindings.conf` or in the settings panel. The command palette has the full list.

## Shells

On Windows, Termie uses the first of `pwsh`, `powershell` and `cmd` that it finds. Each installed WSL distro and each plain `Host` alias in `~/.ssh/config` gets its own profile, such as `wsl: Ubuntu` or `ssh: prod`. On Linux the order is `bash`, `zsh`, `fish`, `pwsh`. PowerShell starts with `-NoLogo -NoProfile` unless you turn profile loading on.

Bash, zsh, fish, PowerShell and CMD report prompts, command start and finish, exit status and the current folder, as far as each shell allows. Prompt navigation, status badges, scrollbar marks, tab labels and "new tab here" depend on those reports.

For any other shell, add `profile.<name>=<command line>` to `config`, with quotes around paths that contain spaces:

    profile.git-bash="C:\Program Files\Git\bin\bash.exe" -i -l
    profile.nu=nu.exe

A profile appears in the palette as `new tab: <name>`. It can be bound to a key by that label or used as the `shell` default, and it is restored with the session.

`theme.<name>=<theme>` gives a shell or profile its own colors. The window itself keeps the global theme:

    theme.wsl=gruvbox
    theme.git-bash=nord

## Configuration

On Windows everything is in `%APPDATA%\termie\`. Linux uses the XDG folders:

| what | folder |
|---|---|
| configuration | `$XDG_CONFIG_HOME/termie` (usually `~/.config/termie`) |
| plugins | `$XDG_DATA_HOME/termie` |
| session state and logs | `$XDG_STATE_HOME/termie` |
| shell hooks and the update stamp | `$XDG_CACHE_HOME/termie` |

Files in the old Linux config folder are moved on first use.

There are three files. Lines Termie can't parse are reported in `termie.log`, in the state folder.

`config` holds the general settings, which the settings panel also writes: `shell`, `theme`, `scrollback` and so on. Some others:

| setting | effect |
|---|---|
| `plugin_sandbox=off` | run plugins without the sandbox |
| `quake_key=ctrl+grave` | hotkey for the drop-down window |
| `osc52=true` | let programs write to the clipboard |
| `acrylic=true` | Mica on Windows, compositor blur on Linux |
| `right_click=paste` | paste on right-click |
| `term_program=ghostty` | terminal name reported to programs |
| `font_weight=semibold` | terminal font weight |
| `font_features=zero, ss01, -calt` | OpenType features: a 4-letter tag turns one on, `-tag` turns it off, `tag=2` picks a variant |
| `ligatures=false` | no ligatures |
| `min_contrast=3` | minimum text contrast |
| `background_image=<path.png>` | background image, with `background_image_opacity=0.3` |
| `bell=off` | no border flash, tab dot or taskbar flash on a bell |
| `latency_hud=true` | show the latency overlay |

`colors.conf` overrides theme colors, one `key=color` per line. Keys are `fg`, `bg`, `cursor`, `sel` and `ansi0` to `ansi255`; colors are `#rrggbb`, `#rgb` or `r,g,b`. To bring in a scheme from another terminal, copy a Windows Terminal scheme, a Ghostty theme, or the path to one of those files or an `.itermcolors` file, then run `import color scheme from clipboard` from the palette. It changes only the colors that the scheme sets.

`keybindings.conf` rebinds keys, one `combo=action` per line, for example `ctrl+alt+t=new tab here`.

## Command line

Termie accepts Windows Terminal's syntax:

    termie new-tab -d ~/src --title api ; split-pane -H -s 0.3 -p bash htop ; focus-tab -t 0

The short forms are `nt`, `sp` and `ft`. `-V` splits beside (the default), `-H` splits below, and `-D` repeats the pane being split. `--tabColor #rrggbb` picks the nearest tab tint. Anything after the flags is the command to run.

Window options go before the first verb: `-M` for maximized, `-F` for fullscreen, `--pos x,y` for a position, and `-w 0` to add the tabs to the window you used last. Windows opened this way don't overwrite your saved session.

### Remote control

With `remote_control=true` in `config`, scripts can drive the running Termie:

- `termie @ list` prints one tab-separated line per pane: pane id, window, tab, `*` if focused, title, folder
- `termie @ send-text --pane 3 make test\r` types into a pane, or into the focused one without `--pane`. `\r`, `\t`, `\e` and `\\` are escapes.
- `termie @ new-tab -d ~/src --title api` takes the same flags as `new-tab` above
- `termie @ focus --pane 3` brings a pane forward

It is off by default because any program running as you could then type into your panes. Sandboxed plugins can't reach it, and an elevated Termie doesn't listen. On Windows, cmd and PowerShell return to the prompt before Termie prints, so pipe the output (`termie @ list | more`) to read it in order.

### Drive scripts

`--drive script.txt` plays timed input through the normal input handlers, for tests and demos. The number at the start of each line is a delay in milliseconds.

- Input: `500 key ctrl+shift+m`, `100 type hello`, `50 pointer 320 140`, `0 mouse down`, `100 mouse up`. Pointer positions are client pixels and may be outside the window, to test tearing tabs out. `pointer-window 1 300 120` aims at another Termie window.
- Checks across all windows: `assert windows 2`, `assert tabs 3`, `assert panes 4`
- Checks on one window, where 0 is the main one: `assert window-tabs 1 2`, `assert window-panes 0 3`
- Other checks: `assert settings 1` (the settings panel is open), `assert cursor-row 0` (the focused pane's cursor row)
- `remote list` runs a `termie @` command, even with remote control off

If a check fails, Termie returns an error after `exit`. On Windows the window opens without taking focus. On Linux the compositor decides.

## Build from source

You need the stable [Rust toolchain](https://rustup.rs/).

On Windows:

```powershell
git clone https://github.com/zeo/termie
cd termie
powershell -ExecutionPolicy Bypass -File install.ps1
```

This makes a release build, installs it with its fonts to `%LOCALAPPDATA%\Programs\termie`, adds that folder to your user `PATH`, and adds "Open in termie" to folder menus. Restart your shell and run `termie`. `uninstall.ps1` removes it. To run without installing, use `cargo run --release`.

Linux needs the windowing and input headers first:

```sh
sudo apt install pkg-config libwayland-dev libxkbcommon-dev libx11-dev \
                 libxcursor-dev libxi-dev libxrandr-dev unzip
# Fedora: pkgconf-pkg-config wayland-devel libxkbcommon-devel libX11-devel \
#         libXcursor-devel libXi-devel libXrandr-devel
# Arch:   pkgconf wayland libxkbcommon libx11 libxcursor libxi libxrandr

git clone https://github.com/zeo/termie
cd termie
cargo build --release      # target/release/termie
```

At runtime Termie needs those same libraries and a Vulkan or GL driver (`mesa-vulkan-drivers` provides a software fallback). Installing plugins from the marketplace also needs `unzip` and `bubblewrap`. Three tools are optional: `systemd-run` keeps an out-of-memory kill to a single pane, `xdg-open` opens links, and `gdbus` lets `theme=auto` follow the desktop's light or dark setting through `xdg-desktop-portal`.

A binary built from source needs `assets/fonts/` next to it, unless you run it from the repo. The release archive already includes the fonts.

On either system:

```sh
cargo build            # debug
cargo test             # unit tests (incl. golden snapshots)
cargo clippy --all-targets
cargo build --release  # optimized
```

## Plugins

A plugin is a separate process that exchanges newline-delimited JSON with Termie, so it can be written in any language. It draws text or graphics in a side dock and can send messages to other plugins.

Plugins run in a sandbox by default: an AppContainer on Windows, or a [bubblewrap](https://github.com/containers/bubblewrap) jail on Linux that shows the plugin only its own folder and allows network access only with the `network` permission.

The marketplace inside the app lists and installs plugins. Each Termie release is pinned to one commit of the catalog in [`zeo/termie-plugins`](https://github.com/zeo/termie-plugins).

## License

Licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Bundled fonts and other third-party material keep their own licenses, listed in [THIRDPARTY.md](THIRDPARTY.md).

Built with [wgpu](https://github.com/gfx-rs/wgpu), [winit](https://github.com/rust-windowing/winit), [vte](https://github.com/alacritty/vte), [portable-pty](https://github.com/wezterm/wezterm/tree/main/pty) and [cosmic-text](https://github.com/pop-os/cosmic-text).
