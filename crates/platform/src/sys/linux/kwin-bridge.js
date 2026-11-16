// The wheel's window into KWin, loaded into KWin by the wheel itself at every start. It is
// the KDE twin of the GNOME Shell extension, but a KWin script can call D-Bus and not be
// called, so it long-polls the wheel for commands and pushes state back as text: one
// tab-separated line per fact, in the format kwin.rs parses.

const SERVICE = "dev.kile.Wheel9000";
const PATH = "/dev/kile/Wheel9000";
const INTERFACE = "dev.kile.Wheel9000.KWin";

// KWin ids are uuids and the wheel's are numbers, so each window gets one on first sight
const ids = new Map();
const gone = new Set();
let nextId = 1;
let tracking = false;

function keyOf(window) {
    return window.internalId.toString();
}

function idOf(window) {
    const key = keyOf(window);
    if (!ids.has(key))
        ids.set(key, nextId++);
    return ids.get(key);
}

function listed(window) {
    return window.normalWindow && !window.skipTaskbar && !gone.has(keyOf(window));
}

function clean(text) {
    return String(text || "").replace(/[\t\r\n]/g, " ");
}

function pointerLine() {
    const pointer = workspace.cursorPos;
    return ["P", pointer.x, pointer.y].join("\t");
}

function snapshot() {
    const lines = [pointerLine()];
    const active = workspace.activeWindow;
    lines.push(["F", active ? idOf(active) : 0, active && active.fullScreen ? 1 : 0].join("\t"));

    for (const window of workspace.windowList()) {
        if (!listed(window))
            continue;
        const app = window.desktopFileName
            ? window.desktopFileName + ".desktop"
            : "window:" + (window.resourceClass || "unknown");
        lines.push(["W", idOf(window), clean(app), "", clean(window.caption), window.pid || 0].join("\t"));
    }

    // KWin has no primary output for scripts; the first is the highest priority one
    workspace.screens.forEach((output, index) => {
        const bounds = output.geometry;
        const work = workspace.clientArea(KWin.MaximizeArea, output, workspace.currentDesktop);
        lines.push([
            "M", bounds.x, bounds.y, bounds.width, bounds.height,
            work.x, work.y, work.width, work.height,
            output.devicePixelRatio, index === 0 ? 1 : 0,
        ].join("\t"));
    });
    return lines.join("\n");
}

function find(id) {
    return workspace.windowList().find(window => ids.get(keyOf(window)) === id) || null;
}

function run(command) {
    const [op, argument] = String(command).split(" ");
    const window = op === "activate" || op === "minimize" ? find(Number(argument)) : null;
    if (op === "activate" && window) {
        window.minimized = false;
        workspace.activeWindow = window;
    } else if (op === "minimize" && window) {
        window.minimized = true;
    } else if (op === "track") {
        tracking = argument === "1";
    }
    // "refresh" and "idle" need nothing: the next poll carries a fresh snapshot
}

// a failed call never runs its callback, so once the wheel exits this loop just stops
function poll() {
    callDBus(SERVICE, PATH, INTERFACE, "Poll", snapshot(), command => {
        run(command);
        poll();
    });
}

// one call in flight at a time; whatever changed meanwhile goes in a single follow-up
function throttled(build) {
    let busy = false;
    let again = false;
    const send = () => {
        if (busy) {
            again = true;
            return;
        }
        busy = true;
        again = false;
        callDBus(SERVICE, PATH, INTERFACE, "Update", build(), () => {
            busy = false;
            if (again)
                send();
        });
    };
    return send;
}

const pushAll = throttled(snapshot);
const pushPointer = throttled(pointerLine);

function watch(window) {
    window.captionChanged.connect(pushAll);
    window.fullScreenChanged.connect(pushAll);
    window.skipTaskbarChanged.connect(pushAll);
}

workspace.windowList().forEach(watch);
workspace.windowAdded.connect(window => {
    watch(window);
    pushAll();
});
workspace.windowRemoved.connect(window => {
    gone.add(keyOf(window));
    ids.delete(keyOf(window));
    pushAll();
});
workspace.windowActivated.connect(pushAll);
workspace.screensChanged.connect(pushAll);
workspace.cursorPosChanged.connect(() => {
    if (tracking)
        pushPointer();
});

poll();
