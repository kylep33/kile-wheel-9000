//! The KDE stand-in for the GNOME Shell extension. The wheel serves the extension's own
//! D-Bus interface, so everything else talks to KDE exactly as it talks to GNOME. Behind
//! it, a KWin script (kwin-bridge.js, loaded into KWin here) pushes window, monitor and
//! pointer state in and long-polls for commands, because a KWin script cannot be called.
//! The overlay is a layer-shell surface and the clipboard is Klipper's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use async_io::Timer;
use futures_lite::future;
use tracing::debug;
use zbus::blocking::Proxy;
use zbus::fdo;
use zbus::object_server::SignalEmitter;

use super::layer;

pub const NAME: &str = "dev.kile.Wheel9000";

const SCRIPT_NAME: &str = "kile-wheel-9000";
const SCRIPT_FILE: &str = "kile-wheel-9000-kwin.js";
const SCRIPT: &str = include_str!("kwin-bridge.js");

/// Answered well inside the 25 s D-Bus timeout, since a poll that times out ends the loop.
const POLL_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a read waits for the script to report the pointer before using the last one.
const FRESH_TIMEOUT: Duration = Duration::from_millis(100);

/// How long startup waits for the script's first poll.
const FIRST_CONTACT: Duration = Duration::from_secs(3);

/// id, app id, app name, title, pid, as the extension's `ListWindows` sends them.
type WindowRow = (u64, String, String, String, u32);

/// Bounds xywh, work area xywh, UI scale, primary, as the extension's `Monitors` sends them.
type MonitorRow = (i32, i32, i32, i32, i32, i32, i32, i32, f64, bool);

static SERVER: OnceLock<zbus::blocking::Connection> = OnceLock::new();

/// Serves the interface under [`NAME`] and loads the script into KWin.
pub fn start(path: &str, protocol: u32) -> Result<(), String> {
    let overlay = layer::start().map_err(|error| format!("could not create the KDE overlay: {error}"))?;
    let commands = async_channel::unbounded();
    let fresh = async_channel::bounded(1);
    let shared = Arc::new(Shared {
        state: Mutex::default(),
        commands,
        fresh,
        tracking: AtomicBool::new(false),
        overlay,
        path: path.to_owned(),
        protocol,
    });

    let connection = zbus::blocking::connection::Builder::session()
        .and_then(|builder| builder.name(NAME))
        .and_then(|builder| builder.serve_at(path, Wheel(Arc::clone(&shared))))
        .and_then(|builder| builder.serve_at(path, Script(shared)))
        .and_then(|builder| builder.build())
        .map_err(|error| {
            format!("could not serve {NAME} on the session bus: {error}; is another copy of the wheel running?")
        })?;
    load_script(&connection)?;
    let _ = SERVER.set(connection);
    Ok(())
}

fn load_script(connection: &zbus::blocking::Connection) -> Result<(), String> {
    let file = dirs::runtime_dir()
        .ok_or("XDG_RUNTIME_DIR is not set, so there is nowhere to put the KWin script; start the wheel from the desktop session")?
        .join(SCRIPT_FILE);
    std::fs::write(&file, SCRIPT).map_err(|error| format!("could not write {}: {error}", file.display()))?;

    let failed = |error: zbus::Error| format!("KWin would not load its script: {error}");
    let scripting = Proxy::new(connection, "org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting").map_err(failed)?;
    // a copy left by an earlier run is polling a wheel that is gone
    let _: bool = scripting.call("unloadScript", &(SCRIPT_NAME,)).map_err(failed)?;
    let id: i32 = scripting
        .call("loadScript", &(file.to_string_lossy().as_ref(), SCRIPT_NAME))
        .map_err(failed)?;
    if id < 0 {
        return Err(format!("KWin refused to load {}", file.display()));
    }

    Proxy::new(connection, "org.kde.KWin", format!("/Scripting/Script{id}"), "org.kde.kwin.Script")
        .and_then(|script| script.call::<_, _, ()>("run", &()))
        .map_err(failed)
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    commands: (async_channel::Sender<String>, async_channel::Receiver<String>),
    /// Rung whenever the script reports, for reads that need its newest pointer.
    fresh: (async_channel::Sender<()>, async_channel::Receiver<()>),
    /// While the wheel is shown the script streams the pointer, so reads need not ask.
    tracking: AtomicBool,
    overlay: Sender<layer::Request>,
    path: String,
    protocol: u32,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn command(&self, command: String) {
        let _ = self.commands.0.try_send(command);
    }

    /// Waits up to `limit` for the script's next report.
    async fn next_report(&self, limit: Duration) -> bool {
        while self.fresh.1.try_recv().is_ok() {}
        future::or(async { self.fresh.1.recv().await.is_ok() }, async {
            Timer::after(limit).await;
            false
        })
        .await
    }

    async fn refresh(&self) {
        if self.tracking.load(Ordering::Acquire) {
            return;
        }
        self.command("refresh".to_owned());
        self.next_report(FRESH_TIMEOUT).await;
    }

    async fn take(&self, connection: &zbus::Connection, report: &str) {
        let (listed, moved) = {
            let mut state = self.state();
            let before = state.pointer;
            state.heard = true;
            (state.apply(report), (state.pointer != before).then_some(state.pointer))
        };
        let _ = self.fresh.0.try_send(());

        let Ok(emitter) = SignalEmitter::new(connection, self.path.as_str()) else {
            return;
        };
        if listed {
            let _ = Wheel::windows_changed(&emitter).await;
        }
        if let Some((x, y)) = moved.filter(|_| self.tracking.load(Ordering::Acquire)) {
            let _ = Wheel::pointer_moved(&emitter, x, y).await;
        }
    }

    fn show(&self, request: layer::Request) {
        let showing = matches!(request, layer::Request::Show(_));
        let _ = self.overlay.send(request);
        if self.tracking.swap(showing, Ordering::AcqRel) != showing {
            self.command(format!("track {}", u8::from(showing)));
        }
    }
}

/// What the script last reported.
#[derive(Debug, Default, PartialEq)]
struct State {
    pointer: (i32, i32),
    focused: u64,
    fullscreen: bool,
    windows: Vec<WindowRow>,
    monitors: Vec<MonitorRow>,
    heard: bool,
}

impl State {
    /// Takes one report: a pointer line alone, or a whole snapshot. True when the window
    /// list or focus changed.
    fn apply(&mut self, report: &str) -> bool {
        let mut focus = None;
        let mut windows = Vec::new();
        let mut monitors = Vec::new();

        for line in report.lines() {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                ["P", x, y] => {
                    if let (Some(x), Some(y)) = (whole(x), whole(y)) {
                        self.pointer = (x, y);
                    }
                }
                ["F", id, fullscreen] => focus = Some((id.parse().unwrap_or(0), *fullscreen == "1")),
                ["W", id, app, name, title, pid] => windows.push((
                    id.parse().unwrap_or(0),
                    (*app).to_owned(),
                    (*name).to_owned(),
                    (*title).to_owned(),
                    pid.parse().unwrap_or(0),
                )),
                ["M", numbers @ .., scale, primary] => match numbers.iter().map(|n| whole(n)).collect::<Option<Vec<_>>>() {
                    Some(n) if n.len() == 8 => monitors.push((
                        n[0],
                        n[1],
                        n[2],
                        n[3],
                        n[4],
                        n[5],
                        n[6],
                        n[7],
                        scale.parse().unwrap_or(1.0),
                        *primary == "1",
                    )),
                    _ => debug!("skipping a monitor the KWin script described oddly: {line:?}"),
                },
                _ => debug!("skipping a line the KWin script sent: {line:?}"),
            }
        }

        let Some((focused, fullscreen)) = focus else {
            return false;
        };
        let changed = focused != self.focused || windows != self.windows;
        self.focused = focused;
        self.fullscreen = fullscreen;
        self.windows = windows;
        self.monitors = monitors;
        changed
    }

    fn current_monitor(&self) -> i32 {
        let (x, y) = self.pointer;
        self.monitors
            .iter()
            .position(|&(left, top, width, height, ..)| {
                (left..left + width).contains(&x) && (top..top + height).contains(&y)
            })
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or(-1)
    }
}

/// KWin reports logical positions as reals.
fn whole(number: &str) -> Option<i32> {
    number.parse::<f64>().ok().map(|number| number.round() as i32)
}

/// The GNOME extension's interface, method for method.
#[derive(Debug)]
struct Wheel(Arc<Shared>);

#[zbus::interface(name = "dev.kile.Wheel9000")]
impl Wheel {
    /// Answers only once the script has polled, so a script KWin did not run fails startup.
    async fn version(&self) -> fdo::Result<u32> {
        if !self.0.state().heard && !self.0.next_report(FIRST_CONTACT).await {
            return Err(fdo::Error::Failed(format!(
                "KWin loaded the {SCRIPT_NAME} script but it never reported; check `journalctl --user -b | grep -i kwin` for script errors"
            )));
        }
        Ok(self.0.protocol)
    }

    fn list_windows(&self) -> Vec<WindowRow> {
        self.0.state().windows.clone()
    }

    fn focused_window(&self) -> u64 {
        self.0.state().focused
    }

    fn activate(&self, id: u64) {
        self.0.command(format!("activate {id}"));
    }

    fn minimize(&self, id: u64) {
        self.0.command(format!("minimize {id}"));
    }

    fn focus_is_fullscreen(&self) -> bool {
        self.0.state().fullscreen
    }

    fn monitors(&self) -> Vec<MonitorRow> {
        self.0.state().monitors.clone()
    }

    async fn current_monitor(&self) -> i32 {
        self.0.refresh().await;
        self.0.state().current_monitor()
    }

    #[zbus(out_args("x", "y"))]
    async fn pointer(&self) -> (i32, i32) {
        self.0.refresh().await;
        self.0.state().pointer
    }

    // shortcut: KWin gives scripts no way to move the pointer, so cursor snapping does
    // nothing on KDE; the RemoteDesktop portal could, at the price of a consent prompt
    fn warp_pointer(&self, _x: i32, _y: i32) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("KWin lets no script move the pointer".to_owned()))
    }

    #[allow(clippy::too_many_arguments)]
    fn show_frame(&self, path: String, x: i32, y: i32, width: i32, height: i32, pixel_width: i32, pixel_height: i32) {
        self.0.show(layer::Request::Show(layer::Frame {
            path,
            x,
            y,
            width,
            height,
            pixel_width,
            pixel_height,
        }));
    }

    fn hide_frame(&self) {
        self.0.show(layer::Request::Hide);
    }

    async fn set_clipboard(&self, #[zbus(connection)] connection: &zbus::Connection, text: String) -> fdo::Result<()> {
        klipper(connection, "setClipboardContents", &(text,)).await.map(drop)
    }

    async fn get_clipboard(&self, #[zbus(connection)] connection: &zbus::Connection) -> fdo::Result<String> {
        klipper(connection, "getClipboardContents", &())
            .await?
            .body()
            .deserialize()
            .map_err(|error| fdo::Error::Failed(format!("Klipper sent an odd clipboard: {error}")))
    }

    #[zbus(signal)]
    async fn windows_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn pointer_moved(emitter: &SignalEmitter<'_>, x: i32, y: i32) -> zbus::Result<()>;
}

async fn klipper<B>(connection: &zbus::Connection, method: &str, body: &B) -> fdo::Result<zbus::Message>
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    connection
        .call_method(Some("org.kde.klipper"), "/klipper", Some("org.kde.klipper.klipper"), method, body)
        .await
        .map_err(|error| fdo::Error::Failed(format!("Klipper, which holds the KDE clipboard, did not answer: {error}")))
}

/// The side the KWin script calls.
#[derive(Debug)]
struct Script(Arc<Shared>);

#[zbus::interface(name = "dev.kile.Wheel9000.KWin")]
impl Script {
    /// Takes a snapshot and answers with the next command, or "idle" before KWin gives up.
    async fn poll(&self, #[zbus(connection)] connection: &zbus::Connection, snapshot: String) -> String {
        self.0.take(connection, &snapshot).await;
        future::or(async { self.0.commands.1.recv().await.unwrap_or_default() }, async {
            Timer::after(POLL_TIMEOUT).await;
            "idle".to_owned()
        })
        .await
    }

    async fn update(&self, #[zbus(connection)] connection: &zbus::Connection, report: String) {
        self.0.take(connection, &report).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SNAPSHOT: &str = "P\t2000.5\t300\nF\t2\t1\nW\t1\torg.kde.dolphin.desktop\t\tHome\t42\nW\t2\twindow:xterm\t\txterm\t0\nM\t0\t0\t1920\t1200\t0\t0\t1920\t1156\t1\t1\nM\t1920\t0\t2560\t1440\t1920\t0\t2560\t1396\t1.5\t0";

    #[test]
    fn a_snapshot_fills_the_state_and_reports_a_change_once() {
        let mut state = State::default();

        assert!(state.apply(SNAPSHOT));
        assert_eq!(state.pointer, (2001, 300));
        assert_eq!((state.focused, state.fullscreen), (2, true));
        assert_eq!(state.windows[0], (1, "org.kde.dolphin.desktop".into(), String::new(), "Home".into(), 42));
        assert_eq!(state.monitors[1], (1920, 0, 2560, 1440, 1920, 0, 2560, 1396, 1.5, false));
        assert_eq!(state.current_monitor(), 1);
        assert!(!state.apply(SNAPSHOT));
    }

    #[test]
    fn a_pointer_line_moves_only_the_pointer() {
        let mut state = State::default();
        state.apply(SNAPSHOT);

        assert!(!state.apply("P\t10\t20"));
        assert_eq!(state.pointer, (10, 20));
        assert_eq!(state.windows.len(), 2);
        assert_eq!(state.current_monitor(), 0);
    }
}
