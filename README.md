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
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/ldicons"
```

Save your settings as `ldicons.conf` in that directory. Here is an example with larger filenames and tooltips turned off.

```ini
[Appearance]
label_font_size = 16

[Layout]
spacing = 140, 180

[Behavior]
tooltip_delay_ms = off
```

- Add `directory = ~/Projects` under `[Desktop]` to always show a different folder.
- Add `placement = free` under `[Layout]` to place icons anywhere on the desktop.
- If you already use ld-icons, keep your existing config and icon positions in the `ldicons` config directory. Use `--conf` or `--pos` if you keep them elsewhere.

## Use the desktop

- **Open** an item by double-clicking it. To choose an app for a file, use **Open With…** from its right-click menu.
- **Move** items by dragging them. Drop them on a highlighted folder icon to move them inside.
- **Select multiple items** by holding Shift and dragging a rectangle. If your compositor keeps keyboard focus elsewhere, click an icon first and then drag on empty space.
- **Create a folder** with **New Folder** in the desktop menu or under **More** on an item. The new folder is selected for inline rename.
- **Move to Trash** from the right-click menu. **More → Delete Permanently…** asks for confirmation.
- **Rename** through the right-click menu. Type the new name in place, then press Enter to save or Escape to cancel.
- **Cut or copy** from the right-click menu. Right-click empty space for **Paste** or **Cancel**, or right-click a folder for **Paste Into**.
- **Show hidden files** from **More → Show Hidden Files** in the right-click menu.

## Optional mount icons

If you already run nsd, set its socket path in your config.

```ini
[Nsd]
socket_path = /tmp/nsd.sock
```

## License

GPL-3.0. Based on [ld-icons](https://github.com/Nightshade-DE/ld-icons) by Thomas Funk.
