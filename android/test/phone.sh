#!/bin/sh
# Security checks on a phone with the app installed: from adb's shell, tries to get at what the app
# keeps to itself. That shell has more rights than an app from a store, so what it is refused, such
# an app is refused too. It installs nothing and changes no setting.
#
#   phone.sh            works beside whatever the app is doing; the most with receiving turned on
#   phone.sh --screen   also shares odd things to the app, which opens it; with nothing running and
#                       the adapter plugged in
#
# ADB names adb if it isn't on the PATH, and ANDROID_SERIAL the phone if there are several.
set -u
app=app.dongledrop
fails=0

on() {
    "${ADB:-adb}" shell "$1" < /dev/null 2>&1 | tr -d '\r'
}
ok() {
    echo "ok       $1"
}
bad() {
    echo "FAIL     $1"
    [ -z "${2:-}" ] || echo "$2" | sed 's/^/             /' | head -5
    fails=$((fails + 1))
}
skip() {
    echo "skipped  $1"
}
# refused WHAT COMMAND: the phone must refuse COMMAND.
refused() {
    said=$(on "$2")
    if echo "$said" | grep -qiE 'not exported|requires permission|permission denied|permission denial|not debuggable'; then
        ok "$1"
    else
        bad "$1" "${said:-(no answer)}"
    fi
}
running() {
    on 'ps -A -o PID,NAME' | grep -E 'libwirdrop|libusbfwd' | sort
}

uid=$(on "pm list packages -U $app" | sed -n "s/^package:$app uid:\([0-9]*\).*/\1/p")
[ -n "$uid" ] || { echo "$app isn't installed, or adb can't reach the phone" >&2; exit 2; }
info=$(on "dumpsys package $app")
echo "$app $(echo "$info" | sed -n 's/^ *versionName=//p' | head -1), Android $(on 'getprop ro.build.version.release')"

# As installed.
flags=$(echo "$info" | grep -E '^ *(pkgFlags|flags)=' | head -1)
case $flags in
    '') bad "its flags can be read" ;;
    *DEBUGGABLE* | *ALLOW_BACKUP*) bad "no debugging and no backup" "$flags" ;;
    *) ok "no debugging and no backup" ;;
esac
wants=$(echo "$info" | sed -n '/^ *requested permissions:/,/^ *install permissions:/p' | sed -n 's/^ *\([A-Za-z_.]*\.[A-Z_]*\).*/\1/p' | sort -u)
known='android.permission.BLUETOOTH_ADVERTISE
android.permission.FOREGROUND_SERVICE
android.permission.FOREGROUND_SERVICE_CONNECTED_DEVICE
android.permission.INTERNET
android.permission.POST_NOTIFICATIONS
android.permission.WAKE_LOCK'
if [ "$wants" = "$known" ]; then ok "asks for the 6 permissions it needs, no other"; else bad "asks for the 6 permissions it needs, no other" "$wants"; fi
lib=$(on "pm path $app" | sed -n 's/^package:\(.*\)\/base\.apk$/\1/p' | head -1)
if [ -z "$lib" ]; then
    bad "its programs can be found"
elif [ "$(on "for f in $lib $lib/base.apk $lib/lib/arm64/*; do [ -w \$f ] && echo \$f; done; echo end")" = end ]; then
    ok "its programs can't be replaced"
else
    bad "its programs can't be replaced"
fi

# What it keeps.
refused "its files can't be listed" "ls /data/data/$app/"
refused "nobody can run as the app" "run-as $app id"

# Its insides. Only MainActivity is for others, and the tile for Android alone.
for a in SwitchActivity SettingsActivity ToolsActivity LicencesActivity; do
    refused "$a can't be started" "am start -n $app/.$a"
done
refused "TransferService can't be started" "am start-foreground-service -n $app/.TransferService"
refused "ReceiveTile can't be started" "am startservice -n $app/.ReceiveTile"
if [ -n "$(on "pidof $app")" ]; then
    # Another app accepting a file in the person's place, or saying that Android gave access.
    for a in ANSWER USB_PERMISSION; do
        # Android keeps what became of each message. The id tells this one from an earlier check's.
        id=check$$
        on "am broadcast -a $app.$a -i $id -p $app --es request none --ez accept true --ez permission true" > /dev/null
        sleep 1
        said=$(on "dumpsys activity broadcasts" | grep "Exported Denial" | grep "act=$app\.$a id=$id ")
        if [ -n "$said" ]; then ok "a made-up $a isn't delivered"; else bad "a made-up $a isn't delivered"; fi
    done
else
    skip "made-up messages to the app: it isn't running"
fi

# Its sockets. Column 2 is the local address, 4 the state (0A listens), 8 the user.
socks=$(on "cat /proc/net/tcp /proc/net/tcp6 /proc/net/udp /proc/net/udp6" | awk -v u="$uid" '$8 == u { print $2, $4 }')
engine=$(running)
if [ -z "$engine" ]; then
    skip "its sockets: turn receiving on first"
elif [ -z "$socks" ]; then
    bad "its sockets can be read"
else
    open=$(echo "$socks" | grep -v '^0100007F:')
    if [ -z "$open" ]; then ok "nothing of it can be reached from the network"; else bad "nothing of it can be reached from the network" "$open"; fi
    # Junk at both ends of the link between the engine and the driver, as any app could send.
    for hex in $(echo "$socks" | sed -n 's/^0100007F:\([0-9A-F]*\) 07$/\1/p' | sort -u); do
        on "dd if=/dev/urandom bs=1400 count=3000 2>/dev/null | timeout 5 nc -u 127.0.0.1 $((0x$hex))" > /dev/null
    done
    sleep 5
    if [ "$(running)" = "$engine" ]; then ok "junk from another program changes nothing"; else bad "junk from another program changes nothing" "$(running)"; fi
fi

if [ "${1:-}" = --screen ]; then
    if [ -n "$(running)" ]; then
        skip "odd shares: something is running"
    else
        since=$(on "date '+%m-%d %H:%M:%S.000'")
        stream=android.intent.extra.STREAM
        share() {
            on "am start -n $app/.MainActivity $1" > /dev/null
            sleep 2
        }
        # Its own files, by path: it could read them, and whoever shares them can't.
        share "-a android.intent.action.SEND -t text/plain --eu $stream file:///data/data/$app/files/state/awdl-mac.txt"
        share "-a android.intent.action.SEND_MULTIPLE -t '*/*' --eu $stream file:///data/data/$app/files/state/awdl-mac.txt"
        if [ -z "$(running)" ]; then ok "a file shared by path isn't sent"; else bad "a file shared by path isn't sent" "$(running)"; fi
        share "-a android.intent.action.SEND -t '*/*'"
        share "-a android.intent.action.SEND -t '*/*' --ei $stream 7"
        share "-a android.intent.action.SEND -t '*/*' --es $stream content://nobody/1"
        share "-a android.intent.action.SEND_MULTIPLE -t '*/*' --esa $stream a,b"
        share "-a android.intent.action.SEND -t '*/*' --eu $stream content://nobody/1"
        share "-a android.intent.action.SEND -t '*/*' --eu $stream content://$app/../state"
        share "-a android.hardware.usb.action.USB_DEVICE_ATTACHED --es device x"
        share "-a android.service.quicksettings.action.QS_TILE_PREFERENCES --es android.intent.extra.COMPONENT_NAME x"
        said=$(on "logcat -b crash -d -T '$since'" | grep -A8 "$app")
        if [ -z "$said" ] && [ -n "$(on "pidof $app")" ]; then ok "odd shares don't crash it"; else bad "odd shares don't crash it" "$said"; fi
    fi
fi

[ $fails = 0 ] || { echo "$fails failed"; exit 1; }
