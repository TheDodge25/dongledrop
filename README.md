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

## Installing and using it

You need an Android phone (13 or later, 64-bit Arm), a TP-Link Archer T3U Nano, and a USB-C to USB-A
(OTG) adapter to plug it into the phone.

1. **Get the app.** Download the APK from the [releases](../../releases) on the phone. While there is
   none, [build it](#building).
2. **Install it.** Open the downloaded file. Android asks once whether the browser or file manager
   may install apps: allow it, go back, and tap Install. You can take that permission away again
   afterwards. If Play Protect offers to scan the app, let it.
3. **Plug in the adapter.** Android asks whether DongleDrop may use it: tap OK. The app then says
   "USB adapter connected".

The first time you send or turn receiving on, Android asks about two more things. Notifications let
you accept a file, and see how it goes, without the app open. Nearby devices (Bluetooth) wakes Apple
devices when you send. The app works without them, less well.

### Receiving

![Three screens: the Send and Receive buttons, "Ready to receive", and a request with Decline and Accept](docs/receiving.png)

1. Tap **Receive**, or the DongleDrop switch in Quick Settings. **Add to Quick Settings** in the
   app's menu puts it there.
2. On the iPhone, iPad or Mac, share something, choose AirDrop, and tap the phone's name. It is the
   phone's model, such as "Pixel 8 Pro".
3. Tap **Accept** on the phone, in the app or in the notification.

The phone stays ready for more until you turn receiving off.

### Sending

![Two screens: "Choose a device" with an iPad and an iPhone, and the progress of a file being sent](docs/sending.png)

1. On the Apple device, set AirDrop to **Everyone for 10 Minutes** (in Settings, General, AirDrop, or
   in Control Center), and keep its screen on.
2. Tap **Send** and choose the files, or share them to DongleDrop from another app.
3. Tap the device when it appears, and accept on it.

### If something doesn't work

| What you see | What to try |
|---|---|
| "Plug in the USB Wi-Fi adapter to start", though it is plugged in | Unplug it, plug it back in, and tap OK if Android asks. Another adapter won't work: only the one above does. |
| The Apple device doesn't appear | The 10 minutes may be over, so choose Everyone again. Keep its screen on, and Bluetooth on at both ends. |
| The Apple device doesn't find the phone | The phone must say "Ready to receive". |
| It is slow, or stops | Bring the two closer together. The adapter's antenna is small. |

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

`android/test/phone.sh` checks a phone with the app installed, over adb: that other programs on it
can't start the app's insides, read its files, answer for the person or reach its sockets. It
installs nothing and changes no setting.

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
