# What DongleDrop is built from

The repository's own code is under the MIT licence ([LICENSE](LICENSE)). It includes and builds on:

| Project | Used for | Where | Licence |
|---|---|---|---|
| [WirDrop](https://github.com/JungyoKim/WirDrop) by JungyoKim | the engine and the adapter driver | `crates/` | MIT, [LICENSE](LICENSE) |
| Linux [rtw88 and rtw89](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/tree/drivers/net/wireless/realtek), Realtek Corporation | the adapter's bring-up, tables and registers | `crates/radio/` | BSD-3-Clause, [crates/radio/NOTICE.md](crates/radio/NOTICE.md) |
| Realtek firmware, from linux-firmware | runs on the adapter; unmodified | `crates/radio/firmware/` | redistributable binary, [LICENCE.rtlwifi_firmware.txt](crates/radio/firmware/LICENCE.rtlwifi_firmware.txt) |
| [owly](https://github.com/t4t5/owly) | the AWDL node and the AirDrop protocol | `vendor/owly-awdl/`, `vendor/owly-airdrop/` | MIT, `LICENSE` in each |
| [smoltcp](https://github.com/smoltcp-rs/smoltcp) | TCP/IP inside the app | `vendor/smoltcp/` | 0BSD, [LICENSE-0BSD.txt](vendor/smoltcp/LICENSE-0BSD.txt) |
| [tokio-smoltcp](https://github.com/spacemeowx2/tokio-smoltcp) | smoltcp with async sockets | `vendor/tokio-smoltcp/` | MIT, [NOTICE.md](vendor/tokio-smoltcp/NOTICE.md) |

What was changed in each vendored library is in its `README.md` or `NOTICE.md`. The other Rust
libraries come from crates.io under their own licences; `Cargo.lock` lists them.

Anyone who passes on the app itself must pass on these notices with it (the BSD-3-Clause and
firmware licences ask for it in binary form too). `android/licences.sh` puts them all in the app,
which shows them under Version and licences in its menu.
