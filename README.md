# termie

A fast, lightweight GPU terminal multiplexer for Windows and Linux — tabs, split panes, and many shells across many repos in one window.

![termie](shot.png)

- downloads: [GitHub Releases](https://github.com/zeo/termie/releases) (Windows x64 installer; Linux x86-64 archive)
- plugins: registry at [`zeo/termie-plugins`](https://github.com/zeo/termie-plugins)
- license: MIT OR Apache-2.0

> Early but daily-usable. Windows and Linux (X11 and Wayland) run the same rendering, emulation, and plugin core.

## features

GPU-rendered (wgpu glyph-atlas), a ~9.3 MB binary, and a lean dependency tree. A pre-warmed shell pool keeps the default shell ready, so new tabs and splits feel instant and the window appears before any shell finishes spawning. To save idle memory, set `warm_pool=false` in `config` and restart. The first tab still starts normally; subsequent tabs and splits start a shell on demand, so they can take longer to open (especially PowerShell with a profile).

Tabs and recursive split panes: split vertically or horizontally, drag tabs to reorder them, dock live panes on any side of another pane, move panes between Termie windows, tear tabs or panes into their own window, and broadcast input to every pane in a tab. A pane can swap places with its neighbour, restart its shell in the same folder, or go read-only so stray keys and clicks never reach it. Splits and "new tab here" open in the focused pane's directory; pick a per-tab shell from the command palette: `pwsh` / `cmd` / `wsl` on Windows, `bash` / `zsh` / `fish` on Linux, plus any custom profile. When a background tab's command finishes, its tab rail draws in green or red and settles into a dot; a bell in a background tab dots that tab, and a bell while the window is unfocused asks for attention (a taskbar flash on Windows, the window-manager's urgency hint on Linux), so a finished agent or build finds you first. The status bar follows the focused pane: its directory, a live timer while a command runs, then the exit status and how long it took. Right-click the pinned launcher for a new window, a built-in shell, or any custom profile on either OS (`termie --shell bash` from a script does the same everywhere).

Drag a tab out to make a window, or drop it into any other ordinary Termie window to combine them again. Starting Termie from a shortcut, shell, launcher, or `Ctrl+Shift+N` opens that window inside the running app, so live tabs and panes can move between them. Each move keeps the pane tree, shell processes, title, color, and status. Docking the final tab or pane closes the emptied source window.

To combine a complete window at once, drag the square Termie app badge at the far left of its title bar into another Termie tab strip. Every tab moves in order and the emptied window closes. Dragging the neighboring `termie` wordmark still moves the OS window.

Real terminal emulation: a [vte](https://github.com/alacritty/vte)-based parser, alt screen, scroll regions, mouse reporting, bracketed paste, OSC 7 cwd (tab labels + window title), reflow on resize, the kitty keyboard protocol (so `Shift+Enter` inserts a newline in TUIs), OSC 8 hyperlinks, optional OSC 52 clipboard writes, OSC 4/10/11/12 color queries, OSC 9;4 taskbar progress, underline styles, strikethrough, blink, and DEC 2026 synchronized output for tear-free frames.

Inline images via the kitty graphics protocol (raw RGB / RGBA / PNG, cursor flow like kitty's, z-index stacking, scoped deletes, unicode placeholders so images survive tmux and scrollback) and sixel — `img2sixel`, `chafa`, `lsix`, and anything else that probes DA1 finds both — plus full-color emoji, all packed into a dedicated RGBA atlas beside the glyph cache. On Windows, installs ship a current ConPTY host (`conpty.dll` + `OpenConsole.exe`, MIT, from microsoft/terminal) beside the exe, because the ConPTY built into Windows strips sixel before a terminal ever sees it; on Linux the kernel pty passes every byte through untouched, so nothing extra is needed. IME composition, a screen-reader path via AccessKit, and session restore: every window comes back with its tabs and splits, and after a clean exit each pane's last 5,000 lines come back too (`restore_contents=false` keeps only the layout). The layout also survives a crash.

Termie can be the **default terminal**: run "default terminal" from the palette once. On Windows 11, console apps launched from the run box, the start menu, or a double-clicked script open in a Termie window instead of the legacy console host. On KDE Plasma and Linux desktops that use `xdg-terminal-exec`, terminal launchers and `Terminal=true` desktop apps open in Termie. When Termie is selected, the same palette action turns it off and restores the previous choice. See [Uninstall on Windows](#uninstall-on-windows) before removing Termie. The Linux archive's `uninstall.sh` restores the previous choice for you.

"New admin window" opens the focused directory with an elevated shell. Windows uses its UAC relaunch; Linux keeps the graphical process in the desktop session and elevates only the new PTY through Polkit, with `sudo` as the fallback.

A command palette (`Ctrl+P`) for fuzzy access to every action, each listed with its shortcut, plus a searchable numbered tab switcher (`tab search` in the palette) for crowded windows. Save the focused directory with `bookmark current location`, or use the same action in a tab's context menu. Saved locations become searchable `open bookmark` actions. Snippets from `snippet.<name>=<text>` config lines, plus the nearest `.termie-snippets` file (`name = text` per line) at or above the focused folder, show up as `snippet:` rows that type their text at the prompt without pressing Enter. Seven built-in themes, three house schemes plus Catppuccin Mocha, Gruvbox, Tokyo Night, and Nord, a bundled Maple Mono Nerd Font, adjustable font size / padding / cursor / opacity, and per-user `colors.conf` and `keybindings.conf`. The live font picker checks each installed face for real fixed-width ASCII and shows a specimen before it can be selected. Windows, Linux X11, and KDE Plasma Wayland have an optional Quake-style drop-down (`quake_key`).

![the command palette](palette.gif)

With shell integration, every command becomes a block: `copy command output`, `select command output`, `copy command`, and `rerun command` in the palette act on the command in view, and `add mark` / `clear marks` set your own scrollbar marks. Find (`Ctrl+Shift+F`) switches to regular expressions on its `.*` button or `Alt+R`, and to matching case on `Aa` or `Alt+C`.

Accessibility comes first in the chrome. Screen readers see the tabs, title-bar buttons, menus, dialogs, the palette, find, and settings through AccessKit, and read the terminal as text with a caret and a polite announcement of new output. A lone `Alt` tap moves keyboard focus to the title bar with a visible ring: arrows or `Tab` move, `Enter` presses, `Esc` hands the keys back. Menus and the settings panel (`Ctrl+,`) work from the keyboard alone, including rebinding a shortcut by pressing the new chord. Chrome text follows the system text size, and `ui_scale` (0.75 to 2) scales it further without touching the terminal font. Windows high contrast redraws the chrome in system colors. Done and failed marks carry a check or a bang as well as a color, tab close and the new-tab chevron are 24 points wide, and reduced motion turns animations into fades and holds the cursor steady.

A plugin system: plugins run as separate processes over a small JSON protocol, render widgets in a side dock (text or drawn graphics), talk over an in-process bus, and run inside an OS sandbox by default: a Windows AppContainer or a Linux [bubblewrap](https://github.com/containers/bubblewrap) jail. An in-app marketplace browses and installs them.

## install

**Windows.** Download `termie-<version>-setup.exe` from the [latest release](https://github.com/zeo/termie/releases/latest) and run it. It is the small installer shared by the rot apps: it downloads the termie package, checks it against the release's minisign key, and installs it. `termie-<version>-offline-setup.exe` carries the package inside for machines without a connection. A per-user install lands in `%LOCALAPPDATA%\Programs\termie` with no admin prompt, adds a Start-menu shortcut, registers `termie` with the Run box, puts "Open in Termie" on folder right-click menus, and shows up in Add/Remove Programs (see [Uninstall on Windows](#uninstall-on-windows)). It does not touch `PATH` or remove an old MSI install; uninstall that from Add/Remove Programs first. The installer and binaries carry an Authenticode signature from the project's own certificate rather than a public authority, so SmartScreen may still warn: **More info → Run anyway**.

termie checks for a newer release once a day and shows a small `UPDATE` chip on the status bar when one exists. Clicking it (or running "update termie" from the palette) checks the release asset against its GitHub sha256 digest and the project's minisign signature (key `RWQRQ/2x8ye761U+afRxVwfgmAO6Z8kWzoLiBuZ6Lrlm1KLuokQ/PA/8`), installs the new version, and relaunches with your session restored; nothing downloads without that confirmation. Linux archive installs update in place. Package-manager and source builds keep their owner and open the release page. Turn the check off entirely with `update_check=false` in `config`.

**Linux.** Download `termie-<version>-linux-x86_64.tar.gz`, extract it, and run `./install.sh`. The default prefix is `~/.local`; pass an absolute prefix such as `/usr/local` to install elsewhere. `./uninstall.sh` uses the same prefix. The archive includes the desktop entry, icon, licenses, and bundled assets. Termie runs on X11 and Wayland; a working Vulkan or GL driver is all the GPU side needs.

### Uninstall on Windows

If Termie is still your default terminal, open its command palette (`Ctrl+P` by default), run `default terminal` once, and check for the message `termie is no longer the default terminal`. Then remove Termie from Add/Remove Programs.

If you already picked a different default terminal, skip the palette command. It's a toggle, so running it would select Termie again. If Termie no longer opens, [choose a different default terminal in Windows](https://support.microsoft.com/en-us/windows/apps/command-prompt-and-windows-powershell) before uninstalling.

## keybindings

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

Every binding is rebindable (or unbindable) in `keybindings.conf` or from the settings panel, where you pick a shortcut and press the new chord; the full list is in the command palette.

## shells

Windows auto-detects `pwsh` → `powershell` → `cmd`, with WSL selectable. Every installed WSL distro and every literal `Host` alias in `~/.ssh/config` also shows up as its own profile (`wsl: Ubuntu`, `ssh: prod`). Linux auto-detects `bash` → `zsh` → `fish` → `pwsh`. PowerShell launches `-NoLogo -NoProfile` unless profile loading is enabled. Bash, zsh, fish, PowerShell, and CMD emit prompt, command-start, command-finished, exit-status, and current-directory marks where the shell exposes them. These marks drive prompt navigation, status badges, scrollbar marks, tab labels, and "new tab here".

Any other shell works as a custom profile — add `profile.<name>=<command line>` to `config` (quote paths with spaces):

    profile.git-bash="C:\Program Files\Git\bin\bash.exe" -i -l
    profile.nu=nu.exe

Each profile shows up on the palette as `new tab: <name>`, can be bound in `keybindings.conf` by that same label, restores with the session, and duplicates like the built-in shells. A profile name also works as the `shell` default.

A shell or profile can carry its own theme — `theme.<name>=<theme>` paints that shell's panes with a different palette while the window chrome keeps the global theme, so a WSL split reads apart from your PowerShell pane at a glance:

    theme.wsl=gruvbox
    theme.git-bash=nord

## configuration

Configuration lives in `%APPDATA%\termie\` on Windows. Linux follows the XDG base-directory split: configuration in `$XDG_CONFIG_HOME/termie` (usually `~/.config/termie`), plugins in `$XDG_DATA_HOME/termie`, session state and logs in `$XDG_STATE_HOME/termie`, and generated shell hooks plus the update stamp in `$XDG_CACHE_HOME/termie`. Existing Linux files migrate from the old config directory on first use.

- `config`: general settings the in-app panel also writes (`shell`, `theme`, `scrollback`, ...). Plugins are sandboxed by default; `plugin_sandbox=off` disables confinement. Other opt-ins include `quake_key=ctrl+grave` on Windows or Linux, `osc52=true` for terminal-controlled clipboard writes, `latency_hud=true`, `acrylic=true` for Windows Mica or Linux compositor blur, `right_click=paste`, `term_program=ghostty`, `font_weight=semibold`, `min_contrast=3`, `background_image=<path.png>` with `background_image_opacity=0.3`, `ligatures=false`, `font_features=zero, ss01, -calt` for the terminal font's OpenType features (a 4-letter tag turns one on, `-tag` off, `tag=2` picks a variant), and `bell=off` to drop the bell's border flash, tab dot and taskbar flash.
- `colors.conf` — override theme colors, one `key=color` per line (`fg`, `bg`, `cursor`, `sel`, `ansi0`..`ansi255`; `#rrggbb`, `#rgb`, or `r,g,b`). To bring a scheme from another terminal, copy a Windows Terminal scheme object, a Ghostty theme, or the path to an `.itermcolors` (or either other) file, then run `import color scheme from clipboard` in the palette; it rewrites only the color keys the scheme sets and applies at once.
- `keybindings.conf` — rebind keys, one `combo=action` per line, e.g. `ctrl+alt+t=new tab here`.

Mistyped lines are reported to `termie.log` in the state directory.

The command line takes Windows Terminal's syntax too: `termie new-tab -d ~/src --title api ; split-pane -H -s 0.3 -p bash htop ; focus-tab -t 0` opens a window with that layout (`nt`/`sp`/`ft` for short; `-V` splits beside and is the default, `-H` below, `-D` repeats the pane being split, and anything after the flags is the command to run). `--tabColor #rrggbb` picks the nearest tab tint. Before the verbs, `-M` opens maximized, `-F` fullscreen, `--pos x,y` at a position, and `-w 0` adds the tabs to the window you used last instead of a new one. Scripted windows never overwrite your saved session.

With `remote_control=true` in `config`, scripts can drive the running termie: `termie @ list` prints one line per pane (pane id, window, tab, `*` for a focused pane, title, cwd, tab-separated), `termie @ send-text --pane 3 make test\r` types into a pane (the focused one without `--pane`; `\r`, `\t`, `\e` and `\\` are escapes), `termie @ new-tab -d ~/src --title api` takes the `new-tab` flags above, and `termie @ focus --pane 3` brings a pane forward. It is off by default because any program running as you could then type into your panes. Sandboxed plugins can't reach it, and an elevated termie doesn't listen. On Windows, cmd and PowerShell return to the prompt before termie prints, so pipe it (`termie @ list | more`) to read the output in order.

For automation and demos, `--drive script.txt` plays timed input through the normal handlers: `500 key ctrl+shift+m`, `100 type hello`, `50 pointer 320 140`, and `0 mouse down` / `100 mouse up`. Pointer coordinates are client pixels and may sit outside the window to exercise tab or pane tear-out. `pointer-window 1 300 120` aims at client coordinates in another Termie window without hard-coding its desktop position. `assert windows 2`, `assert tabs 3`, and `assert panes 4` check process-wide live counts. `assert window-tabs 1 2` and `assert window-panes 0 3` inspect one window, with the main window at index 0. `assert settings 1` checks that the settings panel is open, and `assert cursor-row 0` checks the focused pane's cursor row. `remote list` runs a `termie @` command in place, even with remote control off. A failed assertion makes the process return an error after `exit`. Windows creates this window without activation. Linux compositors control activation, so a drive window can receive focus there.

## build from source

Requires the [Rust toolchain](https://rustup.rs/) (stable).

**Windows:**

```powershell
git clone https://github.com/zeo/termie
cd termie
powershell -ExecutionPolicy Bypass -File install.ps1
```

This builds in release, installs to `%LOCALAPPDATA%\Programs\termie`, bundles the fonts, adds the directory to your user `PATH`, and registers an "Open in termie" context-menu entry. Restart your shell, then run `termie`. Remove it with `uninstall.ps1`. To run without installing, use `cargo run --release`.

**Linux** needs the windowing and input development headers before building. On Debian/Ubuntu:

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

At runtime the binary needs those same libraries, `unzip` and `bubblewrap` for marketplace plugins, and a Vulkan or GL driver. `mesa-vulkan-drivers` covers the software fallback. Optional: `systemd-run` isolates each pane for independent out-of-memory handling, and `xdg-open` opens links. `theme=auto` reads and monitors the desktop color scheme through `xdg-desktop-portal` using `gdbus`. Copy `assets/fonts/` next to a source-built binary (or run from the repo); the release archive already carries them.

Every platform:

```sh
cargo build            # debug
cargo test             # unit tests (incl. golden snapshots)
cargo clippy --all-targets
cargo build --release  # optimized
```

## plugins

Plugins are separate processes termie talks to over newline-delimited JSON, so a plugin can be written in any language and be as heavy as it likes while the core stays lean. They render widgets in a side dock, talk to each other over an in-process bus, and run in an OS sandbox by default. Windows uses an AppContainer. Linux uses a bubblewrap jail that shows the plugin only its own install directory and grants network only with the `network` permission. The in-app marketplace pins downloads to one catalog commit per Termie release. The registry, plugin source, and catalog live at [`zeo/termie-plugins`](https://github.com/zeo/termie-plugins).

## license

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Bundled fonts and other third-party material keep their own licenses — see [THIRDPARTY.md](THIRDPARTY.md).

## built with

[wgpu](https://github.com/gfx-rs/wgpu) · [winit](https://github.com/rust-windowing/winit) · [vte](https://github.com/alacritty/vte) · [portable-pty](https://github.com/wezterm/wezterm/tree/main/pty) · [cosmic-text](https://github.com/pop-os/cosmic-text)
