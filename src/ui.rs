//! The keyboard UI: a phone-style English layout.
//! Lives on the wlr-layer-shell overlay layer, never takes focus, and can be
//! dragged by its handle with a finger or the mouse.
//! Keys are sent through a /dev/uinput virtual keyboard, translated to whatever
//! layout the system uses.

use std::collections::HashMap;
use std::io::Read;
use std::time::Instant;

use evdev::{uinput::VirtualDevice, uinput::VirtualDeviceBuilder, AttributeSet, EventType, InputEvent, Key};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_touch,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        touch::TouchHandler,
        Capability, SeatHandler, SeatState,
    },
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface, wl_touch},
    Connection, QueueHandle,
};

// ---------------------------------------------------------------- layout

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Char(char),
    Key(Key),
    Shift,
    Page(u8),
    /// Sticky modifier (Ctrl, Alt): held down together with the next key
    Mod(Key),
}

struct KeyDef {
    label: &'static str,
    act: Act,
    /// Width in letter-key units
    w: f32,
    /// Non-letter (darker) key
    special: bool,
}

fn c(ch: char, label: &'static str) -> KeyDef {
    KeyDef { label, act: Act::Char(ch), w: 1.0, special: false }
}
fn sp(label: &'static str, act: Act, w: f32) -> KeyDef {
    KeyDef { label, act, w, special: true }
}

/// A row: (left indent in key units, keys)
type Row = (f32, Vec<KeyDef>);

fn chars(s: &'static str) -> Vec<KeyDef> {
    // Use each character's own &'static str slice as its label
    s.char_indices().map(|(i, ch)| c(ch, &s[i..i + ch.len_utf8()])).collect()
}

fn bottom_row(page_key: KeyDef) -> Row {
    (
        0.0,
        vec![
            sp("Ctrl", Act::Mod(Key::KEY_LEFTCTRL), 1.25),
            page_key,
            c(',', ","),
            KeyDef { label: "English", act: Act::Char(' '), w: 4.0, special: false },
            c('.', "."),
            sp("⏎", Act::Key(Key::KEY_ENTER), 1.5),
        ],
    )
}

fn page(n: u8) -> Vec<Row> {
    let bksp = || sp("⌫", Act::Key(Key::KEY_BACKSPACE), 1.5);
    match n {
        0 => {
            let mut r3 = vec![sp("⇧", Act::Shift, 1.5)];
            r3.extend(chars("zxcvbnm"));
            r3.push(bksp());
            vec![
                (0.0, chars("qwertyuiop")),
                (0.5, chars("asdfghjkl")),
                (0.0, r3),
                bottom_row(sp("?123", Act::Page(1), 1.25)),
            ]
        }
        1 => {
            let mut r3 = vec![sp("=\\<", Act::Page(2), 1.5)];
            r3.extend(chars("*\"':;!?"));
            r3.push(bksp());
            vec![
                (0.0, chars("1234567890")),
                (0.0, chars("@#$_&-+()/")),
                (0.0, r3),
                bottom_row(sp("ABC", Act::Page(0), 1.25)),
            ]
        }
        _ => {
            let mut r2 = chars("^%=");
            r2.extend([
                sp("Tab", Act::Key(Key::KEY_TAB), 1.0),
                sp("Esc", Act::Key(Key::KEY_ESC), 1.0),
                sp("←", Act::Key(Key::KEY_LEFT), 1.0),
                sp("↑", Act::Key(Key::KEY_UP), 1.0),
                sp("↓", Act::Key(Key::KEY_DOWN), 1.0),
                sp("→", Act::Key(Key::KEY_RIGHT), 1.0),
                sp("Del", Act::Key(Key::KEY_DELETE), 1.0),
            ]);
            vec![
                (0.0, chars("~`|\\{}[]<>")),
                (0.0, r2),
                (
                    0.0,
                    vec![
                        sp("?123", Act::Page(1), 1.5),
                        sp("Alt", Act::Mod(Key::KEY_LEFTALT), 2.25),
                        sp("Home", Act::Key(Key::KEY_HOME), 2.25),
                        sp("End", Act::Key(Key::KEY_END), 2.5),
                        bksp(),
                    ],
                ),
                bottom_row(sp("ABC", Act::Page(0), 1.25)),
            ]
        }
    }
}

/// Key producing a character on the US layout, and whether Shift is needed (fallback)
fn us_key(ch: char) -> Option<(Key, bool)> {
    use Key as K;
    let letters = [
        K::KEY_A, K::KEY_B, K::KEY_C, K::KEY_D, K::KEY_E, K::KEY_F, K::KEY_G, K::KEY_H, K::KEY_I,
        K::KEY_J, K::KEY_K, K::KEY_L, K::KEY_M, K::KEY_N, K::KEY_O, K::KEY_P, K::KEY_Q, K::KEY_R,
        K::KEY_S, K::KEY_T, K::KEY_U, K::KEY_V, K::KEY_W, K::KEY_X, K::KEY_Y, K::KEY_Z,
    ];
    let digits = [K::KEY_0, K::KEY_1, K::KEY_2, K::KEY_3, K::KEY_4, K::KEY_5, K::KEY_6, K::KEY_7, K::KEY_8, K::KEY_9];
    Some(match ch {
        'a'..='z' => (letters[ch as usize - 'a' as usize], false),
        'A'..='Z' => (letters[ch as usize - 'A' as usize], true),
        '0'..='9' => (digits[ch as usize - '0' as usize], false),
        ')' => (K::KEY_0, true),
        '!' => (K::KEY_1, true),
        '@' => (K::KEY_2, true),
        '#' => (K::KEY_3, true),
        '$' => (K::KEY_4, true),
        '%' => (K::KEY_5, true),
        '^' => (K::KEY_6, true),
        '&' => (K::KEY_7, true),
        '*' => (K::KEY_8, true),
        '(' => (K::KEY_9, true),
        '-' => (K::KEY_MINUS, false),
        '_' => (K::KEY_MINUS, true),
        '=' => (K::KEY_EQUAL, false),
        '+' => (K::KEY_EQUAL, true),
        '[' => (K::KEY_LEFTBRACE, false),
        '{' => (K::KEY_LEFTBRACE, true),
        ']' => (K::KEY_RIGHTBRACE, false),
        '}' => (K::KEY_RIGHTBRACE, true),
        '\\' => (K::KEY_BACKSLASH, false),
        '|' => (K::KEY_BACKSLASH, true),
        ';' => (K::KEY_SEMICOLON, false),
        ':' => (K::KEY_SEMICOLON, true),
        '\'' => (K::KEY_APOSTROPHE, false),
        '"' => (K::KEY_APOSTROPHE, true),
        ',' => (K::KEY_COMMA, false),
        '<' => (K::KEY_COMMA, true),
        '.' => (K::KEY_DOT, false),
        '>' => (K::KEY_DOT, true),
        '/' => (K::KEY_SLASH, false),
        '?' => (K::KEY_SLASH, true),
        '`' => (K::KEY_GRAVE, false),
        '~' => (K::KEY_GRAVE, true),
        ' ' => (K::KEY_SPACE, false),
        _ => return None,
    })
}

/// Key and modifiers to press to produce a character
#[derive(Clone, Copy, PartialEq)]
struct Combo {
    key: Key,
    shift: bool,
    altgr: bool,
}

/// Short name and variant of KWin's active keyboard layout (e.g. "tr", "")
fn current_layout() -> Option<(String, String)> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let call = |m: &str| {
        conn.call_method(Some("org.kde.keyboard"), "/Layouts", Some("org.kde.KeyboardLayouts"), m, &())
            .ok()
    };
    let idx: u32 = call("getLayout")?.body().deserialize().ok()?;
    let list: Vec<(String, String, String)> = call("getLayoutsList")?.body().deserialize().ok()?;
    let (short, variant, _) = list.into_iter().nth(idx as usize)?;
    Some((short, variant))
}

/// Works out which key combination produces each character on the active
/// system layout, so the English on-screen keyboard types the right characters
/// whatever the system layout is (e.g. Turkish Q).
fn build_charmap() -> HashMap<char, Combo> {
    use xkbcommon::xkb;
    let mut map = HashMap::new();
    let (layout, variant) = current_layout().unwrap_or_else(|| ("us".into(), String::new()));
    let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap = xkb::Keymap::new_from_names(&ctx, "evdev", "pc105", &layout, &variant, None, xkb::KEYMAP_COMPILE_NO_FLAGS);
    if let Some(km) = keymap {
        let (min, max) = (km.min_keycode().raw(), km.max_keycode().raw());
        // Prefer no modifiers, then Shift, AltGr, Shift+AltGr
        for level in 0..4u32 {
            for kc in min..=max {
                let code = xkb::Keycode::new(kc);
                // Main key block only (no keypad or special keys)
                let ev = kc.wrapping_sub(8);
                let main_block = (2..=53).contains(&ev) || ev == 57 || ev == 86;
                if kc < 8 || !main_block || level >= km.num_levels_for_key(code, 0) {
                    continue;
                }
                for sym in km.key_get_syms_by_level(code, 0, level) {
                    let Some(ch) = char::from_u32(xkb::keysym_to_utf32(*sym)) else { continue };
                    if ch == '\0' || ch.is_control() {
                        continue;
                    }
                    map.entry(ch).or_insert(Combo {
                        key: Key::new((kc - 8) as u16),
                        shift: level == 1 || level == 3,
                        altgr: level >= 2,
                    });
                }
            }
        }
    }
    if map.is_empty() {
        eprintln!("ratboard: cannot read keyboard layout, assuming US");
        for ch in (32u8..127).map(char::from) {
            if let Some((key, shift)) = us_key(ch) {
                map.insert(ch, Combo { key, shift, altgr: false });
            }
        }
    }
    map
}

fn all_keys(charmap: &HashMap<char, Combo>) -> AttributeSet<Key> {
    let mut set = AttributeSet::<Key>::new();
    for p in 0..3 {
        for (_, row) in page(p) {
            for k in row {
                if let Act::Key(key) | Act::Mod(key) = k.act {
                    set.insert(key);
                }
            }
        }
    }
    for c in charmap.values() {
        set.insert(c.key);
    }
    set.insert(Key::KEY_LEFTSHIFT);
    set.insert(Key::KEY_RIGHTALT);
    set
}

// ---------------------------------------------------------------- fonts

struct Fonts(Vec<fontdue::Font>);

impl Fonts {
    fn load() -> Self {
        let paths = [
            "/usr/share/fonts/adwaita-sans-fonts/AdwaitaSans-Regular.ttf",
            "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/google-noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/gdouros-symbola/Symbola.ttf",
        ];
        let fonts: Vec<_> = paths
            .iter()
            .filter_map(|p| std::fs::read(p).ok())
            .filter_map(|b| fontdue::Font::from_bytes(b, fontdue::FontSettings::default()).ok())
            .collect();
        if fonts.is_empty() {
            eprintln!("ratboard: no usable font found");
            std::process::exit(1);
        }
        Fonts(fonts)
    }

    fn pick(&self, ch: char) -> &fontdue::Font {
        self.0.iter().find(|f| f.lookup_glyph_index(ch) != 0).unwrap_or(&self.0[0])
    }

    /// Draws text centred on (cx, cy).
    fn draw(&self, pm: &mut Pixmap, text: &str, cx: f32, cy: f32, px: f32, rgb: [u8; 3]) {
        let glyphs: Vec<_> = text.chars().map(|ch| (ch, self.pick(ch))).collect();
        let width: f32 = glyphs.iter().map(|(ch, f)| f.metrics(*ch, px).advance_width).sum();
        let base = self.0[0].horizontal_line_metrics(px);
        let (asc, desc) = base.map(|m| (m.ascent, m.descent)).unwrap_or((px * 0.8, -px * 0.2));
        // Roughly centre the cap height
        let baseline = cy + (asc + desc) / 2.0 - desc * 0.15;
        let mut x = cx - width / 2.0;
        let (pw, ph) = (pm.width() as i32, pm.height() as i32);
        let data = pm.data_mut();
        for (ch, f) in glyphs {
            let (m, bmp) = f.rasterize(ch, px);
            let gx = (x + m.xmin as f32).round() as i32;
            let gy = (baseline - m.ymin as f32 - m.height as f32).round() as i32;
            for row in 0..m.height as i32 {
                for col in 0..m.width as i32 {
                    let (px_x, px_y) = (gx + col, gy + row);
                    if px_x < 0 || px_y < 0 || px_x >= pw || px_y >= ph {
                        continue;
                    }
                    let a = bmp[(row * m.width as i32 + col) as usize] as u32;
                    if a == 0 {
                        continue;
                    }
                    let i = ((px_y * pw + px_x) * 4) as usize;
                    for (k, v) in rgb.iter().enumerate() {
                        data[i + k] = ((*v as u32 * a + data[i + k] as u32 * (255 - a)) / 255) as u8;
                    }
                    data[i + 3] = ((255 * a + data[i + 3] as u32 * (255 - a)) / 255) as u8;
                }
            }
            x += m.advance_width;
        }
    }
}

fn rounded(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, rgba: [u8; 4]) {
    let r = r.min(w / 2.0).min(h / 2.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

// ---------------------------------------------------------------- state

const BASE_W: f32 = 640.0;
const PAD: f32 = 6.0;
const GAP: f32 = 6.0;
const BAR_H: f32 = 26.0;
const ROW_H: f32 = 50.0;

#[derive(Clone, Copy, PartialEq)]
enum ShiftState {
    Off,
    Once,
    Locked,
}

#[derive(Clone, Copy, PartialEq)]
enum Hit {
    Key(usize, usize),
    Drag,
    Close,
    Smaller,
    Bigger,
}

struct Pressed {
    hit: Hit,
    /// The combination we pressed, released on touch up
    sent: Option<Combo>,
}

struct Kbd {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    layer: LayerSurface,
    pool: SlotPool,
    pointer: Option<wl_pointer::WlPointer>,
    touch: Option<wl_touch::WlTouch>,
    configured: bool,

    dev: VirtualDevice,
    charmap: HashMap<char, Combo>,
    fonts: Fonts,
    page: u8,
    rows: Vec<Row>,
    shift: ShiftState,
    last_shift_tap: Instant,
    mods: Vec<Key>,
    pressed: HashMap<i32, Pressed>,
    pointer_pos: (f64, f64),

    /// Size factor (− / + buttons) and position (left, top; logical pixels)
    zoom: f32,
    pos: (i32, i32),
    placed: bool,
    drag: Option<(i32, (f64, f64))>,
    buf_scale: i32,
}

fn layout_size(zoom: f32) -> (u32, u32) {
    let w = BASE_W * zoom;
    let h = (PAD * 2.0 + BAR_H + GAP + 4.0 * ROW_H + 3.0 * GAP) * zoom;
    (w.round() as u32, h.round() as u32)
}

/// Clickable areas in logical coordinates
fn layout_hits(rows: &[Row], zoom: f32) -> Vec<(Hit, [f32; 4])> {
    let z = zoom;
    let (w, _) = layout_size(zoom);
    let w = w as f32;
    let mut out = Vec::new();
    let (pad, gap, bar, rh) = (PAD * z, GAP * z, BAR_H * z, ROW_H * z);
    let b = bar;
    out.push((Hit::Smaller, [pad, pad, b * 1.4, b]));
    out.push((Hit::Bigger, [pad + b * 1.4 + gap, pad, b * 1.4, b]));
    out.push((Hit::Close, [w - pad - b * 1.4, pad, b * 1.4, b]));
    let dl = pad + 2.0 * (b * 1.4 + gap);
    out.push((Hit::Drag, [dl, pad, w - pad - b * 1.4 - gap - dl, b]));

    let unit = (w - 2.0 * pad - 9.0 * gap) / 10.0;
    for (ri, (indent, row)) in rows.iter().enumerate() {
        let y = pad + bar + gap + ri as f32 * (rh + gap);
        let mut x = pad + indent * (unit + gap);
        for (ki, k) in row.iter().enumerate() {
            let kw = k.w * unit + (k.w - 1.0) * gap;
            out.push((Hit::Key(ri, ki), [x, y, kw, rh]));
            x += kw + gap;
        }
    }
    out
}

fn label_of(k: &KeyDef, shift: ShiftState) -> String {
    match k.act {
        Act::Char(ch) if ch.is_ascii_lowercase() && shift != ShiftState::Off => ch.to_ascii_uppercase().to_string(),
        Act::Shift if shift == ShiftState::Locked => "⇪".to_string(),
        _ => k.label.to_string(),
    }
}

/// Draws the keyboard at the given buffer scale.
#[allow(clippy::too_many_arguments)]
fn render(
    rows: &[Row],
    shift: ShiftState,
    mods: &[Key],
    zoom: f32,
    fonts: &Fonts,
    pressed: &[Hit],
    dragging: bool,
    scale: i32,
) -> Option<Pixmap> {
    let s = scale as f32;
    let (lw, lh) = layout_size(zoom);
    let (bw, bh) = (lw * scale as u32, lh * scale as u32);
    let mut pm = Pixmap::new(bw, bh)?;
    let z = zoom;

    rounded(&mut pm, 0.0, 0.0, bw as f32, bh as f32, 12.0 * z * s, [0x20, 0x21, 0x24, 0xF2]);

    for (hit, r) in layout_hits(rows, zoom) {
        let [x, y, w, h] = r.map(|v| v * s);
        let down = pressed.contains(&hit);
        match hit {
            Hit::Drag => {
                let pw = 48.0 * z * s;
                rounded(&mut pm, x + w / 2.0 - pw / 2.0, y + h / 2.0 - 2.5 * z * s, pw, 5.0 * z * s, 3.0 * z * s,
                    if dragging { [0xA8, 0xC7, 0xFA, 0xFF] } else { [0x80, 0x86, 0x8B, 0xFF] });
            }
            Hit::Close | Hit::Smaller | Hit::Bigger => {
                if down {
                    rounded(&mut pm, x, y, w, h, 6.0 * z * s, [0x5F, 0x63, 0x68, 0xFF]);
                }
                let t = match hit {
                    Hit::Close => "✕",
                    Hit::Smaller => "−",
                    _ => "+",
                };
                fonts.draw(&mut pm, t, x + w / 2.0, y + h / 2.0, h * 0.6, [0xBD, 0xC1, 0xC6]);
            }
            Hit::Key(ri, ki) => {
                let k = &rows[ri].1[ki];
                let active = match k.act {
                    Act::Shift => shift != ShiftState::Off,
                    Act::Mod(m) => mods.contains(&m),
                    _ => false,
                };
                let bg = if down {
                    [0x6F, 0x73, 0x78, 0xFF]
                } else if active {
                    [0xA8, 0xC7, 0xFA, 0xFF]
                } else if k.special {
                    [0x2E, 0x30, 0x33, 0xFF]
                } else {
                    [0x3C, 0x40, 0x43, 0xFF]
                };
                rounded(&mut pm, x, y, w, h, 7.0 * z * s, bg);
                let label = label_of(k, shift);
                let fg = if active && !down { [0x20, 0x21, 0x24] } else if label == "English" { [0x9A, 0xA0, 0xA6] } else { [0xE8, 0xEA, 0xED] };
                let n = label.chars().count();
                let px = if n == 1 { h * 0.46 } else if n <= 3 { h * 0.32 } else { h * 0.28 };
                fonts.draw(&mut pm, &label, x + w / 2.0, y + h / 2.0, px, fg);
            }
        }
    }

    Some(pm)
}

fn config_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    base.join("ratboard.conf")
}

impl Kbd {
    fn size(&self) -> (u32, u32) {
        layout_size(self.zoom)
    }

    fn output_size(&self) -> Option<(i32, i32)> {
        self.output_state.outputs().find_map(|o| self.output_state.info(&o)?.logical_size)
    }

    fn clamp_pos(&mut self) {
        if let Some((ow, oh)) = self.output_size() {
            let (w, h) = self.size();
            self.pos.0 = self.pos.0.clamp(0, (ow - w as i32).max(0));
            self.pos.1 = self.pos.1.clamp(0, (oh - h as i32).max(0));
        }
    }

    fn apply_pos(&mut self) {
        self.clamp_pos();
        self.layer.set_margin(self.pos.1, 0, 0, self.pos.0);
        self.layer.commit();
    }

    fn save(&self) {
        let _ = std::fs::write(config_path(), format!("{} {} {}\n", self.pos.0, self.pos.1, self.zoom));
    }

    /// Clickable areas in logical coordinates
    fn hits(&self) -> Vec<(Hit, [f32; 4])> {
        layout_hits(&self.rows, self.zoom)
    }

    fn hit_at(&self, p: (f64, f64)) -> Option<Hit> {
        let (x, y) = (p.0 as f32, p.1 as f32);
        let g = GAP * self.zoom / 2.0; // gaps between keys count towards the nearest key
        self.hits()
            .into_iter()
            .find(|(_, r)| x >= r[0] - g && x < r[0] + r[2] + g && y >= r[1] - g && y < r[1] + r[3] + g)
            .map(|(h, _)| h)
    }

    fn send(&mut self, key: Key, v: i32) {
        let _ = self.dev.emit(&[InputEvent::new(EventType::KEY, key.code(), v)]);
    }

    fn press(&mut self, c: Combo) {
        if c.shift {
            self.send(Key::KEY_LEFTSHIFT, 1);
        }
        if c.altgr {
            self.send(Key::KEY_RIGHTALT, 1);
        }
        self.send(c.key, 1);
    }

    fn release(&mut self, c: Combo) {
        self.send(c.key, 0);
        if c.altgr {
            self.send(Key::KEY_RIGHTALT, 0);
        }
        if c.shift {
            self.send(Key::KEY_LEFTSHIFT, 0);
        }
    }

    fn down(&mut self, id: i32, p: (f64, f64), qh: &QueueHandle<Self>) {
        let Some(hit) = self.hit_at(p) else { return };
        let mut sent = None;
        match hit {
            Hit::Drag => {
                self.drag = Some((id, p));
            }
            Hit::Close => {
                std::process::exit(0);
            }
            Hit::Smaller | Hit::Bigger => {
                let d = if hit == Hit::Bigger { 0.1 } else { -0.1 };
                self.zoom = ((self.zoom + d) * 10.0).round().clamp(6.0, 20.0) / 10.0;
                let (w, h) = self.size();
                self.layer.set_size(w, h);
                self.apply_pos();
                self.save();
            }
            Hit::Key(ri, ki) => {
                let act = self.rows[ri].1[ki].act;
                match act {
                    Act::Shift => {
                        let quick = self.last_shift_tap.elapsed().as_millis() < 400;
                        self.shift = match self.shift {
                            ShiftState::Off => ShiftState::Once,
                            ShiftState::Once if quick => ShiftState::Locked,
                            _ => ShiftState::Off,
                        };
                        self.last_shift_tap = Instant::now();
                    }
                    Act::Page(n) => {
                        self.page = n;
                        self.rows = page(n);
                    }
                    Act::Mod(key) => {
                        if let Some(i) = self.mods.iter().position(|m| *m == key) {
                            self.mods.remove(i);
                            self.send(key, 0);
                        } else {
                            self.mods.push(key);
                            self.send(key, 1);
                        }
                    }
                    Act::Char(ch) => {
                        let ch = if ch.is_ascii_lowercase() && self.shift != ShiftState::Off {
                            ch.to_ascii_uppercase()
                        } else {
                            ch
                        };
                        if let Some(combo) = self.charmap.get(&ch).copied() {
                            self.press(combo);
                            sent = Some(combo);
                        }
                    }
                    Act::Key(key) => {
                        let combo = Combo { key, shift: false, altgr: false };
                        self.press(combo);
                        sent = Some(combo);
                    }
                }
            }
        }
        self.pressed.insert(id, Pressed { hit, sent });
        self.draw(qh);
    }

    fn up(&mut self, id: i32, qh: &QueueHandle<Self>) {
        if self.drag.map(|d| d.0) == Some(id) {
            self.drag = None;
            self.save();
        }
        let Some(p) = self.pressed.remove(&id) else { return };
        if let Some(combo) = p.sent {
            self.release(combo);
            if self.shift == ShiftState::Once {
                self.shift = ShiftState::Off;
            }
            for m in std::mem::take(&mut self.mods) {
                self.send(m, 0);
            }
        }
        self.draw(qh);
    }

    fn motion(&mut self, id: i32, p: (f64, f64)) {
        if let Some((did, grab)) = self.drag {
            if did == id {
                // surface-local position + current position = screen position
                let sx = p.0 + self.pos.0 as f64;
                let sy = p.1 + self.pos.1 as f64;
                self.pos = ((sx - grab.0).round() as i32, (sy - grab.1).round() as i32);
                self.apply_pos();
            }
        }
    }

    fn release_all(&mut self) {
        let ids: Vec<i32> = self.pressed.keys().copied().collect();
        for id in ids {
            if let Some(p) = self.pressed.remove(&id) {
                if let Some(combo) = p.sent {
                    self.release(combo);
                }
            }
        }
        self.drag = None;
    }

    fn draw(&mut self, _qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let Some(pm) = render(
            &self.rows,
            self.shift,
            &self.mods,
            self.zoom,
            &self.fonts,
            &self.pressed.values().map(|p| p.hit).collect::<Vec<_>>(),
            self.drag.is_some(),
            self.buf_scale,
        ) else {
            return;
        };
        let (bw, bh) = (pm.width(), pm.height());
        let stride = bw as i32 * 4;
        let Ok((buffer, canvas)) =
            self.pool.create_buffer(bw as i32, bh as i32, stride, wl_shm::Format::Argb8888)
        else {
            return;
        };
        // tiny-skia: premultiplied RGBA -> wl_shm ARGB8888 (little endian: B G R A)
        for (dst, src) in canvas.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = src[3];
        }
        let surface = self.layer.wl_surface();
        surface.set_buffer_scale(self.buf_scale);
        surface.damage_buffer(0, 0, bw as i32, bh as i32);
        let _ = buffer.attach_to(surface);
        self.layer.commit();
    }
}

// ---------------------------------------------------------------- Wayland

impl CompositorHandler for Kbd {
    fn scale_factor_changed(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, f: i32) {
        if f != self.buf_scale {
            self.buf_scale = f.max(1);
            self.draw(qh);
        }
    }
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for Kbd {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Kbd {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.release_all();
        std::process::exit(0);
    }
    fn configure(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &LayerSurface, _: LayerSurfaceConfigure, _: u32) {
        self.configured = true;
        if !self.placed {
            self.placed = true;
            if let Some((ow, oh)) = self.output_size() {
                if self.pos == (i32::MIN, i32::MIN) {
                    let (w, h) = self.size();
                    self.pos = ((ow - w as i32) / 2, oh - h as i32 - 48);
                }
            }
            if self.pos == (i32::MIN, i32::MIN) {
                self.pos = (0, 0);
            }
            self.apply_pos();
        }
        self.draw(qh);
    }
}

impl SeatHandler for Kbd {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Pointer && self.pointer.is_none() {
            self.pointer = self.seat_state.get_pointer(qh, &seat).ok();
        }
        if cap == Capability::Touch && self.touch.is_none() {
            self.touch = self.seat_state.get_touch(qh, &seat).ok();
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Pointer {
            if let Some(p) = self.pointer.take() {
                p.release();
            }
        }
        if cap == Capability::Touch {
            if let Some(t) = self.touch.take() {
                t.release();
            }
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

const POINTER_ID: i32 = -1;

impl PointerHandler for Kbd {
    fn pointer_frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for e in events {
            if &e.surface != self.layer.wl_surface() {
                continue;
            }
            self.pointer_pos = e.position;
            match e.kind {
                PointerEventKind::Press { button: 0x110, .. } => self.down(POINTER_ID, e.position, qh),
                PointerEventKind::Release { button: 0x110, .. } => self.up(POINTER_ID, qh),
                PointerEventKind::Motion { .. } => self.motion(POINTER_ID, e.position),
                _ => {}
            }
        }
    }
}

impl TouchHandler for Kbd {
    fn down(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32,
            surface: wl_surface::WlSurface, id: i32, pos: (f64, f64)) {
        if &surface == self.layer.wl_surface() {
            Kbd::down(self, id, pos, qh);
        }
    }
    fn up(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, _: u32, id: i32) {
        Kbd::up(self, id, qh);
    }
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: u32, id: i32, pos: (f64, f64)) {
        Kbd::motion(self, id, pos);
    }
    fn shape(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64, _: f64) {}
    fn orientation(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_touch::WlTouch, _: i32, _: f64) {}
    fn cancel(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_touch::WlTouch) {
        self.release_all();
        self.draw(qh);
    }
}

impl ShmHandler for Kbd {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Kbd {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(Kbd);
delegate_output!(Kbd);
delegate_shm!(Kbd);
delegate_seat!(Kbd);
delegate_pointer!(Kbd);
delegate_touch!(Kbd);
delegate_layer!(Kbd);
delegate_registry!(Kbd);

// ---------------------------------------------------------------- entry points

pub fn run(piped: bool) {
    let charmap = build_charmap();
    let dev = VirtualDeviceBuilder::new()
        .and_then(|b| b.name("ratboard").with_keys(&all_keys(&charmap)))
        .and_then(|b| b.build())
        .unwrap_or_else(|e| {
            eprintln!("ratboard: cannot open /dev/uinput: {e}");
            std::process::exit(1);
        });

    if piped {
        // Quit when the background process closes stdin. Destroying the virtual
        // device makes the system release any keys still held.
        std::thread::spawn(|| {
            let mut buf = Vec::new();
            let _ = std::io::stdin().read_to_end(&mut buf);
            std::process::exit(0);
        });
    }

    let conn = Connection::connect_to_env().unwrap_or_else(|e| {
        eprintln!("ratboard: cannot connect to Wayland: {e}");
        std::process::exit(1);
    });
    let (globals, mut queue) = registry_queue_init(&conn).expect("Wayland registry");
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor not available");
    let layer_shell = LayerShell::bind(&globals, &qh).expect("layer-shell not supported");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm not available");

    let (pos, zoom) = std::fs::read_to_string(config_path())
        .ok()
        .and_then(|s| {
            let v: Vec<&str> = s.split_whitespace().collect();
            Some(((v.first()?.parse().ok()?, v.get(1)?.parse().ok()?), v.get(2)?.parse().ok()?))
        })
        .unwrap_or(((i32::MIN, i32::MIN), 1.0f32));

    let surface = compositor.create_surface(&qh);
    let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("ratboard"), None);
    layer.set_anchor(Anchor::TOP | Anchor::LEFT);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(-1);

    let mut kbd = Kbd {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        pool: SlotPool::new(1024 * 1024 * 4, &shm).expect("shm pool"),
        shm,
        layer,
        pointer: None,
        touch: None,
        configured: false,
        dev,
        charmap,
        fonts: Fonts::load(),
        page: 0,
        rows: page(0),
        shift: ShiftState::Off,
        last_shift_tap: Instant::now(),
        mods: Vec::new(),
        pressed: HashMap::new(),
        pointer_pos: (0.0, 0.0),
        zoom: zoom.clamp(0.6, 2.0),
        pos,
        placed: false,
        drag: None,
        buf_scale: 1,
    };
    // One roundtrip first so output sizes are known
    let _ = queue.roundtrip(&mut kbd);
    let (w, h) = kbd.size();
    kbd.layer.set_size(w, h);
    kbd.layer.commit();

    loop {
        if let Err(e) = queue.blocking_dispatch(&mut kbd) {
            eprintln!("ratboard: Wayland error: {e}");
            kbd.release_all();
            std::process::exit(1);
        }
    }
}

/// `--dump-map`: prints the key combination sent for every character on the keyboard
pub fn dump_map() {
    let map = build_charmap();
    println!("layout: {:?}", current_layout());
    for p in 0..3 {
        for (_, row) in page(p) {
            for k in row {
                if let Act::Char(ch) = k.act {
                    for ch in [ch, ch.to_ascii_uppercase()] {
                        match map.get(&ch) {
                            Some(c) => println!("{ch:?} -> {:?}{}{}", c.key, if c.shift { " +Shift" } else { "" }, if c.altgr { " +AltGr" } else { "" }),
                            None => println!("{ch:?} -> MISSING"),
                        }
                    }
                }
            }
        }
    }
}

/// `--screenshot <file.png>`: renders every page of the keyboard to PNG files,
/// without touching the screen (used for the README).
pub fn screenshot(path: &str) {
    let fonts = Fonts::load();
    let stem = path.strip_suffix(".png").unwrap_or(path);
    for n in 0..3u8 {
        let file = if n == 0 { format!("{stem}.png") } else { format!("{stem}-{n}.png") };
        let pm = render(&page(n), ShiftState::Off, &[], 1.0, &fonts, &[], false, 2).expect("render");
        pm.save_png(&file).unwrap_or_else(|e| {
            eprintln!("ratboard: cannot write {file}: {e}");
            std::process::exit(1);
        });
        println!("{file}");
    }
}
