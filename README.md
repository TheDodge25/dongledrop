# dongledrop

AirDrop on an unrooted Android phone, through a USB Wi-Fi adapter.

AirDrop runs over AWDL, Apple's own Wi-Fi link, which an Android phone's built-in Wi-Fi can't join
without root. dongledrop leaves the built-in Wi-Fi alone: a small USB adapter plugs into the phone,
and the app drives it itself. Nothing is installed into the system, and the bootloader stays locked.

## Status

It sends and receives photos, videos and other files, and asks before it receives anything, on
screen or in a notification. Received photos go to Pictures/DongleDrop, videos to
Movies/DongleDrop, and anything else to Download/DongleDrop.

- Tested with a Pixel 8 Pro (Android 17), a TP-Link Archer T3U Nano (`2357:012e`, RTL8822BU) and an
  iPad. No other phone, adapter or Apple device has been tried with the app.
- Receiving can be turned on in the app or with a tap on its switch in Quick Settings, which the
  app's menu adds. A long press there opens the app. Quick Settings closes at a tap, unless that is
  turned off in the app's settings.
- To receive, the Apple device sends with AirDrop as usual. To send, it needs AirDrop set to
  "Everyone for 10 Minutes".
- The app needs Android 13 or later, on a 64-bit Arm phone.
- A single file to send can be up to 8.5 GB, which is what AirDrop's archive format holds.

## How it works

| Part | Where | Language |
|---|---|---|
| App: screen, USB permission, background service, Bluetooth wake-up | `android/` | Java |
| Engine (`wirdrop-cli`): AWDL link, TCP/IP inside the app, AirDrop | `crates/wirdrop/` | Rust |
| Adapter driver (`usbfwd`): runs as an ordinary program, no kernel driver | `crates/radio/` | Rust |
| Libraries with changes for this app | `vendor/` | Rust |

1. The user lets the app use the adapter, and Android gives the app an open USB file descriptor.
2. The app starts the engine, packed in the APK as `libwirdrop.so`, with that descriptor as its
   standard input.
3. The engine starts the driver, `libusbfwd.so`, which inherits the descriptor, loads the adapter's
   firmware and drives it over USB.
4. The engine and the driver pass Wi-Fi frames to each other over UDP on 127.0.0.1.

In the app, `Engine` starts these programs and keeps what every window shows, `TransferStatus` reads
their output, `TransferService` keeps a transfer going in the background, `ReceiveTile` is the
switch in Quick Settings (`SwitchActivity` is a tap on it), and `Saver` files what was received. The
engine puts each request to the app as a line of output, and the app answers with a file
(`--answers`). The app also packs `hopbench`, which measures how fast the adapter changes channel;
it is in the menu under Test tools and log, with the engine's log.

## Building

On Linux, with Rust 1.88 or later and its `aarch64-linux-android` target, a JDK (17 or later),
`zip`, an Android NDK (r27 or later), and the Android SDK's build-tools and `android.jar`:

```sh
export ANDROID_NDK=/path/to/android-ndk
export BUILD_TOOLS=/path/to/sdk/build-tools/37.0.0
export ANDROID_JAR=/path/to/sdk/platforms/android-37/android.jar
sh android/build.sh
```

The APK is `android/out/dongledrop.apk`. The first build makes a signing key,
`android/out/dongledrop.keystore`, which stays out of git. Keep it safe: Android installs an update
only if it is signed with the same key, and whoever has the key can sign as you.

To install it from a computer, and to copy the logs of the last 30 runs back:

```sh
adb install -r android/out/dongledrop.apk
adb pull /sdcard/Android/data/app.dongledrop/files logs
```

## Tests

```sh
cargo test -p wirdrop
cargo test -p wirdrop-radio
cargo test --manifest-path vendor/owly-awdl/Cargo.toml --features driver
cargo test --manifest-path vendor/owly-airdrop/Cargo.toml --features tokio --lib --test hostile
cargo test --manifest-path vendor/smoltcp/Cargo.toml --lib
android/test/run.sh
```

The last one runs the Android app on the computer, with a stand-in for the engine, and draws every
state of its screen into `android/out/screens`.

`crates/wirdrop/tests/loopback.rs` needs IPv6 on the machine. A transfer of more than 4 GB runs only
when asked for, as it writes 10 GB:

```sh
cargo test --release -p wirdrop --test transfer -- --ignored
```

## Security

AirDrop takes data from anyone in range, so these are treated as hostile:

- **Devices nearby.** Radio frames, requests, archives and mDNS messages are read by bounded
  parsers, and `tests/hostile.rs` in each vendored owly library feeds them changed and made-up
  input. Nothing is written before the person accepts, nor outside the app's own folder, links and
  devices in an archive are refused, and an upload ends before it fills the storage. Names from
  other devices are cleaned before they reach the app.
- **Other apps on the phone.** The engine and the driver take datagrams only from each other. Files
  are handed over on a socket that checks for the app's own user. Other apps can share files to be
  sent only through a content provider, not by path. Only what the engine received is saved to
  shared storage.

AirDrop in "Everyone" mode has no way to prove who a sender is: a device can call itself anything.
Accept only what you expect. A device whose requests weren't accepted 5 times in 5 minutes has to
wait before the app asks about it again, though one that changes its address can get around that.

`cargo audit` checks the libraries for known vulnerabilities:

```sh
for lock in Cargo.lock vendor/owly-*/Cargo.lock; do cargo audit --file "$lock"; done
```

Please report a vulnerability through GitHub's private reporting (Security, Report a
vulnerability), not in an issue.

## Where it comes from

dongledrop began as a fork of [WirDrop](https://github.com/JungyoKim/WirDrop), AirDrop for Windows by
JungyoKim, at commit `f226a1b` (0.2.14). The driver and the engine are WirDrop's, moved to Android;
they still carry its Windows code, which the Android build leaves out. [NOTICE.md](NOTICE.md) lists
everything the app is built from, with the licences.

Not affiliated with Apple, Google, Realtek or TP-Link. AirDrop is a trademark of Apple Inc.
