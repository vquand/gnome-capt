#!/bin/sh
# Build and install for the current user. Run again to update.
set -eu
cd "$(dirname "$0")"
uuid=gnome-capt@vquand
data=${XDG_DATA_HOME:-$HOME/.local/share}

for program in gst-launch-1.0 gst-play-1.0 pactl pw-dump pw-link ffmpeg ffprobe; do
    command -v "$program" >/dev/null || { echo "Missing program: $program" >&2; exit 1; }
done
for element in pipewiresrc pulsesrc x264enc vp9enc avenc_aac opusenc lamemp3enc flacenc mp4mux; do
    gst-inspect-1.0 --exists "$element" || echo "Warning: GStreamer lacks $element, some formats will fail" >&2
done

cargo build --release
install -Dm755 target/release/gnome-capt "$HOME/.local/bin/gnome-capt"
mkdir -p "$data/gnome-shell/extensions/$uuid"
install -m644 extension/metadata.json extension/extension.js "$data/gnome-shell/extensions/$uuid/"
install -d "$data/applications"
sed "s|^Exec=gnome-capt|Exec=\"$HOME/.local/bin/gnome-capt\"|" data/gnome-capt.desktop > "$data/applications/gnome-capt.desktop"

if gnome-extensions enable "$uuid" 2>/dev/null; then
    echo "Installed. After an update, log out and in to load the new extension code."
else
    # GNOME finds new extensions at login only, so enable it in the settings for then.
    gjs -c "
        const s = new imports.gi.Gio.Settings({schema_id: 'org.gnome.shell'});
        const list = s.get_strv('enabled-extensions');
        if (!list.includes('$uuid')) s.set_strv('enabled-extensions', [...list, '$uuid']);
        imports.gi.Gio.Settings.sync();"
    echo "Installed. Start Screen Capture from the app grid. Log out and in once to activate the Print key and quick settings button."
fi
