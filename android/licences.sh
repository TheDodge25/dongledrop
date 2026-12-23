#!/bin/sh
# Writes the licences of everything in the app to $1, for the app's Licences screen: the texts have
# to go wherever the app goes. Sections are separated by a form feed; the first line of each is its
# title. Fails if a library comes without a text.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out=$1
cd "$root"
section() { # title, files...
    printf '%s\n' "$1"
    shift
    for f in "$@"; do
        echo
        tr -d '\r\f' < "$f"
    done
    printf '\f'
}
{
    section "DongleDrop, and WirDrop, which its engine and driver are based on" LICENSE
    section "Linux rtw88 and rtw89 (the adapter's driver)" crates/radio/NOTICE.md
    section "Realtek firmware (runs on the adapter, unmodified)" crates/radio/firmware/LICENCE.rtlwifi_firmware.txt
    section "owly (AWDL and AirDrop; changed)" vendor/owly-awdl/LICENSE
    section "smoltcp (TCP/IP; changed)" vendor/smoltcp/LICENSE-0BSD.txt
    section "tokio-smoltcp (changed)" vendor/tokio-smoltcp/NOTICE.md
        sed 's/<year> <copyright holders>/The Rust Project Contributors/' "$(rustc --print sysroot)/share/doc/rust/licenses/MIT.txt" \
        | section "The Rust standard library" /dev/stdin
} > "$out"

cargo fetch --quiet --locked --target aarch64-linux-android
for package in wirdrop wirdrop-radio; do
    cargo tree --quiet --locked --target aarch64-linux-android -p $package -e normal,no-proc-macro --prefix none -f '{p}|{l}'
done | sed 's/ (\*)$//' | sort -u | grep -v ' (/' | while IFS='|' read -r crate licence; do
    name=${crate% v*}
    version=${crate##* v}
    set -- "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$name-$version"
    dir=$1
    # Where there is a choice, MIT; and whatever comes with it.
    case "$licence" in
        *AND*Unicode*) set -- "$dir"/LICENSE-MIT* "$dir"/LICENSE-UNICODE* ;;
        *AND*) set -- "$dir"/LICENSE* ;;
        *MIT*) set -- "$dir"/LICENSE-MIT*; [ -f "$1" ] || set -- "$dir"/LICENSE* ;;
        *) set -- "$dir"/LICENSE* ;;
    esac
    [ -f "$1" ] || { echo "licences.sh: no licence text for $name $version ($licence)" >&2; exit 1; }
    section "$name $version" "$@"
done >> "$out"
