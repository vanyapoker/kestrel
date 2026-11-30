#!/usr/bin/env bash
# Shared desktop integration for source and release installations.
set -euo pipefail

bin="$HOME/.local/bin"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
config="${XDG_CONFIG_HOME:-$HOME/.config}"
portal_dir="$config/xdg-desktop-portal"
key=org.freedesktop.impl.portal.FileChooser

# Keep the old chooser line beside our override so uninstall can restore it
# without discarding unrelated edits made after installation.
edit_preference() {
    local file="$1" mode="$2" tmp
    tmp="$(mktemp "${file}.XXXXXX")"
    trap 'rm -f -- "$tmp"' RETURN
    awk -v mode="$mode" -v key="$key" '
        function add() { if (mode == "install" && !added) { print key "=kestrel"; added=1 } }
        function is_key_line(line,    eq, lhs) {
            eq = index(line, "=")
            if (eq == 0) return 0
            lhs = substr(line, 1, eq - 1)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", lhs)
            return lhs == key
        }
        /^# kestrel previous: / {
            if (mode == "remove") { sub(/^# kestrel previous: /, ""); print }
            else { prev_seen=1; print }
            next
        }
        /^[[:space:]]*\[/ { if (preferred) add(); preferred=($0 ~ /^[[:space:]]*\[preferred\][[:space:]]*$/); seen=seen || preferred }
        preferred && is_key_line($0) {
            if (mode == "install") {
                if ($0 !~ "=[[:space:]]*kestrel[[:space:]]*$" && !prev_seen) {
                    print "# kestrel previous: " $0
                    prev_seen=1
                }
                add()
            } else if ($0 !~ "=[[:space:]]*kestrel[[:space:]]*$") print
            next
        }
        { print }
        END { if (mode == "install" && !seen) print "\n[preferred]"; add() }
    ' "$file" > "$tmp"
    mv "$tmp" "$file"
}

# Firefox profile directories (those holding prefs.js) in every known install layout.
firefox_profiles() {
    local root
    for root in "$HOME/.mozilla/firefox" "$config/mozilla/firefox" \
        "$HOME/.var/app/org.mozilla.firefox/.mozilla/firefox" "$HOME/snap/firefox/common/.mozilla/firefox"; do
        [ -d "$root" ] || continue
        find "$root" -maxdepth 2 -name prefs.js -printf '%h\n'
    done
}

# Drops the block between our markers from a user.js, keeping everything else.
strip_firefox_block() {
    local file="$1" tmp
    tmp="$(mktemp "${file}.XXXXXX")"
    trap 'rm -f -- "$tmp"' RETURN
    awk '/^\/\/ kestrel begin$/ { skip=1; next } /^\/\/ kestrel end$/ { skip=0; next } !skip { print }' "$file" > "$tmp"
    mv "$tmp" "$file"
}

refresh() {
    update-desktop-database "$data/applications" 2>/dev/null || true
    gtk-update-icon-cache -q "$data/icons/hicolor" 2>/dev/null || true
    busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig >/dev/null 2>&1 || true
    # Restart only Kestrel's owned backend; avoid matching unrelated command lines.
    if command -v pgrep >/dev/null; then
        local target_exe
        target_exe="$(realpath -m "$bin/kestrel" 2>/dev/null || printf '%s' "$bin/kestrel")"
        while read -r pid; do
            exe="$(readlink "/proc/$pid/exe" 2>/dev/null || true)"
            if [ "${exe% (deleted)}" = "$target_exe" ]; then kill "$pid" 2>/dev/null || true; fi
        done < <(pgrep -f '^.*kestrel --portal$' || true)
    fi
    if ! systemctl --user try-restart xdg-desktop-portal.service 2>/dev/null; then
        # Non-systemd sessions activate the portal through D-Bus on the next call.
        # Match only the frontend, leaving screen sharing backend processes alone.
        pkill -u "$(id -u)" -f '^(/usr/(local/)?lib(exec)?/)?xdg-desktop-portal([[:space:]]|$)' 2>/dev/null || true
    fi
}

if [ "${1:-}" = --uninstall ]; then
    if [ -f "$data/kestrel/portal-configs" ]; then
        while IFS= read -r conf; do
            [ -f "$conf" ] || continue
            edit_preference "$conf" remove
        done < "$data/kestrel/portal-configs"
        rm -f "$data/kestrel/portal-configs"
    fi
    if [ -f "$data/kestrel/firefox-profiles" ]; then
        while IFS= read -r userjs; do
            [ -f "$userjs" ] || continue
            strip_firefox_block "$userjs"
            if ! grep -q '[^[:space:]]' "$userjs"; then rm -f "$userjs"; fi
        done < "$data/kestrel/firefox-profiles"
        rm -f "$data/kestrel/firefox-profiles"
    fi
    rm -f "$config/environment.d/kestrel-portal.conf"
    rm -f "$bin/kestrel" "$bin/kestrel-update" "$bin/kestrel-uninstall" \
        "$data/applications/kestrel.desktop" \
        "$data/icons/hicolor/scalable/apps/kestrel.svg" \
        "$data/xdg-desktop-portal/portals/kestrel.portal" \
        "$data/dbus-1/services/org.freedesktop.impl.portal.desktop.kestrel.service"
    refresh
    echo 'Kestrel uninstalled. Source checkout and app settings were kept.'
    exit 0
fi

mkdir -p "$bin" "$portal_dir" "$data/xdg-desktop-portal/portals" "$data/dbus-1/services" "$data/kestrel"
cat > "$data/xdg-desktop-portal/portals/kestrel.portal" <<'EOP'
[portal]
DBusName=org.freedesktop.impl.portal.desktop.kestrel
Interfaces=org.freedesktop.impl.portal.FileChooser;
EOP
cat > "$data/dbus-1/services/org.freedesktop.impl.portal.desktop.kestrel.service" <<EOP
[D-BUS Service]
Name=org.freedesktop.impl.portal.desktop.kestrel
Exec="$bin/kestrel" --portal
EOP

IFS=: read -ra desktops <<< "${XDG_CURRENT_DESKTOP:-}"
IFS=: read -ra config_dirs <<< "${XDG_CONFIG_DIRS:-/etc/xdg}"
IFS=: read -ra data_dirs <<< "${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
conf="$portal_dir/portals.conf"
[ -z "${desktops[0]:-}" ] || conf="$portal_dir/${desktops[0],,}-portals.conf"
# Follow the portal's search order so an override retains the effective settings,
# including desktop-specific defaults for screen sharing and screenshots.
effective=""
for base in "$config" "${config_dirs[@]}" "$data" "${data_dirs[@]}"; do
    for desktop in "${desktops[@]}" ""; do
        name=portals.conf
        [ -z "$desktop" ] || name="${desktop,,}-portals.conf"
        candidate="$base/xdg-desktop-portal/$name"
        if [ -f "$candidate" ]; then effective="$candidate"; break 2; fi
    done
done
if [ -n "$effective" ]; then
    case "$effective" in
        "$portal_dir/"*) conf="$effective" ;;
        *) cp "$effective" "$conf" ;;
    esac
elif [ ! -f "$conf" ]; then
    printf '[preferred]\ndefault=gtk\n' > "$conf"
fi
edit_preference "$conf" install
if ! grep -Fxq "$conf" "$data/kestrel/portal-configs" 2>/dev/null; then
    printf '%s\n' "$conf" >> "$data/kestrel/portal-configs"
fi

# GTK3 apps skip the portal unless asked; GTK4 and Qt already use it.
mkdir -p "$config/environment.d"
printf 'GTK_USE_PORTAL=1\n' > "$config/environment.d/kestrel-portal.conf"

# Firefox only uses the portal file picker when its pref says so.
firefox_updated=0
while IFS= read -r profile; do
    [ -n "$profile" ] || continue
    userjs="$profile/user.js"
    [ ! -f "$userjs" ] || strip_firefox_block "$userjs"
    printf '// kestrel begin\nuser_pref("widget.use-xdg-desktop-portal.file-picker", 1);\n// kestrel end\n' >> "$userjs"
    if ! grep -Fxq "$userjs" "$data/kestrel/firefox-profiles" 2>/dev/null; then
        printf '%s\n' "$userjs" >> "$data/kestrel/firefox-profiles"
    fi
    firefox_updated=1
done < <(firefox_profiles)

# Absolute Exec works even when ~/.local/bin is absent from the launcher's PATH.
# Escape Desktop Entry reserved characters and literal field-code percent signs.
KESTREL_DESKTOP_EXE="$bin/kestrel" awk '
    BEGIN {
        path=ENVIRON["KESTREL_DESKTOP_EXE"]
        for (i=1; i<=length(path); i++) {
            c=substr(path,i,1)
            if (c == "%") out=out "%%"
            else if (c == "\\" || c == "\"" || c == "`" || c == "$") out=out "\\\\" c
            else out=out c
        }
    }
    /^Exec=/ { print "Exec=\"" out "\" %f"; next }
    { print }
' "$data/applications/kestrel.desktop" > "$data/applications/kestrel.desktop.tmp"
mv "$data/applications/kestrel.desktop.tmp" "$data/applications/kestrel.desktop"

helper="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/integrate.sh"
[ "$helper" = "$data/kestrel/integrate.sh" ] || install -m755 "$helper" "$data/kestrel/integrate.sh"
printf '#!/usr/bin/env bash\nexec bash %q --uninstall\n' "$data/kestrel/integrate.sh" > "$bin/kestrel-uninstall"
chmod 755 "$bin/kestrel-uninstall"
refresh
echo 'File dialogs configured for apps using xdg-desktop-portal. Reopen apps to use them.'
echo 'Log out and in once so GTK apps pick up GTK_USE_PORTAL=1.'
if [ "$firefox_updated" = 1 ]; then
    echo 'Firefox: restart it to use Kestrel for uploads.'
else
    echo 'Firefox: set widget.use-xdg-desktop-portal.file-picker to 1 in about:config to use Kestrel for uploads.'
fi
