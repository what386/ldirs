# ldirs

Show files and folders as desktop icons on Linux with a Wayland compositor such as SomeWM or Sway. Drag icons to arrange them, and right-click for file actions.

## 1. Install

Install Rust and Cargo. On Debian or Ubuntu, these packages provide the build tools and libraries.

```sh
sudo apt install build-essential pkg-config libgtk-3-dev libxkbcommon-dev
```

Clone the repository and install `ldirs`.

```sh
git clone https://github.com/what386/ldirs.git
cd ldirs
cargo install --locked --path .
```

If your shell cannot find `ldirs`, add `~/.cargo/bin` to your `PATH`.

## 2. Start

Run `ldirs` from a terminal in your Wayland session. It shows your Desktop folder by default. To try another directory, run `ldirs --desktop ~/Projects`.

To start it automatically, add `ldirs` to your compositor's startup commands. In Sway, add `exec ldirs` to your config. If you launch SomeWM directly, use `somewm -s ldirs`.

## 3. Customize

Create the config directory if it does not already exist.

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/ldirs"
```

Save your settings as `config.toml` in that directory. `ldirs` also saves icon positions there in `icon_positions.json` by default. Use `--conf` or `--pos` to specify different paths.

Copy [example.toml](example.toml) to get every supported setting with its default.

Here is an example with larger filenames and tooltips turned off.

```toml
[appearance]
label_font_size = 16

[layout]
spacing = [140, 128]

[behavior]
tooltip_delay_ms = "off"
```

- Add `directory = "~/Projects"` under `[desktop]` to always show a different folder.
- Add `placement = "free"` under `[layout]` to place icons anywhere on the desktop.
- Change `spacing = [horizontal, vertical]` under `[layout]` to adjust the grid in logical pixels. To apply the new spacing to icons already on the desktop, right-click the desktop and choose **Sort → Clean up Grid**.
- File and folder icons use the system GTK icon theme. To select a specific installed theme, add `icon_theme = "breeze-dark"` under `[appearance]`, using the theme name you want.

## Use the desktop

- **Open** an item by double-clicking it. Executable files and application launchers ask for confirmation before running. To choose an app for a file, use **Open With…** from its right-click menu.
- If the desktop runs out of icon slots, use **More → Open Desktop Folder** to access all files. Additional icons appear as slots free up.
- **Move** items by dragging them. Drop them on a highlighted folder icon to move them inside.
- **Drag files into another app** to copy, move, or open them as supported by that app.
- **Drop files onto the desktop** from a Wayland file manager to move them into the desktop directory. If the drag offers only a copy or the compositor selects copy, `ldirs` copies the files instead. Icons snap to the nearest free grid cells by default. In free placement, the first icon can land directly at the drop point if there is room.
- **Select multiple items** by dragging a rectangle from empty desktop space. Hold Ctrl while dragging to add to the selection, use Ctrl-click to toggle individual icons, or use Shift-click to select a range in grid order. To require a modifier for rectangle selection, set `selection_modifier` under `[behavior]`.
- **Navigate with the keyboard** after clicking the desktop to focus it. Use the arrow keys to select an icon, Shift+Arrow to extend the selection, Ctrl+Arrow to move focus alone, and Ctrl+Space to toggle the focused icon. Press Ctrl+A to select all and Enter to open the focused icon or the single selected icon.
- **Create an empty file or folder** with **New File** or **New Folder** in the desktop background menu. The new item is selected for inline rename. **New Folder** is also available under **More** on an item.
- **Move to Trash** from the right-click menu. **More → Delete Permanently…** asks for confirmation.
- **Rename** through the right-click menu. Type the new name in place, then press Enter to save or Escape to cancel.
- **Cut or copy** from the right-click menu. Right-click empty space for **Paste** or **Cancel**, or right-click a folder for **Paste Into**.
- **Track file transfers** in the progress dialog that appears for longer operations. Cancel to stop the remaining work. If a name is taken, choose **Keep Both**, **Skip**, or **Replace** where supported.
- **Show hidden files** from **More → Show Hidden Files** in the right-click menu.

## Mounted drives

`ldirs` shows mounted filesystems under `/media`, `/mnt`, `/run/media/$USER`, and visible paths beneath your home directory. Icons update when filesystems are mounted or unmounted. Double-click a drive icon to open its mount point in your default file manager.

Right-click a drive for **Unmount** or **Eject** when the system's GIO volume backend supports the action.

To hide drive icons, add this setting to `config.toml`.

```toml
[drives]
enabled = false
```

To use a different file manager for drives, set `file_manager` under `[drives]`, for example `file_manager = "thunar --new-window"`.

## License

GPL-3.0. Based on [ld-icons](https://github.com/Nightshade-DE/ld-icons) by Thomas Funk.
