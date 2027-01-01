# Changelog

## 0.6.3 - 2027-01-02

### Memory and speed
- Large output takes about half the work on the UI thread.
- Selecting text, moving over tabs and buttons, and waiting on a running command redraw only what changed. A size readout or a finished background tab draws nothing while it holds still.
- Saving the layout or the settings no longer freezes the window when the disk is busy, and a save with nothing new is skipped. A new text size is saved 750 ms after the last zoom step, so a crash right after zooming loses it.
- The download is about 3 MB smaller: icons shared by the font's four styles are stored once.
- Without a GPU, drawing a whole frame takes about half the CPU time.

### Fixes
- Text no longer goes missing when a large image or many new characters fill the glyph atlas.
- Tab titles and the status bar keep every letter whole at 100 to 150% scaling.
- Making the window narrower no longer adds blank rows after lines erased in color, as grep and gcc print them.
- The grid size leaves the status bar on time in a window without focus.

### Security
- A launch handed to the running window goes only to a pipe your own account owns.
- zbus 5.19.3 and zvariant 5.15.2, for RUSTSEC-2026-0724, RUSTSEC-2026-0740, RUSTSEC-2026-0741 and RUSTSEC-2026-0752.

## 0.6.2 - 2026-12-27

### Memory and speed
- Scrollback is stored as text with style runs, so a long history takes much less memory.
- Printed text goes to the screen in runs, and shell output is queued by bytes.
- Typing at a prompt or running a command redraws only what changed instead of the whole window.
- The cursor stops blinking after the system's caret timeout, and the config files are watched instead of checked every second, so an idle window rests.
- The glyph atlas keeps no copy in main memory, and hinting data is dropped after each frame.
- Linux: only the graphics driver the window uses stays loaded, and the X11 clipboard opens on the first copy or paste.

### Fixes
- Wayland: shells keep running while the window is hidden.
- Restoring a session keeps its history and the panes that survived, and reopening a closed tab can be retried when it fails.
- Renaming stays with the tab it began on, and a read-only pane stays read-only when its shell restarts.
- The broadcast indicator matches across windows.
- IME input goes only to a focused terminal.
- The font picker saves the font you chose instead of the one being previewed; pickers keep the keyboard selection and fit short windows.
- A context menu in a narrow window no longer crashes.

## 0.6.1 - 2026-12-17

### Memory and speed
- Screen and scrollback rows are allocated on first write and keep only their text, so blank rows and padding no longer cost memory.
- The glyph atlas is allocated on demand, grows by the rows it uses, uploads only changed rectangles, and keeps no second CPU copy of rasterized glyphs.
- Fallback font and ligature lookup tables are dropped after each frame, and ordinary prompts stay on the bundled fonts, with fallback lookups moved off the UI thread.
- Find, Hints, link hover, word navigation, command output and scrollback export leave untouched blank rows lazy instead of building them.
- Reflow, resizes and line edits move rows in place and bound their allocations; lowering or clearing scrollback hands memory back.
- Terminal images (SIXEL, Kitty, PNG) decode and grow in place, and identical previews share one copy.
- Minimized windows and static tab badges no longer schedule redraws.
- A new setting lets memory-sensitive users turn off the spare shell kept ready for new tabs.

### Fixes
- Regex shorthands such as `\d` work inside Find character classes.
- Session saves truncate on a UTF-8 boundary.
- The accessibility tree leaves out the terminal node when no tabs are open.

## 0.6.0 - 2026-11-12

### Interface
- The chrome takes on the rot suite's Aqua surface: a graphite gloss title bar in every theme, gel buttons, inset fields, bevelled panels, and an aqua gradient for selection and the default action. Labels, menus, settings and dialogs use Source Sans 3 (bundled, OFL); tab titles, keycaps, paths, the status bar and the terminal stay in Maple Mono. The terminal grid itself stays flat.
- Menus walk by keyboard, show each item's shortcut, dim rows that can't run, and mark submenus with a chevron.
- The settings panel works from the keyboard alone, keybindings included: pick a shortcut and press the new chord. Changes apply live and keep the comments in `keybindings.conf`.
- Command blocks: with shell integration, the palette can copy or select a command's output, copy the command, or rerun it, and `add mark` / `clear marks` set your own scrollbar marks.
- Find matches case on its `Aa` button or `Alt+C`, next to the regex toggle.
- Snippets: `snippet.<name>=<text>` lines in `config` and a `.termie-snippets` file in the nearest folder up from the pane's directory show up in the palette and type into the focused pane.
- Hints (`Ctrl+Shift+H`) label every link, path, git hash and IP address on screen, soft-wrapped ones included. Type a label to copy it, or Shift and the label to type it at the prompt.
- Panes can be swapped, restarted, or made read-only from the palette and the pane menu.
- Every literal `Host` alias in `~/.ssh/config` appears as its own `ssh:` profile, next to the WSL distros.
- `import color scheme from clipboard` takes a Windows Terminal scheme object, a Ghostty theme, or an iTerm2 `.itermcolors` file.
- `font_features` turns the terminal font's OpenType features on or off, such as `ss01` or `zero`.
- The command line takes Windows Terminal's verbs and flags: `new-tab`, `split-pane` and `focus-tab` separated by `;`, plus the window options and tab flags that go with them.
- `termie @ list`, `send-text`, `new-tab` and `focus` drive a running termie when `remote_control=true`. It is off by default, sandboxed plugins can't reach it, and an elevated termie doesn't listen.
- Session restore brings back every window with its own tabs and splits. After a clean exit each pane's last 5,000 lines come back too; `restore_contents=false` keeps only the layout.
- cmd's first prompt starts on the top row instead of below a blank line.
- The bell flash fires at most once a second, and `bell=off` drops the flash, the tab dot and the taskbar flash.
- The chrome is rebuilt on one spacing, type, and motion scale. Overlays, menus, the find bar, dialogs, the marketplace, and settings share rounded surfaces with soft shadows, inset row highlights, and an open animation that grows from 98% while fading in. Window controls, tab buttons, and settings controls use one set of anti-aliased vector icons, and window close turns red on hover.
- Tabs size to their titles and give way widest-first when the strip fills. The active tab keeps its fill and a short rounded rail that springs between tabs; hairline dividers separate idle tabs. When a background tab's command finishes, its rail draws in green or red, holds, and settles into a dot. A running command's dot breathes.
- Split panes meet on a single hairline. Focus dims the other panes instead of boxing the focused one, crossfading on every switch. A bell now pools a warm glow along the pane's inner edge.
- The status bar shows the focused pane's directory, a live timer while a command runs, then its result and duration. The grid size appears for a moment after a resize. The command palette lists each command's shortcut.
- Hover fills fade in and fade out more slowly, the cursor blink eases in and out, and every positional animation becomes a plain fade when the system asks for reduced motion.
- Secondary chrome text (status bar, labels, shortcut hints, inactive tabs) is lifted to at least 4.5:1 against its surface in every theme, including user color overrides. Selections in Koi, Paper, Gruvbox, Tokyo Night, and Nord are stronger while selected text stays above 4.5:1, and Koi's red and Paper's bright yellow are deepened for legibility.
- The very first launch plays a short welcome: the badge settles in, winks, and dissolves, leaving three key hints that clear on the first keystroke. It never plays again, and never for an existing install.
- The installer shares the app's palette and font, with rounded controls, switches instead of checkboxes, and a red close button.
- Plugin widget colors accept `ok`, `err`, `warn`, `info`, and `ansi0` to `ansi15`. A raw hex color snaps to the active theme's nearest color, so widgets stay on-palette in every theme.
- Hovered web links now show their destination in the status bar. Ctrl-click requires a reviewed target with a plain ASCII authority, rejects directional formatting, and pauses if the destination changes under the pointer.
- Precision wheels and touchpads accumulate small zoom deltas and reset at gesture boundaries, giving each font-size step deliberate weight.
- Find keeps its newest matches within fixed scan, run, and result budgets, refreshes live output without losing the selected result, and paints wrapped or wide-cell matches across every covered row. Reflowed and evicted results cannot leave stale highlights or dead navigation entries.

### Accessibility
- Screen readers see every overlay through AccessKit: the palette, find, menus, settings, dialogs, the marketplace and notices, with focus and clicks routed through the same actions as the mouse.
- The terminal is exposed as text with a caret, and new output is announced politely.
- A lone `Alt` tap moves keyboard focus to the title bar with a visible ring. Arrows or `Tab` move, `Enter` presses, `Esc` gives the keys back to the terminal.
- Chrome text follows the system text size, and `ui_scale` (0.75 to 2, also a stepper in settings) scales it further without touching the terminal font.
- Windows high contrast redraws the chrome in system colors.
- Done and failed marks carry a check or a bang as well as a color, status marks hold 3:1 contrast, and tab close and the new-tab chevron are 24 points wide.
- Errors stay on the status bar until dismissed and carry a cross.
- The cursor follows the system caret blink rate and holds steady under reduced motion.

### Reliability
- Idle windows paint only when a blink or a running-command dot is due, instead of on every vsync.
- The find bar no longer crashes on a regex with `|` inside a character class, and a keybindings action with multibyte text no longer panics at startup.
- A tall kitty image can no longer push the cursor past the bottom of the screen.
- Scrollback marks keep their ids when old lines are dropped, the cursor homes inside the margins in origin mode, overwriting half of a wide glyph clears its other half, and torn-off windows honor synchronized output and close cleanly when the main window goes first.
- Config parsing moved into its own module. A UTF-8 byte order mark or a stray invalid byte no longer discards the whole file, a file that can't be read is never overwritten with defaults, fractional font sizes survive a save, and every switch takes the same on/off spellings.
- An exit requested between events no longer leaves the event loop waiting.
- Unsandboxed plugins start in their install folder, so relative script arguments resolve, and the `hello-plugin` example loads as shipped.
- Quit confirmation now counts tabs and panes in every window. Saved sessions keep tabs and split trees from detached interactive windows while command-line layout windows remain ephemeral.
- Debounced session writes now set their own event-loop deadline, so an idle or unfocused app persists changes on time.

### Security
- The updater checks every download against the release's minisign key before it is written to disk.
- On Linux, the single-instance launch socket moved from the abstract namespace into a private `$XDG_RUNTIME_DIR` folder, so a sandboxed plugin that shares the network can't reach it.
- Windows loads DLLs only from the app and system folders.
- PNG decoding is capped by its expanded RGBA size, and a Linux update archive by its unpacked size.
- Plugin notices show in the status bar, and each plugin's widgets are bounded.
- A misspelled `plugin_sandbox` value keeps the sandbox on.
- CI and release jobs no longer keep the checkout token after checkout.
- Dropped paths now use the launch shell's literal syntax only after Termie's prompt and shell-ownership checks pass. WSL paths are converted with `wslpath`; drops outside terminal content, nested programs, parser-active filename characters, control characters, and unsupported or custom shells are rejected instead of receiving input. Platforms without a fresh native drop point open the location in a new tab without injecting terminal input.
- Windows AppContainer plugins now receive a minimal container-local environment and inherit only stdin, stdout, and a NUL stderr handle. They join a kill-on-close job before their first instruction can run. Plugin files grant access to the exact package SID, legacy all-container access is removed, and long plugin IDs retain separate stable container profiles.

### Platform
- Windows installs and updates through the shared rot installer only; the unused WiX source is gone.
- wgpu 30, accesskit 0.25 and accesskit_winit 0.34, with routine dependency updates.
- CI runs on pull requests from forks.

## 0.5.2 - 2026-07-26

### Changed
- Updates now use the shared signed installer and publish online, offline, Windows, and Linux payloads from one release path.

### Security
- Plugins now run inside the platform sandbox by default. Marketplace downloads are restricted to an immutable catalog commit, manifests cannot launch outside their install directory, and archives cannot expand past 256 MiB.
- OSC 52 clipboard writes now require `osc52=true`. Unprotected pastes with any line break require confirmation.
- OSC 7 current-directory reports accept local absolute paths only. Remote file authorities and Windows UNC paths are rejected, and terminal-provided paths no longer trigger repository metadata reads.
- Windows releases now use the signed shared installer payload and no longer build or execute WiX.

## 0.5.0 - 2026-07-18

### Interface
- Bookmark the focused directory from the command palette or a tab's context menu. Each bookmark becomes a searchable `open bookmark` action and is saved in the config.
- The font picker leaves out symbol fonts, style-only families, fonts missing ASCII characters, and fonts with broken fixed-width metrics. A preview strip shows `0O`, `1l`, brackets, and operators.
- Screen readers can use the title bar: tabs, new-tab controls, pane splits, pane mode, settings, and the window buttons.
- Drag a tab out of its strip to open it in a new window, or drop it on another termie window to move it there. Its panes, running shells, title, color, zoom, and command status move with it.
- Drag the app badge onto another termie window to merge all of the window's tabs into it. The wordmark beside it still moves the OS window.
- In pane mode, dragging a pane now docks it on the left, right, top, or bottom of another pane instead of swapping the two. Drop it on a tab strip to make it a tab, on another termie window to move it there, or on the desktop to give it its own window. Shells keep running throughout.
- Tab and pane drags work between windows on KDE Wayland, using a temporary KWin helper that unloads when the drag ends.
- A label follows the pointer while you drag a tab or pane, and the destination strip marks the insertion point.
- Tabs and the app badge show a grab cursor and a status bar hint on hover.
- A torn-off tab or pane opens where you were holding it, and the receiving window takes focus.
- Releasing a tab or pane on the desktop after passing over another termie window no longer sends it to that window. If the destination closes during a tab drag, the tab is kept.
- A window can now receive another window's last tab or pane. The empty window closes.
- Torn-out panes use termie's own title bar without an OS title bar around it.
- `Ctrl+Shift+N` opens a window inside the running app, in the focused shell and directory, so tabs can move between the two.
- Starting termie a second time opens another window in the running app and keeps the requested directory, shell, command, or layout. `--drive` runs, elevated shells, and default-terminal handoffs stay separate.
- Pane mode outlines every pane, adds a drag handle to each top edge, and lists its mouse and keyboard controls in the status bar.
- Symbols first drawn before the system fonts finish loading no longer stay as missing-glyph boxes.
- `termie --drive` scripts can move the pointer in a chosen window and check tab and pane counts. A failed or unfinished script exits with an error. The Windows CI job runs the drag tests on every build.

### Platform
- termie runs on Linux, on X11 and Wayland. It uses the XDG base directories and migrates files from the preview layout. Bash, zsh, and fish report commands, exit status, prompts, and the current directory. Plugins are sandboxed with bubblewrap. Tagged releases include an x86-64 archive with desktop integration.
- The Quake drop-down works on Linux. `quake_key=ctrl+grave` registers through the GlobalShortcuts portal; on KDE Wayland, KWin positions and focuses the window.
- Always-on-top works on KDE Wayland through KWin.
- termie can be the default terminal on Linux, through `xdg-terminal-exec` and the KDE Plasma settings. The `default terminal` palette action switches it on, and switching it off restores the previous choice.
- "New admin window" works on Linux. It elevates the new shell with `pkexec --keep-cwd`, or `sudo -s` if that is unavailable, and keeps the focused directory.
- The appearance panel has a "system blur" setting on Linux. KDE Wayland blurs the background; unsupported compositors show plain transparency.
- Right-clicking a pinned termie icon on Linux offers a new window, Bash, Zsh, and Fish, plus any profiles from `profile.*` in the config.
- OSC 9;4 progress shows on the Linux taskbar launcher and is cleared at startup and shutdown.
- A bell in an unfocused window marks the Linux launcher urgent until the window is focused.
- Linux archive installs can update from the update chip. The download is checked against GitHub's SHA-256 digest. Package-manager and source builds open the release page instead.
- Each Linux shell runs in its own systemd scope, so running out of memory in one pane doesn't take down the others. If the user manager doesn't answer within two seconds, the shell starts without a scope.
- Closing several windows on Linux no longer risks a crash while the clipboard and GPU resources are released.
- Windows are kept within the screen, frame included, when they open, are restored, are torn off, or move between monitors. The default size stays 1000×640 logical units on fractionally scaled Wayland displays.
- Fixes since the Linux preview: bubblewrap clears the host environment, marketplace ZIP paths are validated and symlinks rejected, and Ctrl-click links, file drops, Wayland size restore, X11 urgency clearing, zsh `ZDOTDIR`, and the Linux update wording are corrected. The Mica control, which did nothing on Linux, is gone.
- Dropped the `wayland-scanner` git patch, which no longer compiled. crates.io still ships version 0.31.10 with a vulnerable `quick-xml` (RUSTSEC-2026-0194/0195), so both advisories are ignored in `.cargo/audit.toml` until a fixed release. The crate runs only at build time, on protocol XML bundled with it.

## 0.4.0 - 2026-07-11

### Security
- Kitty and sixel images now share a 256 MB memory budget, with the oldest evicted first. Previously a hostile stream could hold about 2 GB. At most 4 chunked uploads can be in progress at once.
- Updated `anyhow` (RUSTSEC-2026-0190), `memmap2` (RUSTSEC-2026-0186), and `zbus_xml`, and patched `wayland-scanner` to a commit using `quick-xml` 0.41 (RUSTSEC-2026-0194/0195). `cargo audit` reports no vulnerabilities, only a notice that `ttf-parser` is unmaintained.

### Installer
- Removing an old per-machine MSI now asks for elevation when a quiet uninstall isn't enough, then cleans up `Program Files\termie`, the all-users Start shortcut, and the machine PATH entry.

### Interface
- `send` keybindings type text into the focused pane, for example `ctrl+alt+g = send git status\r` in `keybindings.conf`. `\r` and `\n` press enter, `\t` is tab, `\e` is escape, and `\\` is a backslash.
- Drop a file or folder on the tab strip or the `+` to open a tab in that directory. Dropping onto a pane still types the quoted path.
- Color a tab from its right-click menu, with six swatches or none. Colors follow theme changes and are restored with the session. They are also palette actions, such as `tab color: blue`, and can be bound to keys.
- Programming ligatures such as `==>`, `->`, `!=`, and `::` are drawn when the font has them, as the bundled Maple Mono does. Turn them off with `ligatures=false`.
- `font_weight` sets the weight of regular text by name (`light`, `medium`, `semibold`) or number (100 to 900). Bold text stays bold.
- `min_contrast` sets a minimum WCAG contrast ratio (up to 21). Text too close to its background is pushed toward white or black.
- `background_image=<path.png>` draws a PNG behind every pane at `background_image_opacity` (0 to 1, default 0.3).
- `termie --drive script.txt` plays a timed key script, one step per line, such as `500 key ctrl+shift+m` or `100 type hello`. The window opens without taking focus.
- Open a window layout from the command line with Windows Terminal's syntax: `termie new-tab -d C:\src ; split-pane -H --shell cmd`. `nt` and `sp` are short forms, `-V` splits beside, `-H` splits below, and `-d` and `--shell`/`-p` apply per pane. These windows don't overwrite the saved session.
- `tab search` in the command palette opens a numbered fuzzy search over the window's tabs.
- `Ctrl+Shift+N` opens a new window in the focused pane's shell and directory.
- `Ctrl+Shift+A` selects the focused pane's whole history and screen. "Jump to attention" moved to `Ctrl+Alt+A`.
- Mark mode (`Ctrl+Shift+M`) selects text from the keyboard. Arrows move the cursor, `Shift` extends the selection, `Ctrl+Left`/`Ctrl+Right` move by word, `Home`/`End`, `PgUp`/`PgDn`, and `Ctrl+Home`/`Ctrl+End` jump, `Enter` or `Ctrl+C` copies, and `Esc` leaves.
- termie can be the default terminal on Windows 11, so console apps started from the Run box, the Start menu, or a `.bat` file open in a termie window. Toggle it with "default terminal" in the palette. Toggling it off, or uninstalling, restores the previous default. It needs the Windows Terminal package that ships with Windows 11.
- Right-clicking the taskbar icon offers new windows for each built-in shell and custom profile. The new `--shell <name>` flag does the same from the command line.
- `profile.<name>=<command line>` in `config` adds a shell to the palette as `new tab: <name>`. Profiles are restored with the session, can be bound to keys, and can be the default `shell`.
- "Export scrollback" in the palette saves the focused pane's history and screen to a timestamped `.txt` file in Downloads. Soft-wrapped lines are rejoined.
- `acrylic=true` (or `mica=true`) turns on the Windows 11 system backdrop. It shows only with `opacity` below 100, and Windows 10 ignores it.
- The scrollbar stays in the right gutter whenever a pane has history, so it never covers text. Marks on it show where each prompt is.

### Terminal fidelity
- The mouse wheel scrolls an alternate-screen app's history once it has some. Otherwise the wheel still sends arrow keys, so pagers work as before.
- When a full-screen program is killed, the next prompt restores the primary screen and turns off mouse, focus, synchronized-output, application-cursor, and kitty-keyboard modes.
- Leaving the alternate screen, or a soft reset, now also clears focus reporting and synchronized output.
- Kitty Unicode placeholders are supported, so `kitten icat --unicode-placeholder` and tmux-aware image tools work.
- Kitty images uploaded in chunks with an image id now display. Before, only the first chunk was matched to the id.
- Kitty images larger than 2046 px are scaled down to fit instead of not being drawn.
- Displaying a kitty image moves the cursor past it, so following text no longer prints over it. `C=1` opts out.
- Kitty `z=` stacking works: negative values draw beneath the text, zero and up above it.
- Kitty `a=d` deletes honor the `d=` target: image id, id range, z layer, cell, column, row, or cursor position. A hard reset also frees decoded images.
- Kitty keyboard flags 8 (report all keys) and 16 (associated text) are supported.
- Panes in torn-off windows report key releases and focus changes to apps that ask for them.
- Sixel images work on a stock install. The ConPTY built into Windows strips them, so the installers now include Microsoft's current `conpty.dll` and `OpenConsole.exe`.
- Emoji ZWJ sequences such as 👩‍⚕️, ❤️‍🔥, and 🏳️‍🌈 take one wide cell, draw as one glyph where Segoe UI Emoji has one, and copy whole. Multi-person families draw as their first member because the font has no combined glyph for them.
- Reverse-video text in default colors is visible again. It was drawn in the background color.
- `CSI ? 12 h/l` turns cursor blinking on and off, and a soft reset restores your default.
- Insert mode (`CSI 4 h`) is supported.
- Apps can turn off wheel-to-arrow-key translation with `CSI ? 1007 l`.
- `ESC # 8` fills the screen with the alignment pattern. Before, it restored the saved cursor position.
- Custom tab stops work (`ESC H`, `CSI g`, `CSI I`, `CSI Z`), including through `tabs` and `tput hts`, and survive a resize.
- CMD has shell integration, so prompt jumping, scrollbar marks, tab labels, and "new tab here" work without changing your prompt.
- `Ctrl+Up`/`Ctrl+Down` prompt jumping keeps working after the window is resized.
- Sequences that set several modes at once, such as `CSI ? 1000;1002;1003;1006 h`, now apply all of them. Only the first was applied, which broke mouse support in many full-screen apps.
- Mouse reports past column or row 223 use SGR instead of sending invalid bytes to apps that didn't enable SGR mode.
- Mouse motion is reported once per cell instead of on every pointer movement.
- `TERM_PROGRAM` is now `termie`, with `TERM_PROGRAM_VERSION` set to match. For apps that enable features only for known terminals, set `term_program=ghostty` (or another name) in `%APPDATA%\termie\config`.
- Programs that ask the console for its size in pixels get the real size instead of 0×0.

### Rendering
- Scrollback uses a quarter less memory: 10,000 lines at 200 columns takes 46 MB instead of 61 MB.

## 0.3.2 - 2026-07-09

### Workflow
- `Ctrl+Shift+D` duplicates a tab, with the focused pane's shell and directory. "New tab here" still opens the default shell.
- Drag a tab along the strip to reorder it, or use `Ctrl+Shift+PgUp`/`Ctrl+Shift+PgDn`. Tabs now activate on press instead of release.
- Find follows the focused pane when you switch, split, close, or tear off a pane or tab. A shell exiting in a background tab no longer disturbs it.
- Find matches text that wraps across lines, and wide characters no longer break a match.

### Terminal fidelity
- XTGETTCAP queries (`DCS + q`) are answered, so nvim and similar programs detect truecolor and styled underlines, including over ssh.
- DECRQSS queries (`DCS $ q`) report the current text style, scroll region, cursor style, DECSCL, and DECSCA.
- Sixel images from `img2sixel`, `chafa --format sixels`, `lsix`, and gnuplot are supported, with the same 64 MB limit as kitty images. DA1 and XTSMGRAPHICS report sixel support.

## 0.3.1 - 2026-07-02

### Installing & updating
- A new installer, `termie-<version>-setup.exe`, replaces the WiX wizard. It installs per user without an admin prompt, offers to migrate an old MSI install, and includes an uninstaller. The MSI is still attached to releases for scripted installs.
- termie checks GitHub for a new release once a day and shows an `UPDATE x.y.z` chip in the status bar. Click it, or run "install update" from the palette, to confirm the update; termie then installs it and relaunches with your session. Pre-releases are never offered. Set `update_check=false` to turn the check off.

## 0.3.0 - 2026-07-02

### Fixes
- Copying soft-wrapped text no longer adds a line break at each wrap. Alt+drag block copies still produce one line per row.
- Apps that ask for a steady cursor (`CSI 2/4/6 SP q`) get one instead of a blinking one.
- `ESC[3J` erases the scrollback instead of only blanking the screen.
- Pasted text containing an end-of-paste sequence can no longer escape a bracketed paste and run as keystrokes.
- Rounded box corners (`╭─╮`) are drawn round again.
- The mouse wheel scrolls `less`, `man`, `git log`, and other full-screen apps that don't capture the mouse, by sending arrow keys.
- Slow touchpad scrolling works. Small movements used to round down to nothing.
- The `CSI > 4;2 m` keyboard probe sent by tmux and neovim no longer leaves text dim and underlined.
- Saving settings no longer removes `quake_key` from the config.
- The README gave the wrong shortcut for the command palette. It is `Ctrl+P`.
- The view stays where you scrolled while new output arrives. Typing or pasting returns to the prompt.
- AltGr characters such as `[`, `]`, `{`, `}`, `@`, `\`, and `€` work on European keyboard layouts. They were sent as escape sequences.

### Terminal fidelity
- Programs can turn autowrap off (`CSI ? 7 l`, `tput rmam`).
- termie reports its name and version to XTVERSION queries (`CSI > 0 q`).
- `CSI 14t`, `16t`, and `18t` report the text area in pixels, the cell size, and the cell count. `imgcat`, `chafa`, `timg`, and `icat` use these to size images.
- Kitty images sent with a column or row size (`c=`, `r=`) are scaled to it. Giving only one keeps the aspect ratio.

### Rendering
- Images over roughly 1000 to 2000 px on a side are drawn. They used to fail and use CPU on every frame.
- Tabs shrink to fit, so a full tab strip no longer slides under the window controls. Very narrow tabs lose their close button; middle-click still closes them.
- Underlines, double underlines, and strikethrough follow the text baseline at line heights above 1.0.
- Curly underlines (`SGR 4:3`) are drawn as a continuous line.
- Colored underlines (SGR 58/59) and overlines (SGR 53/55) are supported.
- Column widths are whole pixels, which evens out glyph weight and box drawing, most visibly at 125% and 150% scaling.
- Four new themes: Catppuccin Mocha, Gruvbox, Tokyo Night, and Nord. The settings panel shows live swatches, and `colors.conf` still overrides individual colors.
- Dim text (SGR 2) is brighter and readable.
- The cursor in an unfocused pane is a hollow block, so the character under it stays readable.

### Workflow
- Closing a window with more than one pane or tab asks for confirmation, including torn-off windows.
- Mistakes in `colors.conf`, `keybindings.conf`, and `config` are logged to `%APPDATA%\termie\termie.log`, which restarts past 512 KB.
- `Shift+PgUp`/`Shift+PgDn` scroll by page and `Ctrl+Shift+Home`/`Ctrl+Shift+End` jump to either end of the history. The palette adds "clear scrollback" and "scroll to top / bottom".
- `Ctrl+Up`/`Ctrl+Down` jump between prompts in PowerShell; the prompt marks they depend on were never sent before. The PowerShell hook now wraps your own prompt, so starship and oh-my-posh work when profile loading is on.
- Alt+drag selects a rectangle. Inside an app that captures the mouse, use `Shift+Alt+drag`.
- Shift+click extends the selection to the clicked cell.
- A bell in a background tab puts a dot on that tab until you view it.
- A bell in an unfocused window flashes its taskbar button.
- `OSC 9` and `OSC 777` notifications count as a bell, and their text shows in the status bar for a few seconds.

### Resiliency & security
(previously tagged as 0.2.11-rc1)
- Fixed a COM reference leak when reading the folder of an Explorer window.
- A failed plugin install across drives no longer leaves a partial folder behind.
- Plugin output is limited to 256 KB per line. Longer lines are logged and skipped.
- Missing `=` signs and invalid colors in `colors.conf` are reported.

## 0.2.10 - 2026-06-18

### Fixes
- `Ctrl+C` copies when text is selected and sends an interrupt otherwise. `Ctrl+Shift+C` always copies, and the right-click menu has a Copy entry.

### Scrollback
- The scrollbar can be dragged, and clicking its track jumps to that spot. It also appears when you hover over the right edge.

## 0.2.9 - 2026-06-15

### Fixes
- The tab bar matches the terminal background instead of showing as a darker band.
- The space above the first row matches the sides and bottom.
- Restoring a minimized window no longer flashes a stretched, blurry frame.
- Mouse, application-cursor, and extended-key modes are turned off when an app leaves the alternate screen, so sequences such as `^[[<0;29;17M` no longer appear at the prompt.
- The path underline shown while Ctrl is held no longer gets stuck on.

### Rendering
- Fractional blocks, eighth-edges, and quadrant characters fill their cells exactly, so progress bars and block art have no seams.

## 0.2.8 - 2026-06-14

### Packaging
- The MSI now creates its Start-menu and desktop shortcuts. They were silently skipped before.
- Installing removes a leftover per-user copy from the pre-MSI installer, which could keep launching the old version.

## 0.2.7 - 2026-06-14

### Fixes
- Ctrl no longer stays held after the window loses focus, which left paths underlined on hover.

## 0.2.6 - 2026-06-14

### Packaging
- The installer is now an MSI (`termie-<version>-windows-x64.msi`), and new versions replace the old one. It installs per machine, with one admin prompt. If you installed a build before 0.2.6, uninstall it from Add/Remove Programs first.

## 0.2.5 - 2026-06-13

### Packaging
- Releases ship a Windows installer (`termie-<version>-windows-x64-setup.exe`) instead of a zip. It creates shortcuts, adds termie to `PATH`, registers the "Open in termie" right-click entry, and includes an uninstaller.

## 0.2.4 - 2026-06-13

### Fixes
- Box-drawing lines, corners, tees, blocks, and shades fill the whole cell, so borders have no gaps at line heights above 1.0.
- `termie.exe` has its own icon in Explorer, the taskbar, and Alt-Tab.

## 0.2.3 - 2026-06-13

### Fixes
- Typing `termie` in File Explorer's address bar opens in that folder again instead of your home directory.
- Double-clicking `termie.exe` restores the saved session instead of opening a tab in the install folder.

## 0.2.2 - 2026-06-11

### Fixes
- Fixed the release build, which failed on the build runner. 0.2.0 and 0.2.1 were tagged without a download; 0.2.2 is the first 0.2.x release with one.

## 0.2.1 - 2026-06-11

### Project
- Plugins moved to the [`termie-plugins`](https://github.com/zeo/termie-plugins) registry, which holds their source and builds the catalog for the in-app store. The termie binary is unchanged.
- GitHub Actions are pinned to full commit SHAs, the workflow token is limited to `contents: read`, and CI runs `cargo-audit`.

## 0.2.0 - 2026-06-11

### Terminal fidelity
- Progress reported with OSC 9;4 shows on the Windows taskbar button: green for normal, red for error, yellow for paused, pulsing for indeterminate. With several panes, an error wins, then paused, then the highest percentage.

### Workflow
- Typing `termie` in File Explorer's address bar, the Run box, or a shell opens the first tab in the current directory. Start-menu and desktop launches still restore the saved session, and folder or `--cwd` launches don't overwrite it.
- `Ctrl`+mouse wheel changes the font size.
- `F11` toggles borderless fullscreen.
- `Ctrl+Insert` copies and `Shift+Insert` pastes by default. `keybindings.conf` accepts `insert`, `delete`, `home`, `end`, `pageup`, and `pagedown`, plus the aliases `ins`, `del`, `pgup`, and `pgdn`.

### Performance
- Nothing is painted while the window is minimized or hidden. Output is still processed.

### Hardening
- Pasting into a program that has stopped reading no longer freezes the window.
- Copy and paste retry briefly when another app is holding the clipboard.

### Plugins
- Plugins can draw rectangles and text in their widget (`api_version` 2), clipped to the widget and limited to 256 primitives. Version 1 plugins work as before.
- `plugin_sandbox=appcontainer` in `config` runs each plugin in a Windows AppContainer without access to your files, registry, network, windows, or other processes unless granted. It is off by default. If the sandbox can't start, the plugin is skipped.
- The plugin store can be used with the mouse.
- Plugins and the store's download helpers no longer flash a console window. The tamagotchi and relay plugins are also built without one.
- The tamagotchi plugin has an animated pet that reacts to bells and focus changes and is petted and fed by clicking. Food and joy show as gauges.

### Rendering
- Terminal output is painted up to a frame sooner. Set `inline_paint=false` for the previous behavior, or `latency_hud=true` to show input latency and frame times.

### Fixes
- The settings panel slides shut instead of appearing to snap.
- The "browse" button in the settings PLUGINS row is no longer clipped along its top edge.

## 0.1.3 - 2026-06-08

### Terminal fidelity
- Kitty graphics accept PNG images (`f=100`) as well as raw RGB (`f=24`) and RGBA (`f=32`).

### Dev tooling
- Added integration tests that run a real shell and check the rendered grid. CI skips them; run them with `cargo test -- --ignored`.

## 0.1.2 - 2026-06-08

### Plugins
- The plugin store is now a full page. Each plugin's card shows its version, description, permissions, and an Install / Enabled / Disabled action.
- Catalog and plugin downloads use the GitHub CLI (`gh`) when the file is in the catalog repo, so private catalogs work with your login. Public hosts use `curl`.
- The store distinguishes a failed catalog download from an empty catalog.

### Fixes
- The line in the settings PLUGINS section no longer draws through the "browse" button.

## 0.1.1 - 2026-06-08

### Terminal fidelity
- Kitty keyboard protocol (disambiguate and event types), so `Shift+Enter` inserts a newline in apps that support it. termie sets `TERM_PROGRAM=ghostty` so those apps enable it. `Ctrl+J` and `\` then Enter also work.
- OSC 8 hyperlinks (Ctrl-click to open), OSC 52 clipboard writes, and OSC 4 / 10 / 11 / 12 color queries. Clipboard reads are refused so a remote program can't read your clipboard.
- Single, double, curly, dotted, and dashed underlines, strikethrough, and blink are now drawn.
- Soft-wrapped lines rewrap when the window is resized, in the scrollback and on screen.
- Inline images through the kitty graphics protocol, in raw RGB (`f=24`) and RGBA (`f=32`), with chunked uploads, image ids, queries, and deletes. PNG (`f=100`) is not supported yet.
- Color emoji. Combining marks, ZWJ, and variation selectors stay with their character when drawn and copied.
- Added DECOM, DECRQM/DECRPM, DA2, REP, DECSTR, DEC special graphics (SO/SI), and shift/alt/ctrl in mouse reports.

### Workflow
- Splits and the new "new tab here" palette action open in the focused pane's directory.
- "new tab: pwsh / cmd / wsl" picks the shell for a tab. WSL is new.
- Drag a file into the terminal to type its path. Right-click copies the selection or pastes.
- Plugin dock widgets can be clicked, which sends the plugin a `widget_clicked` event.
- Quake drop-down mode: `quake_key=ctrl+grave` in `config` sets a global hotkey that shows and hides termie at the top of the screen. It is also in the palette as "quake drop-down".
- Tear a pane off into its own window, with its own tabs and splits.
- Tabs and splits are saved and restored on launch, including after a crash.
- Pane zoom, tab rename from the palette, and `Shift`+arrows to resize panes in pane mode.

### Customization
- `colors.conf` overrides colors and `keybindings.conf` rebinds keys, both under `%APPDATA%\termie\`.

### Fixes & hardening
- Fixed panes that started with their width and height swapped, which made programs wrap at the wrong column.
- Fixed the title-bar close button being blocked by the window resize border.
- Limited the nesting depth of plugin JSON to prevent a stack overflow, and added a VT parser stress test.

### Performance
- Fewer allocations while parsing and drawing: drawing a full screen takes 33% less time, and plain text parses 25% faster.
- The first prompt appears sooner. The shell and glyph atlas start loading early, and the system font scan waits until the prompt is on screen.
- Lower input latency, with output combined into one paint per frame.

### Licensing
- Dual MIT / Apache-2.0, with notices for the bundled Maple Mono (OFL) and Nerd Fonts.

### Dev tooling
- Debug builds have `--termview` (text) and `--png` (image) to render without a window.
- Added snapshot tests (`cargo test golden`) and parser fuzzing.
- Added a feature-gated `--microbench` for the CPU hot paths, not included in release builds.
