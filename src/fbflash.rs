//! Direct-USB fastboot writer: speaks the fastboot protocol straight to the
//! phone's bulk endpoints, bypassing the host `fastboot` binary.
//!
//! Why this exists: a sibling-pack boot loads an ABL that can't fully talk
//! to its Titan M, so `getvar:unlocked` returns an unparseable `error`
//! string. The host `fastboot` binary refuses to flash anything on that
//! response ("error getting device locked state", exit -1). This writer
//! never calls `getvar:unlocked`, so it just lets the ABL decide whether
//! to accept each `flash:` command. If the ABL still refuses, we see the
//! phone's own FAIL reason instead of the client bailing before the wire.
//!
//! The protocol is the same one AOSP documents in fastboot_protocol.txt:
//! each command is up to 64 ASCII bytes on the bulk-OUT endpoint, each
//! response is 4 bytes of status (`OKAY`/`FAIL`/`INFO`/`DATA`) + text on
//! bulk-IN. `download:` is followed by raw payload bytes; `flash:` writes
//! the last download to the named partition.
//!
//! Scope: minimum needed to flash one partition from an `.img` file. No
//! getvar, no reboot, no userspace fastboot magic. Keep it boring.
//!
//! All transfers go to the phone's bulk endpoints. We never touch any
//! kernel-held serial device; USB-CDC doesn't apply here.

use anyhow::{anyhow, bail, Context, Result};
use rusb::{Direction, TransferType, UsbContext};
use std::path::Path;
use std::time::Duration;

/// Google's USB vendor id. Every PID the Pixel ships to fastboot sits under
/// it (4ee0/4ee1/4ee2 are the common ones; we match by interface instead
/// so a new PID works without a code change).
const VID_GOOGLE: u16 = 0x18d1;

/// The three bytes the fastboot interface advertises in its descriptor,
/// from fastboot_protocol.txt. Matching on the interface, not the PID,
/// is how the reference `fastboot` binary finds the phone too.
const FB_CLASS: u8 = 0xff;
const FB_SUBCLASS: u8 = 0x42;
const FB_PROTOCOL: u8 = 0x03;

/// Command/response timeout. Generous because a `flash:bootloader` on the
/// phone side can spend several seconds erasing the UFS region before any
/// INFO/OKAY comes back.
const CMD_TIMEOUT: Duration = Duration::from_secs(30);

/// Bulk write chunk. The Pixel accepts any size up to a few MB but 1 MB
/// is a good tradeoff between syscall overhead and per-transfer timeout.
const BULK_WRITE: usize = 1024 * 1024;

/// Max response length we care to read in one go. Fastboot responses are
/// 4 ASCII status bytes + up to 60 bytes of message, so 64 is the spec.
const MAX_RESP: usize = 64;

pub struct FastbootDevice {
    handle: rusb::DeviceHandle<rusb::Context>,
    interface: u8,
    ep_in: u8,
    ep_out: u8,
    /// Reported USB serial (iSerialNumber), for logging.
    pub serial: String,
}

/// Open the one Pixel in fastboot mode. If several are attached the caller
/// disambiguates with the USB serial; passing None works when there's one.
pub fn open(wanted_serial: Option<&str>) -> Result<FastbootDevice> {
    let ctx = rusb::Context::new().context("initializing libusb")?;
    let list = ctx.devices().context("listing USB devices")?;
    let mut matches: Vec<FastbootDevice> = Vec::new();
    let mut tried = 0usize;
    for device in list.iter() {
        let desc = match device.device_descriptor() {
            Ok(d) => d,
            Err(_) => continue,
        };
        if desc.vendor_id() != VID_GOOGLE {
            continue;
        }
        tried += 1;
        let Some((interface, ep_in, ep_out)) = find_fastboot_interface(&device, &desc)? else {
            continue;
        };
        let handle = match device.open() {
            Ok(h) => h,
            Err(e) => {
                eprintln!(
                    "skipping {:04x}:{:04x}: {e} (try `sudo` or a udev rule for 18d1)",
                    desc.vendor_id(),
                    desc.product_id()
                );
                continue;
            }
        };
        handle.set_auto_detach_kernel_driver(true).ok();
        handle
            .claim_interface(interface)
            .with_context(|| format!("claiming fastboot interface {interface}"))?;
        let serial = handle
            .read_serial_number_string_ascii(&desc)
            .unwrap_or_default();
        if let Some(want) = wanted_serial {
            if want != serial {
                handle.release_interface(interface).ok();
                continue;
            }
        }
        matches.push(FastbootDevice {
            handle,
            interface,
            ep_in,
            ep_out,
            serial,
        });
    }
    match matches.len() {
        0 if tried == 0 => bail!(
            "no Google USB device found. Is the phone in fastboot and the cable connected?"
        ),
        0 => bail!(
            "no Pixel in fastboot mode found (saw {tried} Google device(s) but none exposed \
             a fastboot interface — a phone in ROM-recovery or ADB doesn't count)"
        ),
        1 => Ok(matches.into_iter().next().unwrap()),
        n => {
            let serials: Vec<String> = matches.iter().map(|d| d.serial.clone()).collect();
            bail!(
                "{n} Pixels in fastboot: {}; pick one with --serial",
                serials.join(", ")
            )
        }
    }
}

/// Walk the device's active configuration looking for an interface tagged
/// with the fastboot class/subclass/protocol. Returns (interface_number,
/// bulk IN endpoint address, bulk OUT endpoint address).
fn find_fastboot_interface(
    device: &rusb::Device<rusb::Context>,
    desc: &rusb::DeviceDescriptor,
) -> Result<Option<(u8, u8, u8)>> {
    for cfg_idx in 0..desc.num_configurations() {
        let cfg = device.config_descriptor(cfg_idx)?;
        for interface in cfg.interfaces() {
            for alt in interface.descriptors() {
                if alt.class_code() != FB_CLASS
                    || alt.sub_class_code() != FB_SUBCLASS
                    || alt.protocol_code() != FB_PROTOCOL
                {
                    continue;
                }
                let mut ep_in = None;
                let mut ep_out = None;
                for ep in alt.endpoint_descriptors() {
                    if ep.transfer_type() != TransferType::Bulk {
                        continue;
                    }
                    match ep.direction() {
                        Direction::In => ep_in = Some(ep.address()),
                        Direction::Out => ep_out = Some(ep.address()),
                    }
                }
                let (i, o) = match (ep_in, ep_out) {
                    (Some(i), Some(o)) => (i, o),
                    _ => continue,
                };
                return Ok(Some((alt.interface_number(), i, o)));
            }
        }
    }
    Ok(None)
}

#[derive(Debug, Clone)]
enum Reply {
    Okay(String),
    Info(String),
    Data(u32),
    Fail(String),
}

impl FastbootDevice {
    /// Write one command string to the bulk-OUT endpoint. The phone's
    /// fastboot engine reads one command per bulk packet, so we send it
    /// as a single write, truncating to the 64-byte limit the spec allows.
    fn write_command(&self, cmd: &str) -> Result<()> {
        ensure_ascii(cmd)?;
        if cmd.len() > MAX_RESP {
            bail!("fastboot command too long ({} > 64 bytes): {cmd}", cmd.len());
        }
        self.handle
            .write_bulk(self.ep_out, cmd.as_bytes(), CMD_TIMEOUT)
            .with_context(|| format!("sending `{cmd}`"))?;
        Ok(())
    }

    /// Read exactly one 4-byte-prefixed reply packet.
    fn read_reply(&self) -> Result<Reply> {
        let mut buf = [0u8; MAX_RESP];
        let n = self
            .handle
            .read_bulk(self.ep_in, &mut buf, CMD_TIMEOUT)
            .context("reading fastboot reply")?;
        if n < 4 {
            bail!("short fastboot reply ({n} bytes): {:?}", &buf[..n]);
        }
        let tag = std::str::from_utf8(&buf[..4]).unwrap_or("????");
        let rest = String::from_utf8_lossy(&buf[4..n]).trim_end().to_string();
        Ok(match tag {
            "OKAY" => Reply::Okay(rest),
            "INFO" => Reply::Info(rest),
            "FAIL" => Reply::Fail(rest),
            "DATA" => {
                // `DATAHHHHHHHH`: hex size the phone is ready to receive.
                let size = u32::from_str_radix(&rest, 16).with_context(|| {
                    format!("bad DATA size from phone: {rest:?}")
                })?;
                Reply::Data(size)
            }
            _ => bail!("unknown fastboot reply tag {tag:?} (payload {rest:?})"),
        })
    }

    /// Read replies until something non-INFO arrives, echoing INFOs as the
    /// reference client does. Returns the terminal reply (OKAY/FAIL/DATA).
    fn read_until_terminal(&self) -> Result<Reply> {
        loop {
            match self.read_reply()? {
                Reply::Info(msg) => println!("  (bootloader) {msg}"),
                other => return Ok(other),
            }
        }
    }

    /// Run a getvar — useful for the `probe` subcommand, and for showing
    /// what the ABL thinks it is before we start writing.
    pub fn getvar(&self, name: &str) -> Result<String> {
        self.write_command(&format!("getvar:{name}"))?;
        match self.read_until_terminal()? {
            Reply::Okay(v) => Ok(v),
            Reply::Fail(reason) => bail!("getvar:{name} failed: {reason}"),
            Reply::Data(_) => bail!("getvar:{name} unexpectedly returned DATA"),
            Reply::Info(_) => unreachable!("read_until_terminal filters INFO"),
        }
    }

    /// Upload one image into the phone's download buffer with `download:`.
    fn download(&self, payload: &[u8]) -> Result<()> {
        let size = u32::try_from(payload.len())
            .map_err(|_| anyhow!("image is >4 GiB, fastboot's download size is a u32"))?;
        self.write_command(&format!("download:{:08x}", size))?;
        match self.read_until_terminal()? {
            Reply::Data(advertised) => {
                if advertised != size {
                    bail!(
                        "phone wants {advertised} bytes but the image is {size}; refusing to send"
                    );
                }
            }
            Reply::Fail(reason) => bail!("phone refused download: {reason}"),
            Reply::Okay(_) => bail!("phone OKAY'd a download before receiving it"),
            Reply::Info(_) => unreachable!(),
        }
        for chunk in payload.chunks(BULK_WRITE) {
            self.handle
                .write_bulk(self.ep_out, chunk, CMD_TIMEOUT)
                .context("uploading image payload")?;
        }
        match self.read_until_terminal()? {
            Reply::Okay(_) => Ok(()),
            Reply::Fail(reason) => bail!("phone rejected upload: {reason}"),
            other => bail!("unexpected reply after upload: {other:?}"),
        }
    }

    /// Flash the most recently downloaded image to `partition`. INFO
    /// messages are printed as the phone emits them (erase progress,
    /// warnings about missing slots, and so on).
    pub fn flash(&self, partition: &str, image: &Path) -> Result<()> {
        let bytes = std::fs::read(image)
            .with_context(|| format!("reading {}", image.display()))?;
        println!(
            "download {} ({} bytes) → phone buffer",
            image.display(),
            bytes.len()
        );
        self.download(&bytes)?;
        println!("flash:{partition}");
        self.write_command(&format!("flash:{partition}"))?;
        match self.read_until_terminal()? {
            Reply::Okay(msg) => {
                if msg.is_empty() {
                    println!("  OKAY");
                } else {
                    println!("  OKAY {msg}");
                }
                Ok(())
            }
            Reply::Fail(reason) => bail!(
                "phone refused flash:{partition}: {reason}. If this says \"not allowed in locked \
                 state\" or similar, no client-side workaround can get past it — the ABL \
                 itself is the gate."
            ),
            other => bail!("unexpected reply after flash:{partition}: {other:?}"),
        }
    }

    /// Issue `reboot-bootloader`. The phone drops off USB, re-enumerates
    /// having re-read its (just-flashed) bootloader from storage.
    pub fn reboot_bootloader(&self) -> Result<()> {
        self.write_command("reboot-bootloader")?;
        match self.read_until_terminal()? {
            Reply::Okay(_) => Ok(()),
            Reply::Fail(reason) => bail!("reboot-bootloader failed: {reason}"),
            other => bail!("unexpected reply to reboot-bootloader: {other:?}"),
        }
    }
}

impl Drop for FastbootDevice {
    fn drop(&mut self) {
        self.handle.release_interface(self.interface).ok();
    }
}

fn ensure_ascii(s: &str) -> Result<()> {
    if !s.is_ascii() {
        bail!("fastboot commands must be ASCII, got {s:?}");
    }
    Ok(())
}
