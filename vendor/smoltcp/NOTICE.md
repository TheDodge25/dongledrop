# smoltcp, vendored

From smoltcp 0.14.0 on crates.io (https://github.com/smoltcp-rs/smoltcp), by whitequark and the
smoltcp contributors, under the 0BSD licence (LICENSE-0BSD.txt). The workspace's Cargo.toml puts
it in place of the crates.io release with `[patch.crates-io]`. The `.github` folder is left out.

Changes for DongleDrop's Android app, where AirDrop runs over this stack inside the app and the
link (AWDL, through a USB Wi-Fi adapter) loses a few segments of a big window now and then. All of
them are in `src/socket/tcp.rs` and marked "WirDrop".

## Why

Sending a 20 MB video to an iPad took 6.4 s, with three pauses of about 1.3 s. Each pause was:

1. three duplicate ACKs, and a fast retransmit of the first missing segment only;
2. the ACK for it, a partial ACK, because a later segment was missing too;
3. nothing more to send, as the whole 1 MB send buffer was waiting on that ACK, so no more
   duplicate ACKs, and a one-second wait for the retransmission timeout;
4. a resend of everything from the second hole on (756 segments), though the iPad had said with
   SACK that it held almost all of it.

## What changed

- **SACK loss recovery** (RFC 2018, RFC 6675, simplified). A scoreboard keeps the ranges the
  peer reports holding above SND.UNA. Loss recovery starts on three duplicate ACKs, or when the
  scoreboard shows a segment lost by RFC 6675's IsLost test (three ranges, or more than two
  segments, reported above it). In recovery, every hole that IsLost calls gone is resent once,
  straight away, while new data goes on. Recovery ends when SND.UNA reaches the highest sequence
  number sent when it began.
- **Partial ACKs** (RFC 6582, NewReno). In recovery, an ACK that moves SND.UNA to a segment not
  resent yet resends it at once, which also helps a peer without SACK.
- **Duplicate ACKs with SACK blocks count** even when the window changed, as it does while the
  peer holds out-of-order data. smoltcp skipped them as window updates.
- **The resend after a retransmission timeout skips what the peer SACKed.** A second timeout in
  a row with SND.UNA stuck clears the scoreboard, in case the peer dropped data it had reported.
  No fast recovery starts until SND.UNA passes what was sent before the timeout (RFC 6675 5.1).
- **Karn's rule** for the new resends: no round-trip sample across one.
- **The retransmission timeout's floor is 300 ms**, not 1 s: Linux uses 200 ms, plus room for an
  AWDL peer's 100-200 ms away from the channel.
- **The retransmission timeout's ceiling is 2 s**, not 60 s: a stalled upload to an iPad that
  stayed in range waited 10 s, then 19 s, between resends until the send timed out.
- `ack_all` counts what was sent before a timeout rewound the resend, so the retransmission timer
  doesn't stop while that data is still unacknowledged.
- `reset()` clears the duplicate ACK count and a pending fast retransmit, besides the new state.

Seven new unit tests cover these (`test_sack_*`, `test_partial_ack_*`, `test_timeout_*`,
`test_second_timeout_*`, `test_rto_floor_is_300_ms`). All 680 library tests pass.

The network simulation (`cargo test --release --features _netsim --test netsim`) now records
higher throughput at every loss rate and buffer size, with zero loss unchanged. For example, with
a 32 KB buffer and 100 ms round trips, in bytes per second:

| loss | 0.1% | 1% | 5% | 10% |
|---|---|---|---|---|
| 0.14.0 | 314,780 | 219,671 | 76,626 | 37,775 |
| this copy | 316,679 | 269,281 | 161,055 | 117,108 |

Its snapshots in `tests/snapshots` hold the new numbers.

`rustfmt.toml` is empty here so that this copy keeps rustfmt's defaults, as upstream does, and
not the workspace's 150-column width.
