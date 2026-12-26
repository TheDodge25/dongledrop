# owly-awdl (vendored)

The AWDL node of [owly](https://github.com/t4t5/owly) v0.4.0 (commit
`2e9b2b0228432d5e402a9c90a031b419960d0bd1`), MIT, see `LICENSE`. The original overview is in
`UPSTREAM-README.md`.

This copy carries changes for DongleDrop's radio, under the same license:

- received frames carry a host timestamp (`Input::FrameAt`, `driver::Received::received_at`); the
  driver services due timers before traffic, polls both directions fairly, bounds its retry
  queues, and joins its thread when dropped;
- `Config` settings for A-MSDU, accepting a peer's Block Ack session (with A-MSDU and a window),
  VHT capabilities, the country code and an infrastructure channel;
- Block Ack as the originator (`Config::tx_addba`): an ADDBA request when bulk traffic starts,
  ADDBA response and DELBA handling, single packets as QoS data, and their counters in the
  driver's STATS line;
- `Config::roam` and `Config::far_hop_us`: a radio with a fixed channel moves to the 80 MHz where a
  peer spends most of its slots while a bulk transfer runs with it, and back afterwards;
- `tests/hostile.rs`: frames changed at random, and a flood of made-up peers.

Test with `cargo test --manifest-path vendor/owly-awdl/Cargo.toml --features driver`.
