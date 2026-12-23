//! hopbench: times channel hops on an RTL8822BU. Receive only: nothing is sent.
//!
//!     hopbench [--channels 44,149] [--bw 80] [--hops 400] [--dwell-ms 50]
//!              [--mode all|both|none|full,fast,lean,lean+xtal+igi+rxpsel+cck] [--prewake-ms N]
//!              [--interleave] [--spin] [--dump] [--eco] [--no-rx]
//!
//! full: Rtl8822b::set_channel per hop, as WirDrop changes channel today.
//! fast: only the register writes that differ between the channels, toggles kept (hop::plan).
//! lean: only the end state of the registers that change, toggles dropped (hop::plan_lean).
//! lean+xtal, lean+igi, lean+rxpsel, lean+cck (and combinations): lean, but replaying that
//! set_channel toggle in full (hop::Keep), to find which ones reception needs.
//! all (the default) runs full, fast and lean; both is full and fast. --spin busy-waits through
//! each dwell instead of sleeping, to see what waking from idle costs. --prewake-ms N reads a
//! register N ms before each hop, to wake the USB link ahead of a hop whose time is known.
//!
//! For each mode it prints p50/p95/max of the hop time, USB control transfers per hop, how many
//! hops landed (RF 0x18 on path A reads back as the target channel's word, checked after the
//! timed part), and the frames heard on each channel after its hops, all frames and AWDL frames
//! (to or from the AWDL BSSID) apart. A channel that never hears frames while others do suggests
//! the hop didn't take. For fast and lean it also prints the p50 time of each write in the plan.
//! --dump prints each fast and lean plan. At the end it lists the AWDL senders heard, by channel.
//!
//! Without --interleave each mode makes its hops in one block, so the modes see the air at
//! different times. With it the modes take turns, each making one hop to every channel, so a
//! change in traffic falls on all of them alike; give a full mode as a control.
//!
//! Before the hops it times single USB control transfers (register reads back to back and after
//! an idle dwell, and register writes of an unchanged value) and, at 80 MHz, WirDrop's
//! same-block primary-channel move (Rtl8822b::set_primary, as usbfwd follows a peer within 80 MHz).
//! Like usbfwd it opts out of Windows power throttling (EcoQoS) and runs at high priority; --eco
//! skips that, for comparison. --no-rx runs without the receive thread.
//!
//!     USBFWD_VID / USBFWD_PID   adapter (default 2357:012e, TP-Link Archer T3U Nano)
//!
//! Linux and Android: the same, over usbfs. On Android, with no root, the device must come from an
//! app that holds USB permission: `--fd N` (or a bare trailing number, as termux-usb -e passes it)
//! uses that file descriptor. HOPBENCH_ARGS adds options when the caller can't pass them.

use std::collections::BTreeMap;
use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use wirdrop_radio::radio::AWDL_BSSID;
use wirdrop_radio::rtl8822b::hop::{self, ChannelWrites};
use wirdrop_radio::rtl8822b::phy::Channel;
use wirdrop_radio::{Config, Radio, UsbId};

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_level(false)
        .without_time()
        .with_ansi(false)
        .init();
    if let Err(e) = run() {
        eprintln!("hopbench: {e}");
        std::process::exit(1);
    }
}

struct Args {
    channels: Vec<u8>,
    bw: u16,
    hops: usize,
    dwell: Duration,
    modes: Vec<Mode>,
    prewake: Duration,
    spin: bool,
    interleave: bool,
    dump: bool,
    eco: bool,
    rx: bool,
    fd: Option<i32>,
}

fn parse_args() -> io::Result<Args> {
    let bad = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
    let mut a = Args {
        channels: vec![44, 149],
        bw: 80,
        hops: 400,
        dwell: Duration::from_millis(50),
        modes: Mode::list("all").unwrap(),
        prewake: Duration::ZERO,
        spin: false,
        interleave: false,
        dump: false,
        eco: false,
        rx: true,
        fd: None,
    };
    let extra: Vec<String> = std::env::var("HOPBENCH_ARGS")
        .map(|v| v.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    let mut it = std::env::args().skip(1).chain(extra);
    while let Some(k) = it.next() {
        match k.as_str() {
            "--dump" => {
                a.dump = true;
                continue;
            }
            "--eco" => {
                a.eco = true;
                continue;
            }
            "--spin" => {
                a.spin = true;
                continue;
            }
            "--interleave" => {
                a.interleave = true;
                continue;
            }
            "--no-rx" => {
                a.rx = false;
                continue;
            }
            n if n.parse::<i32>().is_ok() => {
                a.fd = n.parse().ok();
                continue;
            }
            _ => {}
        }
        let v = it.next().ok_or_else(|| bad(format!("{k} needs a value")))?;
        match k.as_str() {
            "--channels" => {
                a.channels = v
                    .split(',')
                    .map(|c| c.trim().parse::<u8>().map_err(|_| bad(format!("bad channel {c}"))))
                    .collect::<io::Result<_>>()?
            }
            "--fd" => a.fd = Some(v.parse().map_err(|_| bad(format!("bad --fd {v}")))?),
            "--bw" => a.bw = v.parse().map_err(|_| bad(format!("bad --bw {v}")))?,
            "--hops" => a.hops = v.parse().map_err(|_| bad(format!("bad --hops {v}")))?,
            "--dwell-ms" => a.dwell = Duration::from_millis(v.parse().map_err(|_| bad(format!("bad --dwell-ms {v}")))?),
            "--mode" => a.modes = Mode::list(&v).ok_or_else(|| bad(format!("bad --mode {v}")))?,
            "--prewake-ms" => a.prewake = Duration::from_millis(v.parse().map_err(|_| bad(format!("bad --prewake-ms {v}")))?),
            _ => return Err(bad(format!("unknown option {k}"))),
        }
    }
    if a.channels.len() < 2 || a.channels.iter().any(|&c| c <= 14) {
        return Err(bad("give two or more 5 GHz channels".into()));
    }
    Ok(a)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Full,
    Fast,
    Lean,
}

#[derive(Clone)]
struct Mode {
    name: String,
    kind: Kind,
    keep: Vec<hop::Keep>,
}

impl Mode {
    fn parse(s: &str) -> Option<Mode> {
        let mut parts = s.split('+');
        let kind = match parts.next()? {
            "full" => Kind::Full,
            "fast" => Kind::Fast,
            "lean" => Kind::Lean,
            _ => return None,
        };
        let keep = parts.map(hop::Keep::parse).collect::<Option<Vec<_>>>()?;
        if kind != Kind::Lean && !keep.is_empty() {
            return None;
        }
        Some(Mode {
            name: s.to_string(),
            kind,
            keep,
        })
    }

    fn list(s: &str) -> Option<Vec<Mode>> {
        match s {
            "all" => Mode::list("full,fast,lean"),
            "both" => Mode::list("full,fast"),
            "none" => Some(Vec::new()),
            _ => s.split(',').map(Mode::parse).collect(),
        }
    }
}

/// Sleeps, or with --spin busy-waits, for `d`.
fn dwell(d: Duration, spin: bool) {
    if spin {
        let end = Instant::now() + d;
        while Instant::now() < end {
            std::hint::spin_loop();
        }
    } else {
        std::thread::sleep(d);
    }
}

fn env_hex(k: &str) -> Option<u16> {
    let v = std::env::var(k).ok()?;
    u16::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
}

/// One hop's result.
struct Hop {
    us: u64,
    ops: u64,
    landed: bool,
}

fn run() -> io::Result<()> {
    // Sleep in 1 ms steps rather than Windows' default 15.6 ms tick, as usbfwd does.
    #[cfg(windows)]
    // SAFETY: a plain call.
    unsafe {
        windows::Win32::Media::timeBeginPeriod(1)
    };
    let args = parse_args()?;
    #[cfg(windows)]
    if !args.eco {
        full_speed();
    }
    #[cfg(not(windows))]
    if let Some(fd) = args.fd {
        wirdrop_radio::usb::use_fd(fd);
    }
    let usb = UsbId {
        vid: env_hex("USBFWD_VID").unwrap_or(UsbId::T3U_NANO.vid),
        pid: env_hex("USBFWD_PID").unwrap_or(UsbId::T3U_NANO.pid),
    };
    let cfg = Config {
        usb,
        channel: args.channels[0],
        bw_mhz: args.bw,
        ..Config::default()
    };
    let radio = Radio::open(cfg)?;
    let chip = radio.rtw88().ok_or_else(|| io::Error::other("hopbench supports the RTL8822BU only"))?;
    let chans: Vec<Channel> = args.channels.iter().map(|&c| Channel::new(c, args.bw)).collect();
    println!(
        "adapter {} {:04x}:{:04x}, channels {:?} at {} MHz (centres {:?}), {} hops per mode, dwell {} ms, prewake {} ms, {}",
        radio.name(),
        usb.vid,
        usb.pid,
        args.channels,
        args.bw,
        chans.iter().map(|c| c.center).collect::<Vec<_>>(),
        args.hops,
        args.dwell.as_millis(),
        args.prewake.as_millis(),
        if args.spin { "spin" } else { "sleep" }
    );

    // Frames heard, by slot: the mode that made the last hop and the channel it went to
    // (mode * channels + channel). The last slot takes frames that arrive outside the hop test
    // or during a hop. AWDL frames are also counted on their own, and by sender and channel.
    let n = chans.len();
    let hop_slot = args.modes.len() * n;
    let cur = AtomicUsize::new(hop_slot);
    let heard: Vec<AtomicU64> = (0..=hop_slot).map(|_| AtomicU64::new(0)).collect();
    let awdl: Vec<AtomicU64> = (0..=hop_slot).map(|_| AtomicU64::new(0)).collect();
    let senders: Mutex<BTreeMap<[u8; 6], Vec<u64>>> = Mutex::new(BTreeMap::new());
    let stop = AtomicBool::new(false);

    std::thread::scope(|s| -> io::Result<()> {
        s.spawn(|| {
            if !args.rx {
                return;
            }
            let mut rx = match radio.receiver(8) {
                Ok(rx) => rx,
                Err(e) => {
                    eprintln!("receiver: {e}");
                    return;
                }
            };
            while !stop.load(Relaxed) {
                let r = rx.next_timeout(Duration::from_millis(100), |buf| {
                    radio.parse(buf, |f| {
                        if !f.crc_err && f.data.len() >= 10 {
                            let slot = cur.load(Relaxed);
                            heard[slot].fetch_add(1, Relaxed);
                            if let Some(ta) = awdl_sender(f.data) {
                                awdl[slot].fetch_add(1, Relaxed);
                                if slot != hop_slot {
                                    senders.lock().unwrap().entry(ta).or_insert_with(|| vec![0; n])[slot % n] += 1;
                                }
                            }
                        }
                    })
                });
                if let Err(e) = r {
                    if !stop.load(Relaxed) {
                        eprintln!("receive: {e}");
                    }
                    return;
                }
            }
        });

        let result = (|| -> io::Result<()> {
            // Records, one per channel; this also leaves the radio on the last channel.
            let recs: Vec<ChannelWrites> = chans.iter().map(|&c| chip.record_channel(c)).collect::<io::Result<_>>()?;
            for r in &recs {
                println!(
                    "channel {} (centre {}): set_channel makes {} register writes, RF 0x18 = {:05x}",
                    r.chan.primary,
                    r.chan.center,
                    r.writes.len(),
                    r.rf18().unwrap_or(0)
                );
            }
            let mut at = recs.len() - 1;

            // Single control transfers: a harmless baseband register read.
            let mut xfer = Vec::with_capacity(200);
            for _ in 0..200 {
                let t = Instant::now();
                chip.regs.r32(0x0808)?;
                xfer.push(t.elapsed().as_micros() as u64);
            }
            print_times("usb register read", &mut xfer, None);

            // The same read after idling for a dwell, as the first transfer of a hop does.
            let mut idle = Vec::with_capacity(50);
            for _ in 0..50 {
                dwell(args.dwell, args.spin);
                let t = Instant::now();
                chip.regs.r32(0x0808)?;
                idle.push(t.elapsed().as_micros() as u64);
            }
            print_times(&format!("usb register read after a {} ms dwell", args.dwell.as_millis()), &mut idle, None);

            // Writes: REG_DATA_SC (0x0483) written back with the value it already holds.
            let sc = chip.regs.r8(0x0483)?;
            let mut wr = Vec::with_capacity(200);
            for _ in 0..200 {
                let t = Instant::now();
                chip.regs.w8(0x0483, sc)?;
                wr.push(t.elapsed().as_micros() as u64);
            }
            print_times("usb register write (unchanged value)", &mut wr, None);

            // WirDrop's same-block move, between the last channel and its neighbour in the block.
            let home = recs[at].chan;
            if args.bw == 80 {
                let other = [home.primary + 4, home.primary.wrapping_sub(4)]
                    .into_iter()
                    .map(|p| Channel::new(p, 80))
                    .find(|c| c.center == home.center && c.primary != home.primary);
                if let Some(other) = other {
                    let mut prim = Vec::with_capacity(100);
                    let ops0 = chip.regs.usb.ops();
                    for i in 0..100 {
                        let c = if i % 2 == 0 { other } else { home };
                        let t = Instant::now();
                        chip.set_primary(c)?;
                        prim.push(t.elapsed().as_micros() as u64);
                        dwell(Duration::from_millis(5), args.spin);
                    }
                    let ops = (chip.regs.usb.ops() - ops0) as f64 / 100.0;
                    print_times(
                        &format!("primary move {}<->{} (set_primary)", home.primary, other.primary),
                        &mut prim,
                        Some(ops),
                    );
                    chip.set_primary(home)?;
                }
            }

            let landed = |i: usize| -> bool {
                match (recs[i].rf18(), chip.regs.rf_read(0, 0x18, 0xfffff)) {
                    (Some(want), Ok(got)) => want == got,
                    _ => false,
                }
            };

            let n = recs.len();
            let mut runs: Vec<Run> = args
                .modes
                .iter()
                .map(|mode| {
                    let plans: Vec<Vec<Vec<hop::Write>>> = (0..n)
                        .map(|i| {
                            (0..n)
                                .map(|j| match mode.kind {
                                    Kind::Lean => hop::plan_keeping(&recs[i], &recs[j], &mode.keep),
                                    _ => hop::plan(&recs[i], &recs[j]),
                                })
                                .collect()
                        })
                        .collect();
                    let per = plans.iter().map(|row| row.iter().map(|p| vec![Vec::new(); p.len()]).collect()).collect();
                    Run {
                        mode,
                        plans,
                        per,
                        hops: Vec::with_capacity(args.hops),
                        errors: 0,
                    }
                })
                .collect();
            for run in &runs {
                if run.mode.kind == Kind::Full {
                    continue;
                }
                let name = &run.mode.name;
                for i in 0..n {
                    for j in 0..n {
                        if i == j {
                            continue;
                        }
                        let plan = &run.plans[i][j];
                        println!(
                            "{name} plan {} -> {}: {} writes (set_channel: {})",
                            recs[i].chan.primary,
                            recs[j].chan.primary,
                            plan.len(),
                            recs[j].writes.len()
                        );
                        if args.dump {
                            for (a, v, len) in plan {
                                println!("    w{} 0x{a:04x} = 0x{v:08x}", len * 8);
                            }
                        }
                    }
                }
            }

            // Which mode makes each hop: in blocks of `hops` per mode, or with --interleave, the
            // modes take turns, each making one hop to every channel, so they share the same air.
            let schedule: Vec<usize> = if args.interleave {
                (0..args.hops.div_ceil(n))
                    .flat_map(|_| (0..runs.len()).flat_map(|m| std::iter::repeat_n(m, n)))
                    .collect()
            } else {
                (0..runs.len()).flat_map(|m| std::iter::repeat_n(m, args.hops)).collect()
            };
            let prewake = args.prewake.min(args.dwell);
            for &m in &schedule {
                let run = &mut runs[m];
                let to = (at + 1) % n;
                if !prewake.is_zero() {
                    chip.regs.r32(0x0808)?;
                    dwell(prewake, args.spin);
                }
                cur.store(hop_slot, Relaxed);
                let mut times = Vec::new();
                let ops0 = chip.regs.usb.ops();
                let t = Instant::now();
                let r = match run.mode.kind {
                    Kind::Full => chip.set_channel(recs[to].chan),
                    _ => chip.apply_hop_timed(&run.plans[at][to], Some(&mut times)),
                };
                let us = t.elapsed().as_micros() as u64;
                let ops = chip.regs.usb.ops() - ops0;
                if let Err(e) = r {
                    run.errors += 1;
                    if run.errors <= 3 {
                        eprintln!("{} hop to {}: {e}", run.mode.name, recs[to].chan.primary);
                    }
                    continue;
                }
                for (k, t) in times.into_iter().enumerate() {
                    run.per[at][to][k].push(t);
                }
                at = to;
                cur.store(m * n + at, Relaxed);
                let ok = landed(at);
                run.hops.push(Hop { us, ops, landed: ok });
                dwell(args.dwell - prewake, args.spin);
            }
            cur.store(hop_slot, Relaxed);

            for (m, run) in runs.iter().enumerate() {
                report(run, &recs, &heard[m * n..(m + 1) * n], &awdl[m * n..(m + 1) * n]);
            }
            println!(
                "during hops (not counted above): {} frames, {} AWDL",
                heard[hop_slot].load(Relaxed),
                awdl[hop_slot].load(Relaxed)
            );
            let senders = senders.lock().unwrap();
            if senders.is_empty() {
                println!("AWDL senders heard: none");
            }
            for (ta, by) in senders.iter() {
                let counts: Vec<String> = recs.iter().zip(by).map(|(r, c)| format!("{}: {c}", r.chan.primary)).collect();
                println!("AWDL sender ..:{:02x}:{:02x}:{:02x}: frames {}", ta[3], ta[4], ta[5], counts.join(", "));
            }
            Ok(())
        })();
        stop.store(true, Relaxed);
        radio.abort_rx();
        result
    })?;
    radio.close();
    Ok(())
}

/// One mode's plans and results.
struct Run<'m> {
    mode: &'m Mode,
    /// Plan from channel i to channel j (empty for full).
    plans: Vec<Vec<Vec<hop::Write>>>,
    /// Time of each write of plans[i][j], in µs, one list per position in the plan.
    per: Vec<Vec<Vec<Vec<u64>>>>,
    hops: Vec<Hop>,
    errors: u32,
}

/// The transmitter address of an AWDL frame (sent to or from the AWDL BSSID), or None.
fn awdl_sender(d: &[u8]) -> Option<[u8; 6]> {
    if d.len() < 24 || d[16..22] != AWDL_BSSID {
        return None;
    }
    d[10..16].try_into().ok()
}

fn p50(us: &mut [u64]) -> f64 {
    us.sort_unstable();
    us[(us.len() - 1) / 2] as f64 / 1000.0
}

fn report(run: &Run, recs: &[ChannelWrites], heard: &[AtomicU64], awdl: &[AtomicU64]) {
    let name = &run.mode.name;
    let (hops, errors) = (&run.hops, run.errors);
    if hops.is_empty() {
        println!("{name}: no hops completed ({errors} errors)");
        return;
    }
    let mut us: Vec<u64> = hops.iter().map(|h| h.us).collect();
    us.sort_unstable();
    let at = |q: usize| us[(us.len() - 1) * q / 100];
    let ops = hops.iter().map(|h| h.ops).sum::<u64>() as f64 / hops.len() as f64;
    let landed = hops.iter().filter(|h| h.landed).count();
    let count = |c: &[AtomicU64]| -> String {
        recs.iter()
            .zip(c)
            .map(|(r, h)| format!("{}: {}", r.chan.primary, h.load(Relaxed)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "{name}: {} hops, p50 {:.2} ms, p95 {:.2} ms, max {:.2} ms, mean {:.1} USB transfers per hop, landed {landed}/{}, errors {errors} | frames heard {} | AWDL frames {}",
        hops.len(),
        at(50) as f64 / 1000.0,
        at(95) as f64 / 1000.0,
        us[us.len() - 1] as f64 / 1000.0,
        ops,
        hops.len(),
        count(heard),
        count(awdl)
    );
    for (i, row) in run.plans.iter().enumerate() {
        for (j, plan) in row.iter().enumerate() {
            if i == j || plan.is_empty() || run.per[i][j].iter().all(Vec::is_empty) {
                continue;
            }
            let parts: Vec<String> = plan
                .iter()
                .zip(&run.per[i][j])
                .map(|((a, ..), t)| {
                    let mut t = t.clone();
                    if t.is_empty() {
                        format!("{a:04x} -")
                    } else {
                        format!("{a:04x} {:.2}", p50(&mut t))
                    }
                })
                .collect();
            println!(
                "    {name} {} -> {} write times p50 (ms): {}",
                recs[i].chan.primary,
                recs[j].chan.primary,
                parts.join(", ")
            );
        }
    }
}

fn print_times(name: &str, us: &mut [u64], ops: Option<f64>) {
    if us.is_empty() {
        return;
    }
    us.sort_unstable();
    let at = |q: usize| us[(us.len() - 1) * q / 100];
    println!(
        "{name}: {} samples, p50 {:.3} ms, p95 {:.3} ms, max {:.3} ms{}",
        us.len(),
        at(50) as f64 / 1000.0,
        at(95) as f64 / 1000.0,
        us[us.len() - 1] as f64 / 1000.0,
        ops.map(|o| format!(", {o:.1} USB transfers each")).unwrap_or_default()
    );
}

/// As usbfwd: out of Windows power throttling (EcoQoS), timer resolution kept, high priority.
#[cfg(windows)]
fn full_speed() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, HIGH_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetPriorityClass,
        SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: our own process's pseudo handle and a struct of the size passed.
    if let Err(e) = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const PROCESS_POWER_THROTTLING_STATE as *const _,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
    } {
        eprintln!("power throttling: {e}");
    }
    // SAFETY: our own process's pseudo handle.
    if let Err(e) = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) } {
        eprintln!("priority: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn awdl_sender_reads_the_transmitter_of_awdl_frames_only() {
        let mut f = [0u8; 30];
        f[0] = 0xd0; // action
        f[4..10].copy_from_slice(&[0xff; 6]);
        f[10..16].copy_from_slice(&[0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        f[16..22].copy_from_slice(&AWDL_BSSID);
        assert_eq!(awdl_sender(&f), Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]));
        f[21] ^= 1;
        assert_eq!(awdl_sender(&f), None);
        assert_eq!(awdl_sender(&f[..20]), None);
    }
}
