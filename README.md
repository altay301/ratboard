# ratboard

A floating, phone-style on-screen keyboard for KDE Plasma on Wayland, written in Rust.

![ratboard letters page](docs/keyboard.png)

- **Phone-style English layout.** Letters on the main page, digits and common
  symbols on `?123`, the rest (plus Tab, Esc, arrows, Del, Alt, Home, End) on `=\<`.
- **Floats anywhere.** Drag the handle at the top with a finger or the mouse;
  `−` / `+` resize it. Position and size are remembered.
- **Never steals focus.** It lives on the layer-shell overlay layer, so the
  window you are typing into stays focused.
- **Works with any system layout.** The keyboard always shows English keys, but
  every character is translated to the key combination that produces it on the
  active layout (read with xkbcommon). Your laptop keyboard can stay Turkish,
  German, etc.
- **Shows up only when needed.** As KWin's virtual keyboard it appears in tablet
  mode when a text field is focused, and hides when the field loses focus —
  like Plasma's own keyboard.
- Shift: tap once for one capital letter, double-tap for caps lock.
  Ctrl and Alt are sticky: tap Ctrl, then `v` to paste.

### Symbol pages

| `?123` | `=\<` |
| --- | --- |
| ![digits and common symbols](docs/keyboard-1.png) | ![remaining symbols and editing keys](docs/keyboard-2.png) |

## Requirements

- KDE Plasma 6 on Wayland (uses `wlr-layer-shell`, `zwp_input_method_v1` and
  KWin's D-Bus interfaces)
- Write access to `/dev/uinput`
- `libxkbcommon` and a font such as Adwaita Sans or Noto Sans

## Install

```sh
cargo install --path .
install -Dm644 ratboard.desktop ~/.local/share/applications/ratboard.desktop
sed -i "s|^Exec=ratboard|Exec=$HOME/.cargo/bin/ratboard|" ~/.local/share/applications/ratboard.desktop
```

Then choose **Ratboard** in *System Settings → Keyboard → Virtual Keyboard*.

### /dev/uinput access

Many distributions already give the logged-in user access to `/dev/uinput`
(check with `getfacl /dev/uinput`). If not, add a udev rule:

```sh
echo 'KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"' |
  sudo tee /etc/udev/rules.d/70-uinput.rules
sudo udevadm control --reload && sudo udevadm trigger
```

## Usage

| Command | What it does |
| --- | --- |
| `ratboard --auto` | Background mode used by KWin: shows the keyboard in tablet mode while a text field is focused |
| `ratboard` | Shows the keyboard until you close it |
| `ratboard --dump-map` | Prints the key combination sent for each character on the current layout |
| `ratboard --screenshot docs/keyboard.png` | Renders all keyboard pages to PNG files (used for this README) |

Settings are stored in `~/.config/ratboard.conf` (`left top size`).

## License

MIT
