//! ratboard: a floating, phone-style on-screen keyboard for KDE Plasma (Wayland).
//!
//! Modes:
//! - `--auto`: run as KWin's virtual keyboard. Shows the keyboard while in tablet
//!   mode and a text field is focused, hides it otherwise.
//! - `--ui`: the keyboard itself (spawned by `--auto`; exits when stdin closes).
//! - `--dump-map`: print which key combination is sent for every character.
//! - `--screenshot <file.png>`: render the keyboard pages to PNG files.
//! - no arguments: show the keyboard until it is closed.

mod ui;

use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--screenshot") {
        ui::screenshot(args.get(i + 1).map(String::as_str).unwrap_or("ratboard.png"));
    } else if args.iter().any(|a| a == "--dump-map") {
        ui::dump_map();
    } else if args.iter().any(|a| a == "--auto") {
        auto_mode();
    } else {
        let piped = args.iter().any(|a| a == "--ui");
        ui::run(piped);
    }
}

/// The connection KWin hands to its virtual keyboard (zwp_input_method_v1):
/// "activate" arrives when a text field gets focus, "deactivate" when it loses it.
mod input_method {
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Arc;
    use wayland_client::protocol::wl_registry;
    use wayland_client::{event_created_child, Connection, Dispatch, QueueHandle};
    use wayland_protocols::wp::input_method::zv1::client::{
        zwp_input_method_context_v1::ZwpInputMethodContextV1,
        zwp_input_method_v1::{self, ZwpInputMethodV1},
    };

    struct State {
        active: Arc<AtomicI32>,
        bound: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for State {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { name, interface, .. } = event {
                if interface == "zwp_input_method_v1" {
                    registry.bind::<ZwpInputMethodV1, _, _>(name, 1, qh, ());
                    state.bound = true;
                }
            }
        }
    }

    impl Dispatch<ZwpInputMethodV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &ZwpInputMethodV1,
            event: zwp_input_method_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwp_input_method_v1::Event::Activate { .. } => {
                    eprintln!("ratboard: activate");
                    state.active.fetch_add(1, Ordering::Relaxed);
                }
                zwp_input_method_v1::Event::Deactivate { context } => {
                    eprintln!("ratboard: deactivate");
                    context.destroy();
                    let _ = state.active.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        Some((n - 1).max(0))
                    });
                }
                _ => {}
            }
        }

        event_created_child!(State, ZwpInputMethodV1, [
            zwp_input_method_v1::EVT_ACTIVATE_OPCODE => (ZwpInputMethodContextV1, ()),
        ]);
    }

    impl Dispatch<ZwpInputMethodContextV1, ()> for State {
        fn event(
            _: &mut Self,
            _: &ZwpInputMethodContextV1,
            _: <ZwpInputMethodContextV1 as wayland_client::Proxy>::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    /// Returns None when there is no such connection (e.g. started by hand).
    pub fn start() -> Option<Arc<AtomicI32>> {
        std::env::var_os("WAYLAND_SOCKET")?;
        let conn = Connection::connect_to_env().ok()?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let active = Arc::new(AtomicI32::new(0));
        let mut state = State { active: active.clone(), bound: false };
        queue.roundtrip(&mut state).ok()?;
        if !state.bound {
            eprintln!("ratboard: zwp_input_method_v1 not available");
            return None;
        }
        eprintln!("ratboard: input method connected");
        std::thread::spawn(move || loop {
            if queue.blocking_dispatch(&mut state).is_err() {
                eprintln!("ratboard: lost connection to KWin");
                std::process::exit(1);
            }
        });
        Some(active)
    }
}

/// Reads a boolean D-Bus property from KWin.
fn kwin_bool(conn: &zbus::blocking::Connection, path: &str, iface: &str, prop: &str) -> bool {
    conn.call_method(
        Some("org.kde.KWin"),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(iface, prop),
    )
    .ok()
    .and_then(|m| m.body().deserialize::<zbus::zvariant::OwnedValue>().ok())
    .and_then(|v| bool::try_from(v).ok())
    .unwrap_or(false)
}

fn stop_child(mut child: Child) {
    // Closing stdin tells the UI to quit
    drop(child.stdin.take());
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Background mode: show the keyboard while in tablet mode and a text field is
/// focused, hide it otherwise.
fn auto_mode() {
    let conn = zbus::blocking::Connection::session().unwrap_or_else(|e| {
        eprintln!("cannot connect to D-Bus: {e}");
        std::process::exit(1);
    });
    let exe = std::env::current_exe().expect("cannot find own executable");
    // When KWin started us as its virtual keyboard, get text field focus from it directly
    let im_active = input_method::start();
    let mut child: Option<Child> = None;
    let mut off_since: Option<Instant> = None;
    // If the user closed the keyboard with ✕, keep it closed until focus leaves the field
    let mut dismissed = false;

    loop {
        let field_focused = match &im_active {
            Some(n) => n.load(Ordering::Relaxed) > 0,
            None => kwin_bool(&conn, "/VirtualKeyboard", "org.kde.kwin.VirtualKeyboard", "active"),
        };
        let want = field_focused
            && kwin_bool(&conn, "/org/kde/KWin", "org.kde.KWin.TabletModeManager", "tabletMode");

        if let Some(c) = child.as_mut() {
            if let Ok(Some(_)) = c.try_wait() {
                child = None;
                if want {
                    dismissed = true;
                }
            }
        }

        if want {
            off_since = None;
            if child.is_none() && !dismissed {
                let mut cmd = Command::new(&exe);
                cmd.arg("--ui").stdin(Stdio::piped()).env_remove("WAYLAND_SOCKET");
                if std::env::var_os("WAYLAND_DISPLAY").is_none() {
                    cmd.env("WAYLAND_DISPLAY", "wayland-0");
                }
                child = cmd.spawn().ok();
            }
        } else {
            dismissed = false;
            if child.is_some() {
                // Wait a little so a brief focus change does not make it flicker
                let since = *off_since.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_millis(400) {
                    stop_child(child.take().unwrap());
                    off_since = None;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}
