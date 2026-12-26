# DongleDrop

AirDrop for Android, through a small USB Wi-Fi adapter. DongleDrop sends photos, videos and other
files to a nearby iPhone, iPad or Mac, and receives them, without an internet connection and with
nothing to install on the Apple device.

![Three screens: the Send and Receive buttons, "Ready to receive", and a request with Decline and Accept](docs/receiving.png)

**Why the adapter?** AirDrop uses a kind of Wi-Fi of Apple's own, called AWDL, that an Android
phone's built-in Wi-Fi can't join. DongleDrop runs it on a USB adapter instead. The phone's own Wi-Fi
isn't touched and stays connected, and no root is needed.

## What you need

- An Android phone with Android 13 or later and a 64-bit Arm processor, as nearly all have.
- A **TP-Link Archer T3U Nano** Wi-Fi adapter. [Others with the same chip](#other-adapters) may work.
- A USB-C to USB-A (OTG) adapter, to plug it into the phone.
- An iPhone, iPad or Mac with AirDrop.

It has been tested with a Pixel 8 Pro on Android 17, an iPad and an iPhone. Other phones and Macs should
work the same way, but haven't been tried yet. If you try one, an [issue](../../issues) that says how
it went is welcome.

### Other adapters

The app also accepts 35 other adapters with the T3U Nano's chip, a Realtek RTL8822BU or RTL8812BU.
**None of them has been tested**, and the app says so when you plug one in. Among them are:

- TP-Link Archer T3U, T3U Plus and T4U (version 3)
- ASUS USB-AC55 (B1) and USB-AC58 (A1)
- D-Link DWA-181, DWA-182 (D1), DWA-183 (D) and DWA-T185 (A1)
- Edimax EW-7822ULC, EW-7822UTC and EW-7822UAD
- Linksys WUSB6400M, Mercusys MA30H and MA30N, and Netgear A6150

Makers often change the chip between versions of the same model, so check the version too.
[device_filter.xml](android/res/xml/device_filter.xml) lists them all with their USB IDs. Adapters with
another chip don't work.

## Installing

1. On the phone, download the APK from the [releases](../../releases), or [build it](#building)
   yourself.
2. Open the downloaded file. The first time, Android asks whether the browser or file manager may
   install apps: allow it, go back, and tap **Install**. You can take that permission away again
   afterwards.
3. Open DongleDrop and plug in the adapter. When Android asks whether DongleDrop may use it, tap
   **OK**. The app then says "USB adapter connected".

When you first send or receive, Android asks for these permissions. Both are optional:

- **Notifications** let you accept a file and follow a transfer without having the app open.
- **Nearby devices** (Bluetooth) wakes up Apple devices when you send, so that they show up sooner.

## Receiving

1. Tap **Receive**. The app says "Ready to receive".
2. On the Apple device, share something, choose AirDrop, and tap your phone. It shows up under its
   model name, such as "Pixel 8 Pro".
3. Tap **Accept** on the phone, in the app or in the notification.

The phone stays ready for more files until you tap **Stop receiving**. Photos are saved in
Pictures/DongleDrop, videos in Movies/DongleDrop, and everything else in Download/DongleDrop.

**From Quick Settings.** Choose **Add to Quick Settings** in the app's menu to get a switch for
receiving next to those for Wi-Fi and Bluetooth. A tap turns receiving on or off, and a long press
opens the app.

## Sending

![Two screens: "Choose a device" with an iPad and an iPhone, and the progress of a file being sent](docs/sending.png)

1. On the Apple device, set AirDrop to **Everyone for 10 Minutes**. It is in Settings, General,
   AirDrop, and in Control Center. Keep the screen on.
2. On the phone, tap **Send** and choose the files. You can also share them to DongleDrop from
   another app.
3. Tap the device when it shows up, and accept the files on it.

## Good to know

- Transfers go on with the app in the background and the phone locked.
- A 2.3 GB video took about a minute and a half to receive and three minutes to send, with the
  devices next to each other. Distance makes it slower.
- One file can be up to 8.5 GB when you send it. That is a limit of AirDrop's file format.
- Links and text can't be sent yet, only files.

## If something doesn't work

| What you see | What to try |
|---|---|
| "Plug in the USB Wi-Fi adapter to start", though it is plugged in | Unplug it and plug it back in, and tap OK if Android asks. Check that it is [one of these models](#what-you-need). |
| The Apple device doesn't show up when you send | Set AirDrop to Everyone for 10 Minutes again, as the time may be over. Keep its screen on, and Bluetooth on at both ends. Version 1.0.0 misses some iPhones, so update if you still have it. If that doesn't help, try **Also look on channel 6** in the app's Settings. |
| Your phone doesn't show up on the Apple device | Check that DongleDrop says "Ready to receive". |
| A transfer is slow or stops | Bring the two devices closer together. |

If that doesn't help, open an [issue](../../issues). The app's log, under **Test tools and log** in
its menu, says what happened. Look through it before you post it: it has the names of files and of
nearby devices in it.

## Privacy and security

- Files go straight from one device to the other, encrypted. DongleDrop has no server and no account,
  and collects nothing. It has Android's internet permission because its own parts talk to each other
  over the phone's internal network, which Android counts as internet access.
- Nothing is received until you accept it.
- A device can give itself any name, so accept only what you expect. DongleDrop remembers the devices
  you accept, by their name and the Apple account they prove, and warns you when a different one uses
  the same name. It can't tell you whose device it is the first time, or warn about a name that only
  looks alike. It keeps fingerprints of the name and the account, on the phone only, and **Settings**
  in the app's menu has a button to forget them.
- A device that keeps asking is ignored for a few minutes, though one that changes its address can
  get around that.
- The same goes for the device you send to: the connection is encrypted, but DongleDrop can't yet
  check who is on the other end, so in Everyone mode someone nearby could pose as it or sit between
  the two. Send to a device you can see is the right one, and prefer a quiet place over a crowd.
- Data from other devices is treated as hostile: it is checked against strict limits, files can't be
  written outside their folder, and a transfer ends before it fills the phone's storage.
- Other apps on the phone can't answer a request for you, read a file before it is saved, or have
  DongleDrop send its own private files.

To report a vulnerability, please use **Report a vulnerability** on the repository's Security tab
instead of a public issue.

## How it works

| Part | Where | Language |
|---|---|---|
| The app: screens, permissions, notifications, Bluetooth wake-up | `android/` | Java |
| The engine (`wirdrop-cli`): the AWDL link, TCP/IP and the AirDrop protocol | `crates/wirdrop/` | Rust |
| The adapter's driver (`usbfwd`), an ordinary program instead of a part of Android's kernel | `crates/radio/` | Rust |
| Libraries, with changes for DongleDrop | `vendor/` | Rust |

1. When you let the app use the adapter, Android gives it a direct connection to that USB device.
2. The app starts the engine and hands it this connection. The engine starts the driver, which loads
   the adapter's firmware and runs its radio.
3. The engine joins the AWDL network of the Apple devices nearby and speaks AirDrop with them. It and
   the driver pass Wi-Fi frames to each other inside the phone.
4. The app shows what the engine reports, asks you about each request, and moves received files to
   the phone's shared storage.

In `android/src`, `Engine` runs these programs, `TransferStatus` turns their output into what the
screens say, `TransferService` keeps a transfer going in the background, `Saver` files what was
received, and `ReceiveTile` is the switch in Quick Settings.

## Building

You need Linux, with:

- Rust 1.88 or later, and its Android target: `rustup target add aarch64-linux-android`
- a JDK, version 17 or later, and `zip`
- an Android NDK, r27 or later
- the Android SDK's build-tools, and the `android.jar` of a platform

```sh
export ANDROID_NDK=/path/to/android-ndk
export BUILD_TOOLS=/path/to/sdk/build-tools/37.0.0
export ANDROID_JAR=/path/to/sdk/platforms/android-37.2/android.jar
sh android/build.sh
```

The app is then in `android/out/dongledrop.apk`. These versions are known to work: Rust 1.97.0,
JDK 21, NDK r29, build-tools 37.0.0 and the platform `android-37.2`.

The first build also makes a signing key, `android/out/dongledrop.keystore`. Android installs an
update only if it is signed with the same key as the app it replaces, so an app you built can't update
one from the releases, or the other way round. If you give your build to others, keep the key safe and
private.

## Tests

```sh
cargo test -p wirdrop
cargo test -p wirdrop-radio
cargo test --manifest-path vendor/owly-awdl/Cargo.toml --features driver
cargo test --manifest-path vendor/owly-airdrop/Cargo.toml --features tokio --lib --test hostile
cargo test --manifest-path vendor/smoltcp/Cargo.toml --lib
sh android/test/run.sh
```

`android/test/run.sh` tests the Android app on the computer, without a phone. It needs Maven and
JDK 21, and `BUILD_TOOLS` and `ANDROID_JAR` as above. It also draws every screen into
`android/out/screens`. One test of `wirdrop`, `loopback`, needs a computer with IPv6.

Two more are run by hand:

```sh
# A transfer of more than 4 GB. It writes 10 GB.
cargo test --release -p wirdrop --test transfer -- --ignored

# Security checks on a phone that has the app, over adb. They change nothing on it.
sh android/test/phone.sh
```

## Credits

DongleDrop is based on [WirDrop](https://github.com/JungyoKim/WirDrop), AirDrop for Windows by
JungyoKim, and on [owly](https://github.com/t4t5/owly), smoltcp, tokio-smoltcp and the Linux drivers
for Realtek adapters. [NOTICE.md](NOTICE.md) lists them all with their licences. DongleDrop itself is
under the [MIT licence](LICENSE).

DongleDrop isn't affiliated with Apple, Google, Realtek or TP-Link. AirDrop is a trademark of
Apple Inc.
