// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use anyhow::{anyhow, Result};
use clap::Parser;
use dlpi::{sys::dlpi_recvinfo_t, DlpiHandle};
use libloading::os::unix::{Library, Symbol, RTLD_NOW};
use slog::{debug, error, info, warn, Drain, Logger};
use softnpu::p4rs::{packet_in, packet_out, Pipeline};
use softnpu_client::cli::get_styles;
use softnpu_client::config::{Config, Port};
use std::fs::read_to_string;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::net::UnixDatagram;

// Ethernet header, which the sidecar header is inserted after.
const ETH_HDR_LEN: usize = 14;
// Sidecar header added to frames from the scrimlet.
const SIDECAR_HDR_LEN: usize = 24;
// Receive and frame buffers are the port MTU plus this much: an Ethernet
// header, an 802.1Q tag and the sidecar header.
const L2_HEADROOM: usize = ETH_HDR_LEN + 4 + SIDECAR_HDR_LEN;

// Enough RX buffer space to hold ~100 jumbo frames.
const RX_BUFFER_SIZE: u32 = 0x120000;

#[derive(Clone)]
pub struct Switch {
    pub ports: Vec<SwitchPort>,
}

#[derive(Clone, Copy)]
pub struct SwitchPort {
    pub sidecar: DlpiHandle,
    pub scrimlet: DlpiHandle,
    pub mtu: usize,
}

impl Switch {
    fn new(ports: &Vec<Port>) -> Result<Switch> {
        Ok(Switch {
            ports: Self::init_ports(ports)?,
        })
    }

    fn init_ports(ports: &Vec<Port>) -> Result<Vec<SwitchPort>> {
        let mut result = Vec::new();
        for p in ports {
            let sidecar =
                Self::init_port(&p.sidecar).map_err(|e| {
                    anyhow!(
                        "initializing sidecar port {} failed: {}",
                        p.sidecar,
                        e,
                    )
                })?;
            let scrimlet = Self::init_port(&p.scrimlet).map_err(|e| {
                anyhow!(
                    "initializing scrimlet port {} failed: {}",
                    p.sidecar,
                    e,
                )
            })?;
            result.push(SwitchPort {
                sidecar,
                scrimlet,
                mtu: p.mtu,
            })
        }
        Ok(result)
    }

    fn init_port(devname: &str) -> Result<DlpiHandle> {
        let p = dlpi::open(devname, dlpi::sys::DLPI_RAW)?;
        set_rx_buffer_size(p, RX_BUFFER_SIZE)?;
        dlpi::bind(p, 0x86dd)?;
        dlpi::promisc_on(p, dlpi::sys::DL_PROMISC_MULTI)?;
        dlpi::promisc_on(p, dlpi::sys::DL_PROMISC_SAP)?;
        dlpi::promisc_on(p, dlpi::sys::DL_PROMISC_PHYS)?;
        dlpi::promisc_on(p, dlpi::sys::DL_PROMISC_RX_ONLY)?;
        Ok(p)
    }
}

#[repr(C)]
struct StrIoctl {
    ic_cmd: i32,
    ic_timout: i32,
    ic_len: i32,
    ic_dp: *mut libc::c_char,
}

fn strioc<T>(fd: i32, cmd: i32, arg: &mut T) -> std::io::Result<()> {
    #[cfg(target_os = "illumos")]
    let rq = libc::I_STR;
    #[cfg(not(target_os = "illumos"))]
    let rq = 0xdeadbeef;

    let mut si = StrIoctl {
        ic_cmd: cmd,
        ic_timout: -1,
        ic_len: std::mem::size_of::<T>() as i32,
        ic_dp: arg as *mut T as *mut libc::c_char,
    };
    if unsafe { libc::ioctl(fd, rq, &mut si as *mut StrIoctl) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

// STREAMS uses a high water mark as a backpressure mechanism. When we hit the
// high water mark, messages are dropped until we drain to the low water mark.
// This essentially makes the high water mark a receive buffer size.
//
// For DLPI the high water mark is not set and defaults to 5120 bytes, so we
// hit it at the first jumbo frame and start dropping packets whenever softnpu
// falls even slightly behind.
//
// The only way to influence this from outside the kernel is to push a
// passthrough bufmod STREAMS module, so that's what we do here. This mirrors
// the approach taken in propolis (oxidecomputer/propolis#1204).
fn set_rx_buffer_size(h: DlpiHandle, size: u32) -> std::io::Result<()> {
    // <sys/bufmod.h>
    const SBIOCSTIME: i32 = 0x4201; // ('B'<<8)|1
    const SBIOCSCHUNK: i32 = 0x4204; // ('B'<<8)|4
    const SBIOCSFLAGS: i32 = 0x4208; // ('B'<<8)|8
    const SB_NO_HEADER: u32 = 0x02;
    const SB_NO_PROTO_CVT: u32 = 0x04;
    const SB_NO_DROPS: u32 = 0x10;

    let fd = dlpi::fd(h)?;

    // bufmod calculates the high water mark as 4*chunk + 512, do the inverse
    // to get our target buffer size.
    let mut chunk: u32 = size.saturating_sub(512) / 4;
    // Put bufmod in passthrough mode.
    let mut flags: u32 = SB_NO_HEADER | SB_NO_PROTO_CVT | SB_NO_DROPS;
    // Disable chunking. This still keeps the water mark that was applied for
    // the supplied chunk size. Yes, this relies on implicit behavior.
    let mut zero = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };

    // Push the STREAMS module.
    #[cfg(target_os = "illumos")]
    let rq = libc::I_PUSH;
    #[cfg(not(target_os = "illumos"))]
    let rq = 0xdeadbeef;
    if unsafe { libc::ioctl(fd, rq, c"bufmod".as_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }

    // Apply the flags/chunk/time values described above.
    strioc(fd, SBIOCSFLAGS, &mut flags)?;
    strioc(fd, SBIOCSCHUNK, &mut chunk)?;
    strioc(fd, SBIOCSTIME, &mut zero)?;

    Ok(())
}

#[derive(Parser, Debug)]
#[command(version, about, long_about = None, styles = get_styles())]
struct Cli {
    /// soft-npu configuration file path
    config: String,

    /// UDS socket path
    #[arg(long, default_value = "/stuff")]
    uds_path: String,
}

fn load_program(
    path: &str,
    radix: u16,
) -> Result<(Library, Box<dyn Pipeline>)> {
    let lib = match unsafe { Library::open(Some(&path), RTLD_NOW) } {
        Ok(l) => l,
        Err(e) => return Err(anyhow!("failed to load p4 program: {}", e)),
    };
    let func: Symbol<unsafe extern "C" fn(u16) -> *mut dyn Pipeline> =
        match unsafe { lib.get(b"_main_pipeline_create") } {
            Ok(f) => f,
            Err(e) => {
                return Err(anyhow!(
                    "failed to load _main_pipeline_create func: {}",
                    e
                ))
            }
        };

    let boxpipe = unsafe { Box::from_raw(func(radix)) };
    Ok((lib, boxpipe))
}

fn init_logger() -> Logger {
    let decorator = slog_term::TermDecorator::new().build();
    let drain = slog_term::FullFormat::new(decorator).build().fuse();
    let drain = slog_envlogger::new(drain).fuse();
    let drain = slog_async::Async::new(drain)
        .chan_size(0x2000)
        .build()
        .fuse();
    slog::Logger::root(drain, slog::o!())
}

/// Read the next packet from a DLPI link.
///
/// `dlpi::recv_async` registers the link's fd with tokio and deregisters it
/// again for every packet, several system calls per packet. Under load that
/// is slow enough for the stream head to fill up and drop packets. Read any
/// packet that is already queued directly, and use `recv_async` only to wait
/// when the queue is empty.
async fn recv(
    h: DlpiHandle,
    src: &mut [u8],
    msg: &mut [u8],
    info: &mut dlpi_recvinfo_t,
) -> std::io::Result<usize> {
    // The direct read never waits, so give other tasks a turn now and then.
    tokio::task::consume_budget().await;
    match dlpi::recv(h, src, msg, 0, Some(&mut *info)) {
        Ok((_, n)) => return Ok(n),
        Err(e) if !is_timeout(&e) => return Err(e),
        Err(_) => {} // queue is empty
    }
    loop {
        match dlpi::recv_async(h, src, msg, Some(&mut *info)).await {
            Ok((_, n)) => return Ok(n),
            // Woken with nothing queued; wait again.
            Err(e) if is_timeout(&e) => continue,
            Err(e) => return Err(e),
        }
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    e.get_ref()
        .and_then(|e| e.downcast_ref::<dlpi::ResultCode>())
        .is_some_and(|rc| *rc == dlpi::ResultCode::ETimedout)
}

/// Most packets a port loop reads at once. The pipeline lock is taken once
/// per batch instead of once per packet.
const RX_BATCH: usize = 32;

/// Read a batch of packets from a DLPI link into `bufs`: wait for the first
/// one, then take whatever else is already queued without waiting. The
/// length of each packet read goes in `lens`.
async fn recv_batch(
    h: DlpiHandle,
    bufs: &mut [Vec<u8>],
    lens: &mut Vec<usize>,
    index: usize,
    log: &Logger,
) {
    lens.clear();
    let mut src = [0u8; dlpi::sys::DLPI_PHYSADDR_MAX];
    let mut recvinfo = dlpi_recvinfo_t::default();
    match recv(h, &mut src, &mut bufs[0][..], &mut recvinfo).await {
        Ok(n) => lens.push(n),
        Err(e) => {
            error!(log, "rx error at index {}: {}", index, e);
            return;
        }
    }
    for buf in bufs[1..].iter_mut() {
        match dlpi::recv(h, &mut src, &mut buf[..], 0, Some(&mut recvinfo)) {
            Ok((_, n)) => lens.push(n),
            Err(e) if is_timeout(&e) => break, // queue is empty
            Err(e) => {
                error!(log, "rx error at index {}: {}", index, e);
                break;
            }
        }
    }
}

async fn run_ingress_packet_handler(
    index: usize,
    switch: Switch,
    pipeline: &Mutex<Box<dyn Pipeline>>,
    log: Logger,
) {
    info!(log, "ingress packet handler is running for port {}", index);
    let dh = switch.ports[index].sidecar;
    let mtu = switch.ports[index].mtu + L2_HEADROOM;
    let mut bufs = vec![vec![0u8; mtu]; RX_BATCH];
    let mut lens = Vec::with_capacity(RX_BATCH);
    loop {
        recv_batch(dh, &mut bufs, &mut lens, index, &log).await;
        let mut pkts: Vec<packet_in<'_>> = bufs
            .iter()
            .zip(&lens)
            .map(|(msg, &n)| packet_in::new(&msg[..n]))
            .collect();
        handle_external_packets(index + 1, &mut pkts, &switch, pipeline, &log)
            .await;
    }
}

/// Copy an Ethernet frame from the scrimlet into `frame`, adding a sidecar
/// header after the Ethernet header. Returns the new frame length, or `None`
/// if `msg` is too short to hold an Ethernet header.
fn add_sidecar_header(
    frame: &mut [u8],
    msg: &[u8],
    index: usize,
) -> Option<usize> {
    let n = msg.len();
    if n < ETH_HDR_LEN {
        return None;
    }
    frame[..ETH_HDR_LEN].clone_from_slice(&msg[..ETH_HDR_LEN]);
    let orig_ethertype = [frame[12], frame[13]];
    frame[12] = 0x09;
    frame[13] = 0x01;
    // set up sidecar header
    let portnum = (index as u16 + 1).to_be_bytes();
    frame[14] = 0; // sc_code = forward from userspace
    frame[15] = 0; // pad
    frame[16] = portnum[0];
    frame[17] = portnum[1];
    frame[18] = portnum[0];
    frame[19] = portnum[1];
    frame[20] = orig_ethertype[0];
    frame[21] = orig_ethertype[1];
    // The rest of the sidecar header is zero. Frame buffers are reused, so
    // set it explicitly.
    frame[22..ETH_HDR_LEN + SIDECAR_HDR_LEN].fill(0);
    let m = n + SIDECAR_HDR_LEN;
    frame[ETH_HDR_LEN + SIDECAR_HDR_LEN..m]
        .clone_from_slice(&msg[ETH_HDR_LEN..n]);
    Some(m)
}

async fn run_egress_packet_handler(
    index: usize,
    switch: Switch,
    pipeline: &Mutex<Box<dyn Pipeline>>,
    log: Logger,
) {
    info!(log, "egress packet handler is running for port {}", index);
    let dh = switch.ports[index].scrimlet;
    let mtu = switch.ports[index].mtu + L2_HEADROOM;
    let mut bufs = vec![vec![0u8; mtu]; RX_BATCH];
    let mut frames = vec![vec![0u8; mtu]; RX_BATCH];
    let mut lens = Vec::with_capacity(RX_BATCH);
    loop {
        recv_batch(dh, &mut bufs, &mut lens, index, &log).await;
        let mut pkts: Vec<packet_in<'_>> = Vec::with_capacity(lens.len());
        for ((msg, frame), &n) in bufs.iter().zip(frames.iter_mut()).zip(&lens)
        {
            match add_sidecar_header(frame, &msg[..n], index) {
                Some(m) => pkts.push(packet_in::new(&frame[..m])),
                None => {
                    debug!(log, "dropping {n} byte runt frame on port {index}")
                }
            }
        }
        handle_internal_packets(index + 1, &mut pkts, &switch, pipeline, &log);
    }
}

fn handle_internal_packets(
    index: usize,
    pkts: &mut [packet_in<'_>],
    switch: &Switch,
    pipeline: &Mutex<Box<dyn Pipeline>>,
    log: &Logger,
) {
    let outputs: Vec<_> = {
        let mut pl = pipeline.lock().unwrap();
        pkts.iter_mut()
            .map(|pkt| pl.process_packet(index as u16, pkt))
            .collect()
    };
    for (mut out_pkt, port) in outputs.into_iter().flatten() {
        if port == 0 {
            debug!(
                log,
                "egress port=0 for internal packet on index {index}, dropping"
            );
            continue;
        }
        handle_packet_to_ext_port(&mut out_pkt, switch, port, log);
    }
}

async fn handle_external_packets(
    index: usize,
    pkts: &mut [packet_in<'_>],
    switch: &Switch,
    pipeline: &Mutex<Box<dyn Pipeline>>,
    log: &Logger,
) {
    let outputs: Vec<_> = {
        let mut pl = pipeline.lock().unwrap();
        pkts.iter_mut()
            .map(|pkt| pl.process_packet(index as u16, pkt))
            .collect()
    };
    for (mut out_pkt, port) in outputs.into_iter().flatten() {
        // packet is going to CPU port
        if port == 0 {
            handle_packet_to_cpu_port(&mut out_pkt, switch, log).await;
        }
        // packet is passing through
        else {
            handle_packet_to_ext_port(&mut out_pkt, switch, port, log);
        }
    }
}

fn handle_packet_to_ext_port(
    pkt: &mut packet_out<'_>,
    switch: &Switch,
    port: u16,
    log: &Logger,
) {
    let Some(sp) = (port as usize)
        .checked_sub(1)
        .and_then(|i| switch.ports.get(i))
    else {
        warn!(
            log,
            "egress port {port} out of range (1..={}), dropping",
            switch.ports.len(),
        );
        return;
    };
    let dh = sp.sidecar;

    //TODO avoid copying the whole packet
    let mut out = pkt.header_data.clone();
    out.extend_from_slice(pkt.payload_data);

    match dlpi::send(dh, &[], out.as_slice(), None) {
        Ok(_) => {}
        Err(e) => {
            error!(log, "tx (ext,0): {}", e);
        }
    }
}

async fn handle_packet_to_cpu_port(
    pkt: &mut packet_out<'_>,
    switch: &Switch,
    log: &Logger,
) {
    // get the destination port
    // 16 =
    //   size_of(ethernet) = 14 +
    //   offset(sidecar.sc_egress) = 2
    let portnum =
        u16::from_be_bytes([pkt.header_data[16], pkt.header_data[17]]) as usize;

    if portnum == 0 {
        warn!(log, "got sidecar egress port of 0");
        warn!(log, "this is probably a p4 program bug");
        warn!(log, "dropping packet");
        return;
    }

    if portnum > switch.ports.len() {
        warn!(
            log,
            "portnum too large, {} of {}",
            portnum - 1,
            switch.ports.len() - 1
        );
        return;
    }
    let dh = switch.ports[portnum - 1].scrimlet;

    // replace sidecar ethertype with encapsulated packet ethertype
    let et0 = pkt.header_data[20];
    let et1 = pkt.header_data[21];
    let eth = &mut pkt.header_data.as_mut_slice()[..14];
    eth[12] = et0;
    eth[13] = et1;

    //TODO avoid copying the whole packet
    let mut out = eth.to_vec();
    // skip sidecar header and write out L3 header
    // 38 = 14 (eth) + 24 (sidecar)
    let l3 = &pkt.header_data.as_mut_slice()[38..];
    out.extend_from_slice(l3);
    out.extend_from_slice(pkt.payload_data);

    match dlpi::send(dh, &[], out.as_slice(), None) {
        Ok(_) => {}
        Err(e) => {
            error!(log, "tx (int,0): {}", e);
        }
    }
}

#[tokio::main]
async fn main() {
    let log = init_logger();

    if let Err(e) = run(log.clone()).await {
        error!(log, "{}", e);
    }
}

async fn run(log: Logger) -> Result<()> {
    let cli = Cli::parse();
    let txt = read_to_string(&cli.config)
        .map_err(|e| anyhow!("read config file {} error: {}", cli.config, e))?;

    let config: Config = toml::from_str(&txt).map_err(|e| {
        anyhow!("parse config file {} error: {}", cli.config, e)
    })?;

    println!("{:#?}", config);

    let sw = Switch::new(&config.ports)?;
    let radix = u16::try_from(config.ports.len() + 1)
        .map_err(|_| anyhow!("too many ports: {}", config.ports.len()))?;
    let (_lib, pipe) = load_program(&config.p4_program, radix)?;
    let pipe = Arc::new(Mutex::new(pipe));

    for (index, _) in sw.ports.iter().enumerate() {
        let sw_ = sw.clone();
        let pipe_ = pipe.clone();
        let log_ = log.clone();
        tokio::spawn(async move {
            run_ingress_packet_handler(index, sw_, &pipe_, log_).await;
        });
        let sw_ = sw.clone();
        let pipe_ = pipe.clone();
        let log_ = log.clone();
        tokio::spawn(async move {
            run_egress_packet_handler(index, sw_, &pipe_, log_).await;
        });
    }

    //TODO as parameters
    let server = format!("{}/server", cli.uds_path);
    let client = format!("{}/client", cli.uds_path);

    let _ = std::fs::remove_file(&server);

    let uds = UnixDatagram::bind(&server)
        .map_err(|e| anyhow!("failed to open management socket: {}", e))?;

    loop {
        let mut buf = vec![0u8; 10240];
        let n = match uds.recv(&mut buf).await {
            Ok(n) => n,
            Err(e) => {
                error!(log, "management socket recv: {}", e);
                continue;
            }
        };
        let msg: softnpu::ManagementRequest =
            match serde_json::from_slice(&buf[..n]) {
                Ok(msg) => msg,
                Err(_) => continue,
            };

        if let Err(e) = softnpu::handle_management_message(
            msg,
            &pipe,
            &uds,
            client.as_ref(),
            config.ports.len(),
        )
        .await
        {
            error!(log, "management request failed"; "error" => %e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_header_fits_largest_frame() {
        // Standard, the dev environment's jumbo MTU, and propolis's maximum.
        for mtu in [1500, 9000, 9216] {
            // Largest frame from the scrimlet: Ethernet + 802.1Q tag + MTU.
            let msg = vec![0xaa; mtu + ETH_HDR_LEN + 4];
            let mut frame = vec![0xff; mtu + L2_HEADROOM];
            let m = add_sidecar_header(&mut frame, &msg, 0).unwrap();
            assert_eq!(m, msg.len() + SIDECAR_HDR_LEN, "mtu {mtu}");
            assert_eq!(&frame[12..14], &[0x09, 0x01], "mtu {mtu}");
            assert!(
                frame[22..ETH_HDR_LEN + SIDECAR_HDR_LEN]
                    .iter()
                    .all(|&b| b == 0),
                "mtu {mtu}"
            );
            assert_eq!(
                &frame[ETH_HDR_LEN + SIDECAR_HDR_LEN..m],
                &msg[ETH_HDR_LEN..],
                "mtu {mtu}"
            );
        }
    }

    #[test]
    fn sidecar_header_rejects_runt() {
        let mut frame = vec![0; 64];
        assert_eq!(add_sidecar_header(&mut frame, &[0; 13], 0), None);
        assert_eq!(add_sidecar_header(&mut frame, &[0; 14], 0), Some(38));
    }
}
