# owly-airdrop (vendored)

The AirDrop protocol of [owly](https://github.com/t4t5/owly) v0.4.0 (commit
`2e9b2b0228432d5e402a9c90a031b419960d0bd1`), MIT, see `LICENSE`. The original overview is in
`UPSTREAM-README.md`.

This copy carries changes for Windows and current iPhones, under the same license:

- validated compression and HTTP completion before files are published, bounded upload
  progress, cancellable archive preparation, Windows no-replace publication with rollback, and
  an Apple ID identity (validation record, TLS chain, BLE hashes);
- several files from an iPhone: iOS wraps each item in a temporary folder
  (`./NSIRD_AirDrop_*/IMG_0001.PNG`); the receiver accepts such paths when the leaf is the
  offered name and saves the file under that name;
- the receiver driver ends a DVZip upload at the archive's end when iOS leaves the connection
  open without the last chunk (`Config::allow_dvzip_archive_boundary`, `tests/dvzip_boundary.rs`),
  logs each upload's compression, and reports an upload that stops as `Failed`;
- Android (`usernet` feature): the receiver, the sender and mDNS run over a TCP/IP stack inside the
  process (`src/driver/net.rs`, `tests/usernet.rs`);
- a sender takes files already open, without copying them first, and gives the real `TotalBytes`,
  so an iPad shows the progress; a receiver waits for the sender to close the connection;
- a send's progress leaves out what the receiver hasn't acknowledged yet;
- an upload ends before it fills the storage (`Options::keep_free`);
- the TLS key is made with ring, not p256;
- `tests/hostile.rs`: requests, archives and mDNS messages changed at random or made to do harm.

Test with `cargo test --manifest-path vendor/owly-airdrop/Cargo.toml --lib --test dvzip_boundary --test vectors`.
