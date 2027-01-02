// The parts only GNOME Shell can do: take over the capture button and key,
// freeze the screen, place the overlay, and show the recording controls and notifications.
// Everything else is in the gnome-capt program, one process per capture.
// Both sides talk in JSON lines over the program's stdin and stdout.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';

// Values of UIMode in GNOME's screenshot.js, which does not export it.
const SCREENCAST = 1;
const SCREENSHOT_ONLY = 2;

// Shows the buttons at once, not only when the mouse is over the notification.
const ExpandedPolicy = GObject.registerClass(
class ExpandedPolicy extends MessageTray.NotificationGenericPolicy {
    get forceExpanded() {
        return true;
    }
});

// Mutter cannot move or raise a window until just after it is shown.
function onceShown(window, action) {
    window.connect('shown', () => {
        global.compositor.get_laters().add(Meta.LaterType.BEFORE_REDRAW, () => {
            // The window may be gone again already.
            if (window.get_compositor_private())
                action();
            return GLib.SOURCE_REMOVE;
        });
    });
}

function findProgram() {
    const local = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', 'gnome-capt']);
    if (GLib.file_test(local, GLib.FileTest.IS_EXECUTABLE))
        return local;
    return GLib.find_program_in_path('gnome-capt');
}

function programSignature(path) {
    if (!path)
        return '';
    try {
        const info = Gio.File.new_for_path(path).query_info(
            'standard::size,time::modified,time::modified-usec,unix::inode,unix::device',
            Gio.FileQueryInfoFlags.NONE, null);
        return [
            path,
            info.get_attribute_as_string('standard::size'),
            info.get_attribute_as_string('time::modified'),
            info.get_attribute_as_string('time::modified-usec'),
            info.get_attribute_as_string('unix::inode'),
            info.get_attribute_as_string('unix::device'),
        ].join('\0');
    } catch {
        return '';
    }
}

async function writePng(content, scale, path, x = 0, y = 0, width = -1, height = -1) {
    const stream = Gio.File.new_for_path(path).replace(null, false, Gio.FileCreateFlags.PRIVATE, null);
    await Shell.Screenshot.composite_to_stream(
        content.get_texture(), x, y, width, height, scale, null, 0, 0, 1, stream);
    stream.close(null);
}

function deleteFolder(path) {
    const folder = Gio.File.new_for_path(path);
    const files = folder.enumerate_children('standard::name', Gio.FileQueryInfoFlags.NONE, null);
    for (const info of files)
        folder.get_child(info.get_name()).delete(null);
    folder.delete(null);
}

// Lets the program, started from the app grid, hand over to this extension.
const INTERFACE = `
<node>
  <interface name="io.github.vquand.GnomeCapt">
    <method name="Capture"/>
  </interface>
</node>`;

// One run of the program.
class Run {
    constructor(owner, args) {
        this._owner = owner;
        this.program = owner.program;
        this.programSignature = programSignature(owner.program);
        this._windows = new Map();
        this._screens = new Map();
        this._preview = null;
        this._finished = false;
        this._overlayLock = false;
        this.discarded = false;
        this._window = null;
        this._monitor = null;
        const launcher = new Gio.SubprocessLauncher({
            flags: Gio.SubprocessFlags.STDIN_PIPE | Gio.SubprocessFlags.STDOUT_PIPE,
        });
        // Without this the program works on its own, as from the app grid.
        launcher.setenv('GNOME_CAPT_EXTENSION', '1', true);
        this._process = launcher.spawnv([owner.program, ...args]);
        this.pid = Number(this._process.get_identifier());
        this._stdin = this._process.get_stdin_pipe();
        this._stdout = new Gio.DataInputStream({base_stream: this._process.get_stdout_pipe()});
        this._readLine();
        this._process.wait_async(null, () => {
            this._finished = true;
            this.releaseUnredirect();
            // First, so that no error below can block the Print key.
            this.clearPreview();
            this._owner.finished(this);
            // Status 1 means that the program has reported the error itself.
            const crashed = this._process.get_if_signaled() || this._process.get_exit_status() > 1;
            if (crashed && !this.killed)
                this._owner.notify('Screen capture failed', 'The program stopped unexpectedly.');
            if (this.folder)
                deleteFolder(this.folder);
        });
    }

    async sendDesktop(video, recording) {
        // Until the overlay closes, so that a second Print does not open another one.
        this.choosing = true;
        this.holdUnredirect();
        const monitor = Main.layoutManager.currentMonitor;
        this.monitorIndex = monitor.index;
        this._monitor = monitor;
        this.folder = GLib.build_filenamev(
            [GLib.get_user_runtime_dir(), 'gnome-capt', GLib.uuid_string_random()]);
        if (GLib.mkdir_with_parents(this.folder, 0o700) !== 0)
            throw new Error(`Cannot create ${this.folder}`);

        const windows = [];
        const workspace = global.workspace_manager.get_active_workspace();
        for (const actor of global.get_window_actors().reverse()) {
            const window = actor.metaWindow;
            if (window.is_override_redirect() || window.minimized || !actor.visible ||
                !window.located_on_workspace(workspace))
                continue;
            const frame = window.get_frame_rect();
            const buffer = window.get_buffer_rect();
            this._windows.set(window.get_id(), {
                content: actor.paint_to_content(null),
                scale: actor.get_resource_scale(),
                origin: [buffer.x - monitor.x, buffer.y - monitor.y],
            });
            windows.push({
                id: window.get_id(),
                title: window.title ?? '',
                app: Shell.WindowTracker.get_default().get_window_app(window)?.get_name() ?? 'Window',
                rect: [frame.x - monitor.x, frame.y - monitor.y, frame.width, frame.height],
                buffer: [buffer.x - monitor.x, buffer.y - monitor.y, buffer.width, buffer.height],
            });
        }

        const [content, scale, pointerContent, pointerAt, pointerScale] =
            await new Shell.Screenshot().screenshot_stage_to_content();
        // The screen may have locked while the shot was pending.
        if (this.killed || this._finished)
            return;
        this.showPreview(content);
        // Open menus are in the picture already. Close them, they hold the input.
        Main.layoutManager.emit('system-modal-opened');
        Main.overview.hide();

        this._stage = {content, scale};
        const writeMonitor = ({x, y, width, height}, file) => writePng(
            content, scale, `${this.folder}/${file}`, x * scale, y * scale, width * scale, height * scale);
        const others = Main.layoutManager.monitors
            .filter(other => other.index !== monitor.index)
            .map(other => ({
                monitor: [other.x, other.y, other.width, other.height],
                monitor_scale: global.display.get_monitor_scale(other.index),
                file: `screen-${other.index}.png`,
                source: other,
            }));
        for (const {file, source} of others)
            this._screens.set(file, source);
        const writing = [writeMonitor(monitor, 'screen.png')];
        let pointer = null;
        if (pointerContent) {
            writing.push(writePng(pointerContent, 1, `${this.folder}/pointer.png`));
            pointer = {x: pointerAt.x - monitor.x, y: pointerAt.y - monitor.y, scale: pointerScale};
        }
        await Promise.all(writing);
        this._send({
            dir: this.folder,
            monitor: [monitor.x, monitor.y, monitor.width, monitor.height],
            monitor_scale: global.display.get_monitor_scale(monitor.index),
            scale, pointer, windows, video, recording, can_copy: true, can_live_video: true, can_capture_now: true, lazy_screens: true,
            others: others.map(({source, ...other}) => other),
        });
    }

    showPreview(content) {
        this.clearPreview();
        const shot = new St.Widget();
        shot.add_constraint(new Clutter.BindConstraint({
            source: global.stage,
            coordinate: Clutter.BindCoordinate.ALL,
        }));
        shot.set_content(content);
        const shade = new St.Widget({style: 'background-color: rgba(0, 0, 0, 0.45);'});
        shade.add_constraint(new Clutter.BindConstraint({
            source: global.stage,
            coordinate: Clutter.BindCoordinate.ALL,
        }));
        const preview = new St.Widget({reactive: true});
        preview.add_constraint(new Clutter.BindConstraint({
            source: global.stage,
            coordinate: Clutter.BindCoordinate.ALL,
        }));
        preview.add_child(shot);
        preview.add_child(shade);
        Main.layoutManager.screenshotUIGroup.add_child(preview);
        this._preview = preview;
    }

    clearPreview() {
        this._preview?.destroy();
        this._preview = null;
    }

    // A transparent fullscreen surface can be scanned out as opaque black.
    holdUnredirect() {
        if (this._overlayLock)
            return;
        this._overlayLock = true;
        global.compositor.disable_unredirect();
    }

    releaseUnredirect() {
        if (!this._overlayLock)
            return;
        this._overlayLock = false;
        global.compositor.enable_unredirect();
    }

    stop() {
        // End of file tells the program to stop recording, or to give up waiting.
        if (!this._stdin.is_closed())
            this._stdin.close(null);
    }

    kill() {
        this.killed = true;
        this.clearPreview();
        this._process.force_exit();
    }

    placeWindow(window) {
        // Only the first window of a capture is the overlay.
        if (this.monitorIndex !== undefined && !this._placed) {
            this._placed = true;
            this._window = window;
            const actorOf = () => window.get_compositor_private();
            const skipEffect = () => {
                const actor = actorOf();
                if (actor)
                    Main.wm.skipNextEffect(actor);
            };
            skipEffect();
            // GPUI asks for fullscreen after creating the window. That size change
            // would use the skip, so keep it until the window is mapped.
            const skipOnSizeChange = (_wm, actor) => {
                if (actor === actorOf())
                    Main.wm.skipNextEffect(actor);
            };
            const sizeChangeId = global.window_manager.connect('size-change', skipOnSizeChange);
            let watchingSize = true;
            const stopWatchingSize = () => {
                if (watchingSize) {
                    watchingSize = false;
                    global.window_manager.disconnect(sizeChangeId);
                }
            };
            onceShown(window, () => {
                stopWatchingSize();
                if (!window.get_compositor_private())
                    return;
                this.clearPreview();
                window.move_to_monitor(this.monitorIndex);
                window.activate(global.get_current_time());
                // The overview keeps the keyboard until it is closed.
                if (Main.overview.visible) {
                    const id = Main.overview.connect('hidden', () => {
                        Main.overview.disconnect(id);
                        if (window.get_compositor_private())
                            window.activate(global.get_current_time());
                    });
                }
            });
            window.connect('unmanaging', () => {
                stopWatchingSize();
                skipEffect();
                this.clearPreview();
                this.releaseUnredirect();
                this.choosing = false;
                this._windows.clear();
                this._screens.clear();
                this._stage = null;
                this._window = null;
            });
        } else {
            onceShown(window, () => window.activate(global.get_current_time()));
        }
    }

    _send(message) {
        this._stdin.write_all(`${JSON.stringify(message)}\n`, null);
    }

    _readLine() {
        this._stdout.read_line_async(GLib.PRIORITY_DEFAULT, null, (stream, result) => {
            let line;
            try {
                [line] = stream.read_line_finish_utf8(result);
            } catch (e) {
                logError(e, 'gnome-capt: cannot read from the program');
                return;
            }
            if (line === null)
                return;
            this._handle(JSON.parse(line)).catch(e => {
                logError(e, `gnome-capt: ${line}`);
                this.stop();
            });
            this._readLine();
        });
    }

    async _handle(message) {
        switch (message.event) {
        case 'capture': {
            try {
                const actor = this._window?.get_compositor_private();
                const hidden = actor?.visible;
                if (hidden)
                    actor.hide();
                let shot;
                try {
                    shot = await new Shell.Screenshot().screenshot_stage_to_content();
                } finally {
                    if (hidden && this._window?.get_compositor_private())
                        actor.show();
                }
                if (this.killed || this._finished)
                    return;
                const [content, scale, pointerContent, pointerAt, pointerScale] = shot;
                const [x, y, width, height] = message.monitor;
                const file = `${this.folder}/fresh.png`;
                await writePng(content, scale, file,
                    x * scale, y * scale, width * scale, height * scale);
                let pointer = null;
                if (message.pointer && pointerContent) {
                    const pointerFile = `${this.folder}/fresh-pointer.png`;
                    await writePng(pointerContent, 1, pointerFile);
                    pointer = {file: pointerFile, x: pointerAt.x - x, y: pointerAt.y - y, scale: pointerScale};
                }
                this._send({file, scale, pointer});
            } catch (e) {
                this._send({error: e.message});
            }
            break;
        }
        case 'screen': {
            try {
                const source = this._screens.get(message.file);
                const {content, scale} = this._stage ?? {};
                if (!source || !content)
                    throw new Error(`No screen ${message.file}`);
                const file = `${this.folder}/${message.file}`;
                await writePng(content, scale, file,
                    source.x * scale, source.y * scale, source.width * scale, source.height * scale);
                this._send({file});
            } catch (e) {
                this._send({error: e.message});
            }
            break;
        }
        case 'window': {
            try {
                let entry;
                if (message.live) {
                    const actor = global.get_window_actors()
                        .find(candidate => candidate.metaWindow.get_id() === message.id);
                    if (!actor)
                        throw new Error('Window is gone');
                    const buffer = actor.metaWindow.get_buffer_rect();
                    const monitor = this._monitor;
                    let pointer = null;
                    let pointerError = null;
                    if (message.pointer) {
                        try {
                            const [, , pointerContent, pointerAt, pointerScale] =
                                await new Shell.Screenshot().screenshot_stage_to_content();
                            if (pointerContent) {
                                const pointerFile = `${this.folder}/window-pointer.png`;
                                await writePng(pointerContent, 1, pointerFile);
                                pointer = {
                                    file: pointerFile,
                                    x: pointerAt.x - monitor.x,
                                    y: pointerAt.y - monitor.y,
                                    scale: pointerScale,
                                };
                            }
                        } catch (e) {
                            pointerError = e.message;
                        }
                    }
                    entry = {
                        content: actor.paint_to_content(null),
                        scale: actor.get_resource_scale(),
                        origin: [buffer.x - monitor.x, buffer.y - monitor.y],
                        pointer,
                        pointerError,
                    };
                } else {
                    entry = this._windows.get(message.id);
                    if (!entry)
                        throw new Error('Window is gone');
                }
                const file = `${this.folder}/window.png`;
                await writePng(entry.content, entry.scale, file);
                this._send({
                    file,
                    origin: entry.origin,
                    scale: entry.scale,
                    pointer: entry.pointer ?? null,
                    pointer_error: entry.pointerError ?? null,
                });
            } catch (e) {
                this._send({error: e.message});
            }
            break;
        }
        case 'copy': {
            const [bytes] = Gio.File.new_for_path(message.file).load_bytes(null);
            St.Clipboard.get_default().set_content(St.ClipboardType.CLIPBOARD, 'image/png', bytes);
            this._send({});
            break;
        }
        case 'annotating':
            // Until the process ends, so that Print does not open an overlay above the editor.
            this.annotating = true;
            break;
        case 'recording':
            this._owner.recordingStarted(this, message.rect);
            break;
        case 'saved':
            this._owner.notifySaved(message.path, message.kind);
            break;
        case 'failed':
            this._owner.notify('Screen capture failed', message.message);
            break;
        }
    }
}

export default class GnomeCaptExtension extends Extension {
    enable() {
        // Editors that were open when the screen locked are still there.
        this._runs ??= new Set();
        // Start GPUI before Print is pressed, like Shell's already-built capture controls.
        this.program = findProgram();
        this._warmRun = null;
        if (this.program) {
            try {
                this._warmRun = this._run(['capture']);
            } catch (e) {
                logError(e, 'gnome-capt: cannot prewarm');
            }
        }
        // Both the Print key and the quick settings button call this method.
        const original = Main.screenshotUI.open;
        Main.screenshotUI.open = async mode => {
            this.program = findProgram();
            // Apps that ask GNOME for a screenshot wait for GNOME's own dialog.
            if (!this.program || mode === SCREENSHOT_ONLY)
                return original.call(Main.screenshotUI, mode);
            return this._capture(mode === SCREENCAST);
        };
        this._service = Gio.DBusExportedObject.wrapJSObject(INTERFACE, {
            Capture: () => {
                Main.screenshotUI.open().catch(e => logError(e, 'gnome-capt'));
            },
        });
        this._service.export(Gio.DBus.session, '/io/github/vquand/GnomeCapt');
        global.display.connectObject('window-created', (_display, window) => {
            for (const run of this._runs) {
                if (run.pid === window.get_pid())
                    run.placeWindow(window);
            }
        }, this);
    }

    // GNOME also calls this when the screen locks. Recordings end there and are kept.
    disable() {
        delete Main.screenshotUI.open;
        this._service.unexport();
        this._service = null;
        global.display.disconnectObject(this);
        for (const run of this._runs) {
            // An overlay or an unused pre-started process is of no use without the extension.
            if (run.choosing || run === this._warmRun)
                run.kill();
            else
                run.stop();
        }
        this._removeControls();
        this._runs = new Set([...this._runs].filter(run => run.annotating));
        this._warmRun = null;
        this._starting = false;
    }

    async _capture(video) {
        if (this._starting || [...this._runs].some(run => run.choosing || run.annotating))
            return;
        this._starting = true;
        let run;
        try {
            const program = findProgram();
            const signature = programSignature(program);
            if (this._warmRun &&
                (this._warmRun.program !== program || this._warmRun.programSignature !== signature)) {
                this._warmRun.discarded = true;
                this._warmRun.kill();
                this._warmRun = null;
            }
            this.program = program;
            run = this._warmRun ?? this._run(['capture']);
            this._warmRun = null;
            await run.sendDesktop(video, !!this._recording);
        } catch (e) {
            // The screen locked in the meantime.
            if (run?.killed)
                return;
            run?.kill();
            logError(e, 'gnome-capt');
            this.notify('Screen capture failed', e.message);
        } finally {
            this._starting = false;
        }
    }

    _run(args) {
        const run = new Run(this, args);
        this._runs.add(run);
        return run;
    }

    finished(run) {
        this._runs.delete(run);
        const wasWarm = this._warmRun === run;
        if (wasWarm)
            this._warmRun = null;
        if (this._recording === run)
            this._removeControls();
        // A broken pre-started process must not start an endless sequence of new ones.
        if (this._service && !wasWarm && !run.discarded && !this._warmRun) {
            try {
                this._warmRun = this._run(['capture']);
            } catch (e) {
                logError(e, 'gnome-capt: cannot prewarm');
            }
        }
    }

    recordingStarted(run, rect) {
        // The screen may have locked in between.
        if (!this._runs.has(run)) {
            run.stop();
            return;
        }
        // Only one can have the controls. The earlier recording ends and is kept.
        this._recording?.stop();
        this._removeControls();
        this._recording = run;
        const stop = () => {
            run.stop();
            this._removeControls();
            return Clutter.EVENT_STOP;
        };

        // Next to the clock, like on a phone.
        const box = new St.BoxLayout({
            y_align: Clutter.ActorAlign.CENTER,
            style: 'background-color: #e01b24; color: #ffffff; border-radius: 99px; padding: 2px 10px; spacing: 6px;',
        });
        const panelLabel = new St.Label({text: '0:00', y_align: Clutter.ActorAlign.CENTER});
        box.add_child(new St.Icon({icon_name: 'media-playback-stop-symbolic', icon_size: 14}));
        box.add_child(panelLabel);
        this._indicator = new PanelMenu.Button(0.5, 'Stop and save', true);
        this._indicator.add_child(box);
        this._indicator.connect('button-press-event', stop);
        this._indicator.connect('touch-event', stop);
        this._indicator.connect('key-press-event', (_actor, event) =>
            [Clutter.KEY_Return, Clutter.KEY_space].includes(event.get_key_symbol())
                ? stop() : Clutter.EVENT_PROPAGATE);
        Main.panel.addToStatusArea(this.uuid, this._indicator, 0, 'center');

        // A full-screen app hides the top bar, so then a floating island takes over.
        this._island = new St.BoxLayout({
            reactive: true,
            style: 'background-color: #36363a; color: #ffffff; border-radius: 99px; padding: 6px 6px 6px 16px; spacing: 12px;',
        });
        const label = new St.Label({text: '0:00', y_align: Clutter.ActorAlign.CENTER});
        const button = new St.Button({
            style: 'background-color: #e01b24; border-radius: 99px; padding: 8px;',
            accessible_name: 'Stop and save',
            can_focus: true,
            child: new St.Icon({icon_name: 'media-playback-stop-symbolic', icon_size: 16}),
        });
        button.connect('clicked', stop);
        this._island.add_child(label);
        this._island.add_child(button);
        Main.layoutManager.addTopChrome(this._island);
        // Otherwise a full-screen game could be shown without anything above it.
        global.compositor.disable_unredirect();
        this._placeIsland(rect);
        const update = () => {
            this._island.visible = !!global.display.focus_window?.is_fullscreen() ||
                Main.layoutManager.primaryMonitor.inFullscreen;
        };
        global.display.connectObject(
            'in-fullscreen-changed', update,
            'notify::focus-window', update, this._island);
        update();

        const start = GLib.get_monotonic_time();
        this._timer = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 1, () => {
            const seconds = Math.floor((GLib.get_monotonic_time() - start) / 1e6);
            label.text = panelLabel.text = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
            return GLib.SOURCE_CONTINUE;
        });
    }

    // In a corner that is not recorded, on another monitor if need be. If everything
    // is recorded, the island is in the video too.
    _placeIsland(rect) {
        const margin = 16;
        // Room for hours, so the island does not grow over the edge.
        const width = Math.max(this._island.get_preferred_width(-1)[1] + 30, 130);
        const height = this._island.get_preferred_height(-1)[1];
        const {monitors, currentMonitor} = Main.layoutManager;
        const home = rect
            ? monitors.find(m => {
                const centerX = rect[0] + rect[2] / 2;
                const centerY = rect[1] + rect[3] / 2;
                return centerX >= m.x && centerX < m.x + m.width &&
                    centerY >= m.y && centerY < m.y + m.height;
            }) ?? currentMonitor
            : currentMonitor;
        const corners = [home, ...monitors.filter(m => m !== home)].flatMap(monitor => {
            const area = Main.layoutManager.getWorkAreaForMonitor(monitor.index);
            const [left, top] = [area.x + margin, area.y + margin];
            const right = area.x + area.width - width - margin;
            const bottom = area.y + area.height - height - margin;
            return [[right, bottom], [right, top], [left, bottom], [left, top]];
        });
        const isFree = ([x, y]) => !rect ||
            x >= rect[0] + rect[2] || x + width <= rect[0] ||
            y >= rect[1] + rect[3] || y + height <= rect[1];
        const [x, y] = corners.find(isFree) ?? corners[0];
        this._island.set_position(x, y);
    }

    _removeControls() {
        if (!this._island)
            return;
        GLib.source_remove(this._timer);
        this._timer = null;
        global.compositor.enable_unredirect();
        global.display.disconnectObject(this._island);
        this._island.destroy();
        this._island = null;
        this._indicator.destroy();
        this._indicator = null;
        this._recording = null;
    }

    notifySaved(path, kind) {
        const file = Gio.File.new_for_path(path);
        const view = () => Gio.AppInfo.launch_default_for_uri(
            file.get_uri(), global.create_app_launch_context(0, -1));
        const actions = [
            ['Open in Files', () => Gio.DBus.session.call(
                'org.freedesktop.FileManager1', '/org/freedesktop/FileManager1',
                'org.freedesktop.FileManager1', 'ShowItems',
                new GLib.Variant('(ass)', [[file.get_uri()], '']),
                null, Gio.DBusCallFlags.NONE, -1, null, null)],
            ['View', view],
        ];
        if (kind === 'image')
            actions.push(['Annotate', () => this._run(['annotate', path])]);
        else
            actions.push(['Edit', () => this._run(['trim', path, kind])]);
        const title = kind === 'image' ? 'Screenshot saved' : 'Recording saved';
        this.notify(title, file.get_basename(), actions, view);
    }

    notify(title, body, actions = [], activate = null) {
        const source = new MessageTray.Source({
            title: 'Screen Capture',
            iconName: 'screenshooter-symbolic',
            policy: new ExpandedPolicy(),
        });
        Main.messageTray.add(source);
        const notification = new MessageTray.Notification({source, title, body});
        for (const [label, action] of actions) {
            notification.addAction(label, () => {
                try {
                    action();
                } catch (e) {
                    logError(e, `gnome-capt: ${label}`);
                    this.notify(`${label} failed`, e.message);
                }
            });
        }
        if (activate)
            notification.connect('activated', activate);
        source.addNotification(notification);
    }
}
